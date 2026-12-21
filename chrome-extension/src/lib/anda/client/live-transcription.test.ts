import { expect, it, vi } from 'vitest'
import type { DaemonApi } from './daemon'
import { LiveTranscription } from './live-transcription'
import { VoiceEcho } from './voice-echo'
import { VoiceDetector } from '../composer/continuous-voice'

it('sends each pre-roll and speech frame exactly once while retaining the fallback WAV', () => {
  const uploaded: Float32Array[] = []
  const detector = new VoiceDetector(
    () => {},
    (frames) => uploaded.push(...frames)
  )
  const push = (level: number) => detector.push(new Float32Array(320).fill(level), level)
  for (let i = 0; i < 30; i++) push(0)
  for (let i = 0; i < 9; i++) push(0.2)
  expect(uploaded).toHaveLength(0)
  push(0.2)
  expect(uploaded).toHaveLength(25)
  for (let i = 0; i < 14; i++) push(0)
  for (let i = 0; i < 7; i++) push(0.3)
  for (let i = 0; i < 24; i++) push(0)
  const wav = push(0)!
  expect(uploaded.length * 320).toBe(wav.length)
  expect(uploaded.every((f, i) => f[0] === wav[i * 320])).toBe(true)
})

it('orders PCM uploads, replaces captions and returns only the final transcript', async () => {
  const rpc = vi
    .fn()
    .mockResolvedValueOnce('id')
    .mockResolvedValueOnce('你')
    .mockResolvedValueOnce('您好')
    .mockResolvedValueOnce('您好！')
  const caption = vi.fn()
  const stream = new LiveTranscription(
    { rpc } as unknown as DaemonApi,
    new AbortController().signal,
    caption
  )
  stream.append([new Float32Array([-1, 0.5])])
  stream.append([new Float32Array([0])])
  expect(await stream.commit()).toBe('您好！')
  expect(caption.mock.calls).toEqual([['你'], ['您好']])
  expect(rpc.mock.calls).toEqual([
    ['voice/asr_open', []],
    ['voice/asr_append', ['id', 'AIAAQA==']],
    ['voice/asr_append', ['id', 'AAA=']],
    ['voice/asr_commit', ['id']]
  ])
})

it('retires late opens and uses the recording if no final arrives', async () => {
  const controller = new AbortController()
  const rpc = vi.fn().mockResolvedValueOnce('late').mockResolvedValue(true)
  const daemon = { rpc } as unknown as DaemonApi
  const stream = new LiveTranscription(daemon, controller.signal, vi.fn())
  stream.append([new Float32Array(32)])
  controller.abort()
  expect(await stream.commit()).toBeUndefined()
  expect(rpc.mock.calls).toEqual([
    ['voice/asr_open', []],
    ['voice/asr_cancel', ['late']]
  ])
  rpc
    .mockResolvedValueOnce('id')
    .mockResolvedValueOnce('partial')
    .mockRejectedValueOnce(new Error('offline'))
  const retry = new LiveTranscription(daemon, new AbortController().signal, vi.fn())
  retry.append([new Float32Array(32)])
  expect(await retry.commit()).toBeUndefined()
  expect(rpc).toHaveBeenLastCalledWith('voice/asr_cancel', ['id'])
})

it('removes a delayed speaker copy while keeping overlapping local speech', () => {
  const echo = new VoiceEcho()
  const data = Float32Array.from({ length: 960 }, (_, i) => Math.sin(i * i * 0.17) * 0.5)
  echo.schedule(data, 16000, 100)
  const original = data.slice(107, 427).map((x) => x * 0.4)
  const frame = original.slice()
  echo.clean(frame, 230)
  expect(frame.every((x) => Math.abs(x) < 0.001)).toBe(true)
  const local = original.map((x) => x + 0.04)
  echo.clean(local, 235)
  expect(local.reduce((a, b) => a + b, 0) / local.length).toBeGreaterThan(0.03)
  echo.clear()
  const after = original.slice()
  echo.clean(after, 240)
  expect(after).toEqual(original)
})

it('ignores a completed transcript arriving after the user ended the session', async () => {
  const controller = new AbortController()
  const final = Promise.withResolvers<string>()
  const rpc = vi
    .fn()
    .mockResolvedValueOnce('live')
    .mockResolvedValueOnce('draft')
    .mockReturnValueOnce(final.promise)
    .mockResolvedValue(true)
  const stream = new LiveTranscription({ rpc } as unknown as DaemonApi, controller.signal, vi.fn())
  stream.append([new Float32Array(320)])
  const result = stream.commit()
  await vi.waitFor(() => expect(rpc).toHaveBeenCalledWith('voice/asr_commit', ['live']))
  controller.abort()
  final.resolve('late')
  expect(await result).toBeUndefined()
  expect(rpc).toHaveBeenCalledWith('voice/asr_cancel', ['live'])
})

it('bounds a stalled upload and cancels it before using the WAV fallback', async () => {
  vi.useFakeTimers()
  try {
    const rpc = vi
      .fn()
      .mockResolvedValueOnce('live')
      .mockReturnValueOnce(new Promise(() => {}))
      .mockResolvedValue(true)
    const stream = new LiveTranscription(
      { rpc } as unknown as DaemonApi,
      new AbortController().signal,
      vi.fn()
    )
    stream.append([new Float32Array(320)])
    const result = stream.commit()
    await vi.advanceTimersByTimeAsync(10_000)
    expect(await result).toBeUndefined()
    expect(rpc).toHaveBeenLastCalledWith('voice/asr_cancel', ['live'])
  } finally {
    vi.useRealTimers()
  }
})

it('splits PCM batches above the 32 KB RPC limit into ordered chunks', async () => {
  const rpc = vi
    .fn()
    .mockResolvedValueOnce('live')
    .mockResolvedValueOnce('part1')
    .mockResolvedValueOnce('part2')
    .mockResolvedValueOnce('done')
  const stream = new LiveTranscription(
    { rpc } as unknown as DaemonApi,
    new AbortController().signal,
    vi.fn()
  )
  // 60 frames x 320 samples x 2 bytes = 38,400 bytes -> 32,000 + 6,400
  stream.append(Array.from({ length: 60 }, () => new Float32Array(320)))
  expect(await stream.commit()).toBe('done')
  const appends = rpc.mock.calls.filter(([method]) => method === 'voice/asr_append')
  expect(appends).toHaveLength(2)
  expect(appends[0][1][1].length).toBeLessThanOrEqual(42668)
  expect(appends[1][1][1].length).toBeLessThanOrEqual(42668)
})

it('pipelines up to 3 appends and applies asynchronous voice/asr_delta captions', async () => {
  let pushDelta: ((id: string, text: string) => void) | undefined
  const pendingAppends: Array<() => void> = []
  const rpc = vi.fn((method: string) => {
    if (method === 'voice/asr_open') return Promise.resolve('live-1')
    if (method === 'voice/asr_append') {
      return new Promise<string>((resolve) => {
        pendingAppends.push(() => resolve('stale-rpc-caption'))
      })
    }
    if (method === 'voice/asr_commit') return Promise.resolve('最终文本')
    return Promise.resolve(true)
  })
  const caption = vi.fn()
  const stream = new LiveTranscription(
    {
      rpc,
      onVoiceAsrDelta: (listener: (id: string, text: string) => void) => {
        pushDelta = listener
        return () => {
          pushDelta = undefined
        }
      }
    } as unknown as DaemonApi,
    new AbortController().signal,
    caption
  )

  for (let i = 0; i < 4; i++) stream.append([new Float32Array([0.1, 0.2])])
  await vi.waitFor(() => expect(pendingAppends).toHaveLength(3))
  // 4th chunk stays queued while 3 are in flight.
  expect(rpc.mock.calls.filter(([m]) => m === 'voice/asr_append')).toHaveLength(3)

  pushDelta?.('other', 'ignored')
  pushDelta?.('live-1', '实时推送')
  expect(caption).toHaveBeenCalledExactlyOnceWith('实时推送')

  // Resolving older appends must not overwrite the newer pushed caption, and
  // releases the 4th chunk immediately.
  pendingAppends.shift()?.()
  await vi.waitFor(() => expect(rpc.mock.calls.filter(([m]) => m === 'voice/asr_append')).toHaveLength(4))
  while (pendingAppends.length) pendingAppends.shift()?.()

  expect(await stream.commit()).toBe('最终文本')
  expect(caption).toHaveBeenCalledTimes(1)
  expect(pushDelta).toBeUndefined()
})

it('pre-opens live ASR at 40 ms and discards speculative opens on brief noises', () => {
  const prepare = vi.fn()
  const discard = vi.fn()
  const detector = new VoiceDetector(() => {}, undefined, prepare, discard)
  const push = (level: number) => detector.push(new Float32Array(320).fill(level), level)
  push(0.2)
  expect(prepare).not.toHaveBeenCalled()
  push(0.2)
  expect(prepare).toHaveBeenCalledOnce()
  // Drops back to silence before confirming speech: cancel speculative open.
  push(0)
  expect(discard).toHaveBeenCalledOnce()
})
