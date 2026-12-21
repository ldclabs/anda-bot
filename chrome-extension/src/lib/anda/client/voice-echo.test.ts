import { describe, expect, it } from 'vitest'
import { VoiceEcho } from './voice-echo'

describe('VoiceEcho multi-tap NLMS AEC', () => {
  it('cancels multi-tap reverberant speaker echo while preserving near-end double-talk', () => {
    const echo = new VoiceEcho()
    const frameSize = 320
    const total = frameSize * 10
    const speaker = new Float32Array(total)
    for (let i = 0; i < total; i++) {
      speaker[i] = Math.sin(i * 0.11) * 0.35 + Math.cos(i * i * 0.031) * 0.25
    }
    echo.schedule(speaker, 16_000, 1000)

    const delay = 80
    const reverb = (n: number) => {
      const tap = (off: number) => {
        const idx = n - delay - off
        return idx >= 0 && idx < speaker.length ? speaker[idx] : 0
      }
      return 0.45 * tap(0) - 0.22 * tap(3) + 0.14 * tap(7) - 0.08 * tap(12)
    }

    let lastInEnergy = 0
    let lastOutEnergy = 0
    for (let f = 1; f < 8; f++) {
      const start = f * frameSize
      const mic = new Float32Array(frameSize)
      lastInEnergy = 0
      for (let i = 0; i < frameSize; i++) {
        mic[i] = reverb(start + i)
        lastInEnergy += mic[i] * mic[i]
      }
      echo.clean(mic, 1000 + ((start + frameSize) / 16_000) * 1000)
      lastOutEnergy = 0
      for (let i = 0; i < frameSize; i++) lastOutEnergy += mic[i] * mic[i]
    }
    expect(lastOutEnergy).toBeLessThan(lastInEnergy * 0.05)

    // Inject local speech (double-talk) over the same reverberant echo.
    const start = 8 * frameSize
    const nearEnd = new Float32Array(frameSize)
    const mixed = new Float32Array(frameSize)
    for (let i = 0; i < frameSize; i++) {
      nearEnd[i] = Math.sin(i * 0.09) * 0.25
      mixed[i] = reverb(start + i) + nearEnd[i]
    }
    echo.clean(mixed, 1000 + ((start + frameSize) / 16_000) * 1000)
    let dot = 0
    let nearPow = 1e-6
    let outPow = 1e-6
    for (let i = 0; i < frameSize; i++) {
      dot += mixed[i] * nearEnd[i]
      nearPow += nearEnd[i] * nearEnd[i]
      outPow += mixed[i] * mixed[i]
    }
    expect((dot * dot) / (nearPow * outPow)).toBeGreaterThan(0.85)
  })
})
