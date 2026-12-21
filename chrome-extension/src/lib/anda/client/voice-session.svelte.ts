import { getMessage } from '$lib/i18n'
import type { DaemonApi } from './daemon'
import type { PollConversation } from './poll-conversation'
import { playVoiceStream, type PlaybackGainController } from './voice-playback'
import { LiveTranscription } from './live-transcription'
import type {
  DaemonVoiceCapabilities,
  PageAudioResult,
  PageSpeechResult,
  TranscriptionToolOutput,
  TtsToolOutput,
  VoiceCapabilities,
  VoiceProvider,
  VoiceRecordingInput
} from './types'
import {
  isAudioResource,
  normalizeCapabilityFormats,
  normalTextForSpeech,
  normalizeVoiceRecordingAudio,
  playAudioArtifact,
  playVoiceTtsPipeline,
  prepareVoiceTtsText,
  splitVoiceTtsText,
  voiceTtsChunkChars
} from './voice'

/**
 * The side panel's channel to the service worker, which owns page-context
 * capture and Chrome TTS. Rejects when the worker reports a failure.
 */
export interface ExtensionMessenger {
  send<Result = unknown>(
    type: string,
    message?: Record<string, unknown>
  ): Promise<{ result?: Result }>
}

/**
 * Speech in and speech out for one side panel: capability discovery,
 * transcription, playback, and the page-context capture bridge.
 *
 * `capabilities` is discovered lazily — every verb that needs a capability
 * refreshes once before giving up, so a panel opened before the daemon
 * connected still works on the first try. Playback answers with the provider
 * that actually spoke, or null when none could, rather than throwing: a failed
 * `speak` is a UI state, not an error.
 *
 * Capture verbs mirror the service worker's page-speech and page-audio
 * protocols. `stop*` rejects when the worker reports an error or returns
 * nothing usable; `cancel*` is best-effort and never rejects.
 */
export class VoiceSession {
  #daemon: DaemonApi
  #messenger: ExtensionMessenger
  #speech?: AbortController
  #playback?: DaemonVoiceCapabilities['voice_playback']
  #audioContext?: AudioContext
  #playbackGain?: PlaybackGainController
  #replies?: PollConversation
  #turn = 0
  #liveAsr = false
  #reply?: string
  #replyRun?: Promise<boolean>
  speaking = $state(false)

  capabilities = $state<VoiceCapabilities>({
    transcription: [],
    daemonTts: [],
    chromeTts: false
  })

  constructor(daemon: DaemonApi, messenger: ExtensionMessenger) {
    this.#daemon = daemon
    this.#messenger = messenger
  }

  /** Re-reads Chrome TTS availability and, with a token, the daemon's formats. */
  async refreshCapabilities(): Promise<VoiceCapabilities> {
    const chromeTts = await this.#chromeTtsAvailable().catch(() => false)
    let next: VoiceCapabilities = { transcription: [], daemonTts: [], chromeTts }
    if (!this.#daemon.authorized) {
      this.#liveAsr = false
      this.#playback = undefined
    } else {
      const daemon = await this.#daemon.rpc<DaemonVoiceCapabilities>('capabilities', [])
      this.#playback = daemon.voice_playback
      this.#liveAsr = !!daemon.voice_asr
      next = {
        transcription: normalizeCapabilityFormats(daemon.transcription, ['wav']),
        daemonTts: normalizeCapabilityFormats(daemon.tts, ['mp3']),
        chromeTts
      }
    }
    this.capabilities = next
    return next
  }

  /** Transcribes a recording, transcoding it to a format the daemon accepts. */
  async transcribe(recording: VoiceRecordingInput): Promise<TranscriptionToolOutput> {
    if (this.capabilities.transcription.length === 0) {
      await this.refreshCapabilities()
    }
    if (this.capabilities.transcription.length === 0) {
      throw new Error(getMessage('voiceTranscriptionNotConfigured'))
    }
    if (!recording.audioBase64 || !recording.fileName) {
      throw new Error(getMessage('audioCaptureMissingData'))
    }
    const normalized = await normalizeVoiceRecordingAudio(
      recording,
      this.capabilities.transcription
    )
    const { output } = await this.#daemon.toolCall<TranscriptionToolOutput>('transcribe_audio', {
      file_name: normalized.fileName,
      audio_base64: normalized.audioBase64
    })
    return output
  }

  /** Retire late playback without sending /stop to the agent. */
  beginTurn(): number {
    this.stopSpeaking()
    return this.#turn
  }

  isCurrent(turn: number): boolean {
    return turn === this.#turn
  }

  openTranscription(signal: AbortSignal, caption: (text: string) => void) {
    if (this.#liveAsr) return new LiveTranscription(this.#daemon, signal, caption)
  }

  /** Pre-warms one upstream live ASR socket on the daemon when hands-free
   * streaming transcription is available. Fire-and-forget. */
  warmTranscription(): void {
    if (this.#liveAsr && this.#daemon.authorized) {
      void this.#daemon.rpc('voice/asr_warm', []).catch(() => {})
    }
  }

  /** Soft-ducks active playback to ~15% on early speech onset so brief coughs
   * or noise do not abruptly kill the assistant's reply. */
  duckSpeaking(): void {
    this.#playbackGain?.duck()
  }

  /** Smoothly restores ducked playback to 100% if speech onset was a false alarm. */
  unduckSpeaking(): void {
    this.#playbackGain?.unduck()
  }

  /** Subtle local synthesized audio cue (~35 ms) acknowledging a committed
   * hands-free utterance before the LLM's first spoken token arrives. */
  playCommitCue(): void {
    const context = this.#sharedAudioContext()
    if (
      !context ||
      typeof context.createOscillator !== 'function' ||
      typeof context.createGain !== 'function'
    ) {
      return
    }
    try {
      void context.resume?.().catch(() => {})
      const now = context.currentTime
      const osc = context.createOscillator()
      const gain = context.createGain()
      osc.type = 'sine'
      osc.frequency.setValueAtTime(660, now)
      osc.frequency.exponentialRampToValueAtTime?.(880, now + 0.035)
      gain.gain.setValueAtTime(0.0001, now)
      gain.gain.linearRampToValueAtTime?.(0.035, now + 0.008)
      gain.gain.exponentialRampToValueAtTime?.(0.0001, now + 0.04)
      osc.connect(gain)
      gain.connect(context.destination)
      osc.start(now)
      osc.stop(now + 0.042)
      osc.onended = () => {
        osc.disconnect()
        gain.disconnect()
      }
    } catch {
      // Non-critical earcon; ignore on restricted audio devices.
    }
  }

  #sharedAudioContext(): AudioContext | undefined {
    if (typeof AudioContext === 'undefined') return undefined
    if (!this.#audioContext || this.#audioContext.state === 'closed') {
      this.#audioContext = new AudioContext({ latencyHint: 'interactive' })
    }
    return this.#audioContext
  }

  async prepareReply(turn: number, provider: VoiceProvider): Promise<boolean | string> {
    if (!this.isCurrent(turn)) return false
    if (provider !== 'anda' || !this.#playback?.live || typeof AudioContext === 'undefined')
      return true
    const id = await this.#daemon.rpc<string>('voice/reply', []).catch(() => undefined)
    if (!this.isCurrent(turn)) {
      if (id) void this.#daemon.rpc('voice/cancel', [id]).catch(() => {})
      return false
    }
    this.#reply = id
    return id || true
  }

  /** Begins reading a prepared live reply immediately (in parallel with
   * `agent_run` and conversation hydration) so the first audio frame plays as
   * soon as the model speaks. */
  startPreparedReply(turn: number, onError: () => void): void {
    if (!this.isCurrent(turn) || !this.#reply || this.#replyRun) return
    const id = this.#reply
    this.#reply = undefined
    this.#replyRun = this.#playReply(id, onError)
  }

  discardPrepared(turn: number): void {
    if (!this.isCurrent(turn)) return
    if (this.#reply) {
      void this.#daemon.rpc('voice/cancel', [this.#reply]).catch(() => {})
      this.#reply = undefined
    }
    if (this.#replyRun) {
      this.#replyRun = undefined
      this.#stopAudio()
    }
  }

  async #playReply(id: string, onError: () => void): Promise<boolean> {
    this.#reply = undefined
    const speech = new AbortController()
    this.#speech = speech
    let heard = false
    try {
      await playVoiceStream(
        this.#daemon,
        [],
        this.#playback?.pcm_rate ?? null,
        speech.signal,
        {
          id,
          started: () => {
            heard = true
            this.speaking = true
          }
        },
        this.#sharedAudioContext(),
        (controller) => {
          if (this.#speech === speech || !controller) {
            this.#playbackGain = controller ?? undefined
          }
        }
      )
    } catch {
      if (!speech.signal.aborted && heard) onError()
      if (!heard) void this.#daemon.rpc('voice/cancel', [id]).catch(() => {})
    } finally {
      if (this.#speech === speech) {
        this.#speech = undefined
        this.speaking = false
      }
    }
    return heard || speech.signal.aborted
  }

  async followReplies(
    poll: PollConversation,
    turn: number,
    provider: VoiceProvider,
    onError: () => void
  ): Promise<void> {
    if (!this.isCurrent(turn)) return poll.close()
    this.#replies = poll
    try {
      // Keep the durable reply queued until the first audio arrives. A failed
      // preview can fall back to it, but must never replay a spoken prefix.
      const liveRun =
        this.#replyRun ?? (this.#reply ? this.#playReply(this.#reply, onError) : undefined)
      this.#replyRun = undefined
      if (liveRun && (await liveRun)) return
      for await (const message of poll) {
        if (!this.isCurrent(turn)) break
        if (
          message.role !== 'assistant' ||
          message.noticeKind ||
          message.tools?.length ||
          message.actions?.length
        )
          continue
        const text = normalTextForSpeech(message.text)
        if (!text || !prepareVoiceTtsText(text)) continue
        if (!(await this.speak(text, provider))) {
          if (this.isCurrent(turn)) onError()
          break
        }
      }
    } finally {
      if (this.#replies === poll) this.#replies = undefined
      poll.close()
    }
  }

  /**
   * Speaks `text` through the preferred provider. Returns the provider that
   * spoke, or null when it was unavailable or playback failed.
   */
  async speak(text: string, preferredProvider: VoiceProvider): Promise<VoiceProvider | null> {
    this.#stopAudio()
    const max = preferredProvider === 'anda' ? this.#playback?.max_text_length : undefined
    const chunks = splitVoiceTtsText(
      prepareVoiceTtsText(text),
      Math.min(max || voiceTtsChunkChars, voiceTtsChunkChars)
    )
    if (!chunks.length) {
      return null
    }
    const speech = new AbortController()
    this.#speech = speech
    this.speaking = true
    try {
      if (preferredProvider === 'anda')
        return (await this.#speakWithAndaTts(chunks, speech.signal)) ? 'anda' : null
      return (await this.#speakWithChromeTts(chunks, speech.signal)) ? 'chrome' : null
    } finally {
      if (this.#speech === speech) {
        speech.abort()
        this.#speech = undefined
        this.speaking = false
      }
    }
  }

  stopSpeaking(): void {
    this.discardPrepared(this.#turn)
    this.#turn++
    this.#replies?.close()
    this.#replies = undefined
    this.#stopAudio()
  }

  dispose(): void {
    this.stopSpeaking()
    if (this.#audioContext) {
      void this.#audioContext.close().catch(() => {})
      this.#audioContext = undefined
    }
  }

  #stopAudio(): void {
    this.#playbackGain = undefined
    if (!this.#speech) return
    this.#speech.abort()
    this.#speech = undefined
    this.speaking = false
    void this.#messenger.send('anda_chrome_tts_stop').catch(() => {})
  }

  async startSpeechRecognition(language: string): Promise<void> {
    const result = await this.#capture<PageSpeechResult>('anda_page_speech_start', { language })
    if (result.error || result.started === false) {
      throw new Error(result.error || getMessage('browserSpeechStartFailed'))
    }
  }

  /** Returns the recognized transcript, or '' when nothing was heard. */
  async stopSpeechRecognition(): Promise<string> {
    const result = await this.#capture<PageSpeechResult>('anda_page_speech_stop')
    if (result.error) {
      throw new Error(result.error)
    }
    return result.transcript?.trim() || ''
  }

  async cancelSpeechRecognition(): Promise<void> {
    await this.#messenger.send('anda_page_speech_cancel').catch(() => undefined)
  }

  async startAudioCapture(mimeType?: string): Promise<void> {
    const result = await this.#capture<PageAudioResult>('anda_page_audio_start', { mimeType })
    if (result.error || result.started === false) {
      throw new Error(result.error || getMessage('andaVoiceStartFailed'))
    }
  }

  /** Returns captured audio; rejects when the page produced none. */
  async stopAudioCapture(): Promise<PageAudioResult> {
    const result = await this.#capture<PageAudioResult>('anda_page_audio_stop')
    if (result.error) {
      throw new Error(result.error)
    }
    if (!result.audioBase64 || !result.mimeType) {
      throw new Error(getMessage('noVoiceCaptured'))
    }
    return result
  }

  async cancelAudioCapture(): Promise<void> {
    await this.#messenger.send('anda_page_audio_cancel').catch(() => undefined)
  }

  async #capture<Result extends object>(
    type: string,
    message?: Record<string, unknown>
  ): Promise<Result> {
    const response = await this.#messenger.send<Result>(type, message)
    return response.result || ({} as Result)
  }

  async #speakWithChromeTts(chunks: string[], signal: AbortSignal): Promise<boolean> {
    if (!this.capabilities.chromeTts) {
      await this.refreshCapabilities().catch(() => undefined)
    }
    if (!this.capabilities.chromeTts) {
      return false
    }
    try {
      for (const chunk of chunks) {
        signal.throwIfAborted()
        await this.#messenger.send('anda_chrome_tts_speak', { text: chunk })
      }
      return true
    } catch (_error) {
      await this.#messenger.send('anda_chrome_tts_stop').catch(() => undefined)
      return false
    }
  }

  async #speakWithAndaTts(chunks: string[], signal: AbortSignal): Promise<boolean> {
    if (this.capabilities.daemonTts.length === 0) {
      await this.refreshCapabilities().catch(() => undefined)
    }
    if (this.capabilities.daemonTts.length === 0) {
      return false
    }
    try {
      if (this.#playback && typeof AudioContext !== 'undefined') {
        await playVoiceStream(
          this.#daemon,
          chunks,
          this.#playback.pcm_rate,
          signal,
          undefined,
          this.#sharedAudioContext(),
          (controller) => {
            if (!signal.aborted || !controller) {
              this.#playbackGain = controller ?? undefined
            }
          }
        )
        return true
      }
      // Synthesis runs one chunk ahead of playback so speech stays continuous.
      await playVoiceTtsPipeline(
        chunks,
        async (chunk, index) => {
          signal.throwIfAborted()
          const result = await this.#daemon.toolCall<TtsToolOutput>('synthesize_speech', {
            text: chunk,
            artifact_name: `anda_chrome_voice_${Date.now()}_${index + 1}`
          })
          const artifact = result.artifacts?.find(isAudioResource)
          signal.throwIfAborted()
          if (!artifact?.blob) {
            throw new Error('Anda TTS did not return playable audio.')
          }
          return artifact
        },
        (artifact) => playAudioArtifact(artifact, signal)
      )
      return true
    } catch (_error) {
      return false
    }
  }

  async #chromeTtsAvailable(): Promise<boolean> {
    const response = await this.#messenger.send<{ available?: boolean }>(
      'anda_chrome_tts_available'
    )
    return Boolean(response.result?.available)
  }
}
