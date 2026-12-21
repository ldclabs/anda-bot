import { afterEach, expect, it, vi } from 'vitest'
import type { DaemonApi } from './daemon'
import { playVoiceStream } from './voice-playback'

afterEach(() => vi.unstubAllGlobals())

function speaker() {
  const starts: number[] = []
  const samples: Float32Array[] = []
  const nodes: { onended?: () => void }[] = []
  const stop = vi.fn()
  const close = vi.fn(async () => {})
  vi.stubGlobal(
    'AudioContext',
    class {
      currentTime = 1
      resume = async () => {}
      decodeAudioData = async () => ({ duration: 0.4 })
      close = close
      createBuffer(_channels: number, length: number, rate: number) {
        const data = new Float32Array(length)
        samples.push(data)
        return { duration: length / rate, getChannelData: () => data }
      }
      createBufferSource() {
        const node = {
          onended: undefined,
          connect: vi.fn(),
          disconnect: vi.fn(),
          stop,
          start: (at: number) => starts.push(at)
        }
        nodes.push(node)
        return node
      }
    }
  )
  return { starts, nodes, stop, close, samples }
}

it('queues encoded speech from non-PCM providers on the same clock', async () => {
  const audio = speaker()
  const rpc = vi.fn()
  for (const id of ['first', 'second']) {
    rpc.mockResolvedValueOnce(id).mockResolvedValueOnce('AAA=').mockResolvedValueOnce(null)
  }
  const result = playVoiceStream(
    { rpc } as unknown as DaemonApi,
    ['one', 'two'],
    null,
    new AbortController().signal
  )
  await vi.waitFor(() => expect(audio.starts).toHaveLength(2))
  expect(audio.starts[1] - audio.starts[0]).toBeCloseTo(0.4)
  audio.nodes.forEach((node) => node.onended?.())
  await result
  expect(audio.close).toHaveBeenCalledOnce()
})

it('cancels an id returned after the user interrupted opening a stream', async () => {
  speaker()
  const controller = new AbortController()
  const open = Promise.withResolvers<string>()
  const rpc = vi.fn().mockReturnValueOnce(open.promise).mockResolvedValue(true)
  const result = playVoiceStream({ rpc } as unknown as DaemonApi, ['one'], 24000, controller.signal)
  await vi.waitFor(() => expect(rpc).toHaveBeenCalledWith('voice/open', ['one']))
  controller.abort()
  open.resolve('late')
  await expect(result).rejects.toMatchObject({ name: 'AbortError' })
  expect(rpc).toHaveBeenCalledWith('voice/cancel', ['late'])
  expect(rpc).not.toHaveBeenCalledWith('voice/read', ['late'])
})

it('plays the first frame before EOF and schedules subsequent frames without gaps', async () => {
  const audio = speaker()
  let release!: (data: string) => void
  const slow = new Promise<string>((resolve) => {
    release = resolve
  })
  const rpc = vi
    .fn()
    .mockResolvedValueOnce('segment')
    .mockResolvedValueOnce('AIAAQA==')
    .mockReturnValueOnce(slow)
    .mockResolvedValueOnce(null)
  const result = playVoiceStream(
    { rpc } as unknown as DaemonApi,
    ['hello'],
    24_000,
    new AbortController().signal
  )
  await vi.waitFor(() => expect(audio.starts).toHaveLength(1))
  expect([...audio.samples[0]]).toEqual([-1, 0.5])
  release('AAA=')
  await vi.waitFor(() => expect(audio.starts).toHaveLength(2))
  expect(audio.starts[1]).toBeCloseTo(audio.starts[0] + 2 / 24000, 7)
  audio.nodes.forEach((node) => node.onended?.())
  await result
  expect(audio.close).toHaveBeenCalledOnce()
  expect(rpc).not.toHaveBeenCalledWith('voice/cancel', expect.anything())
})

it('stops scheduled audio and cancels a blocked upstream read on interruption', async () => {
  const audio = speaker()
  const controller = new AbortController()
  let unblock!: () => void
  const rpc = vi.fn(async (method: string) => {
    if (method === 'voice/open') return 'active'
    if (method === 'voice/cancel') {
      unblock()
      return true
    }
    if (audio.starts.length === 0) return 'AAA='
    await new Promise<void>((resolve) => {
      unblock = resolve
    })
    return 'AAA='
  })
  const result = playVoiceStream(
    { rpc } as unknown as DaemonApi,
    ['hello', 'later'],
    24_000,
    controller.signal
  )
  await vi.waitFor(() => expect(audio.starts).toHaveLength(1))
  controller.abort()
  expect(audio.stop).toHaveBeenCalledOnce()
  await expect(result).rejects.toMatchObject({ name: 'AbortError' })
  expect(rpc).toHaveBeenCalledWith('voice/cancel', ['active'])
  expect(rpc).not.toHaveBeenCalledWith('voice/open', ['later'])
  expect(audio.starts).toHaveLength(1)
})
