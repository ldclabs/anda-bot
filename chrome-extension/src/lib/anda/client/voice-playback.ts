import { base64ToBytes } from '$lib/utils/base64'
import type { DaemonApi } from './daemon'
import { playVoiceTtsPipeline } from './voice'
import { voiceEcho } from './voice-echo'

/** Pull only as playback advances. An abort during open must also retire the id
 * that arrives afterwards. */
async function readSegment(
  daemon: DaemonApi,
  text: string | { id: string } | Promise<string>,
  signal: AbortSignal,
  consume: (bytes: Uint8Array<ArrayBuffer>) => Promise<void>
): Promise<void> {
  signal.throwIfAborted()
  const id =
    typeof text === 'string'
      ? await daemon.rpc<string>('voice/open', [text])
      : text instanceof Promise
        ? await text
        : text.id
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

function openPrefetchedSegment(
  daemon: DaemonApi,
  text: string,
  signal: AbortSignal
): { id: Promise<string>; abandon: () => void } {
  let claimed = false
  let resolvedId: string | undefined
  const cancel = () => {
    if (claimed || !resolvedId) return
    const id = resolvedId
    resolvedId = undefined
    void daemon.rpc('voice/cancel', [id]).catch(() => {})
  }
  signal.addEventListener('abort', cancel, { once: true })
  const id = daemon.rpc<string>('voice/open', [text]).then((opened) => {
    if (signal.aborted || claimed) {
      if (signal.aborted) void daemon.rpc('voice/cancel', [opened]).catch(() => {})
      return opened
    }
    resolvedId = opened
    return opened
  })
  id.catch(() => undefined)
  return {
    id: id.then((opened) => {
      claimed = true
      resolvedId = undefined
      signal.removeEventListener('abort', cancel)
      return opened
    }),
    abandon: () => {
      signal.removeEventListener('abort', cancel)
      cancel()
      void id.then((opened) => {
        if (!claimed) void daemon.rpc('voice/cancel', [opened]).catch(() => {})
      }).catch(() => {})
    }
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
  reply?: { id: string; started(): void },
  sharedContext?: AudioContext
): Promise<void> {
  signal.throwIfAborted()
  const ownsContext = !sharedContext
  const context = sharedContext ?? new AudioContext({ latencyHint: 'interactive' })
  const pending = new Map<AudioBufferSourceNode, () => void>()
  let end = 0
  let drained = Promise.resolve()
  const stop = () => {
    voiceEcho.clear()
    for (const [node, finish] of pending) {
      node.stop()
      finish()
    }
    if (ownsContext) void context.close().catch(() => {})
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
    if (buffer.sampleRate && typeof buffer.getChannelData === 'function') {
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
    if (reply) {
      await readSegment(daemon, reply, signal, async (bytes) => {
        const buffer = pcmRate
          ? decodePcm(context, bytes, pcmRate)
          : await context.decodeAudioData(
              bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
                ? bytes.buffer
                : bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength)
            )
        schedule(buffer)
        reply.started()
        await throttle()
      })
    } else if (pcmRate) {
      let prefetched: { id: Promise<string>; abandon: () => void } | undefined
      try {
        for (let index = 0; index < chunks.length; index++) {
          const source = prefetched ? prefetched.id : chunks[index]
          prefetched = undefined
          const nextChunk = chunks[index + 1]
          await readSegment(daemon, source, signal, async (frame) => {
            schedule(decodePcm(context, frame, pcmRate))
            // Once enough audio is buffered (>= 350 ms), start opening the next
            // chunk so its synthesis overlaps playback without premature work
            // on an interrupted first frame.
            if (nextChunk && !prefetched && end - context.currentTime >= 0.35) {
              prefetched = openPrefetchedSegment(daemon, nextChunk, signal)
            }
            await throttle()
          })
        }
      } finally {
        prefetched?.abandon()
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
