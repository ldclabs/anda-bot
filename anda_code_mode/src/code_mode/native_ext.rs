//! Additional pure-computation native modules for Code Mode scripts:
//! - `_stats`: native numeric fast paths for `statistics`
//! - `zlib` / `gzip`: bounded compression/decompression via `flate2`
//! - `_zoneinfo`: embedded IANA time zones via `jiff::tz::TimeZoneDatabase::bundled()`
//! - `random`: fast sandbox-safe PRNG seeded from OS `getrandom`
//! - `uuid`: sandbox-safe `UUID`, `uuid4`, `uuid5`, and RFC-4122 namespaces

pub(crate) use _stats::module_def as stats_module_def;
pub(crate) use _zoneinfo::module_def as zoneinfo_module_def;
pub(crate) use gzip::module_def as gzip_module_def;
pub(crate) use random::module_def as random_module_def;
pub(crate) use uuid::module_def as uuid_module_def;
pub(crate) use zlib::module_def as zlib_module_def;

/// Upper bound on decompressed bytes from `zlib.decompress` / `gzip.decompress`
/// so a tiny compressed zip bomb cannot exhaust the 256 MiB worker limit.
const MAX_DECOMPRESS_BYTES: usize = 64 * 1024 * 1024;

#[rustpython_vm::pymodule]
mod _stats {
    use num_traits::ToPrimitive;
    use rustpython_vm::{
        PyObject, PyObjectRef, PyResult, VirtualMachine,
        builtins::{PyFloat, PyInt, PyList, PyTuple},
        function::OptionalArg,
    };

    fn as_f64_fast(obj: &PyObject, vm: &VirtualMachine) -> Option<f64> {
        if let Some(f) = obj.downcast_ref_if_exact::<PyFloat>(vm) {
            return Some(f.to_f64());
        }
        if let Some(i) = obj.downcast_ref_if_exact::<PyInt>(vm) {
            return i.as_bigint().to_f64().filter(|v| v.is_finite());
        }
        None
    }

    fn extract_floats(obj: &PyObjectRef, vm: &VirtualMachine) -> Option<Vec<f64>> {
        if let Some(list) = obj.downcast_ref::<PyList>() {
            let guard = list.borrow_vec();
            let mut out = Vec::with_capacity(guard.len());
            for item in guard.iter() {
                out.push(as_f64_fast(item, vm)?);
            }
            return Some(out);
        }
        if let Some(tuple) = obj.downcast_ref::<PyTuple>() {
            let slice = tuple.as_slice();
            let mut out = Vec::with_capacity(slice.len());
            for item in slice {
                out.push(as_f64_fast(item, vm)?);
            }
            return Some(out);
        }
        None
    }

    fn fsum_slice(vals: &[f64]) -> Option<f64> {
        pymath::math::fsum(vals.iter().copied()).ok()
    }

    #[pyfunction]
    fn mean_fast(data: PyObjectRef, vm: &VirtualMachine) -> Option<f64> {
        let vals = extract_floats(&data, vm)?;
        if vals.is_empty() {
            return None;
        }
        Some(fsum_slice(&vals)? / vals.len() as f64)
    }

    #[pyfunction]
    fn fmean_weighted_fast(
        data: PyObjectRef,
        weights: PyObjectRef,
        vm: &VirtualMachine,
    ) -> Option<f64> {
        let xs = extract_floats(&data, vm)?;
        let ws = extract_floats(&weights, vm)?;
        if xs.is_empty() || xs.len() != ws.len() {
            return None;
        }
        let denom = fsum_slice(&ws)?;
        if denom <= 0.0 || !denom.is_finite() {
            return None;
        }
        let num = pymath::math::sumprod(&xs, &ws).ok()?;
        Some(num / denom)
    }

    #[pyfunction]
    fn ss_fast(
        data: PyObjectRef,
        mu: OptionalArg<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> Option<f64> {
        let xs = extract_floats(&data, vm)?;
        if xs.is_empty() {
            return None;
        }
        let explicit_mu = match mu {
            OptionalArg::Present(ref m) if !vm.is_none(m) => Some(as_f64_fast(m, vm)?),
            _ => None,
        };
        let c = match explicit_mu {
            Some(m) => m,
            None => fsum_slice(&xs)? / xs.len() as f64,
        };
        let mut sq = Vec::with_capacity(xs.len());
        for &x in &xs {
            let d = x - c;
            sq.push(d * d);
        }
        let total = fsum_slice(&sq)?;
        if explicit_mu.is_some() {
            return Some(total.max(0.0));
        }
        let diffs: Vec<f64> = xs.iter().map(|&x| x - c).collect();
        let err = fsum_slice(&diffs)?;
        Some((total - (err * err) / xs.len() as f64).max(0.0))
    }

    #[pyfunction]
    fn median_fast(data: PyObjectRef, mode: i32, vm: &VirtualMachine) -> Option<f64> {
        let mut xs = extract_floats(&data, vm)?;
        if xs.is_empty() || xs.iter().any(|v| v.is_nan()) {
            return None;
        }
        xs.sort_by(f64::total_cmp);
        let n = xs.len();
        let mid = n / 2;
        Some(match mode {
            // median
            0 => {
                if n % 2 == 1 {
                    xs[mid]
                } else {
                    (xs[mid - 1] + xs[mid]) / 2.0
                }
            }
            // median_low
            1 => {
                if n % 2 == 1 {
                    xs[mid]
                } else {
                    xs[mid - 1]
                }
            }
            // median_high
            _ => xs[mid],
        })
    }

    #[pyfunction]
    fn quantiles_fast(
        data: PyObjectRef,
        n: usize,
        inclusive: bool,
        vm: &VirtualMachine,
    ) -> PyResult<Option<Vec<PyObjectRef>>> {
        let Some(mut xs) = extract_floats(&data, vm) else {
            return Ok(None);
        };
        let ld = xs.len();
        if n < 1 || ld < 2 || xs.iter().any(|v| v.is_nan()) {
            return Ok(None);
        }
        xs.sort_by(f64::total_cmp);
        let mut out = Vec::with_capacity(n.saturating_sub(1));
        if inclusive {
            let m = ld - 1;
            for i in 1..n {
                let prod = i * m;
                let j = prod / n;
                let delta = prod % n;
                let next_j = j + usize::from(delta != 0);
                let val = (xs[j] * (n - delta) as f64 + xs[next_j] * delta as f64) / n as f64;
                out.push(vm.ctx.new_float(val).into());
            }
        } else {
            let m = ld + 1;
            for i in 1..n {
                let mut j = (i * m) / n;
                if j < 1 {
                    j = 1;
                } else if j > ld - 1 {
                    j = ld - 1;
                }
                let delta = (i * m) as isize - (j * n) as isize;
                let val =
                    (xs[j - 1] * (n as isize - delta) as f64 + xs[j] * delta as f64) / n as f64;
                out.push(vm.ctx.new_float(val).into());
            }
        }
        Ok(Some(out))
    }

    #[pyfunction]
    fn bivariate_fast(
        x: PyObjectRef,
        y: PyObjectRef,
        vm: &VirtualMachine,
    ) -> Option<(f64, f64, f64, f64, f64, usize)> {
        let xs = extract_floats(&x, vm)?;
        let ys = extract_floats(&y, vm)?;
        let n = xs.len();
        if n < 2 || n != ys.len() {
            return None;
        }
        let xbar = fsum_slice(&xs)? / n as f64;
        let ybar = fsum_slice(&ys)? / n as f64;
        let dx: Vec<f64> = xs.iter().map(|&v| v - xbar).collect();
        let dy: Vec<f64> = ys.iter().map(|&v| v - ybar).collect();
        let sxx_raw = pymath::math::sumprod(&dx, &dx).ok()?;
        let syy_raw = pymath::math::sumprod(&dy, &dy).ok()?;
        let err_x = fsum_slice(&dx)?;
        let err_y = fsum_slice(&dy)?;
        let sxx = (sxx_raw - (err_x * err_x) / n as f64).max(0.0);
        let syy = (syy_raw - (err_y * err_y) / n as f64).max(0.0);
        let sxy = pymath::math::sumprod(&dx, &dy).ok()?;
        Some((xbar, ybar, sxx, syy, sxy, n))
    }
}

#[rustpython_vm::pymodule]
mod zlib {
    use super::MAX_DECOMPRESS_BYTES;
    use flate2::{
        Compression, Crc,
        read::{DeflateDecoder, GzDecoder, ZlibDecoder},
        write::{DeflateEncoder, GzEncoder, ZlibEncoder},
    };
    use rustpython_vm::{
        FromArgs, PyResult, VirtualMachine,
        builtins::PyTypeRef,
        function::{ArgBytesLike, OptionalArg},
    };
    use std::io::{Read, Write};

    #[pyattr]
    fn error(vm: &VirtualMachine) -> PyTypeRef {
        vm.ctx.exceptions.value_error.to_owned()
    }

    #[pyattr]
    const MAX_WBITS: i32 = 15;
    #[pyattr]
    const Z_DEFAULT_COMPRESSION: i32 = -1;
    #[pyattr]
    const Z_BEST_SPEED: i32 = 1;
    #[pyattr]
    const Z_BEST_COMPRESSION: i32 = 9;
    #[pyattr]
    const Z_NO_COMPRESSION: i32 = 0;

    fn level_from_i32(level: i32, vm: &VirtualMachine) -> PyResult<Compression> {
        match level {
            -1 => Ok(Compression::default()),
            0..=9 => Ok(Compression::new(level as u32)),
            _ => Err(vm.new_value_error("Bad compression level")),
        }
    }

    fn read_bounded<R: Read>(mut reader: R, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
        let mut out = Vec::new();
        let mut limited = (&mut reader).take((MAX_DECOMPRESS_BYTES + 1) as u64);
        limited
            .read_to_end(&mut out)
            .map_err(|e| vm.new_value_error(format!("Error decompressing data: {e}")))?;
        if out.len() > MAX_DECOMPRESS_BYTES {
            return Err(vm.new_value_error("decompressed data exceeds 64 MiB limit"));
        }
        Ok(out)
    }

    #[derive(FromArgs)]
    struct CompressArgs {
        #[pyarg(positional)]
        data: ArgBytesLike,
        #[pyarg(any, default = -1)]
        level: i32,
        #[pyarg(any, default = 15)]
        wbits: i32,
    }

    #[pyfunction]
    fn compress(args: CompressArgs, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
        let level = level_from_i32(args.level, vm)?;
        let raw = args.data.with_ref(|b| b.to_vec());
        let write_err = |e: std::io::Error| vm.new_value_error(format!("compression failed: {e}"));
        if (-15..=-9).contains(&args.wbits) {
            let mut enc = DeflateEncoder::new(Vec::new(), level);
            enc.write_all(&raw).map_err(write_err)?;
            enc.finish().map_err(write_err)
        } else if (9..=15).contains(&args.wbits) {
            let mut enc = ZlibEncoder::new(Vec::new(), level);
            enc.write_all(&raw).map_err(write_err)?;
            enc.finish().map_err(write_err)
        } else if (25..=31).contains(&args.wbits) {
            let mut enc = GzEncoder::new(Vec::new(), level);
            enc.write_all(&raw).map_err(write_err)?;
            enc.finish().map_err(write_err)
        } else {
            Err(vm.new_value_error("Invalid initialization option"))
        }
    }

    #[derive(FromArgs)]
    struct DecompressArgs {
        #[pyarg(positional)]
        data: ArgBytesLike,
        #[pyarg(any, default = 15)]
        wbits: i32,
        #[pyarg(any, optional)]
        bufsize: OptionalArg<usize>,
    }

    #[pyfunction]
    fn decompress(args: DecompressArgs, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
        let _ = args.bufsize;
        let raw = args.data.with_ref(|b| b.to_vec());
        if (-15..=-8).contains(&args.wbits) {
            read_bounded(DeflateDecoder::new(raw.as_slice()), vm)
        } else if (8..=15).contains(&args.wbits) || args.wbits == 0 {
            read_bounded(ZlibDecoder::new(raw.as_slice()), vm)
        } else if (24..=31).contains(&args.wbits) {
            read_bounded(GzDecoder::new(raw.as_slice()), vm)
        } else if (40..=47).contains(&args.wbits) {
            // Auto-detect gzip or zlib header.
            if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
                read_bounded(GzDecoder::new(raw.as_slice()), vm)
            } else {
                read_bounded(ZlibDecoder::new(raw.as_slice()), vm)
            }
        } else {
            Err(vm.new_value_error("Invalid initialization option"))
        }
    }

    #[pyfunction]
    fn crc32(data: ArgBytesLike, value: OptionalArg<u32>) -> u32 {
        let mut crc = Crc::new();
        let init = value.unwrap_or(0);
        if init != 0 {
            // Seed by combining existing CRC with the new bytes.
            let mut inner = Crc::new();
            data.with_ref(|b| inner.update(b));
            // Standard CRC-32 combining via updating a custom table when init != 0:
            // compute byte-by-byte starting from `init` for exact Python semantics.
            return data.with_ref(|bytes| crc32_with_init(bytes, init));
        }
        data.with_ref(|b| crc.update(b));
        crc.sum()
    }

    fn crc32_with_init(bytes: &[u8], init: u32) -> u32 {
        let mut crc = !init;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    #[pyfunction]
    fn adler32(data: ArgBytesLike, value: OptionalArg<u32>) -> u32 {
        const MOD: u32 = 65521;
        let init = value.unwrap_or(1);
        let mut s1 = init & 0xffff;
        let mut s2 = (init >> 16) & 0xffff;
        data.with_ref(|bytes| {
            for chunk in bytes.chunks(5552) {
                for &b in chunk {
                    s1 += u32::from(b);
                    s2 += s1;
                }
                s1 %= MOD;
                s2 %= MOD;
            }
        });
        (s2 << 16) | s1
    }
}

#[rustpython_vm::pymodule]
mod gzip {
    use super::MAX_DECOMPRESS_BYTES;
    use flate2::{Compression, GzBuilder, read::GzDecoder};
    use rustpython_vm::{
        FromArgs, PyResult, VirtualMachine,
        function::{ArgBytesLike, OptionalArg},
    };
    use std::io::{Read, Write};

    #[derive(FromArgs)]
    struct CompressArgs {
        #[pyarg(positional)]
        data: ArgBytesLike,
        #[pyarg(any, default = 9)]
        compresslevel: i32,
        #[pyarg(named, optional)]
        mtime: OptionalArg<Option<f64>>,
    }

    #[pyfunction]
    fn compress(args: CompressArgs, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
        if !(0..=9).contains(&args.compresslevel) {
            return Err(vm.new_value_error("compresslevel must be between 0 and 9"));
        }
        let mtime = args
            .mtime
            .into_option()
            .flatten()
            .map_or(0u32, |t| t.max(0.0) as u32);
        let raw = args.data.with_ref(|b| b.to_vec());
        let mut enc = GzBuilder::new()
            .mtime(mtime)
            .write(Vec::new(), Compression::new(args.compresslevel as u32));
        enc.write_all(&raw)
            .map_err(|e| vm.new_os_error(e.to_string()))?;
        enc.finish().map_err(|e| vm.new_os_error(e.to_string()))
    }

    #[pyfunction]
    fn decompress(data: ArgBytesLike, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
        let raw = data.with_ref(|b| b.to_vec());
        let mut dec = GzDecoder::new(raw.as_slice());
        let mut out = Vec::new();
        let mut limited = (&mut dec).take((MAX_DECOMPRESS_BYTES + 1) as u64);
        limited
            .read_to_end(&mut out)
            .map_err(|e| vm.new_os_error(format!("Not a gzipped file ({e})")))?;
        if out.len() > MAX_DECOMPRESS_BYTES {
            return Err(vm.new_value_error("decompressed data exceeds 64 MiB limit"));
        }
        Ok(out)
    }
}

#[rustpython_vm::pymodule]
mod _zoneinfo {
    use jiff::{
        Timestamp, civil,
        tz::{TimeZone, TimeZoneDatabase},
    };
    use rustpython_vm::{FromArgs, PyObjectRef, PyResult, VirtualMachine, builtins::PyStrRef};
    use std::sync::OnceLock;

    static TZDB: OnceLock<TimeZoneDatabase> = OnceLock::new();

    fn db() -> &'static TimeZoneDatabase {
        TZDB.get_or_init(TimeZoneDatabase::bundled)
    }

    fn get_tz(key: &str, vm: &VirtualMachine) -> PyResult<TimeZone> {
        db().get(key).map_err(|_| {
            vm.new_key_error(
                vm.ctx
                    .new_str(format!("No time zone found with key {key}"))
                    .into(),
            )
        })
    }

    #[pyfunction]
    fn validate(key: PyStrRef, vm: &VirtualMachine) -> PyResult<()> {
        let _ = get_tz(&key.to_string_lossy(), vm)?;
        Ok(())
    }

    #[pyfunction]
    fn available(vm: &VirtualMachine) -> Vec<PyObjectRef> {
        db().available()
            .map(|name| vm.ctx.new_str(name.as_str()).into())
            .collect()
    }

    #[derive(FromArgs)]
    struct CivilArgs {
        #[pyarg(positional)]
        key: PyStrRef,
        #[pyarg(positional)]
        year: i16,
        #[pyarg(positional)]
        month: i8,
        #[pyarg(positional)]
        day: i8,
        #[pyarg(positional)]
        hour: i8,
        #[pyarg(positional)]
        minute: i8,
        #[pyarg(positional)]
        second: i8,
        #[pyarg(positional)]
        fold: i32,
    }

    /// Resolve a civil wall time + PEP-495 `fold` (0 or 1) to `(offset_secs, dst_secs, abbrev)`.
    #[pyfunction]
    fn civil_info(args: CivilArgs, vm: &VirtualMachine) -> PyResult<(i32, i32, String)> {
        let tz = get_tz(&args.key.to_string_lossy(), vm)?;
        let dt = civil::DateTime::new(
            args.year,
            args.month,
            args.day,
            args.hour,
            args.minute,
            args.second,
            0,
        )
        .map_err(|e| vm.new_value_error(e.to_string()))?;
        let amb = tz.to_ambiguous_timestamp(dt);
        let ts = if args.fold != 0 {
            amb.later()
        } else {
            amb.earlier()
        }
        .map_err(|e| vm.new_value_error(e.to_string()))?;
        let info = tz.to_offset_info(ts);
        let offset = info.offset().seconds();
        let dst = if info.dst().is_dst() { 3600 } else { 0 };
        Ok((offset, dst, info.abbreviation().to_owned()))
    }

    #[derive(FromArgs)]
    struct UtcArgs {
        #[pyarg(positional)]
        key: PyStrRef,
        #[pyarg(positional)]
        year: i16,
        #[pyarg(positional)]
        month: i8,
        #[pyarg(positional)]
        day: i8,
        #[pyarg(positional)]
        hour: i8,
        #[pyarg(positional)]
        minute: i8,
        #[pyarg(positional)]
        second: i8,
    }

    /// Resolve a UTC timestamp `(year..second)` in `key` to local civil fields + fold.
    #[pyfunction]
    fn from_utc(args: UtcArgs, vm: &VirtualMachine) -> PyResult<(i16, i8, i8, i8, i8, i8, i32)> {
        let tz = get_tz(&args.key.to_string_lossy(), vm)?;
        let utc_dt = civil::DateTime::new(
            args.year,
            args.month,
            args.day,
            args.hour,
            args.minute,
            args.second,
            0,
        )
        .map_err(|e| vm.new_value_error(e.to_string()))?;
        let ts: Timestamp = jiff::tz::Offset::UTC
            .to_timestamp(utc_dt)
            .map_err(|e| vm.new_value_error(e.to_string()))?;
        let local = tz.to_datetime(ts);
        // Determine PEP-495 fold: 1 if an earlier instant maps to the same local wall time.
        let amb = tz.to_ambiguous_timestamp(local);
        let fold = match (amb.earlier().ok(), amb.later().ok()) {
            (Some(e), Some(l)) if e != l && ts == l => 1,
            _ => 0,
        };
        Ok((
            local.year(),
            local.month(),
            local.day(),
            local.hour(),
            local.minute(),
            local.second(),
            fold,
        ))
    }
}

#[rustpython_vm::pymodule]
mod random {
    use num_traits::ToPrimitive;
    use rand::Rng;
    use rustpython_vm::{
        FromArgs, Py, PyObjectRef, PyPayload, PyResult, VirtualMachine,
        builtins::{PyBytes, PyFloat, PyInt, PyList, PyStr, PyTuple, PyType},
        function::OptionalArg,
        pyclass,
        types::Constructor,
    };
    use std::cell::RefCell;

    /// Fast, zero-allocation Xoshiro256** PRNG seeded from OS `getrandom` or user seed.
    #[derive(Clone, Debug)]
    struct RngState {
        s: [u64; 4],
        gauss_next: Option<f64>,
    }

    impl RngState {
        fn from_os() -> Self {
            let mut rng = rand::rng();
            let mut s = [0u64; 4];
            for slot in &mut s {
                *slot = rng.next_u64();
            }
            if s == [0; 4] {
                s[0] = 0x9e37_79b9_7f4a_7c15;
            }
            Self {
                s,
                gauss_next: None,
            }
        }

        fn from_seed(mut x: u64) -> Self {
            let mut splitmix = || {
                x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = x;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            };
            let s = [splitmix(), splitmix(), splitmix(), splitmix()];
            Self {
                s,
                gauss_next: None,
            }
        }

        fn next_u64(&mut self) -> u64 {
            let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
            let t = self.s[1] << 17;
            self.s[2] ^= self.s[0];
            self.s[3] ^= self.s[1];
            self.s[1] ^= self.s[2];
            self.s[0] ^= self.s[3];
            self.s[2] ^= t;
            self.s[3] = self.s[3].rotate_left(45);
            result
        }

        fn next_f64(&mut self) -> f64 {
            ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
        }

        fn randbelow(&mut self, bound: u64) -> u64 {
            if bound <= 1 {
                return 0;
            }
            let threshold = bound.wrapping_neg() % bound;
            loop {
                let r = self.next_u64();
                if r >= threshold {
                    return r % bound;
                }
            }
        }

        fn gauss(&mut self, mu: f64, sigma: f64) -> f64 {
            if let Some(z) = self.gauss_next.take() {
                return mu + z * sigma;
            }
            let x2pi = self.next_f64() * std::f64::consts::TAU;
            let u = (1.0 - self.next_f64()).max(f64::MIN_POSITIVE);
            let g2rad = (-2.0 * u.ln()).sqrt();
            let z = x2pi.cos() * g2rad;
            self.gauss_next = Some(x2pi.sin() * g2rad);
            mu + z * sigma
        }
    }

    thread_local! {
        static DEFAULT_RNG: RefCell<RngState> = RefCell::new(RngState::from_os());
    }

    fn seed_from_py(obj: OptionalArg<PyObjectRef>, vm: &VirtualMachine) -> PyResult<RngState> {
        let OptionalArg::Present(obj) = obj else {
            return Ok(RngState::from_os());
        };
        if vm.is_none(&obj) {
            return Ok(RngState::from_os());
        }
        if let Some(i) = obj.downcast_ref::<PyInt>() {
            let v = i.as_bigint();
            if let Some(u) = v.to_u64() {
                return Ok(RngState::from_seed(u));
            }
            if let Some(s) = v.to_i64() {
                return Ok(RngState::from_seed(s as u64));
            }
            use sha2::Digest;
            let digest = sha2::Sha256::digest(v.to_string().as_bytes());
            return Ok(RngState::from_seed(u64::from_le_bytes(
                digest[..8].try_into().unwrap(),
            )));
        }
        if let Some(f) = obj.downcast_ref::<PyFloat>() {
            return Ok(RngState::from_seed(f.to_f64().to_bits()));
        }
        if let Some(s) = obj.downcast_ref::<PyStr>() {
            use sha2::Digest;
            let digest = sha2::Sha256::digest(s.to_string_lossy().as_bytes());
            return Ok(RngState::from_seed(u64::from_le_bytes(
                digest[..8].try_into().unwrap(),
            )));
        }
        if let Some(b) = obj.downcast_ref::<PyBytes>() {
            use sha2::Digest;
            let digest = sha2::Sha256::digest(b.as_bytes());
            return Ok(RngState::from_seed(u64::from_le_bytes(
                digest[..8].try_into().unwrap(),
            )));
        }
        Err(vm.new_type_error("seed must be None, int, float, str, or bytes"))
    }

    fn seq_items(seq: &PyObjectRef, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        if let Some(list) = seq.downcast_ref::<PyList>() {
            return Ok(list.borrow_vec().to_vec());
        }
        if let Some(tuple) = seq.downcast_ref::<PyTuple>() {
            return Ok(tuple.as_slice().to_vec());
        }
        seq.try_to_value(vm)
    }

    fn impl_randrange(
        rng: &mut RngState,
        start: i64,
        stop: OptionalArg<i64>,
        step: OptionalArg<i64>,
        vm: &VirtualMachine,
    ) -> PyResult<i64> {
        let (start, stop, step) = match stop {
            OptionalArg::Missing => {
                if start <= 0 {
                    return Err(vm.new_value_error("empty range for randrange()"));
                }
                return Ok(rng.randbelow(start as u64) as i64);
            }
            OptionalArg::Present(stop) => (start, stop, step.unwrap_or(1)),
        };
        if step == 0 {
            return Err(vm.new_value_error("zero step for randrange()"));
        }
        let width = (stop as i128) - (start as i128);
        let n = if step > 0 {
            if width <= 0 {
                return Err(vm.new_value_error("empty range for randrange()"));
            }
            ((width - 1) / (step as i128) + 1) as u64
        } else {
            if width >= 0 {
                return Err(vm.new_value_error("empty range for randrange()"));
            }
            ((width + 1) / (step as i128) + 1) as u64
        };
        let k = rng.randbelow(n) as i128;
        Ok((start as i128 + k * step as i128) as i64)
    }

    fn impl_choice(rng: &mut RngState, seq: &PyObjectRef, vm: &VirtualMachine) -> PyResult {
        let items = seq_items(seq, vm)?;
        if items.is_empty() {
            return Err(vm.new_index_error("Cannot choose from an empty sequence"));
        }
        let idx = rng.randbelow(items.len() as u64) as usize;
        Ok(items[idx].clone())
    }

    fn impl_choices(
        rng: &mut RngState,
        population: &PyObjectRef,
        weights: Option<Vec<f64>>,
        k: usize,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<PyObjectRef>> {
        let items = seq_items(population, vm)?;
        if items.is_empty() {
            return Err(vm.new_index_error("Cannot choose from an empty sequence"));
        }
        let mut out = Vec::with_capacity(k);
        if let Some(ws) = weights {
            if ws.len() != items.len() {
                return Err(
                    vm.new_value_error("The number of weights does not match the population")
                );
            }
            let mut cum = Vec::with_capacity(ws.len());
            let mut total = 0.0;
            for w in ws {
                if w < 0.0 || !w.is_finite() {
                    return Err(vm.new_value_error("weights must be non-negative finite numbers"));
                }
                total += w;
                cum.push(total);
            }
            if total <= 0.0 {
                return Err(vm.new_value_error("Total of weights must be greater than zero"));
            }
            for _ in 0..k {
                let target = rng.next_f64() * total;
                let idx = cum.partition_point(|&c| c <= target).min(items.len() - 1);
                out.push(items[idx].clone());
            }
        } else {
            for _ in 0..k {
                let idx = rng.randbelow(items.len() as u64) as usize;
                out.push(items[idx].clone());
            }
        }
        Ok(out)
    }

    fn impl_sample(
        rng: &mut RngState,
        population: &PyObjectRef,
        k: usize,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<PyObjectRef>> {
        let mut pool = seq_items(population, vm)?;
        let n = pool.len();
        if k > n {
            return Err(vm.new_value_error("Sample larger than population or is negative"));
        }
        let mut out = Vec::with_capacity(k);
        for i in 0..k {
            let j = rng.randbelow((n - i) as u64) as usize;
            out.push(pool.swap_remove(j));
        }
        Ok(out)
    }

    fn impl_shuffle(rng: &mut RngState, seq: &PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        let list = seq
            .downcast_ref::<PyList>()
            .ok_or_else(|| vm.new_type_error("shuffle() expects a list"))?;
        let mut items = list.borrow_vec_mut();
        let n = items.len();
        for i in (1..n).rev() {
            let j = rng.randbelow((i + 1) as u64) as usize;
            items.swap(i, j);
        }
        Ok(())
    }

    fn impl_getrandbits(rng: &mut RngState, k: usize) -> malachite_bigint::BigInt {
        if k == 0 {
            return malachite_bigint::BigInt::from(0u8);
        }
        let num_bytes = k.div_ceil(8);
        let mut bytes = vec![0u8; num_bytes];
        let mut i = 0;
        while i < num_bytes {
            let word = rng.next_u64().to_le_bytes();
            let take = (num_bytes - i).min(8);
            bytes[i..i + take].copy_from_slice(&word[..take]);
            i += take;
        }
        let extra_bits = num_bytes * 8 - k;
        if extra_bits > 0 {
            bytes[num_bytes - 1] >>= extra_bits;
        }
        malachite_bigint::BigInt::from_bytes_le(malachite_bigint::Sign::Plus, &bytes)
    }

    fn impl_randbytes(rng: &mut RngState, n: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; n];
        let mut i = 0;
        while i < n {
            let word = rng.next_u64().to_le_bytes();
            let take = (n - i).min(8);
            bytes[i..i + take].copy_from_slice(&word[..take]);
            i += take;
        }
        bytes
    }

    #[derive(FromArgs)]
    struct ChoicesArgs {
        #[pyarg(positional)]
        population: PyObjectRef,
        #[pyarg(any, optional)]
        weights: OptionalArg<Option<Vec<f64>>>,
        #[pyarg(named, default = 1)]
        k: usize,
    }

    #[pyattr]
    #[pyclass(name = "Random")]
    #[derive(Debug, PyPayload)]
    struct PyRandom {
        state: RefCell<RngState>,
    }

    #[pyclass(with(Constructor))]
    impl PyRandom {
        #[pymethod]
        fn seed(zelf: &Py<Self>, a: OptionalArg<PyObjectRef>, vm: &VirtualMachine) -> PyResult<()> {
            *zelf.state.borrow_mut() = seed_from_py(a, vm)?;
            Ok(())
        }

        #[pymethod]
        fn random(zelf: &Py<Self>) -> f64 {
            zelf.state.borrow_mut().next_f64()
        }

        #[pymethod]
        fn uniform(zelf: &Py<Self>, a: f64, b: f64) -> f64 {
            a + (b - a) * zelf.state.borrow_mut().next_f64()
        }

        #[pymethod]
        fn randint(zelf: &Py<Self>, a: i64, b: i64, vm: &VirtualMachine) -> PyResult<i64> {
            if a > b {
                return Err(vm.new_value_error("empty range for randint()"));
            }
            let span = (b as i128 - a as i128 + 1) as u64;
            Ok((a as i128 + zelf.state.borrow_mut().randbelow(span) as i128) as i64)
        }

        #[pymethod]
        fn randrange(
            zelf: &Py<Self>,
            start: i64,
            stop: OptionalArg<i64>,
            step: OptionalArg<i64>,
            vm: &VirtualMachine,
        ) -> PyResult<i64> {
            impl_randrange(&mut zelf.state.borrow_mut(), start, stop, step, vm)
        }

        #[pymethod]
        fn choice(zelf: &Py<Self>, seq: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            impl_choice(&mut zelf.state.borrow_mut(), &seq, vm)
        }

        #[pymethod]
        fn choices(
            zelf: &Py<Self>,
            args: ChoicesArgs,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<PyObjectRef>> {
            impl_choices(
                &mut zelf.state.borrow_mut(),
                &args.population,
                args.weights.into_option().flatten(),
                args.k,
                vm,
            )
        }

        #[pymethod]
        fn sample(
            zelf: &Py<Self>,
            population: PyObjectRef,
            k: usize,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<PyObjectRef>> {
            impl_sample(&mut zelf.state.borrow_mut(), &population, k, vm)
        }

        #[pymethod]
        fn shuffle(zelf: &Py<Self>, x: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
            impl_shuffle(&mut zelf.state.borrow_mut(), &x, vm)
        }

        #[pymethod]
        fn gauss(zelf: &Py<Self>, mu: OptionalArg<f64>, sigma: OptionalArg<f64>) -> f64 {
            zelf.state
                .borrow_mut()
                .gauss(mu.unwrap_or(0.0), sigma.unwrap_or(1.0))
        }

        #[pymethod]
        fn getrandbits(zelf: &Py<Self>, k: usize) -> malachite_bigint::BigInt {
            impl_getrandbits(&mut zelf.state.borrow_mut(), k)
        }

        #[pymethod]
        fn randbytes(zelf: &Py<Self>, n: usize) -> Vec<u8> {
            impl_randbytes(&mut zelf.state.borrow_mut(), n)
        }
    }

    impl rustpython_vm::types::Constructor for PyRandom {
        type Args = (OptionalArg<PyObjectRef>,);

        fn py_new(
            _cls: &Py<PyType>,
            (seed_arg,): Self::Args,
            vm: &VirtualMachine,
        ) -> PyResult<Self> {
            let state = seed_from_py(seed_arg, vm)?;
            Ok(Self {
                state: RefCell::new(state),
            })
        }
    }

    #[pyfunction]
    fn seed(a: OptionalArg<PyObjectRef>, vm: &VirtualMachine) -> PyResult<()> {
        let next = seed_from_py(a, vm)?;
        DEFAULT_RNG.with_borrow_mut(|r| *r = next);
        Ok(())
    }

    #[pyfunction(name = "random")]
    fn py_random() -> f64 {
        DEFAULT_RNG.with_borrow_mut(RngState::next_f64)
    }

    #[pyfunction]
    fn uniform(a: f64, b: f64) -> f64 {
        a + (b - a) * DEFAULT_RNG.with_borrow_mut(RngState::next_f64)
    }

    #[pyfunction]
    fn randint(a: i64, b: i64, vm: &VirtualMachine) -> PyResult<i64> {
        if a > b {
            return Err(vm.new_value_error("empty range for randint()"));
        }
        let span = (b as i128 - a as i128 + 1) as u64;
        let offset = DEFAULT_RNG.with_borrow_mut(|r| r.randbelow(span));
        Ok((a as i128 + offset as i128) as i64)
    }

    #[pyfunction]
    fn randrange(
        start: i64,
        stop: OptionalArg<i64>,
        step: OptionalArg<i64>,
        vm: &VirtualMachine,
    ) -> PyResult<i64> {
        DEFAULT_RNG.with_borrow_mut(|r| impl_randrange(r, start, stop, step, vm))
    }

    #[pyfunction]
    fn choice(seq: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        DEFAULT_RNG.with_borrow_mut(|r| impl_choice(r, &seq, vm))
    }

    #[pyfunction]
    fn choices(args: ChoicesArgs, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        DEFAULT_RNG.with_borrow_mut(|r| {
            impl_choices(
                r,
                &args.population,
                args.weights.into_option().flatten(),
                args.k,
                vm,
            )
        })
    }

    #[pyfunction]
    fn sample(
        population: PyObjectRef,
        k: usize,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<PyObjectRef>> {
        DEFAULT_RNG.with_borrow_mut(|r| impl_sample(r, &population, k, vm))
    }

    #[pyfunction]
    fn shuffle(x: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        DEFAULT_RNG.with_borrow_mut(|r| impl_shuffle(r, &x, vm))
    }

    #[pyfunction]
    fn gauss(mu: OptionalArg<f64>, sigma: OptionalArg<f64>) -> f64 {
        DEFAULT_RNG.with_borrow_mut(|r| r.gauss(mu.unwrap_or(0.0), sigma.unwrap_or(1.0)))
    }

    #[pyfunction]
    fn getrandbits(k: usize) -> malachite_bigint::BigInt {
        DEFAULT_RNG.with_borrow_mut(|r| impl_getrandbits(r, k))
    }

    #[pyfunction]
    fn randbytes(n: usize) -> Vec<u8> {
        DEFAULT_RNG.with_borrow_mut(|r| impl_randbytes(r, n))
    }
}

#[rustpython_vm::pymodule]
mod uuid {
    use rand::Rng;
    use rustpython_vm::{
        FromArgs, Py, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
        builtins::{PyInt, PyStrRef, PyType},
        function::{ArgBytesLike, OptionalArg},
        pyclass,
        types::{Comparable, Constructor, Hashable, PyComparisonOp, Representable},
    };
    use std::fmt::Write as _;

    fn parse_uuid_str(raw: &str, vm: &VirtualMachine) -> PyResult<[u8; 16]> {
        let s = raw.trim().strip_prefix("urn:").unwrap_or(raw.trim());
        let s = s.strip_prefix("uuid:").unwrap_or(s);
        let s = s
            .strip_prefix('{')
            .and_then(|v| v.strip_suffix('}'))
            .unwrap_or(s);
        let mut hex = [0u8; 32];
        let mut n = 0usize;
        for b in s.bytes() {
            if b == b'-' {
                continue;
            }
            if n >= 32 {
                return Err(vm.new_value_error("badly formed hexadecimal UUID string"));
            }
            hex[n] = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return Err(vm.new_value_error("badly formed hexadecimal UUID string")),
            };
            n += 1;
        }
        if n != 32 {
            return Err(vm.new_value_error("badly formed hexadecimal UUID string"));
        }
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = (hex[i * 2] << 4) | hex[i * 2 + 1];
        }
        Ok(out)
    }

    fn format_uuid(b: &[u8; 16]) -> String {
        let mut s = String::with_capacity(36);
        for (i, &byte) in b.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                s.push('-');
            }
            let _ = write!(s, "{byte:02x}");
        }
        s
    }

    /// Minimal self-contained SHA-1 for RFC-4122 `uuid5` (no extra crate).
    fn sha1_digest(data: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [
            0x6745_2301,
            0xefcd_ab89,
            0x98ba_dcfe,
            0x1032_5476,
            0xc3d2_e1f0,
        ];
        let bit_len = (data.len() as u64) * 8;
        let mut padded = data.to_vec();
        padded.push(0x80);
        while padded.len() % 64 != 56 {
            padded.push(0);
        }
        padded.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in padded.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for i in 0..16 {
                w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                    20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc_u32),
                    _ => (b ^ c ^ d, 0xca62_c1d6_u32),
                };
                let temp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    #[pyattr]
    #[pyclass(name = "UUID")]
    #[derive(Clone, Debug, PyPayload)]
    struct PyUuid {
        bytes: [u8; 16],
    }

    #[derive(FromArgs)]
    struct UuidArgs {
        #[pyarg(any, optional)]
        hex: OptionalArg<Option<PyStrRef>>,
        #[pyarg(any, optional)]
        bytes: OptionalArg<Option<ArgBytesLike>>,
        #[pyarg(named, optional)]
        int: OptionalArg<Option<PyRef<PyInt>>>,
        #[pyarg(named, optional)]
        version: OptionalArg<Option<u8>>,
    }

    impl Constructor for PyUuid {
        type Args = UuidArgs;

        fn py_new(_cls: &Py<PyType>, args: Self::Args, vm: &VirtualMachine) -> PyResult<Self> {
            let hex = args.hex.into_option().flatten();
            let raw_bytes = args.bytes.into_option().flatten();
            let int_val = args.int.into_option().flatten();
            let count = usize::from(hex.is_some())
                + usize::from(raw_bytes.is_some())
                + usize::from(int_val.is_some());
            if count != 1 {
                return Err(
                    vm.new_type_error("one of the hex, bytes, or int arguments must be given")
                );
            }
            let mut b = if let Some(h) = hex {
                parse_uuid_str(&h.to_string_lossy(), vm)?
            } else if let Some(buf) = raw_bytes {
                buf.with_ref(|slice| -> PyResult<[u8; 16]> {
                    slice
                        .try_into()
                        .map_err(|_| vm.new_value_error("bytes is not a 16-char string"))
                })?
            } else {
                let i = int_val.unwrap();
                let (sign, digits) = i.as_bigint().to_bytes_be();
                if sign == malachite_bigint::Sign::Minus || digits.len() > 16 {
                    return Err(vm.new_value_error("int is out of range (need a 128-bit value)"));
                }
                let mut arr = [0u8; 16];
                arr[16 - digits.len()..].copy_from_slice(&digits);
                arr
            };
            if let Some(v) = args.version.into_option().flatten() {
                if !(1..=8).contains(&v) {
                    return Err(vm.new_value_error("illegal version number"));
                }
                b[6] = (b[6] & 0x0f) | (v << 4);
                b[8] = (b[8] & 0x3f) | 0x80;
            }
            Ok(Self { bytes: b })
        }
    }

    impl Comparable for PyUuid {
        fn cmp(
            zelf: &Py<Self>,
            other: &rustpython_vm::PyObject,
            op: PyComparisonOp,
            _vm: &VirtualMachine,
        ) -> PyResult<rustpython_vm::function::PyComparisonValue> {
            let Some(other) = other.downcast_ref::<Self>() else {
                return Ok(rustpython_vm::function::PyComparisonValue::NotImplemented);
            };
            Ok(rustpython_vm::function::PyComparisonValue::Implemented(
                op.eval_ord(zelf.bytes.cmp(&other.bytes)),
            ))
        }
    }

    impl Hashable for PyUuid {
        fn hash(
            zelf: &Py<Self>,
            _vm: &VirtualMachine,
        ) -> PyResult<rustpython_vm::common::hash::PyHash> {
            let hi = u64::from_be_bytes(zelf.bytes[..8].try_into().unwrap());
            let lo = u64::from_be_bytes(zelf.bytes[8..].try_into().unwrap());
            Ok((hi ^ lo) as rustpython_vm::common::hash::PyHash)
        }
    }

    impl Representable for PyUuid {
        fn repr_str(zelf: &Py<Self>, _vm: &VirtualMachine) -> PyResult<String> {
            Ok(format!("UUID('{}')", format_uuid(&zelf.bytes)))
        }
    }

    #[pyclass(with(Constructor, Comparable, Hashable, Representable))]
    impl PyUuid {
        #[pygetset]
        fn hex(zelf: &Py<Self>) -> String {
            super::super::native_hash::hex_encode_bytes(&zelf.bytes)
        }

        #[pygetset]
        fn bytes(zelf: &Py<Self>) -> Vec<u8> {
            zelf.bytes.to_vec()
        }

        #[pygetset(name = "int")]
        fn int_val(zelf: &Py<Self>) -> malachite_bigint::BigInt {
            malachite_bigint::BigInt::from_bytes_be(malachite_bigint::Sign::Plus, &zelf.bytes)
        }

        #[pygetset]
        fn urn(zelf: &Py<Self>) -> String {
            format!("urn:uuid:{}", format_uuid(&zelf.bytes))
        }

        #[pygetset]
        fn version(zelf: &Py<Self>) -> Option<u8> {
            if (zelf.bytes[8] & 0xc0) == 0x80 {
                Some(zelf.bytes[6] >> 4)
            } else {
                None
            }
        }

        #[pymethod(name = "__str__")]
        fn str(zelf: &Py<Self>) -> String {
            format_uuid(&zelf.bytes)
        }
    }

    #[pyfunction]
    fn uuid4() -> PyUuid {
        let mut bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        PyUuid { bytes }
    }

    #[pyfunction]
    fn uuid5(namespace: PyRef<PyUuid>, name: PyStrRef) -> PyUuid {
        let name_str = name.to_string_lossy();
        let mut buf = Vec::with_capacity(16 + name_str.len());
        buf.extend_from_slice(&namespace.bytes);
        buf.extend_from_slice(name_str.as_bytes());
        let digest = sha1_digest(&buf);
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        bytes[6] = (bytes[6] & 0x0f) | 0x50;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        PyUuid { bytes }
    }

    fn const_uuid(bytes: [u8; 16], vm: &VirtualMachine) -> PyObjectRef {
        PyUuid { bytes }.into_pyobject(vm)
    }

    #[pyattr(name = "NAMESPACE_DNS")]
    fn namespace_dns(vm: &VirtualMachine) -> PyObjectRef {
        const_uuid(
            [
                0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4,
                0x30, 0xc8,
            ],
            vm,
        )
    }

    #[pyattr(name = "NAMESPACE_URL")]
    fn namespace_url(vm: &VirtualMachine) -> PyObjectRef {
        const_uuid(
            [
                0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4,
                0x30, 0xc8,
            ],
            vm,
        )
    }

    #[pyattr(name = "NAMESPACE_OID")]
    fn namespace_oid(vm: &VirtualMachine) -> PyObjectRef {
        const_uuid(
            [
                0x6b, 0xa7, 0xb8, 0x12, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4,
                0x30, 0xc8,
            ],
            vm,
        )
    }

    #[pyattr(name = "NAMESPACE_X500")]
    fn namespace_x500(vm: &VirtualMachine) -> PyObjectRef {
        const_uuid(
            [
                0x6b, 0xa7, 0xb8, 0x14, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4,
                0x30, 0xc8,
            ],
            vm,
        )
    }
}
