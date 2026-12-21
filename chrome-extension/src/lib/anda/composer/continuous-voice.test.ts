import { afterEach, describe, expect, it, vi } from 'vitest'
import { endpointSilenceFrames, listenContinuously, VoiceDetector } from './continuous-voice'
import { VoiceRecorder } from './recorder.svelte'

afterEach(() => vi.unstubAllGlobals())

function stubMicrophone() {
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
  return { stop, close, track, port, worklet }
}

it('reports readiness on actual input and releases the device on exit', async () => {
  const controller = new AbortController()
  const { stop, close, track, port, worklet } = stubMicrophone()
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

it('stops manual capture at 120 seconds and waits for the user to send', async () => {
  const { stop, port } = stubMicrophone()
  const send = vi.fn()
  const commit = vi.fn(async () => 'recorded')
  const recorder = new VoiceRecorder({
    capabilities: () => ({ transcription: ['wav'], daemonTts: [], chromeTts: false }),
    ttsEnabled: () => false,
    send,
    openSpeechInput: () => ({ append: vi.fn(), commit })
  })
  await recorder.start()
  const frame = { data: new Float32Array(320) }
  for (let i = 0; i < 5999; i++) port.onmessage(frame)
  expect(recorder.stage).toBe('recording')
  port.onmessage(frame)
  expect(stop).toHaveBeenCalledOnce()
  expect(recorder.stage).toBe('recorded')
  expect(commit).not.toHaveBeenCalled()
  expect(send).not.toHaveBeenCalled()
  await recorder.toggle()
  expect(send).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ transcript: 'recorded' }))
  expect(recorder.stage).toBe('idle')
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

  it('uses two-stage barge-in: ducks on onset, unducks on brief noise, hard-cancels on sustained speech', () => {
    const start = vi.fn()
    const duck = vi.fn()
    const unduck = vi.fn()
    const prepare = vi.fn()
    const discard = vi.fn()
    const detector = new VoiceDetector(start, undefined, prepare, discard, duck, unduck)
    const frame = new Float32Array(320).fill(0.05)

    // 3 frames (60 ms) of transient sound triggers duck + ASR pre-open, not hard cancel.
    for (let n = 0; n < 3; n++) expect(detector.push(frame, 0.05, 0.85)).toBeNull()
    expect(duck).toHaveBeenCalledOnce()
    expect(prepare).toHaveBeenCalledOnce()
    expect(start).not.toHaveBeenCalled()

    // False alarm drops back to silence -> unduck + discard without interrupting playback.
    expect(detector.push(new Float32Array(320), 0.001, 0.05)).toBeNull()
    expect(unduck).toHaveBeenCalledOnce()
    expect(discard).toHaveBeenCalledOnce()
    expect(start).not.toHaveBeenCalled()

    // Sustained speech (8 frames = 160 ms) escalates from ducking to hard cancel.
    for (let n = 1; n <= 8; n++) {
      expect(detector.push(frame, 0.05, 0.9)).toBeNull()
      expect(start).toHaveBeenCalledTimes(n >= 8 ? 1 : 0)
    }
  })

  it('adapts trailing silence dynamically to live ASR captions', () => {
    expect(endpointSilenceFrames('')).toBe(25)
    expect(endpointSilenceFrames('好的。')).toBe(15)
    expect(endpointSilenceFrames('Done!')).toBe(15)
    expect(endpointSilenceFrames('我想说那个')).toBe(45)
    expect(endpointSilenceFrames('Wait,')).toBe(45)
    expect(endpointSilenceFrames('I think um')).toBe(45)
    expect(endpointSilenceFrames('今天天气怎么样')).toBe(26)

    const start = vi.fn()
    const duck = vi.fn()
    const detector = new VoiceDetector(start, undefined, undefined, undefined, duck, vi.fn())
    const speechFrame = new Float32Array(320).fill(0.05)
    const quietFrame = new Float32Array(320)

    for (let n = 0; n < 10; n++) detector.push(speechFrame, 0.05, 0.9)
    expect(start).toHaveBeenCalledOnce()
    detector.setCaption('好的。')
    // Complete sentence with terminal punctuation commits in 15 frames (300 ms).
    for (let n = 0; n < 14; n++) expect(detector.push(quietFrame, 0.001, 0.05)).toBeNull()
    expect(detector.push(quietFrame, 0.001, 0.05)).not.toBeNull()
  })

  it('ignores captions arriving during the previous utterance commit', () => {
    const detector = new VoiceDetector(vi.fn())
    const frame = new Float32Array(320)
    const framesToEnd = () => {
      for (let i = 0; i < 10; i++) detector.push(frame, 0.1)
      for (let i = 1; i <= 45; i++) {
        if (detector.push(frame, 0)) return i
      }
    }
    expect(framesToEnd()).toBe(25)
    detector.setCaption('上一句。')
    expect(framesToEnd()).toBe(25)
  })
})
