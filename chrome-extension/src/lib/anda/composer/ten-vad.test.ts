import { describe, expect, it } from 'vitest'
import { TEN_VAD_HOP_SAMPLES, TenVadEngine } from './ten-vad'

function readVendoredWasm(): Uint8Array<ArrayBuffer> {
  const fs = (
    globalThis as unknown as {
      process: {
        getBuiltinModule(id: string): { readFileSync(path: URL): Uint8Array }
      }
    }
  ).process.getBuiltinModule('node:fs')
  const raw = fs.readFileSync(new URL('./ten-vad/ten_vad.wasm', import.meta.url))
  const copy = new Uint8Array(new ArrayBuffer(raw.byteLength))
  copy.set(raw)
  return copy
}

describe('TenVadEngine (WebAssembly)', () => {
  it('loads the vendored TEN VAD binary and separates silence from voiced harmonics', async () => {
    const vad = await TenVadEngine.create({
      hopSize: TEN_VAD_HOP_SAMPLES,
      threshold: 0.5,
      wasmBytes: readVendoredWasm()
    })
    try {
      expect(vad.version).toBeTruthy()
      const silence = new Float32Array(320)
      let quietProb = 1
      for (let i = 0; i < 15; i++) {
        quietProb = vad.processFrame(silence)
      }
      expect(quietProb).toBeLessThan(0.35)

      let voicedPeak = 0
      for (let frameIdx = 0; frameIdx < 20; frameIdx++) {
        const frame = new Float32Array(320)
        for (let i = 0; i < frame.length; i++) {
          const t = (frameIdx * 320 + i) / 16_000
          frame[i] =
            0.25 * Math.sin(2 * Math.PI * 150 * t) +
            0.2 * Math.sin(2 * Math.PI * 300 * t) +
            0.15 * Math.sin(2 * Math.PI * 600 * t) +
            0.1 * Math.sin(2 * Math.PI * 1200 * t)
        }
        voicedPeak = Math.max(voicedPeak, vad.processFrame(frame))
      }
      expect(voicedPeak).toBeGreaterThan(0.5)
    } finally {
      vad.destroy()
    }
    expect(vad.processFrame(new Float32Array(320))).toBe(0)
  })
})
