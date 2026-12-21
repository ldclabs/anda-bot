import { bytesToBase64 } from '$lib/utils/base64'
import type { DaemonApi } from './daemon'

export interface SpeechInput {
  append(samples: Float32Array[]): void
  commit(): Promise<string | undefined>
}

export type OpenSpeechInput = (
  signal: AbortSignal,
  caption: (text: string) => void
) => SpeechInput | undefined

/** One ordered, bounded upload per utterance. Undefined means retry the local
 * WAV, while an empty final result means the service detected no speech. */
export class LiveTranscription implements SpeechInput {
  #id?: string
  #pending = 0
  #closed = false
  #queue: Promise<void>

  constructor(
    private daemon: DaemonApi,
    private signal: AbortSignal,
    private caption: (text: string) => void
  ) {
    this.#queue = daemon
      .rpc<string>('voice/asr_open', [])
      .then((id) => {
        this.#id = id
        if (this.#closed || signal.aborted) this.#cancel()
      })
      .catch(this.#cancel)
    signal.addEventListener('abort', this.#cancel, { once: true })
  }

  #cancel = () => {
    this.#closed = true
    this.signal.removeEventListener('abort', this.#cancel)
    if (this.#id) {
      void this.daemon.rpc('voice/asr_cancel', [this.#id]).catch(() => {})
      this.#id = undefined
    }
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
      if (this.#pending >= 24) return this.#cancel()
      const chunk = bytes.subarray(pos, Math.min(bytes.length, pos + maxChunkBytes))
      this.#pending++
      this.#queue = this.#queue
        .then(async () => {
          if (!this.#id || this.#closed) return
          const text = await this.daemon.rpc<string>('voice/asr_append', [
            this.#id,
            bytesToBase64(chunk)
          ])
          this.#pending--
          if (!this.#closed) this.caption(text)
        })
        .catch(this.#cancel)
    }
  }

  async commit(): Promise<string | undefined> {
    if (this.#closed) return
    const finish = async () => {
      await this.#queue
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
