import { afterEach, describe, expect, it, vi } from 'vitest'
import { listenContinuously, VoiceDetector } from './continuous-voice'

afterEach(() => vi.unstubAllGlobals())

it('reports readiness on actual input and releases the device on exit', async () => {
  const controller = new AbortController()
  const stop = vi.fn()
  const close = vi.fn(async () => {})
  const track = { stop, onended: undefined as ((event: Event) => void) | undefined }
  const port = { close: vi.fn(), onmessage: (_event: { data: Float32Array }) => {} }
  const worklet = {
    port,
    connect: vi.fn(),
    disconnect: vi.fn(),
    onprocessorerror: undefined as ((event: Event) => void) | undefined
  }
  vi.stubGlobal(
    'AudioContext',
    class {
      resume = async () => {}
      audioWorklet = { addModule: async () => {} }
      createMediaStreamSource = () => ({ connect: vi.fn() })
      close = close
    }
  )
  vi.stubGlobal(
    'AudioWorkletNode',
    class {
      constructor() {
        return worklet
      }
    }
  )
  vi.stubGlobal('navigator', {
    mediaDevices: {
      getUserMedia: async () => ({ getTracks: () => [track], getAudioTracks: () => [track] })
    }
  })
  const ready = vi.fn()
  const level = vi.fn()
  const failed = vi.fn()
  await listenContinuously(controller.signal, {
    ready,
    level,
    busy: () => false,
    start: vi.fn(),
    utterance: vi.fn(),
    failed
  })
  expect(ready).not.toHaveBeenCalled()
  const frame = { data: new Float32Array(320) }
  port.onmessage(frame)
  port.onmessage(frame)
  expect(ready).toHaveBeenCalledOnce()
  track.onended?.(new Event('ended'))
  expect(failed).toHaveBeenCalledExactlyOnceWith()
  controller.abort()
  worklet.onprocessorerror?.(new Event('processorerror'))
  expect(failed).toHaveBeenCalledOnce()
  port.onmessage(frame)
  expect(level).toHaveBeenCalledTimes(2)
  expect(stop).toHaveBeenCalledOnce()
  expect(close).toHaveBeenCalledOnce()
  expect(port.close).toHaveBeenCalledOnce()
})

describe('hands-free endpointing', () => {
  it('retains 300 ms of pre-roll, interrupts on speech and trims trailing silence', () => {
    const start = vi.fn()
    const detector = new VoiceDetector(start)
    const frame = (value: number) => detector.push(new Float32Array(320).fill(value), value)
    for (let n = 0; n < 100; n++) expect(frame(0.001)).toBeNull()
    for (let n = 0; n < 3; n++) expect(frame(0.15)).toBeNull()
    expect(start).not.toHaveBeenCalled()
    frame(0.15)
    expect(start).toHaveBeenCalledOnce()
    for (let n = 4; n < 15; n++) expect(frame(0.15)).toBeNull()
    for (let n = 0; n < 24; n++) expect(frame(0)).toBeNull()
    const samples = frame(0)!
    expect(samples).toHaveLength((15 + 15 + 5) * 320)
    expect(samples[15 * 320]).toBeCloseTo(0.15)
    expect(samples.at(-1)).toBe(0)
    expect(start).toHaveBeenCalledOnce()
  })

  it('rejects clicks and short noises, accepts another turn, and bounds unbroken speech', () => {
    const detector = new VoiceDetector(() => {})
    const frame = new Float32Array(320)
    for (let n = 0; n < 40; n++) expect(detector.push(frame, n < 7 ? 0.08 : 0)).toBeNull()
    let samples: Float32Array | null = null
    for (let n = 0; n < 6000 && !samples; n++) samples = detector.push(frame, 0.2)
    expect(samples).toHaveLength(16_000 * 120)
    for (let n = 0; n < 10; n++) detector.push(frame, 0.1)
    for (let n = 0; n < 25; n++) samples = detector.push(frame, 0)
    expect(samples).toHaveLength(15 * 320)
  })
})
