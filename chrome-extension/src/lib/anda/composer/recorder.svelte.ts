import {
  captureLivePcm,
  listenContinuously,
  type ContinuousVoiceHandle,
  type LivePcmCapture
} from './continuous-voice'
import type { OpenSpeechInput, SpeechInput } from '../client/live-transcription'
import { pcmFramesToWavBytes } from '../client/voice'
import { bytesToBase64 } from '$lib/utils/base64'
import { getMessage } from '$lib/i18n'
import type {
  PageAudioResult,
  VoiceCapabilities,
  VoiceProvider,
  VoiceRecordingInput
} from '../client/types'
import {
  audioCaptureErrorMessage,
  audioExtensionForMime,
  blobToBase64,
  chromeSpeechErrorMessage,
  isPermissionError,
  preferredRecordingMimeType,
  speechRecognitionConstructor,
  speechRecognitionErrorMessage,
  speechRecognitionSupported,
  type BrowserSpeechRecognition,
  type BrowserSpeechRecognitionError,
  type BrowserSpeechRecognitionEvent
} from './voice'

export type VoiceStage = 'idle' | 'recording' | 'recorded' | 'processing'

/**
 * The side panel's page-context capture, when the composer is wired to it.
 * Each pair is present or absent together; absent means "use the local path".
 */
export interface PageCaptureBridge {
  startSpeech?: (language: string) => Promise<void>
  stopSpeech?: () => Promise<string>
  cancelSpeech?: () => Promise<void>
  startAudio?: (mimeType?: string) => Promise<void>
  stopAudio?: () => Promise<PageAudioResult>
  cancelAudio?: () => Promise<void>
}

/** A microphone stream plus the level meter driven from it. */
export interface LocalRecording {
  /** Resolves with the recorded audio once `stop()` completes. */
  readonly blob: Promise<Blob>
  readonly mimeType: string
  stop(): void
  dispose(): void
}

/**
 * The browser APIs the local capture paths need. `browserVoicePlatform()` is
 * the production adapter; tests pass a fake, which is why this module has no
 * direct `window`, `navigator`, or `MediaRecorder` reference.
 */
export interface VoicePlatform {
  language(): string
  /** Whether the browser exposes SpeechRecognition, without allocating one. */
  speechRecognitionSupported(): boolean
  /** null when the browser has no SpeechRecognition. */
  createSpeechRecognition(): BrowserSpeechRecognition | null
  /** null when the browser cannot record; rejects when the mic is refused. */
  startRecording(acceptedFormats: string[]): Promise<LocalRecording> | null
  /** Optional 16 kHz mono PCM worklet capture for live streaming push-to-talk. */
  startLivePcm?(
    signal: AbortSignal,
    callbacks: {
      append: (chunks: Float32Array[]) => void
      level: (value: number) => void
      limitReached: () => void
      failed: () => void
    }
  ): Promise<LivePcmCapture> | null
  /** Drives `onLevel` until the returned handle is disposed. */
  meter(recording: LocalRecording | null, onLevel: (level: number) => void): () => void
  /** Encodes recorded audio for the daemon. */
  toBase64(blob: Blob): Promise<string>
  now(): number
}

export interface VoiceRecorderOptions {
  /** Formats the daemon accepts, used to pick a recording MIME type. */
  capabilities(): VoiceCapabilities
  /** Whether the reply should be spoken back. */
  ttsEnabled(): boolean
  /** Delivers the finished turn; rejecting surfaces as `error`. */
  send(input: VoiceRecordingInput): Promise<void>
  interrupt?: () => void
  duck?: () => void
  unduck?: () => void
  commitCue?: () => void
  openSpeechInput?: OpenSpeechInput
  warmSpeechInput?: () => void
  page?: () => PageCaptureBridge
  platform?: VoicePlatform
}

/**
 * The composer's push-to-talk recorder across all four capture paths: browser
 * speech recognition or raw audio, each either in the page (through the side
 * panel's service worker) or locally in the panel.
 *
 * The view reads `stage`, `transcript`, `error`, `level`, and `provider`, and
 * drives the whole machine with `toggle()` / `cancel()`. Path selection is
 * internal and falls back: Chrome speech degrades to Anda audio when
 * recognition will not start, and page capture degrades to local capture unless
 * the failure was a denied permission (retrying locally would only prompt
 * again).
 *
 * `stage` always returns to 'idle', and every failure lands in `error` rather
 * than rejecting, so a view can call these verbs without a try/catch.
 */
export class VoiceRecorder {
  #generation = 0
  #listener?: AbortController
  continuous = $state(false)
  #starting = false
  #permissionDenied = false
  #options: VoiceRecorderOptions
  #platform: VoicePlatform

  stage = $state<VoiceStage>('idle')
  transcript = $state('')
  error = $state('')
  level = $state(0)
  provider = $state<VoiceProvider>('anda')
  /** True once the user picked a provider, so auto-selection stops overriding. */
  providerSelected = $state(false)

  #speechRecognition: BrowserSpeechRecognition | null = null
  #speechMode: 'local' | 'page' | null = null
  #finalTranscript = ''
  #stopRequested = false
  #fatalError = ''
  #discardRecognition = false

  #recording: LocalRecording | null = null
  #livePcm: LivePcmCapture | null = null
  #livePcmAbort: AbortController | null = null
  #livePcmStream: SpeechInput | null = null
  #audioMode: 'local' | 'page' | null = null
  #discardRecording = false
  #stopMeter: (() => void) | null = null

  constructor(options: VoiceRecorderOptions) {
    this.#options = options
    this.#platform = options.platform || browserVoicePlatform()
  }

  get recording(): boolean {
    return this.stage === 'recording'
  }

  selectProvider(provider: VoiceProvider): void {
    this.provider = provider
    this.providerSelected = true
    this.error = ''
  }

  /** Optional preparation runs under the same cancellation signal as microphone capture. */
  async toggleContinuous(prepare?: (signal: AbortSignal) => Promise<void>): Promise<void> {
    if (this.continuous) return this.cancel()
    if (this.stage !== 'idle' || this.provider !== 'anda' || this.#starting) return
    this.error = ''
    this.transcript = ''
    this.continuous = true
    this.stage = 'processing'
    const generation = ++this.#generation
    const listener = new AbortController()
    this.#listener = listener
    const failed = (error?: unknown) => {
      if (generation !== this.#generation) return
      void this.cancel()
      this.error = audioCaptureErrorMessage(
        error ? errorText(error) : getMessage('andaVoiceStartFailed')
      )
    }
    let stream: SpeechInput | undefined
    let streamAbort: AbortController | undefined
    let detachStreamAbort: (() => void) | undefined
    let attempted = false
    let continuousHandle: ContinuousVoiceHandle | undefined
    const clearUtteranceStream = (abort: boolean) => {
      detachStreamAbort?.()
      detachStreamAbort = undefined
      if (abort) streamAbort?.abort()
      streamAbort = undefined
      stream = undefined
      attempted = false
    }
    const openUtteranceStream = () => {
      if (attempted || listener.signal.aborted) return
      attempted = true
      const currentAbort = new AbortController()
      streamAbort = currentAbort
      const abortOnEnd = () => currentAbort.abort()
      listener.signal.addEventListener('abort', abortOnEnd, { once: true })
      detachStreamAbort = () => listener.signal.removeEventListener('abort', abortOnEnd)
      stream = this.#options.openSpeechInput?.(currentAbort.signal, (text) => {
        if (!listener.signal.aborted && !currentAbort.signal.aborted) {
          this.transcript = text
          continuousHandle?.setCaption(text)
        }
      })
    }
    const discardUtteranceStream = () => {
      clearUtteranceStream(true)
      if (!listener.signal.aborted) {
        this.transcript = ''
        continuousHandle?.setCaption('')
      }
    }
    const submit = async (encodeWav: () => string) => {
      this.stage = 'processing'
      this.#options.commitCue?.()
      const transcript = await stream?.commit().catch(() => undefined)
      clearUtteranceStream(false)
      if (listener.signal.aborted) return
      this.transcript = ''
      if (transcript === '') {
        this.stage = 'recording'
        this.#options.warmSpeechInput?.()
        return
      }
      await this.#deliver({
        signal: listener.signal,
        voiceProvider: 'anda',
        ...(transcript
          ? { transcript }
          : {
              audioBase64: encodeWav(),
              fileName: this.#audioFileName('audio/wav'),
              mimeType: 'audio/wav'
            }),
        ttsEnabled: this.#options.ttsEnabled()
      })
      if (!listener.signal.aborted) this.#options.warmSpeechInput?.()
    }
    try {
      if (prepare) {
        await prepare(listener.signal)
        if (listener.signal.aborted) return
      }
      continuousHandle = await listenContinuously(listener.signal, {
        ready: () => {
          this.stage = 'recording'
          this.#options.warmSpeechInput?.()
        },
        start: () => this.#options.interrupt?.(),
        duck: () => this.#options.duck?.(),
        unduck: () => this.#options.unduck?.(),
        prepare: openUtteranceStream,
        discard: discardUtteranceStream,
        level: (level) => {
          this.level = level
        },
        busy: () => this.stage === 'processing',
        append: (frames) => {
          openUtteranceStream()
          stream?.append(frames)
        },
        utterance: (encodeWav) => void submit(encodeWav).catch(failed),
        failed
      })
    } catch (error) {
      failed(error)
    }
  }

  /** Starts recording, or stops an in-progress recording and sends it. */
  async toggle(): Promise<void> {
    if (this.continuous) return this.cancel()
    if (this.stage === 'recording' || this.stage === 'recorded') {
      await this.stop()
      return
    }
    await this.start()
  }

  async start(): Promise<void> {
    if (this.stage !== 'idle' || this.#starting) return
    this.#options.interrupt?.()
    this.#starting = true
    const generation = ++this.#generation
    try {
      this.transcript = ''
      const { chromeSpeech, andaVoice } = this.#available()

      if (this.provider === 'chrome' && chromeSpeech) {
        if (await this.#startSpeech()) {
          return
        }
        if (generation !== this.#generation) return
        const speechError = this.error
        if (andaVoice) {
          this.provider = 'anda'
          this.error = ''
          await this.#startAndaCapture()
          return
        }
        this.error = chromeSpeechErrorMessage(speechError)
        return
      }

      if (andaVoice) {
        this.provider = 'anda'
        await this.#startAndaCapture()
        return
      }
      this.error = getMessage('voiceUnavailable') || 'Selected voice service is unavailable.'
    } finally {
      if (generation === this.#generation) this.#starting = false
    }
  }

  /** Ends the recording and delivers the turn. */
  async stop(): Promise<void> {
    if (this.#starting) {
      await this.cancel()
      return
    }
    if (this.#speechMode === 'page') {
      await this.#finishPageSpeech()
      return
    }
    if (this.#audioMode === 'page') {
      await this.#finishPageAudio()
      return
    }
    if (this.#speechRecognition) {
      this.#stopRequested = true
      this.stage = 'processing'
      this.#speechRecognition.stop()
      return
    }
    if (this.#livePcm) {
      this.stage = 'processing'
      const capture = this.#livePcm
      const stream = this.#livePcmStream
      const abort = this.#livePcmAbort
      this.#livePcm = null
      this.#livePcmStream = null
      await this.#finishLivePcm(capture, stream, abort)
      return
    }
    if (this.#recording) {
      this.stage = 'processing'
      const recording = this.#recording
      recording.stop()
      await this.#finishLocalRecording(recording)
    }
  }

  /** Abandons the recording without sending anything. */
  async cancel(): Promise<void> {
    this.#generation++
    this.#listener?.abort()
    this.#listener = undefined
    if (this.continuous) this.transcript = ''
    this.continuous = false
    this.#options.interrupt?.()
    this.#starting = false
    this.#discardRecognition = true
    this.#discardRecording = true
    this.#stopRequested = false
    this.#fatalError = ''

    const page = this.#options.page?.()
    if (this.#speechMode === 'page') {
      await page?.cancelSpeech?.().catch(() => undefined)
      this.#speechMode = null
    }
    if (this.#audioMode === 'page') {
      await page?.cancelAudio?.().catch(() => undefined)
      this.#audioMode = null
    }
    if (this.#speechRecognition) {
      const recognition = this.#speechRecognition
      recognition.onend = null
      recognition.onresult = null
      recognition.onerror = null
      try {
        recognition.abort?.()
      } catch (_error) {
        try {
          recognition.stop()
        } catch (_stopError) {
          // Already stopped; nothing left to abandon.
        }
      }
      this.#speechRecognition = null
    }
    this.#recording?.stop()
    this.#cleanup()
    this.stage = 'idle'
    this.level = 0
  }

  #available(): { chromeSpeech: boolean; andaVoice: boolean } {
    const page = this.#options.page?.()
    return {
      chromeSpeech: Boolean(
        (page?.startSpeech && page.stopSpeech) || this.#platform.speechRecognitionSupported()
      ),
      andaVoice: this.#options.capabilities().transcription.length > 0
    }
  }

  async #startSpeech(): Promise<boolean> {
    const page = this.#options.page?.()
    if (page?.startSpeech && page.stopSpeech) {
      return this.#startPageSpeech(page)
    }
    return this.#startLocalSpeech()
  }

  async #startPageSpeech(page: PageCaptureBridge): Promise<boolean> {
    const generation = this.#generation
    this.#resetSpeechState()
    this.#speechMode = 'page'
    this.stage = 'recording'
    this.#startSyntheticPulse()
    try {
      await page.startSpeech?.(this.#platform.language())
      return true
    } catch (error) {
      if (generation !== this.#generation) return true
      this.#speechMode = null
      this.#cleanup()
      this.stage = 'idle'
      this.level = 0
      this.error = chromeSpeechErrorMessage(errorText(error))
      return false
    }
  }

  #startLocalSpeech(): boolean {
    const recognition = this.#platform.createSpeechRecognition()
    if (!recognition) {
      this.error =
        getMessage('voiceInputUnavailable') || 'Browser speech recognition is unavailable.'
      return false
    }

    this.#resetSpeechState()
    try {
      recognition.lang = this.#platform.language()
      recognition.continuous = true
      recognition.interimResults = true
      recognition.onresult = (event) => this.#onSpeechResult(event)
      recognition.onerror = (event) => this.#onSpeechError(event)
      recognition.onend = () => void this.#onSpeechEnd(recognition)
      this.#speechRecognition = recognition
      this.#speechMode = 'local'
      recognition.start()
      this.stage = 'recording'
      this.#startSyntheticPulse()
      return true
    } catch (error) {
      this.#speechRecognition = null
      this.#speechMode = null
      this.stage = 'idle'
      this.error = chromeSpeechErrorMessage(errorText(error))
      return false
    }
  }

  async #startAndaCapture(): Promise<void> {
    // The page bridge only returns a complete file. Prefer live PCM when
    // configured, keeping page and local file capture as fallbacks.
    if (!this.#options.openSpeechInput || !this.#platform.startLivePcm) {
      return this.#startFileCapture()
    }
    const generation = this.#generation
    const abort = new AbortController()
    const stream = this.#options.openSpeechInput(abort.signal, (text) => {
      if (generation === this.#generation && !abort.signal.aborted) this.transcript = text
    })
    if (!stream) return this.#startFileCapture()

    this.error = ''
    this.#discardRecording = false

    // cancel() must be able to close ASR while the permission prompt is open.
    this.#livePcmAbort = abort
    try {
      const capture = await this.#platform.startLivePcm(abort.signal, {
        append: (frames) => stream.append(frames),
        level: (level) => {
          if (generation === this.#generation) this.level = level
        },
        limitReached: () => {
          this.level = 0
          this.stage = 'recorded'
        },
        failed: () => {
          if (generation !== this.#generation || abort.signal.aborted) return
          this.#cleanup()
          this.stage = 'idle'
          this.level = 0
          this.error = audioCaptureErrorMessage(getMessage('andaVoiceStartFailed'))
        }
      })
      if (abort.signal.aborted) {
        capture?.dispose()
        return
      }
      if (capture) {
        this.#livePcm = capture
        this.#livePcmStream = stream
        this.#audioMode = 'local'
        this.#stopMeter?.()
        this.#stopMeter = null
        this.stage = 'recording'
        return
      }
    } catch (error) {
      if (abort.signal.aborted) return
      if (isPermissionError(errorText(error))) {
        this.#cleanup()
        this.stage = 'idle'
        this.error = audioCaptureErrorMessage(errorText(error))
        return
      }
    }
    abort.abort()
    this.#livePcmAbort = null
    await this.#startFileCapture()
  }

  async #startFileCapture(): Promise<void> {
    const generation = this.#generation
    const page = this.#options.page?.()
    if (page?.startAudio && page.stopAudio) {
      if (await this.#startPageAudio(page)) {
        return
      }
      // A denied microphone will only be denied again locally.
      if (generation !== this.#generation || this.#permissionDenied) {
        return
      }
    }
    await this.#startLocalAudio()
  }

  async #startPageAudio(page: PageCaptureBridge): Promise<boolean> {
    const generation = this.#generation
    this.#permissionDenied = false
    this.error = ''
    this.transcript = ''
    this.#discardRecording = false
    this.#audioMode = 'page'
    this.stage = 'recording'
    this.#startSyntheticPulse()
    try {
      await page.startAudio?.(
        preferredRecordingMimeType(this.#options.capabilities().transcription)
      )
      return true
    } catch (error) {
      if (generation !== this.#generation) return true
      this.#audioMode = null
      this.#cleanup()
      this.stage = 'idle'
      this.level = 0
      this.#permissionDenied = isPermissionError(errorText(error))
      this.error = audioCaptureErrorMessage(errorText(error))
      return false
    }
  }

  async #startLocalAudio(): Promise<void> {
    const generation = this.#generation
    this.error = ''
    this.#discardRecording = false
    this.#audioMode = 'local'

    const pending = this.#platform.startRecording(this.#options.capabilities().transcription)
    if (!pending) {
      this.error =
        getMessage('voiceInputUnavailable') || 'Voice input is unavailable in this browser.'
      return
    }
    try {
      const recording = await pending
      if (generation !== this.#generation) {
        recording.stop()
        recording.dispose()
        return
      }
      this.#recording = recording
      // A failed Chrome-speech attempt may have left the synthetic pulse running.
      this.#stopMeter?.()
      this.#stopMeter = this.#platform.meter(this.#recording, (level) => {
        this.level = level
      })
      this.stage = 'recording'
    } catch (error) {
      if (generation !== this.#generation) return
      this.#cleanup()
      this.stage = 'idle'
      this.error = audioCaptureErrorMessage(errorText(error))
    }
  }

  #onSpeechResult(event: BrowserSpeechRecognitionEvent): void {
    this.error = ''
    let interim = ''
    for (let index = event.resultIndex; index < event.results.length; index += 1) {
      const result = event.results[index]
      const transcript = result[0]?.transcript?.trim() || ''
      if (!transcript) {
        continue
      }
      if (result.isFinal) {
        this.#finalTranscript = `${this.#finalTranscript} ${transcript}`.trim()
      } else {
        interim = `${interim} ${transcript}`.trim()
      }
    }
    this.transcript = `${this.#finalTranscript} ${interim}`.trim()
    this.level = Math.min(1, Math.max(0.28, this.level + 0.18))
  }

  #onSpeechError(event: BrowserSpeechRecognitionError): void {
    const errorName = event.error || ''
    // Silence is normal mid-utterance, and an abort we asked for is not a fault.
    if (errorName === 'no-speech' || (errorName === 'aborted' && this.#discardRecognition)) {
      return
    }
    this.#fatalError = errorName || event.message || 'Browser speech recognition failed.'
    this.error = event.message || speechRecognitionErrorMessage(this.#fatalError)
  }

  async #onSpeechEnd(recognition: BrowserSpeechRecognition): Promise<void> {
    if (this.#discardRecognition || this.#fatalError) {
      await this.#finishSpeech()
      return
    }
    // Chrome ends recognition on every pause; restart until the user stops.
    if (!this.#stopRequested && this.stage === 'recording') {
      try {
        recognition.start()
        return
      } catch (error) {
        this.#fatalError = errorText(error)
        this.error = speechRecognitionErrorMessage(this.#fatalError)
      }
    }
    await this.#finishSpeech()
  }

  async #finishPageSpeech(): Promise<void> {
    const generation = this.#generation
    const page = this.#options.page?.()
    if (!page?.stopSpeech) {
      this.#failNotConnected()
      return
    }
    this.#stopRequested = true
    this.stage = 'processing'
    try {
      const transcript = (await page.stopSpeech()).trim()
      if (generation !== this.#generation) return
      this.#finalTranscript = transcript
      this.transcript = transcript
      await this.#finishSpeech()
    } catch (error) {
      if (generation !== this.#generation) return
      this.#speechMode = null
      this.#cleanup()
      this.level = 0
      this.error = chromeSpeechErrorMessage(errorText(error))
      this.stage = 'idle'
    }
  }

  async #finishSpeech(): Promise<void> {
    const transcript = this.transcript.trim() || this.#finalTranscript.trim()
    this.#speechRecognition = null
    this.#speechMode = null
    this.#cleanup()
    this.level = 0
    this.#stopRequested = false

    if (this.#discardRecognition) {
      this.#discardRecognition = false
      this.stage = 'idle'
      return
    }
    if (this.#fatalError) {
      this.#fatalError = ''
      this.stage = 'idle'
      return
    }
    if (!transcript) {
      this.error = getMessage('voiceNoSpeech') || 'No speech was recognized.'
      this.stage = 'idle'
      return
    }
    await this.#deliver({
      transcript,
      ttsEnabled: this.#options.ttsEnabled(),
      voiceProvider: this.provider
    })
  }

  async #finishPageAudio(): Promise<void> {
    const generation = this.#generation
    const page = this.#options.page?.()
    if (!page?.stopAudio) {
      this.#failNotConnected()
      return
    }
    this.stage = 'processing'
    let result: PageAudioResult | null = null
    try {
      result = await page.stopAudio()
    } catch (error) {
      if (generation === this.#generation) this.error = audioCaptureErrorMessage(errorText(error))
    } finally {
      if (generation === this.#generation) {
        this.#cleanup()
        this.level = 0
      }
    }
    if (generation !== this.#generation) return

    if (this.#discardRecording) {
      this.#discardRecording = false
      this.stage = 'idle'
      return
    }
    if (!result) {
      this.stage = 'idle'
      return
    }
    if (!result.audioBase64 || !result.mimeType) {
      this.error = getMessage('noVoiceCaptured')
      this.stage = 'idle'
      return
    }
    await this.#deliver({
      voiceProvider: 'anda',
      audioBase64: result.audioBase64,
      fileName: this.#audioFileName(result.mimeType),
      mimeType: result.mimeType,
      size: result.size,
      ttsEnabled: this.#options.ttsEnabled()
    })
  }

  async #finishLivePcm(
    capture: LivePcmCapture,
    stream: SpeechInput | null,
    abort: AbortController | null
  ): Promise<void> {
    const generation = this.#generation
    let frames: Float32Array[] = []
    const releaseAbort = (shouldAbort: boolean) => {
      if (shouldAbort) abort?.abort()
      if (this.#livePcmAbort === abort) this.#livePcmAbort = null
    }
    try {
      frames = capture.stop()
    } catch (error) {
      releaseAbort(true)
      if (generation === this.#generation) {
        this.#cleanup()
        this.level = 0
      }
      throw error
    }
    if (generation === this.#generation) {
      this.#stopMeter?.()
      this.#stopMeter = null
      this.#audioMode = null
      this.level = 0
    }
    if (generation !== this.#generation) {
      releaseAbort(true)
      return
    }
    if (this.#discardRecording) {
      this.#discardRecording = false
      releaseAbort(true)
      this.stage = 'idle'
      return
    }
    let transcript: string | undefined
    try {
      transcript = await stream?.commit().catch(() => undefined)
    } finally {
      releaseAbort(generation !== this.#generation)
    }
    if (generation !== this.#generation) return
    if (transcript === '') {
      this.error = getMessage('voiceNoSpeech') || 'No speech was recognized.'
      this.stage = 'idle'
      return
    }
    if (transcript) {
      this.transcript = transcript
      await this.#deliver({
        voiceProvider: 'anda',
        transcript,
        ttsEnabled: this.#options.ttsEnabled()
      })
      return
    }
    if (!frames.length) {
      this.error = getMessage('noVoiceCaptured')
      this.stage = 'idle'
      return
    }
    const wavBytes = pcmFramesToWavBytes(frames, 16_000)
    await this.#deliver({
      voiceProvider: 'anda',
      audioBase64: bytesToBase64(wavBytes),
      fileName: this.#audioFileName('audio/wav'),
      mimeType: 'audio/wav',
      size: wavBytes.byteLength,
      ttsEnabled: this.#options.ttsEnabled()
    })
  }

  async #finishLocalRecording(recording: LocalRecording): Promise<void> {
    const generation = this.#generation
    let blob: Blob | null = null
    try {
      blob = await recording.blob
    } catch (error) {
      if (generation === this.#generation) this.error = audioCaptureErrorMessage(errorText(error))
    } finally {
      if (generation === this.#generation) {
        this.#cleanup()
        this.level = 0
      }
    }
    if (generation !== this.#generation) return

    if (this.#discardRecording) {
      this.#discardRecording = false
      this.stage = 'idle'
      return
    }
    if (!blob?.size) {
      if (!this.error) {
        this.error = getMessage('noVoiceCaptured')
      }
      this.stage = 'idle'
      return
    }
    const audioBase64 = await this.#platform.toBase64(blob)
    if (generation !== this.#generation) return
    await this.#deliver({
      voiceProvider: this.provider,
      audioBase64,
      fileName: this.#audioFileName(recording.mimeType),
      mimeType: recording.mimeType,
      size: blob.size,
      ttsEnabled: this.#options.ttsEnabled()
    })
  }

  async #deliver(input: VoiceRecordingInput): Promise<void> {
    const generation = this.#generation
    try {
      this.stage = 'processing'
      await this.#options.send(input)
      if (generation === this.#generation) this.error = ''
    } catch (error) {
      if (generation === this.#generation) this.error = errorText(error)
    } finally {
      if (generation === this.#generation) this.stage = this.continuous ? 'recording' : 'idle'
    }
  }

  #audioFileName(mimeType: string): string {
    return `chrome_voice_${this.#platform.now()}.${audioExtensionForMime(mimeType)}`
  }

  #failNotConnected(): void {
    this.error = getMessage('voiceNotConnected') || 'Voice mode is not connected.'
    this.stage = 'idle'
  }

  #resetSpeechState(): void {
    this.error = ''
    this.transcript = ''
    this.#finalTranscript = ''
    this.#discardRecognition = false
    this.#stopRequested = false
    this.#fatalError = ''
  }

  /** Page capture gives no waveform, so decay a pulse to keep the orb alive. */
  #startSyntheticPulse(): void {
    this.#stopMeter?.()
    this.#stopMeter = this.#platform.meter(null, (level) => {
      this.level = this.stage === 'recording' ? Math.max(0.12, this.level * 0.86 || level) : 0
    })
  }

  #cleanup(): void {
    this.#stopMeter?.()
    this.#stopMeter = null
    this.#livePcmAbort?.abort()
    this.#livePcmAbort = null
    this.#livePcm?.dispose()
    this.#livePcm = null
    this.#livePcmStream = null
    this.#recording?.dispose()
    this.#recording = null
    this.#audioMode = null
  }
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/** The production {@link VoicePlatform}, backed by the panel's own window. */
export function browserVoicePlatform(): VoicePlatform {
  return {
    language: () => navigator.language || 'zh-CN',

    speechRecognitionSupported: () => speechRecognitionSupported(),

    createSpeechRecognition() {
      const Recognition = speechRecognitionConstructor()
      return Recognition ? new Recognition() : null
    },

    startRecording(acceptedFormats) {
      if (!navigator.mediaDevices?.getUserMedia || typeof MediaRecorder === 'undefined') {
        return null
      }
      return (async () => {
        const stream = await navigator.mediaDevices.getUserMedia({
          audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true }
        })
        try {
          const preferred = preferredRecordingMimeType(acceptedFormats)
          const recorder = new MediaRecorder(
            stream,
            preferred ? { mimeType: preferred } : undefined
          )
          const chunks: Blob[] = []
          recorder.ondataavailable = (event) => {
            if (event.data.size > 0) {
              chunks.push(event.data)
            }
          }
          const mimeType = recorder.mimeType || preferred || 'audio/webm'
          const blob = new Promise<Blob>((resolve) => {
            recorder.onstop = () => resolve(new Blob(chunks, { type: mimeType }))
          })
          recorder.start()
          return {
            blob,
            mimeType,
            stream,
            stop: () => {
              if (recorder.state === 'recording') {
                recorder.stop()
              }
            },
            dispose: () => {
              stream.getTracks().forEach((track) => track.stop())
            }
          } satisfies LocalRecording & { stream: MediaStream }
        } catch (error) {
          stream.getTracks().forEach((track) => track.stop())
          throw error
        }
      })()
    },

    startLivePcm(signal, callbacks) {
      if (
        !navigator.mediaDevices?.getUserMedia ||
        typeof AudioContext === 'undefined' ||
        typeof AudioWorkletNode === 'undefined'
      ) {
        return null
      }
      return captureLivePcm(signal, callbacks)
    },

    toBase64: (blob) => blobToBase64(blob),

    meter(recording, onLevel) {
      let frame: number | null = null
      const stream = (recording as (LocalRecording & { stream?: MediaStream }) | null)?.stream
      if (!stream || typeof AudioContext === 'undefined') {
        // No waveform available: let the caller decay its own synthetic level.
        const pulse = () => {
          onLevel(0.12)
          frame = requestAnimationFrame(pulse)
        }
        pulse()
        return () => {
          if (frame !== null) {
            cancelAnimationFrame(frame)
          }
        }
      }

      const context = new AudioContext()
      const analyser = context.createAnalyser()
      analyser.fftSize = 256
      context.createMediaStreamSource(stream).connect(analyser)
      const samples = new Uint8Array(analyser.frequencyBinCount)
      const update = () => {
        analyser.getByteFrequencyData(samples)
        const total = samples.reduce((sum, sample) => sum + sample, 0)
        onLevel(Math.min(1, total / samples.length / 120))
        frame = requestAnimationFrame(update)
      }
      update()
      return () => {
        if (frame !== null) {
          cancelAnimationFrame(frame)
        }
        void context.close().catch(() => undefined)
      }
    },

    now: () => Date.now()
  }
}
