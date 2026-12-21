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

it('reads a live id before the durable reply and does not replay after a partial error', async () => {
  const audio = speaker()
  const { VoiceSession } = await import('./voice-session.svelte')
  const { PollConversation } = await import('./poll-conversation')
  const caps = {
    tts: ['wav'],
    voice_playback: { live: true, pcm_rate: 24000, max_text_length: 4096 }
  }
  for (const partial of [true, false]) {
    const rpc = vi.fn().mockResolvedValueOnce(caps).mockResolvedValueOnce('live')
    if (partial) rpc.mockResolvedValueOnce('AAA=')
    rpc.mockRejectedValueOnce(new Error('lost')).mockResolvedValue(true)
    const session = new VoiceSession({ authorized: true, rpc } as unknown as DaemonApi, {
      send: vi.fn().mockResolvedValue({})
    })
    await session.refreshCapabilities()
    const turn = session.beginTurn()
    expect(await session.prepareReply(turn, 'anda')).toBe('live')
    const speak = vi.spyOn(session, 'speak').mockResolvedValue('anda')
    const poll = new PollConversation()
    poll.push({ id: '1', conversation: 1, role: 'assistant', text: 'fallback' })
    poll.finish()
    const error = vi.fn()
    await session.followReplies(poll, turn, 'anda', error)
    expect(rpc).toHaveBeenCalledWith('voice/read', ['live'])
    expect(speak).toHaveBeenCalledTimes(partial ? 0 : 1)
    expect(error).toHaveBeenCalledTimes(partial ? 1 : 0)
    expect(session.speaking).toBe(false)
  }
  expect(audio.starts).toHaveLength(1)
})

it('streams live encoded segments when pcm_rate is null and starts reading in parallel with submission', async () => {
  const audio = speaker()
  const { VoiceSession } = await import('./voice-session.svelte')
  const { PollConversation } = await import('./poll-conversation')
  const caps = {
    tts: ['mp3'],
    voice_playback: { live: true, pcm_rate: null, max_text_length: 4096 }
  }
  const firstFrame = Promise.withResolvers<string | null>()
  const rpc = vi
    .fn()
    .mockResolvedValueOnce(caps)
    .mockResolvedValueOnce('live-mp3')
    .mockReturnValueOnce(firstFrame.promise)
    .mockResolvedValueOnce('AAA=')
    .mockResolvedValueOnce(null)
  const session = new VoiceSession({ authorized: true, rpc } as unknown as DaemonApi, {
    send: vi.fn().mockResolvedValue({})
  })
  await session.refreshCapabilities()
  const turn = session.beginTurn()
  expect(await session.prepareReply(turn, 'anda')).toBe('live-mp3')
  const error = vi.fn()
  // Start reading immediately before followReplies / conversation hydration.
  session.startPreparedReply(turn, error)
  await vi.waitFor(() => expect(rpc).toHaveBeenCalledWith('voice/read', ['live-mp3']))

  const poll = new PollConversation()
  poll.finish()
  const follow = session.followReplies(poll, turn, 'anda', error)
  firstFrame.resolve('AAA=')
  await vi.waitFor(() => expect(audio.starts).toHaveLength(2))
  audio.nodes.forEach((node) => node.onended?.())
  await follow
  expect(error).not.toHaveBeenCalled()
  // Shared AudioContext stays open across turns until dispose().
  expect(audio.close).not.toHaveBeenCalled()
  session.dispose()
  expect(audio.close).toHaveBeenCalledOnce()
})

it('routes audio through a GainNode for smooth two-stage ducking and unducking', async () => {
  const ramps: [number, number][] = []
  const gainParam = {
    value: 1,
    cancelScheduledValues: vi.fn(),
    setValueAtTime: vi.fn(),
    linearRampToValueAtTime: vi.fn((target: number, at: number) => {
      ramps.push([target, at])
      gainParam.value = target
    })
  }
  const gainNode = {
    gain: gainParam,
    connect: vi.fn(),
    disconnect: vi.fn()
  }
  const nodes: { onended?: () => void; connect: ReturnType<typeof vi.fn> }[] = []
  vi.stubGlobal(
    'AudioContext',
    class {
      currentTime = 2
      destination = {}
      resume = async () => {}
      close = vi.fn(async () => {})
      createGain = () => gainNode
      createBuffer(_channels: number, length: number, rate: number) {
        return { duration: length / rate, sampleRate: rate, getChannelData: () => new Float32Array(length) }
      }
      createBufferSource() {
        const node = {
          onended: undefined,
          connect: vi.fn(),
          disconnect: vi.fn(),
          stop: vi.fn(),
          start: vi.fn()
        }
        nodes.push(node)
        return node
      }
    }
  )
  const gate = Promise.withResolvers<string | null>()
  const rpc = vi
    .fn()
    .mockResolvedValueOnce('seg')
    .mockResolvedValueOnce('AAA=')
    .mockReturnValueOnce(gate.promise)
  let ctrl: { duck(): void; unduck(): void } | null = null
  const stream = playVoiceStream(
    { rpc } as unknown as DaemonApi,
    ['hi'],
    24_000,
    new AbortController().signal,
    undefined,
    undefined,
    (next) => {
      ctrl = next
    }
  )
  await vi.waitFor(() => expect(nodes).toHaveLength(1))
  expect(nodes[0].connect).toHaveBeenCalledWith(gainNode)
  expect(ctrl).not.toBeNull()
  ctrl!.duck()
  ctrl!.unduck()
  expect(ramps).toEqual([
    [0.15, 2.03],
    [1, 2.08]
  ])
  gate.resolve(null)
  await vi.waitFor(() => expect(rpc).toHaveBeenCalledTimes(3))
  nodes.forEach((n) => n.onended?.())
  await stream
  expect(ctrl).toBeNull()
})

it('cancels a resolved prefetched PCM segment when the active chunk is interrupted or fails', async () => {
  const frame400ms = btoa(String.fromCharCode(...new Uint8Array(24_000 * 0.4 * 2)))
  for (const mode of ['abort', 'error'] as const) {
    speaker()
    const controller = new AbortController()
    const blockedRead = Promise.withResolvers<string | null>()
    const rpc = vi.fn(async (method: string, params: unknown[]) => {
      if (method === 'voice/open') {
        return params[0] === 'first' ? 'seg-1' : 'prefetched-2'
      }
      if (method === 'voice/read') {
        const readCount = rpc.mock.calls.filter(([m]) => m === 'voice/read').length
        return readCount === 1 ? frame400ms : blockedRead.promise
      }
      if (method === 'voice/cancel' && params[0] === 'seg-1') {
        blockedRead.resolve(null)
      }
      return true
    })

    const run = playVoiceStream(
      { rpc } as unknown as DaemonApi,
      ['first', 'second'],
      24_000,
      controller.signal
    )
    await vi.waitFor(() => expect(rpc).toHaveBeenCalledWith('voice/open', ['second']))
    // Let the prefetched voice/open promise resolve while chunk 1 is still active.
    await Promise.resolve()
    await Promise.resolve()

    if (mode === 'abort') {
      controller.abort()
      await expect(run).rejects.toMatchObject({ name: 'AbortError' })
    } else {
      blockedRead.reject(new Error('stream dropped'))
      await expect(run).rejects.toThrow('stream dropped')
    }
    expect(rpc).toHaveBeenCalledWith('voice/cancel', ['prefetched-2'])
  }
})
