//! Thread-local reuse of large temporary buffers across layers of a pass.
//!
//! Encoder and attention passes allocate hundreds of buffers from 16 KiB to several MiB. Thread-local pooling avoids
//! both OS page-fault churn and cross-thread mutex contention (and prevents one finishing session from wiping buffers
//! actively pooled by another concurrent session). Worker threads clear their local pools automatically before parking
//! idle; caller threads clear on `Session` / `Transcription` completion or drop.

use std::cell::RefCell;

/// Smaller buffers are left to the system allocator (elements).
const MIN: usize = 4096;
/// Maximum elements retained per thread (~12 MiB for `f32`, ~3 MiB for `i8`).
const CAP: usize = 3 << 20;

#[derive(Default)]
struct Pool {
    free: Vec<Vec<f32>>,
    kept: usize,
    free_i8: Vec<Vec<i8>>,
    kept_i8: usize,
}

thread_local! {
    static POOL: RefCell<Pool> = const { RefCell::new(Pool {
        free: Vec::new(),
        kept: 0,
        free_i8: Vec::new(),
        kept_i8: 0,
    }) };
}

fn take(n: usize) -> Option<Vec<f32>> {
    if n < MIN {
        return None;
    }
    POOL.try_with(|cell| {
        let mut p = cell.borrow_mut();
        let i = (0..p.free.len())
            .filter(|&i| (n..=2 * n).contains(&p.free[i].capacity()))
            .min_by_key(|&i| p.free[i].capacity())?;
        let v = p.free.swap_remove(i);
        p.kept -= v.capacity();
        Some(v)
    })
    .ok()
    .flatten()
}

/// Return an `f32` buffer to the current thread's pool.
pub fn give(v: Vec<f32>) {
    let c = v.capacity();
    if c < MIN {
        return;
    }
    let _ = POOL.try_with(|cell| {
        let mut p = cell.borrow_mut();
        if p.kept + c <= CAP {
            p.kept += c;
            p.free.push(v);
        }
    });
}

fn take_i8(n: usize) -> Option<Vec<i8>> {
    if n < MIN {
        return None;
    }
    POOL.try_with(|cell| {
        let mut p = cell.borrow_mut();
        let i = (0..p.free_i8.len())
            .filter(|&i| (n..=2 * n).contains(&p.free_i8[i].capacity()))
            .min_by_key(|&i| p.free_i8[i].capacity())?;
        let v = p.free_i8.swap_remove(i);
        p.kept_i8 -= v.capacity();
        Some(v)
    })
    .ok()
    .flatten()
}

/// Return an `i8` buffer to the current thread's pool.
pub fn give_i8(v: Vec<i8>) {
    let c = v.capacity();
    if c < MIN {
        return;
    }
    let _ = POOL.try_with(|cell| {
        let mut p = cell.borrow_mut();
        if p.kept_i8 + c <= CAP {
            p.kept_i8 += c;
            p.free_i8.push(v);
        }
    });
}

/// Free all buffers retained on the calling thread.
pub fn clear() {
    let _ = POOL.try_with(|cell| {
        let (free, free_i8) = {
            let mut p = cell.borrow_mut();
            p.kept = 0;
            p.kept_i8 = 0;
            (
                core::mem::take(&mut p.free),
                core::mem::take(&mut p.free_i8),
            )
        };
        drop(free);
        drop(free_i8);
    });
}

/// A buffer of `n` zeros.
pub fn zeros(n: usize) -> Vec<f32> {
    if let Some(mut v) = take(n) {
        v.clear();
        v.resize(n, 0.0);
        return v;
    }
    vec![0.0; n]
}

/// A buffer of `n` values that the caller overwrites completely before reading.
pub fn any(n: usize) -> Vec<f32> {
    if let Some(mut v) = take(n) {
        v.resize(n, 0.0);
        return v;
    }
    vec![0.0; n]
}

/// A pooled copy of `x`.
pub fn copy(x: &[f32]) -> Vec<f32> {
    if let Some(mut v) = take(x.len()) {
        v.clear();
        v.extend_from_slice(x);
        return v;
    }
    x.to_vec()
}

/// A buffer of `n` `i8` zeros.
pub fn zeros_i8(n: usize) -> Vec<i8> {
    if let Some(mut v) = take_i8(n) {
        v.clear();
        v.resize(n, 0);
        return v;
    }
    vec![0; n]
}

/// A buffer of `n` `i8` values that the caller overwrites completely before reading.
pub fn any_i8(n: usize) -> Vec<i8> {
    if let Some(mut v) = take_i8(n) {
        v.resize(n, 0);
        return v;
    }
    vec![0; n]
}
