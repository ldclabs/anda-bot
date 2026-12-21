import workletUrl from './voice-capture.worklet.ts?worker&url'
import { loadTenVad, type SpeechProbabilityDetector } from './ten-vad'
import { pcmFramesToWavBytes } from '../client/voice'
import { voiceEcho } from '../client/voice-echo'
import { bytesToBase64 } from '$lib/utils/base64'

const rate = 16_000
const frameSamples = 320
/** TEN VAD probability threshold for speech onset (hysteresis high). */
const tenVadOnsetThreshold = 0.5
/** TEN VAD probability threshold to sustain speech (hysteresis low). */
const tenVadKeepThreshold = 0.35
/** Minimum RMS floor so near-digital silence / DC buzz never triggers neural VAD. */
const tenVadMinRms = 0.0025
/** Speech frames before soft-ducking playback and pre-opening ASR (40 ms). */
const duckOnsetFrames = 2
/** Sustained speech frames before hard-cancelling playback in two-stage mode (160 ms). */
const hardCancelFrames = 8
/** Minimum voiced frames to accept an utterance (200 ms). */
const minValidVoicedFrames = 10

const zhHesitations = [
  '嗯',
  '啊',
  '呃',
  '那个',
  '就是',
  '然后',
  '但是',
  '不过',
  '因为',
  '所以',
  '或者',
  '如果',
  '而且',
  '那么',
  '比如'
]

const enHesitations = new Set([
  'um',
  'uh',
  'er',
  'ah',
  'and',
  'but',
  'so',
  'or',
  'because',
  'if',
  'that',
  'well',
  'like',
  'then'
])

/** Computes trailing silence frames (20 ms each) dynamically from live ASR text
 * so complete sentences commit quickly (~300 ms) while open clauses or
 * hesitation fillers wait patiently (~900 ms). */
export function endpointSilenceFrames(caption: string): number {
  const trimmed = caption.trim()
  if (!trimmed) return 25 // 500 ms neutral fallback when no live caption yet
  if (trimmed.endsWith('...') || trimmed.endsWith('…')) return 45 // 900 ms
  const last = trimmed[trimmed.length - 1]
  if ('。！？.!?'.includes(last)) return 15 // 300 ms crisp turn end
  if ('，、,;；:：—-'.includes(last)) return 45 // 900 ms mid-sentence pause
  for (const suffix of zhHesitations) {
    if (trimmed.endsWith(suffix)) return 45
  }
  const parts = trimmed.split(/\s+/)
  const lastWord = (parts[parts.length - 1] || '')
    .replace(/^[^a-zA-Z]+|[^a-zA-Z]+$/g, '')
    .toLowerCase()
  if (enHesitations.has(lastWord)) return 45
  return 26 // 520 ms neutral interim speech
}

/** Hybrid TEN VAD + adaptive energy gate for 20 ms mono frames with two-stage
 * barge-in (soft ducking before hard cancel) and ASR-assisted semantic
 * endpointing. */
export class VoiceDetector {
  private noise = 0.003
  private frames: Float32Array[] = []
  private loud = 0
  private silent = 0
  private voiced = 0

  private sent = 0
  private prepared = false
  private ducked = false
  private cancelled = false
  private caption = ''

  constructor(
    private readonly start: () => void,
    private readonly append?: (chunks: Float32Array[]) => void,
    private readonly prepare?: () => void,
    private readonly discard?: () => void,
    private readonly duck?: () => void,
    private readonly unduck?: () => void
  ) {}

  /** Feeds the latest interim live ASR transcript for dynamic endpointing and
   * immediate confirmation of two-stage barge-in. */
  setCaption(text: string): void {
    this.caption = text
    if (text.trim() && this.voiced >= 4 && !this.cancelled) {
      this.cancelled = true
      this.start()
    }
  }

  /** Retains rolling 300 ms pre-roll while a prior utterance is finishing
   * submission so an immediately following word is not clipped. */
  bufferPreRoll(frame: Float32Array, level: number): void {
    if (this.voiced > 0) return
    this.frames.push(frame)
    if (this.frames.length > 19) this.frames.shift()
    this.noise += (level - this.noise) * 0.02
  }

  push(frame: Float32Array, level: number, speechProb?: number): Float32Array | null {
    const speech =
      speechProb !== undefined
        ? speechProb >= (this.voiced ? tenVadKeepThreshold : tenVadOnsetThreshold) &&
          level >= tenVadMinRms
        : level >= Math.max(0.012, this.noise * 3)
    const twoStage = Boolean(this.duck)
    this.frames.push(frame)
    if (!this.voiced) {
      if (this.frames.length > 19) this.frames.shift()
      this.loud = speech ? this.loud + 1 : 0
      if (!speech) {
        this.noise += (level - this.noise) * 0.04
        if (this.ducked) {
          this.ducked = false
          this.unduck?.()
        }
        if (this.prepared) {
          this.prepared = false
          this.discard?.()
        }
      } else if (this.loud === duckOnsetFrames) {
        // Stage 1 barge-in at 40 ms: soft-duck playback and pre-open live ASR
        // so handshake overlaps speech confirmation.
        if (twoStage && !this.ducked) {
          this.ducked = true
          this.duck?.()
        }
        if (!this.prepared) {
          this.prepared = true
          this.prepare?.()
        }
      }
      if (this.loud < 4) return null
      this.voiced = this.loud
      if (!twoStage && !this.cancelled) {
        this.cancelled = true
        this.start()
      }
    } else if (speech) {
      this.voiced++
      this.silent = 0
    } else this.silent++

    // Stage 2 barge-in: hard-cancel playback once sustained speech (160 ms)
    // or a live ASR word confirms real user speech.
    if (
      twoStage &&
      !this.cancelled &&
      (this.voiced >= hardCancelFrames || (this.voiced >= 4 && this.caption.trim().length > 0))
    ) {
      this.cancelled = true
      this.start()
    }

    const silenceTarget = endpointSilenceFrames(this.caption)
    const end = this.silent >= silenceTarget || this.frames.length >= 6000
    // Wait for a valid utterance before releasing the pre-roll. Batch 100 ms
    // at a time, including only the first 100 ms of trailing silence.
    if (this.append && this.voiced >= minValidVoicedFrames) {
      const until = this.frames.length - Math.max(0, this.silent - 5)
      if (until > this.sent && (end || until - this.sent >= 5)) {
        this.append(this.frames.slice(this.sent, until))
        this.sent = until
      }
    }
    if (!end) return null
    this.sent = 0
    const frames = this.frames.slice(0, this.frames.length - Math.max(0, this.silent - 5))
    const valid = this.voiced >= minValidVoicedFrames
    this.frames = []
    this.voiced = this.loud = this.silent = 0
    this.cancelled = false
    this.caption = ''
    if (!valid) {
      if (this.ducked) {
        this.ducked = false
        this.unduck?.()
      }
      if (this.prepared) {
        this.prepared = false
        this.discard?.()
      }
      return null
    }
    this.ducked = false
    this.prepared = false
    const samples = new Float32Array(frames.length * frameSamples)
    frames.forEach((chunk, i) => samples.set(chunk, i * frameSamples))
    return samples
  }
}

/** Captures 16 kHz mono PCM frames through AudioWorklet for push-to-talk live
 * streaming ASR, returning a handle whose `stop()` returns all captured frames
 * for local WAV fallback if needed. */
export interface LivePcmCapture {
  stop(): Float32Array[]
  dispose(): void
}

export async function captureLivePcm(
  signal: AbortSignal,
  callbacks: {
    append: (chunks: Float32Array[]) => void
    level: (value: number) => void
    failed: () => void
  }
): Promise<LivePcmCapture> {
  const context = new AudioContext({ sampleRate: rate })
  let stream: MediaStream | undefined
  let node: AudioWorkletNode | undefined
  const recorded: Float32Array[] = []
  let batch: Float32Array[] = []
  let stopped = false
  const cleanup = () => {
    stopped = true
    node?.port.close()
    node?.disconnect()
    stream?.getTracks().forEach((track) => track.stop())
    if (context.state !== 'closed') void context.close().catch(() => {})
  }
  signal.addEventListener('abort', cleanup, { once: true })
  try {
    await Promise.all([context.resume(), context.audioWorklet.addModule(workletUrl)])
    signal.throwIfAborted()
    stream = await navigator.mediaDevices.getUserMedia({
      audio: {
        channelCount: 1,
        echoCancellation: true,
        noiseSuppression: true,
        autoGainControl: true
      }
    })
    signal.throwIfAborted()
    node = new AudioWorkletNode(context, 'anda-voice-capture', {
      channelCount: 1,
      channelCountMode: 'explicit'
    })
    node.port.onmessage = ({ data }: MessageEvent<Float32Array>) => {
      if (stopped || signal.aborted) return
      let energy = 0
      for (const value of data) energy += value * value
      callbacks.level(Math.min(1, Math.sqrt(energy / data.length) * 8))
      recorded.push(data)
      batch.push(data)
      // Cap total push-to-talk capture at 120 s (6000 x 20 ms frames).
      if (batch.length >= 5) {
        callbacks.append(batch)
        batch = []
      }
      if (recorded.length >= 6000) {
        cleanup()
      }
    }
    const onFailure = () => {
      if (!stopped && !signal.aborted) callbacks.failed()
    }
    node.onprocessorerror = onFailure
    stream.getAudioTracks()[0].onended = onFailure
    context.createMediaStreamSource(stream).connect(node)
    node.connect(context.destination)
    return {
      stop: () => {
        if (batch.length && !signal.aborted) {
          callbacks.append(batch)
          batch = []
        }
        cleanup()
        signal.removeEventListener('abort', cleanup)
        return recorded
      },
      dispose: () => {
        signal.removeEventListener('abort', cleanup)
        cleanup()
      }
    }
  } catch (error) {
    signal.removeEventListener('abort', cleanup)
    cleanup()
    throw error
  }
}

export interface ContinuousVoiceHandle {
  setCaption(text: string): void
}

/** Only an explicit hands-free session opens this local microphone. No
 * microphone stream or raw audio crosses into the web page. */
export async function listenContinuously(
  signal: AbortSignal,
  callbacks: {
    ready: () => void
    start: () => void
    duck?: () => void
    unduck?: () => void
    prepare?: () => void
    discard?: () => void
    append?: (chunks: Float32Array[]) => void
    level: (value: number) => void
    utterance: (encodeWav: () => string) => void
    failed: () => void
    busy: () => boolean
    /** Optional VAD override for testing; defaults to official TEN VAD WASM. */
    vad?: SpeechProbabilityDetector | null
  }
): Promise<ContinuousVoiceHandle> {
  const context = new AudioContext({ sampleRate: rate })
  let stream: MediaStream | undefined
  let node: AudioWorkletNode | undefined
  let vad: SpeechProbabilityDetector | null = null
  const ownsVad = callbacks.vad === undefined
  const cleanup = () => {
    if (ownsVad) {
      vad?.destroy()
      vad = null
    }
    node?.port.close()
    node?.disconnect()
    stream?.getTracks().forEach((track) => track.stop())
    if (context.state !== 'closed') void context.close().catch(() => {})
  }
  signal.addEventListener('abort', cleanup, { once: true })
  try {
    // Load the AudioWorklet processor and TEN VAD WASM in parallel before opening the mic.
    const [, , loadedVad] = await Promise.all([
      context.resume(),
      context.audioWorklet.addModule(workletUrl),
      ownsVad ? loadTenVad() : Promise.resolve(callbacks.vad ?? null)
    ])
    vad = loadedVad
    signal.throwIfAborted()
    stream = await navigator.mediaDevices.getUserMedia({
      audio: {
        channelCount: 1,
        echoCancellation: true,
        noiseSuppression: true,
        autoGainControl: true
      }
    })
    signal.throwIfAborted()
    const detector = new VoiceDetector(
      callbacks.start,
      callbacks.append,
      callbacks.prepare,
      callbacks.discard,
      callbacks.duck,
      callbacks.unduck
    )
    node = new AudioWorkletNode(context, 'anda-voice-capture', {
      channelCount: 1,
      channelCountMode: 'explicit'
    })
    let ready = false
    node.port.onmessage = ({ data }: MessageEvent<Float32Array>) => {
      if (signal.aborted) return
      // Opening a device can precede the first captured samples by hundreds
      // of milliseconds. Only signal readiness when input actually arrives.
      if (!ready) {
        ready = true
        callbacks.ready()
      }
      voiceEcho.clean(data, performance.now())
      let energy = 0
      for (const value of data) energy += value * value
      const level = Math.sqrt(energy / data.length)
      if (callbacks.busy()) {
        detector.bufferPreRoll(data, level)
        return
      }
      callbacks.level(Math.min(1, level * 8))
      const speechProb = vad ? vad.processFrame(data) : undefined
      const samples = detector.push(data, level, speechProb)
      if (!samples) return
      // Only encode a complete recording when the selected provider needs it.
      callbacks.utterance(() => bytesToBase64(pcmFramesToWavBytes([samples], rate)))
    }
    const onFailure = () => {
      if (!signal.aborted) callbacks.failed()
    }
    node.onprocessorerror = onFailure
    stream.getAudioTracks()[0].onended = onFailure
    context.createMediaStreamSource(stream).connect(node)
    // The processor never copies microphone input to its output.
    node.connect(context.destination)
    return {
      setCaption: (text: string) => detector.setCaption(text)
    }
  } catch (error) {
    cleanup()
    throw error
  }
}
