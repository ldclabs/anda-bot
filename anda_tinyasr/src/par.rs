//! Parallel work scheduler.
//!
//! Runs single-threaded unless configured via `Models::set_threads` / `lid::Model::set_threads`.
//! Large tensor operations split into independent row/head blocks via `chunks_mut` and `map` without per-chunk mutex
//! allocations; every output element is computed identically regardless of thread count.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

/// Approximate multiply-add threshold below which a step stays on one thread (~7 us on one core).
pub const MIN_WORK: usize = 1 << 19;

/// Rows per task for `rows` rows: `max` on one thread; with more, ~4 tasks per thread (multiples of 8, at least 16).
pub fn block_rows(rows: usize, max: usize) -> usize {
    let t = threads();
    if t < 2 {
        return max;
    }
    rows.div_ceil(4 * t)
        .div_ceil(8)
        .saturating_mul(8)
        .clamp(16, max)
}

const WAKE0: u64 = 20_000;
const SPIN: u32 = 20_000;

fn spin_for(ns: u64, timed: bool, mut done: impl FnMut() -> bool) -> bool {
    if timed {
        let t = Instant::now();
        loop {
            for _ in 0..32 {
                if done() {
                    return true;
                }
                core::hint::spin_loop();
            }
            if t.elapsed().as_nanos() as u64 >= ns {
                return done();
            }
        }
    }
    for _ in 0..SPIN {
        if done() {
            return true;
        }
        core::hint::spin_loop();
    }
    done()
}

fn timed_spin() -> bool {
    cfg!(any(target_arch = "x86_64", target_os = "macos")) || one_clock()
}

#[cfg(target_os = "linux")]
fn one_clock() -> bool {
    let read = |p: &str| std::fs::read_to_string(p).ok();
    let Some(cpus) = read("/proc/thread-self/status").and_then(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .and_then(cpu_list)
    }) else {
        return false;
    };
    let mut first = None;
    for c in cpus {
        let Some(policy) = read(&format!(
            "/sys/devices/system/cpu/cpu{c}/cpufreq/related_cpus"
        ))
        .and_then(|s| cpu_list(&s)) else {
            return false;
        };
        if *first.get_or_insert_with(|| policy.clone()) != policy {
            return false;
        }
    }
    first.is_some()
}

#[cfg(not(target_os = "linux"))]
fn one_clock() -> bool {
    false
}

#[cfg(any(target_os = "linux", test))]
fn cpu_list(s: &str) -> Option<Vec<usize>> {
    let mut v = Vec::new();
    for part in s
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
    {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b) = (
            a.trim().parse::<usize>().ok()?,
            b.trim().parse::<usize>().ok()?,
        );
        if b < a || b - a > 4096 {
            return None;
        }
        v.extend(a..=b);
    }
    Some(v)
}

thread_local! {
    static CUR: RefCell<Option<Arc<Pool>>> = const { RefCell::new(None) };
}

fn swap(e: Option<Arc<Pool>>) -> Option<Arc<Pool>> {
    CUR.with(|c| c.replace(e))
}

struct Restore(Option<Arc<Pool>>);

impl Drop for Restore {
    fn drop(&mut self) {
        swap(self.0.take());
    }
}

/// Runs `body` with `pool` as this thread's executor.
pub fn enter<R>(pool: Option<&Arc<Pool>>, body: impl FnOnce() -> R) -> R {
    let _r = Restore(swap(pool.cloned()));
    body()
}

/// Runs `body` single-threaded on the current thread.
pub fn serial<R>(body: impl FnOnce() -> R) -> R {
    let _r = Restore(swap(None));
    body()
}

/// Threads the current step may use.
pub fn threads() -> usize {
    CUR.with(|c| c.borrow().as_ref().map_or(1, |p| p.threads))
}

/// Execute `f(i)` for every `i in 0..n` on the active pool.
pub fn run(n: usize, f: &(dyn Fn(usize) + Sync)) {
    let ex = if n > 1 {
        CUR.with(|c| c.borrow().clone())
    } else {
        None
    };
    let Some(pool) = ex.filter(|p| p.threads > 1) else {
        (0..n).for_each(f);
        return;
    };
    let _r = Restore(swap(None));
    pool.run(n, f);
}

struct DisjointMutPtr<T>(*mut T);

impl<T> Clone for DisjointMutPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for DisjointMutPtr<T> {}

#[allow(unsafe_code)]
// SAFETY: `DisjointMutPtr` is only used inside `chunks_mut` / `map` where each task index `i` is claimed at most once
// via atomic `fetch_add(1)` and accesses a strictly non-overlapping sub-slice `[start..end)` of `T: Send`, while
// `Pool::run` blocks until all workers finish before `out` / `slots` go out of scope.
unsafe impl<T: Send> Sync for DisjointMutPtr<T> {}
#[allow(unsafe_code)]
unsafe impl<T: Send> Send for DisjointMutPtr<T> {}

/// Run `f(i, chunk_i)` over non-overlapping chunks of `out` (`len` elements each, last possibly shorter).
pub fn chunks_mut<T: Send>(
    out: &mut [T],
    len: usize,
    work: usize,
    f: impl Fn(usize, &mut [T]) + Sync,
) {
    let step = len.max(1);
    if work < MIN_WORK || out.len() <= step || threads() < 2 {
        out.chunks_mut(step).enumerate().for_each(|(i, c)| f(i, c));
        return;
    }
    let total = out.len();
    let n_chunks = total.div_ceil(step);
    let base = DisjointMutPtr(out.as_mut_ptr());
    run(n_chunks, &|i| {
        assert!(i < n_chunks);
        let start = i * step;
        let count = (total - start).min(step);
        let ptr = base;
        #[allow(unsafe_code)]
        // SAFETY: `i` is unique in `0..n_chunks` (from `AtomicUsize::fetch_add(1)`), so `[start..start + count)` is
        // in-bounds and disjoint across all concurrent tasks, and `Pool::run`'s `Finish` guard joins before returning.
        let slice = unsafe { core::slice::from_raw_parts_mut(ptr.0.add(start), count) };
        f(i, slice);
    });
}

/// Compute `[f(0), .., f(n - 1)]`, in parallel when `work >= MIN_WORK` and threads > 1.
pub fn map<T: Send>(n: usize, work: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    if work < MIN_WORK || n < 2 || threads() < 2 {
        return (0..n).map(f).collect();
    }
    let mut slots: Vec<Option<T>> = (0..n).map(|_| None).collect();
    let base = DisjointMutPtr(slots.as_mut_ptr());
    run(n, &|i| {
        assert!(i < n);
        let ptr = base;
        let val = f(i);
        #[allow(unsafe_code)]
        // SAFETY: `i` is unique in `0..n`, so `slots[i]` is written exclusively by this task; `Option<T>` ensures
        // initialized slots are dropped cleanly even if another task panics.
        unsafe {
            *ptr.0.add(i) = Some(val);
        }
    });
    slots
        .into_iter()
        .map(|s| s.expect("every parallel task ran"))
        .collect()
}

/// Work-stealing counter pool of `threads - 1` background workers (the caller participates as the last thread).
pub struct Pool {
    threads: usize,
    sh: Arc<Shared>,
    started: AtomicBool,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    busy: Mutex<()>,
}

struct Shared {
    st: Mutex<State>,
    wake: Condvar,
    done: Condvar,
    epoch: AtomicU64,
    active: AtomicUsize,
    sleeping: AtomicUsize,
    done_waiting: AtomicBool,
    panicked: AtomicBool,
    t0: Instant,
    posted: AtomicU64,
    wake_ns: AtomicU64,
    timed: AtomicBool,
}

#[derive(Default)]
struct State {
    job: Option<Job>,
    epoch: u64,
    active: usize,
    quit: bool,
    panicked: bool,
}

#[derive(Clone, Copy)]
struct Job {
    f: *const (dyn Fn(usize) + Sync),
    next: *const AtomicUsize,
    n: usize,
}

#[allow(unsafe_code)]
// SAFETY: pointees are `Sync` and outlive every worker access via `Finish` in `Pool::run`.
unsafe impl Send for Job {}

impl Pool {
    pub fn new(threads: usize) -> Pool {
        Pool {
            threads: threads.max(1),
            sh: Arc::new(Shared {
                st: Mutex::new(State::default()),
                wake: Condvar::new(),
                done: Condvar::new(),
                epoch: AtomicU64::new(0),
                active: AtomicUsize::new(0),
                sleeping: AtomicUsize::new(0),
                done_waiting: AtomicBool::new(false),
                panicked: AtomicBool::new(false),
                t0: Instant::now(),
                posted: AtomicU64::new(0),
                wake_ns: AtomicU64::new(WAKE0),
                timed: AtomicBool::new(cfg!(any(target_arch = "x86_64", target_os = "macos"))),
            }),
            started: AtomicBool::new(false),
            workers: Mutex::new(Vec::new()),
            busy: Mutex::new(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.sh.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[allow(unsafe_code)]
    fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        let Ok(_busy) = self.busy.try_lock() else {
            (0..n).for_each(f);
            return;
        };
        if !self.started.load(Ordering::Acquire) {
            self.start();
        }
        let next = AtomicUsize::new(0);
        // SAFETY: lifetime is erased only for the scope of this frame; `Finish::drop` withdraws `st.job` and blocks
        // until `st.active == 0` (even on unwind) before `f` or `next` can be invalidated.
        let f: &'static (dyn Fn(usize) + Sync) = unsafe { core::mem::transmute(f) };
        let need_wake = {
            let mut st = self.lock();
            st.job = Some(Job { f, next: &next, n });
            self.sh
                .posted
                .store(self.sh.t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            st.epoch += 1;
            st.panicked = false;
            self.sh.panicked.store(false, Ordering::Relaxed);
            self.sh.epoch.store(st.epoch, Ordering::Release);
            self.sh.sleeping.load(Ordering::Acquire) > 0
        };
        if need_wake {
            self.sh.wake.notify_all();
        }
        struct Finish<'a>(&'a Pool);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                let mut st = self.0.lock();
                st.job = None;
                if st.active > 0 {
                    drop(st);
                    let sh = &self.0.sh;
                    spin_for(
                        sh.wake_ns.load(Ordering::Relaxed),
                        sh.timed.load(Ordering::Relaxed),
                        || sh.active.load(Ordering::Acquire) == 0,
                    );
                    st = self.0.lock();
                }
                if st.active > 0 {
                    self.0.sh.done_waiting.store(true, Ordering::Release);
                    while st.active > 0 {
                        st = self.0.sh.done.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    self.0.sh.done_waiting.store(false, Ordering::Release);
                }
            }
        }
        let fin = Finish(self);
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= n {
                break;
            }
            f(i);
        }
        drop(fin);
        if self.sh.panicked.load(Ordering::Acquire) {
            panic!("tinyasr: a parallel task panicked");
        }
    }

    fn start(&self) {
        let mut w = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if w.is_empty() && self.threads > 1 {
            self.sh.timed.store(timed_spin(), Ordering::Relaxed);
        }
        while w.len() + 1 < self.threads {
            let sh = self.sh.clone();
            match std::thread::Builder::new()
                .name("tinyasr".into())
                .spawn(move || worker(&sh))
            {
                Ok(h) => w.push(h),
                Err(_) => break,
            }
        }
        self.started.store(true, Ordering::Release);
    }
}

#[allow(unsafe_code)]
fn worker(sh: &Shared) {
    let mut seen = 0;
    loop {
        spin_for(
            sh.wake_ns.load(Ordering::Relaxed),
            sh.timed.load(Ordering::Relaxed),
            || sh.epoch.load(Ordering::Acquire) != seen,
        );
        let job = {
            let mut st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
            let mut slept = false;
            loop {
                if st.quit {
                    crate::pool::clear();
                    return;
                }
                if let Some(j) = st.job.filter(|_| st.epoch != seen) {
                    seen = st.epoch;
                    st.active += 1;
                    sh.active.store(st.active, Ordering::Release);
                    if slept {
                        let ns = (sh.t0.elapsed().as_nanos() as u64)
                            .saturating_sub(sh.posted.load(Ordering::Relaxed))
                            .min(1_000_000);
                        let old = sh.wake_ns.load(Ordering::Relaxed);
                        sh.wake_ns.store((7 * old + ns) / 8, Ordering::Relaxed);
                    }
                    break j;
                }
                // Release thread-local scratch buffers before parking idle so resting memory stays zero.
                if !slept {
                    drop(st);
                    crate::pool::clear();
                    st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
                    if st.quit {
                        return;
                    }
                    if st.job.is_some() && st.epoch != seen {
                        continue;
                    }
                }
                sh.sleeping.fetch_add(1, Ordering::Release);
                st = sh.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                sh.sleeping.fetch_sub(1, Ordering::Release);
                slept = true;
            }
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: valid while `st.active > 0` before reporting completion below.
            let (f, next) = unsafe { (&*job.f, &*job.next) };
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= job.n {
                    break;
                }
                f(i);
            }
        }));
        if r.is_err() {
            sh.panicked.store(true, Ordering::Release);
        }
        let mut st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
        st.panicked |= r.is_err();
        st.active -= 1;
        sh.active.store(st.active, Ordering::Release);
        if st.active == 0 && sh.done_waiting.load(Ordering::Acquire) {
            sh.done.notify_all();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.lock().quit = true;
        self.sh.wake.notify_all();
        for h in self
            .workers
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_lists() {
        assert_eq!(cpu_list("0-5,7\n"), Some(vec![0, 1, 2, 3, 4, 5, 7]));
        assert_eq!(cpu_list("6 7\n"), Some(vec![6, 7]));
        assert_eq!(cpu_list("6,7"), Some(vec![6, 7]));
        assert_eq!(cpu_list(""), Some(vec![]));
        assert_eq!(cpu_list("3-1"), None);
        assert_eq!(cpu_list("x"), None);
        let _ = timed_spin();
    }

    #[test]
    fn pool_runs_every_task_once() {
        let ex = Arc::new(Pool::new(3));
        enter(Some(&ex), || {
            for n in [0usize, 1, 2, 7, 1000] {
                let mut v = vec![0u32; n * 3];
                chunks_mut(&mut v, 3, usize::MAX, |i, c| {
                    c.iter_mut().for_each(|x| *x += i as u32 + 1);
                });
                assert!(
                    v.chunks(3)
                        .enumerate()
                        .all(|(i, c)| c.iter().all(|&x| x == i as u32 + 1))
                );
                assert_eq!(
                    map(n, usize::MAX, |i| i * i),
                    (0..n).map(|i| i * i).collect::<Vec<_>>()
                );
            }
            let r = map(4, usize::MAX, |i| map(3, usize::MAX, |j| i * 10 + j));
            assert_eq!(r[3], vec![30, 31, 32]);
        });
    }

    #[test]
    fn task_panic_reaches_the_caller() {
        let ex = Arc::new(Pool::new(2));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            enter(Some(&ex), || {
                map(64, usize::MAX, |i| if i == 63 { panic!("boom") } else { i })
            })
        }));
        assert!(r.is_err());
        assert_eq!(
            enter(Some(&ex), || map(3, usize::MAX, |i| i)),
            vec![0, 1, 2]
        );
    }
}
