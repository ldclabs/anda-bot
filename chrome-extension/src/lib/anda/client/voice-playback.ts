import { base64ToBytes } from '$lib/utils/base64'
import type { DaemonApi } from './daemon'
import { playVoiceTtsPipeline } from './voice'
import { voiceEcho } from './voice-echo'

/** Pull only as playback advances. The server keeps four frames in flight.
 * An abort during open must also retire the id that arrives afterwards. */
async function readSegment(
  daemon: DaemonApi,
  text: string | { id: string },
  signal: AbortSignal,
  consume: (bytes: Uint8Array<ArrayBuffer>) => Promise<void>
): Promise<void> {
  signal.throwIfAborted()
  const id = typeof text === 'string' ? await daemon.rpc<string>('voice/open', [text]) : text.id
  let closed = false
  const cancel = () => {
    if (closed) return
    closed = true
    void daemon.rpc('voice/cancel', [id]).catch(() => {})
  }
  signal.addEventListener('abort', cancel, { once: true })
  try {
    while (true) {
      signal.throwIfAborted()
      const frame = await daemon.rpc<string | null>('voice/read', [id])
      signal.throwIfAborted()
      if (frame === null) {
        closed = true
        break
      }
      await consume(base64ToBytes(frame))
    }
  } finally {
    signal.removeEventListener('abort', cancel)
    cancel()
  }
}

function decodePcm(
  context: AudioContext,
  bytes: Uint8Array<ArrayBuffer>,
  rate: number
): AudioBuffer {
  if (!bytes.length || bytes.length % 2) throw new Error('Invalid PCM frame')
  const buffer = context.createBuffer(1, bytes.length / 2, rate)
  const samples = buffer.getChannelData(0)
  const data = new DataView(bytes.buffer, bytes.byteOffset, bytes.length)
  for (let i = 0; i < samples.length; i++) samples[i] = data.getInt16(2 * i, true) / 32768
  return buffer
}

/** One audio clock per utterance. Schedule against the previous buffer's
 * end, independent of timer jitter and HTTP chunk boundaries. */
export async function playVoiceStream(
  daemon: DaemonApi,
  chunks: string[],
  pcmRate: number | null,
  signal: AbortSignal,
  reply?: { id: string; started(): void }
): Promise<void> {
  signal.throwIfAborted()
  const context = new AudioContext({ latencyHint: 'interactive' })
  const pending = new Map<AudioBufferSourceNode, () => void>()
  let end = 0
  let drained = Promise.resolve()
  const stop = () => {
    voiceEcho.clear()
    for (const [node, finish] of pending) {
      node.stop()
      finish()
    }
    void context.close().catch(() => {})
  }
  signal.addEventListener('abort', stop, { once: true })
  const schedule = (buffer: AudioBuffer) => {
    signal.throwIfAborted()
    const source = context.createBufferSource()
    source.buffer = buffer
    source.connect(context.destination)
    const start = Math.max(end, context.currentTime + (end ? 0 : 0.025))
    end = start + buffer.duration
    drained = new Promise<void>((resolve) => {
      const finish = () => {
        pending.delete(source)
        source.disconnect()
        resolve()
      }
      pending.set(source, finish)
      source.onended = finish
    })
    source.start(start)
    if (pcmRate && buffer.sampleRate) {
      voiceEcho.schedule(
        buffer.getChannelData(0),
        buffer.sampleRate,
        performance.now() + (start - context.currentTime) * 1000
      )
    }
  }
  // Prevent speculative work and audio queues from growing with reply length.
  async function throttle() {
    while (end - context.currentTime > 1.5) {
      signal.throwIfAborted()
      await new Promise((resolve) => setTimeout(resolve, 40))
    }
  }
  try {
    await context.resume()
    if (pcmRate) {
      for (const text of reply ? [reply] : chunks) {
        await readSegment(daemon, text, signal, async (frame) => {
          schedule(decodePcm(context, frame, pcmRate))
          reply?.started()
          await throttle()
        })
      }
    } else {
      await playVoiceTtsPipeline(
        chunks,
        async (text) => {
          let audio: AudioBuffer | undefined
          await readSegment(daemon, text, signal, async (bytes) => {
            audio = await context.decodeAudioData(bytes.buffer)
          })
          if (!audio) throw new Error('Empty speech response')
          return audio
        },
        async (buffer) => {
          schedule(buffer)
          await throttle()
        }
      )
    }
    await drained
    signal.throwIfAborted()
  } finally {
    signal.removeEventListener('abort', stop)
    if (!signal.aborted) stop()
  }
}
