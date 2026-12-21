/**
 * Direct WebAssembly loader for official TEN VAD (`ten_vad.wasm`, v2.1.2).
 *
 * Uses native `WebAssembly.instantiate` with the six minimal Emscripten host
 * imports required by the binary — no ONNX Runtime Web, no Emscripten JS glue,
 * and no `eval`/`new Function`.
 *
 * Third-party binary provenance: `TEN-framework/ten-vad` (`lib/Web/ten_vad.wasm`),
 * licensed under Apache-2.0 with additional conditions (see `./ten-vad/LICENSE`
 * and `./ten-vad/NOTICES`).
 */
import tenVadWasmUrl from './ten-vad/ten_vad.wasm?url'

/** 10 ms at 16 kHz — divides our 20 ms (320-sample) capture frame evenly. */
export const TEN_VAD_HOP_SAMPLES = 160

export interface SpeechProbabilityDetector {
  /** Evaluates one 16 kHz mono frame (multiple of hop size) and returns speech probability in [0, 1]. */
  processFrame(frame: Float32Array): number
  destroy(): void
}

interface TenVadExports {
  g: WebAssembly.Memory
  h: () => void // __wasm_call_ctors
  i: (size: number) => number // malloc
  j: (ptr: number) => void // free
  k: (handlePtr: number, hopSize: number, threshold: number) => number // ten_vad_create
  l: (
    handle: number,
    audioPtr: number,
    hopSize: number,
    probPtr: number,
    flagPtr: number
  ) => number // ten_vad_process
  m: (handlePtr: number) => number // ten_vad_destroy
  n: () => number // ten_vad_get_version
}

let compiledModulePromise: Promise<WebAssembly.Module> | undefined

async function getCompiledModule(wasmBytes?: BufferSource): Promise<WebAssembly.Module> {
  if (wasmBytes) {
    return WebAssembly.compile(wasmBytes)
  }
  if (!compiledModulePromise) {
    compiledModulePromise = (async () => {
      const response = await fetch(tenVadWasmUrl)
      if (!response.ok) {
        throw new Error(`Failed to fetch TEN VAD WASM (${response.status})`)
      }
      if (typeof WebAssembly.compileStreaming === 'function') {
        try {
          return await WebAssembly.compileStreaming(response.clone())
        } catch {
          // Fallback when MIME type is not application/wasm (e.g. file:// or custom handler).
        }
      }
      return WebAssembly.compile(await response.arrayBuffer())
    })().catch((error) => {
      compiledModulePromise = undefined
      throw error
    })
  }
  return compiledModulePromise
}

export class TenVadEngine implements SpeechProbabilityDetector {
  #exports: TenVadExports
  #memory: WebAssembly.Memory
  #handlePtr: number
  #handle: number
  #audioPtr: number
  #probPtr: number
  #flagPtr: number
  #hopSize: number
  #destroyed = false

  private constructor(
    exports: TenVadExports,
    handlePtr: number,
    handle: number,
    audioPtr: number,
    probPtr: number,
    flagPtr: number,
    hopSize: number
  ) {
    this.#exports = exports
    this.#memory = exports.g
    this.#handlePtr = handlePtr
    this.#handle = handle
    this.#audioPtr = audioPtr
    this.#probPtr = probPtr
    this.#flagPtr = flagPtr
    this.#hopSize = hopSize
  }

  static async create(options?: {
    hopSize?: 160 | 256
    threshold?: number
    wasmBytes?: BufferSource
  }): Promise<TenVadEngine> {
    if (typeof WebAssembly === 'undefined') {
      throw new Error('WebAssembly is unavailable')
    }
    const hopSize = options?.hopSize ?? TEN_VAD_HOP_SAMPLES
    const threshold = options?.threshold ?? 0.5
    const module = await getCompiledModule(options?.wasmBytes)

    let memory: WebAssembly.Memory | undefined
    const imports: WebAssembly.Imports = {
      a: {
        a: () => {
          throw new Error('TEN VAD aborted')
        },
        b: () => 70,
        c: (requested: number) => {
          if (!memory) return 0
          const req = requested >>> 0
          const cur = memory.buffer.byteLength
          if (req <= cur) return 1
          const pages = Math.ceil((req - cur) / 65536)
          try {
            memory.grow(pages)
            return 1
          } catch {
            return 0
          }
        },
        d: (_fd: number, _iov: number, _iovcnt: number, pnum: number) => {
          if (memory) {
            new Uint32Array(memory.buffer)[pnum >>> 2] = 0
          }
          return 0
        },
        e: () => 52,
        f: (dest: number, src: number, len: number) => {
          if (!memory) return
          const u8 = new Uint8Array(memory.buffer)
          u8.copyWithin(dest >>> 0, src >>> 0, (src >>> 0) + (len >>> 0))
        }
      }
    }

    const instance = await WebAssembly.instantiate(module, imports)
    const exports = instance.exports as unknown as TenVadExports
    memory = exports.g
    exports.h()

    const handlePtr = exports.i(4)
    const audioPtr = exports.i(hopSize * 2)
    const probPtr = exports.i(4)
    const flagPtr = exports.i(4)
    const freeAll = () => {
      for (const ptr of [handlePtr, audioPtr, probPtr, flagPtr]) {
        if (ptr) exports.j(ptr)
      }
    }
    if (!handlePtr || !audioPtr || !probPtr || !flagPtr) {
      freeAll()
      throw new Error('TEN VAD WASM allocation failed')
    }
    const rc = exports.k(handlePtr, hopSize, threshold)
    const handle = new Uint32Array(memory.buffer)[handlePtr >>> 2]
    if (rc !== 0 || !handle) {
      freeAll()
      throw new Error(`ten_vad_create failed (${rc})`)
    }
    return new TenVadEngine(exports, handlePtr, handle, audioPtr, probPtr, flagPtr, hopSize)
  }

  get version(): string {
    if (this.#destroyed) return ''
    const ptr = this.#exports.n() >>> 0
    const u8 = new Uint8Array(this.#memory.buffer)
    let end = ptr
    while (end < u8.length && u8[end] !== 0) end++
    return new TextDecoder('utf-8').decode(u8.subarray(ptr, end))
  }

  processFrame(frame: Float32Array): number {
    if (this.#destroyed) return 0
    const hop = this.#hopSize
    let peak = 0
    for (let offset = 0; offset + hop <= frame.length; offset += hop) {
      const pcm = new Int16Array(this.#memory.buffer, this.#audioPtr, hop)
      for (let i = 0; i < hop; i++) {
        const scaled = Math.round(frame[offset + i] * 32768)
        pcm[i] = scaled < -32768 ? -32768 : scaled > 32767 ? 32767 : scaled
      }
      const rc = this.#exports.l(
        this.#handle,
        this.#audioPtr,
        hop,
        this.#probPtr,
        this.#flagPtr
      )
      if (rc === 0) {
        const prob = new Float32Array(this.#memory.buffer)[this.#probPtr >>> 2]
        if (Number.isFinite(prob) && prob > peak) peak = prob
      }
    }
    return Math.max(0, Math.min(1, peak))
  }

  destroy(): void {
    if (this.#destroyed) return
    this.#destroyed = true
    try {
      this.#exports.m(this.#handlePtr)
    } finally {
      for (const ptr of [this.#handlePtr, this.#audioPtr, this.#probPtr, this.#flagPtr]) {
        if (ptr) this.#exports.j(ptr)
      }
    }
  }
}

/** Loads TEN VAD WASM when available; returns null on unsupported environments
 * so continuous capture gracefully falls back to the adaptive energy gate. */
export async function loadTenVad(options?: {
  hopSize?: 160 | 256
  threshold?: number
}): Promise<SpeechProbabilityDetector | null> {
  try {
    return await TenVadEngine.create(options)
  } catch {
    return null
  }
}
