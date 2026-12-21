//! Embedded TEN VAD (`ten_vad.wasm`) executed through pure-Rust `wasmi`.
//!
//! Runs the exact same official 16 kHz TEN VAD binary as the desktop and Chrome
//! extension clients with zero native C++/ONNX runtime dependencies.
//!
//! Third-party binary provenance: `TEN-framework/ten-vad` (`lib/Web/ten_vad.wasm`),
//! licensed under Apache-2.0 with additional conditions (see
//! `anda_bot/assets/ten_vad/LICENSE` and `anda_bot/assets/ten_vad/NOTICES`).
use anda_core::BoxError;
use std::sync::OnceLock;
use wasmi::{Caller, Config, Engine, Linker, Memory, Module, Store, TypedFunc};

/// 10 ms at 16 kHz — divides our 20 ms (320-sample) capture frame evenly.
pub(super) const TEN_VAD_HOP_SAMPLES: usize = 160;
const TEN_VAD_WASM: &[u8] = include_bytes!("../../../assets/ten_vad/ten_vad.wasm");

struct CompiledModule {
    engine: Engine,
    module: Module,
}

static COMPILED: OnceLock<Result<CompiledModule, String>> = OnceLock::new();

fn compiled_module() -> Result<&'static CompiledModule, BoxError> {
    let result = COMPILED.get_or_init(|| {
        let mut config = Config::default();
        config.wasm_simd(true);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, TEN_VAD_WASM)
            .map_err(|err| format!("Failed to compile TEN VAD WASM module: {err}"))?;
        Ok(CompiledModule { engine, module })
    });
    result.as_ref().map_err(|err| err.clone().into())
}

pub(super) struct TenVad {
    store: Store<()>,
    memory: Memory,
    process_fn: TypedFunc<(i32, i32, i32, i32, i32), i32>,
    destroy_fn: TypedFunc<i32, i32>,
    free_fn: TypedFunc<i32, ()>,
    handle_ptr: i32,
    handle: i32,
    audio_ptr: i32,
    prob_ptr: i32,
    flag_ptr: i32,
    hop_size: usize,
    version: String,
}

impl TenVad {
    /// Creates a new 16 kHz TEN VAD instance. `hop_size` must be `160` (10 ms)
    /// or `256` (16 ms).
    pub(super) fn new(hop_size: usize, threshold: f32) -> Result<Self, BoxError> {
        let compiled = compiled_module()?;
        let mut store = Store::new(&compiled.engine, ());
        let mut linker = Linker::<()>::new(&compiled.engine);

        // Emscripten host imports required by official `ten_vad.wasm`:
        //   a.a: abort()
        //   a.b: fd_seek(...) -> ENOSYS/ESPIPE (70)
        //   a.c: emscripten_resize_heap(requested_bytes) -> 0/1
        //   a.d: fd_write(fd, iov, iovcnt, pnum) -> 0
        //   a.e: fd_close(fd) -> EBADF/ENOSYS (52)
        //   a.f: emscripten_memcpy_big(dest, src, len)
        linker.func_wrap("a", "a", || -> Result<(), wasmi::Error> {
            Err(wasmi::Error::new("TEN VAD aborted"))
        })?;
        linker.func_wrap(
            "a",
            "b",
            |_fd: i32, _off_lo: i32, _off_hi: i32, _whence: i32, _out: i32| -> i32 { 70 },
        )?;
        linker.func_wrap("a", "c", |mut caller: Caller<'_, ()>, req: i32| -> i32 {
            let Some(memory) = caller.get_export("g").and_then(|e| e.into_memory()) else {
                return 0;
            };
            let requested = req as u32 as usize;
            let current = memory.data_size(&caller);
            if requested <= current {
                return 1;
            }
            let pages = (requested - current).div_ceil(65_536) as u64;
            i32::from(memory.grow(&mut caller, pages).is_ok())
        })?;
        linker.func_wrap(
            "a",
            "d",
            |mut caller: Caller<'_, ()>, _fd: i32, _iov: i32, _iovcnt: i32, pnum: i32| -> i32 {
                if let Some(memory) = caller.get_export("g").and_then(|e| e.into_memory()) {
                    let pos = pnum as u32 as usize;
                    let data = memory.data_mut(&mut caller);
                    if pos + 4 <= data.len() {
                        data[pos..pos + 4].copy_from_slice(&0u32.to_le_bytes());
                    }
                }
                0
            },
        )?;
        linker.func_wrap("a", "e", |_fd: i32| -> i32 { 52 })?;
        linker.func_wrap(
            "a",
            "f",
            |mut caller: Caller<'_, ()>, dest: i32, src: i32, len: i32| {
                let Some(memory) = caller.get_export("g").and_then(|e| e.into_memory()) else {
                    return;
                };
                let dest = dest as u32 as usize;
                let src = src as u32 as usize;
                let len = len as u32 as usize;
                let data = memory.data_mut(&mut caller);
                if src.saturating_add(len) <= data.len() && dest.saturating_add(len) <= data.len() {
                    data.copy_within(src..src + len, dest);
                }
            },
        )?;

        let instance = linker.instantiate_and_start(&mut store, &compiled.module)?;
        let memory = instance
            .get_memory(&store, "g")
            .ok_or("TEN VAD WASM missing memory export `g`")?;
        let call_ctors = instance.get_typed_func::<(), ()>(&store, "h")?;
        let malloc_fn = instance.get_typed_func::<i32, i32>(&store, "i")?;
        let free_fn = instance.get_typed_func::<i32, ()>(&store, "j")?;
        let create_fn = instance.get_typed_func::<(i32, i32, f32), i32>(&store, "k")?;
        let process_fn = instance.get_typed_func::<(i32, i32, i32, i32, i32), i32>(&store, "l")?;
        let destroy_fn = instance.get_typed_func::<i32, i32>(&store, "m")?;
        let version_fn = instance.get_typed_func::<(), i32>(&store, "n")?;

        call_ctors.call(&mut store, ())?;

        let version_ptr = version_fn.call(&mut store, ())? as u32 as usize;
        let version = {
            let mem = memory.data(&store);
            let tail = mem.get(version_ptr..).unwrap_or_default();
            let end = tail.iter().position(|&b| b == 0).unwrap_or(0);
            String::from_utf8_lossy(&tail[..end]).into_owned()
        };

        let handle_ptr = malloc_fn.call(&mut store, 4)?;
        let audio_ptr = malloc_fn.call(&mut store, (hop_size * 2) as i32)?;
        let prob_ptr = malloc_fn.call(&mut store, 4)?;
        let flag_ptr = malloc_fn.call(&mut store, 4)?;
        if handle_ptr == 0 || audio_ptr == 0 || prob_ptr == 0 || flag_ptr == 0 {
            for ptr in [handle_ptr, audio_ptr, prob_ptr, flag_ptr] {
                if ptr != 0 {
                    let _ = free_fn.call(&mut store, ptr);
                }
            }
            return Err("TEN VAD WASM allocation failed".into());
        }

        let rc = create_fn.call(&mut store, (handle_ptr, hop_size as i32, threshold))?;
        if rc != 0 {
            for ptr in [handle_ptr, audio_ptr, prob_ptr, flag_ptr] {
                let _ = free_fn.call(&mut store, ptr);
            }
            return Err(format!("ten_vad_create failed with code {rc}").into());
        }
        let handle = {
            let pos = handle_ptr as u32 as usize;
            let bytes = &memory.data(&store)[pos..pos + 4];
            i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        };
        if handle == 0 {
            for ptr in [handle_ptr, audio_ptr, prob_ptr, flag_ptr] {
                let _ = free_fn.call(&mut store, ptr);
            }
            return Err("ten_vad_create returned null handle".into());
        }

        Ok(Self {
            store,
            memory,
            process_fn,
            destroy_fn,
            free_fn,
            handle_ptr,
            handle,
            audio_ptr,
            prob_ptr,
            flag_ptr,
            hop_size,
            version,
        })
    }

    pub(super) fn version(&self) -> &str {
        &self.version
    }

    /// Evaluates one hop (`self.hop_size` samples at 16 kHz) and returns speech
    /// probability in `[0.0, 1.0]`.
    pub(super) fn process_hop_f32(&mut self, samples: &[f32]) -> Result<f32, BoxError> {
        if samples.len() != self.hop_size {
            return Err(format!(
                "TEN VAD expected {} samples, got {}",
                self.hop_size,
                samples.len()
            )
            .into());
        }
        {
            let start = self.audio_ptr as u32 as usize;
            let mem = self.memory.data_mut(&mut self.store);
            let buf = &mut mem[start..start + self.hop_size * 2];
            for (dst, &sample) in buf.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
                let pcm = (sample * 32_768.0).clamp(-32_768.0, 32_767.0) as i16;
                *dst = pcm.to_le_bytes();
            }
        }
        let rc = self.process_fn.call(
            &mut self.store,
            (
                self.handle,
                self.audio_ptr,
                self.hop_size as i32,
                self.prob_ptr,
                self.flag_ptr,
            ),
        )?;
        if rc != 0 {
            return Err(format!("ten_vad_process failed with code {rc}").into());
        }
        let pos = self.prob_ptr as u32 as usize;
        let bytes = &self.memory.data(&self.store)[pos..pos + 4];
        Ok(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).clamp(0.0, 1.0))
    }

    /// Evaluates a frame whose length is a positive multiple of `self.hop_size`
    /// (for example, a 320-sample / 20 ms frame split into two 160-sample hops)
    /// and returns the peak speech probability across its hops.
    pub(super) fn process_frame_f32(&mut self, frame: &[f32]) -> Result<f32, BoxError> {
        if frame.is_empty() || !frame.len().is_multiple_of(self.hop_size) {
            return Err(format!(
                "TEN VAD frame length {} is not a multiple of hop {}",
                frame.len(),
                self.hop_size
            )
            .into());
        }
        let mut peak = 0.0f32;
        for chunk in frame.chunks_exact(self.hop_size) {
            peak = peak.max(self.process_hop_f32(chunk)?);
        }
        Ok(peak)
    }
}

impl Drop for TenVad {
    fn drop(&mut self) {
        let _ = self.destroy_fn.call(&mut self.store, self.handle_ptr);
        for ptr in [
            self.handle_ptr,
            self.audio_ptr,
            self.prob_ptr,
            self.flag_ptr,
        ] {
            let _ = self.free_fn.call(&mut self.store, ptr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_vad_distinguishes_silence_from_voiced_harmonics() {
        let mut vad = TenVad::new(TEN_VAD_HOP_SAMPLES, 0.5).unwrap();
        assert!(!vad.version().is_empty());

        let silence = [0.0f32; 320];
        let mut quiet_prob = 1.0f32;
        for _ in 0..15 {
            quiet_prob = vad.process_frame_f32(&silence).unwrap();
        }
        assert!(
            quiet_prob < 0.35,
            "expected silence probability < 0.35, got {quiet_prob}"
        );

        let mut voiced_peak = 0.0f32;
        for frame_idx in 0..20 {
            let mut frame = [0.0f32; 320];
            for (i, sample) in frame.iter_mut().enumerate() {
                let t = (frame_idx * 320 + i) as f32 / 16_000.0;
                *sample = 0.25 * (std::f32::consts::TAU * 150.0 * t).sin()
                    + 0.20 * (std::f32::consts::TAU * 300.0 * t).sin()
                    + 0.15 * (std::f32::consts::TAU * 600.0 * t).sin()
                    + 0.10 * (std::f32::consts::TAU * 1200.0 * t).sin();
            }
            voiced_peak = voiced_peak.max(vad.process_frame_f32(&frame).unwrap());
        }
        assert!(
            voiced_peak > 0.5,
            "expected voiced harmonic peak > 0.5, got {voiced_peak}"
        );
    }
}
