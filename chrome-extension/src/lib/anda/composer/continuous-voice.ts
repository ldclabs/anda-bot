import workletUrl from './voice-capture.worklet.ts?worker&url'
import { pcmFramesToWavBytes } from '../client/voice'
import { voiceEcho } from '../client/voice-echo'
import { bytesToBase64 } from '$lib/utils/base64'

const rate = 16_000
const frameSamples = 320

/** Adaptive energy gate for 20 ms mono frames. Retain the leading consonant,
 * require sustained speech, then trim the silence that ended the turn. */
export class VoiceDetector {
  private noise = 0.003
  private frames: Float32Array[] = []
  private loud = 0
  private silent = 0
  private voiced = 0

  private sent = 0
  private prepared = false

  constructor(
    private readonly start: () => void,
    private readonly append?: (chunks: Float32Array[]) => void,
    private readonly prepare?: () => void,
    private readonly discard?: () => void
  ) {}

  push(frame: Float32Array, level: number): Float32Array | null {
    const speech = level >= Math.max(0.012, this.noise * 3)
    this.frames.push(frame)
    if (!this.voiced) {
      if (this.frames.length > 19) this.frames.shift()
      this.loud = speech ? this.loud + 1 : 0
      if (!speech) {
        this.noise += (level - this.noise) * 0.04
        if (this.prepared) {
          this.prepared = false
          this.discard?.()
        }
      } else if (this.loud === 2 && !this.prepared) {
        // Pre-open live ASR at 40 ms so any WebSocket setup overlaps the
        // remaining speech confirmation window.
        this.prepared = true
        this.prepare?.()
      }
      if (this.loud < 4) return null
      this.voiced = this.loud
      this.start()
    } else if (speech) {
      this.voiced++
      this.silent = 0
    } else this.silent++

    const end = this.silent >= 25 || this.frames.length >= 6000
    // Wait for a valid utterance before releasing the pre-roll. Batch 100 ms
    // at a time, including only the first 100 ms of trailing silence.
    if (this.append && this.voiced >= 10) {
      const until = this.frames.length - Math.max(0, this.silent - 5)
      if (until > this.sent && (end || until - this.sent >= 5)) {
        this.append(this.frames.slice(this.sent, until))
        this.sent = until
      }
    }
    if (!end) return null
    this.sent = 0
    const frames = this.frames.slice(0, this.frames.length - Math.max(0, this.silent - 5))
    const valid = this.voiced >= 10
    this.frames = []
    this.voiced = this.loud = this.silent = 0
    if (!valid) {
      if (this.prepared) {
        this.prepared = false
        this.discard?.()
      }
      return null
    }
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

/** Only an explicit hands-free session opens this local microphone. No
 * microphone stream or raw audio crosses into the web page. */
export async function listenContinuously(
  signal: AbortSignal,
  callbacks: {
    ready: () => void
    start: () => void
    prepare?: () => void
    discard?: () => void
    append?: (chunks: Float32Array[]) => void
    level: (value: number) => void
    utterance: (encodeWav: () => string) => void
    failed: () => void
    busy: () => boolean
  }
): Promise<void> {
  const context = new AudioContext({ sampleRate: rate })
  let stream: MediaStream | undefined
  let node: AudioWorkletNode | undefined
  const cleanup = () => {
    node?.port.close()
    node?.disconnect()
    stream?.getTracks().forEach((track) => track.stop())
    if (context.state !== 'closed') void context.close().catch(() => {})
  }
  signal.addEventListener('abort', cleanup, { once: true })
  try {
    // Load the processor before opening the mic, especially on a cold start.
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
    const detector = new VoiceDetector(
      callbacks.start,
      callbacks.append,
      callbacks.prepare,
      callbacks.discard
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
      if (callbacks.busy()) return
      voiceEcho.clean(data, performance.now())
      let energy = 0
      for (const value of data) energy += value * value
      const level = Math.sqrt(energy / data.length)
      callbacks.level(Math.min(1, level * 8))
      const samples = detector.push(data, level)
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
  } catch (error) {
    cleanup()
    throw error
  }
}
