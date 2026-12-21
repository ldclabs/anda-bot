import { bytesToBase64 } from '$lib/utils/base64'
import type { DaemonApi } from './daemon'

const maxInFlightAppends = 3
const maxPendingChunks = 24

export interface SpeechInput {
  append(samples: Float32Array[]): void
  commit(): Promise<string | undefined>
}

export type OpenSpeechInput = (
  signal: AbortSignal,
  caption: (text: string) => void
) => SpeechInput | undefined

/** One ordered, bounded upload per utterance with a small pipelined send window
 * and asynchronous caption push support. Undefined means retry the local WAV,
 * while an empty final result means the service detected no speech. */
export class LiveTranscription implements SpeechInput {
  #id?: string
  #chunks: Uint8Array[] = []
  #inFlight = 0
  #closed = false
  #sawPushDelta = false
  #lastCaption?: string
  #openPromise: Promise<void>
  #drainResolvers: (() => void)[] = []
  #unsubscribeDelta?: () => void

  constructor(
    private daemon: DaemonApi,
    private signal: AbortSignal,
    private caption: (text: string) => void
  ) {
    this.#unsubscribeDelta = daemon.onVoiceAsrDelta?.((id, text) => {
      if (this.#closed || !this.#id || id !== this.#id) return
      this.#sawPushDelta = true
      this.#emitCaption(text)
    })
    this.#openPromise = daemon
      .rpc<string>('voice/asr_open', [])
      .then((id) => {
        this.#id = id
        if (this.#closed || signal.aborted) {
          this.#cancel()
          return
        }
        this.#pump()
      })
      .catch(this.#cancel)
    signal.addEventListener('abort', this.#cancel, { once: true })
  }

  #emitCaption(text: string): void {
    if (text === this.#lastCaption) return
    this.#lastCaption = text
    this.caption(text)
  }

  #notifyDrained(): void {
    if (this.#inFlight === 0 && this.#chunks.length === 0) {
      for (const resolve of this.#drainResolvers.splice(0)) resolve()
    }
  }

  #cancel = () => {
    this.#closed = true
    this.#chunks.length = 0
    this.signal.removeEventListener('abort', this.#cancel)
    this.#unsubscribeDelta?.()
    this.#unsubscribeDelta = undefined
    if (this.#id) {
      void this.daemon.rpc('voice/asr_cancel', [this.#id]).catch(() => {})
      this.#id = undefined
    }
    this.#notifyDrained()
  }

  #pump(): void {
    while (!this.#closed && this.#id && this.#inFlight < maxInFlightAppends && this.#chunks.length) {
      const id = this.#id
      const chunk = this.#chunks.shift()!
      this.#inFlight++
      void this.daemon
        .rpc<string>('voice/asr_append', [id, bytesToBase64(chunk)])
        .then((text) => {
          this.#inFlight--
          if (!this.#closed && !this.#sawPushDelta) this.#emitCaption(text)
          this.#pump()
          this.#notifyDrained()
        })
        .catch(() => {
          this.#inFlight--
          this.#cancel()
        })
    }
  }

  #waitDrained(): Promise<void> {
    if (this.#closed || (this.#inFlight === 0 && this.#chunks.length === 0)) {
      return Promise.resolve()
    }
    return new Promise((resolve) => {
      this.#drainResolvers.push(resolve)
    })
  }

  append(frames: Float32Array[]): void {
    if (this.#closed) return
    const bytes = new Uint8Array(frames.reduce((n, frame) => n + frame.length * 2, 0))
    const data = new DataView(bytes.buffer)
    let offset = 0
    for (const frame of frames) {
      for (const sample of frame) {
        data.setInt16(offset, Math.max(-32768, Math.min(32767, sample * 32768)), true)
        offset += 2
      }
    }
    const maxChunkBytes = 32_000
    for (let pos = 0; pos < bytes.length; pos += maxChunkBytes) {
      if (this.#inFlight + this.#chunks.length >= maxPendingChunks) return this.#cancel()
      this.#chunks.push(bytes.subarray(pos, Math.min(bytes.length, pos + maxChunkBytes)))
    }
    this.#pump()
  }

  async commit(): Promise<string | undefined> {
    if (this.#closed) return
    const finish = async () => {
      await this.#openPromise
      this.#pump()
      await this.#waitDrained()
      if (!this.#id || this.#closed) return
      const text = await this.daemon.rpc<string>('voice/asr_commit', [this.#id])
      this.#id = undefined
      if (!this.#closed) return text.trim()
    }
    // Also bound a stalled host RPC, including any pending PCM upload.
    let stop!: () => void
    const stopped = new Promise<undefined>((resolve) => {
      stop = () => resolve(undefined)
    })
    const timer = setTimeout(stop, 10_000)
    this.signal.addEventListener('abort', stop, { once: true })
    try {
      return await Promise.race([finish(), stopped])
    } catch {
      return undefined
    } finally {
      clearTimeout(timer)
      this.signal.removeEventListener('abort', stop)
      this.#cancel()
    }
  }
}
