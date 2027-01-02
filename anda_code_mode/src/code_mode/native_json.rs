//! Single-pass native Python -> JSON encoder replacing pure-Python `plain()`
//! and the two-pass `can_fast_dump()` + `py_serde::serialize()` path.

use num_traits::{Signed, ToPrimitive, Zero};
use rustpython_vm::{
    AsObject, PyObject, PyObjectRef, PyResult, VirtualMachine,
    builtins::{PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyStr, PyTuple},
    protocol::{PyIter, PyIterReturn},
};
use serde::Serialize;
use serde_json::{Serializer, value::RawValue};
use std::io::{self, Write};

const MAX_FAST_DEPTH: usize = 64;
const MAX_IPC_DEPTH: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// Strict fast path for `json.dumps(obj)` with default options.
    /// Any unsupported type, non-finite float, bigint, non-str key, or cycle
    /// signals `Fallback` so Python's own `json.dumps` handles it.
    StrictFastDumps,
    /// Host IPC encoding: handles `ToolError`, `datetime.isoformat()`,
    /// iterables/generators, non-string dict keys, and cycle detection in one
    /// native Rust pass without creating intermediate Python dicts/lists.
    Ipc { lenient: bool },
}

pub(super) enum EncodeError {
    /// Only produced in `Mode::StrictFastDumps`.
    Fallback,
    /// Output writer rejected the write (e.g., byte limit exceeded).
    Io(io::Error),
    /// A live Python exception raised while inspecting/iterating an object
    /// (for example `ToolError` raised inside a returned generator).
    PyErr(rustpython_vm::builtins::PyBaseExceptionRef),
    /// Unsupported type or cycle in non-lenient IPC mode.
    Message(String),
}

impl From<io::Error> for EncodeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for EncodeError {
    fn from(err: serde_json::Error) -> Self {
        if err.is_io() {
            Self::Io(io::Error::other(err.to_string()))
        } else {
            Self::Message(err.to_string())
        }
    }
}

/// Fast single-pass `json.dumps(obj)` without options.
pub(super) fn fast_dumps(vm: &VirtualMachine, obj: &PyObjectRef, limit: usize) -> Option<String> {
    let mut out = LimitedVec {
        bytes: Vec::with_capacity(256),
        limit,
    };
    let mut seen = Vec::new();
    match write_value(vm, obj, Mode::StrictFastDumps, 0, &mut seen, &mut out) {
        Ok(()) => {
            // Every byte written by `write_value` is valid UTF-8.
            // SAFETY: all JSON tokens and `write_json_str` emit strictly valid UTF-8.
            Some(unsafe { String::from_utf8_unchecked(out.bytes) })
        }
        Err(_) => None,
    }
}

/// Encode a Python object directly to JSON bytes for IPC (`calls`, `inspect`, `tool_error`).
pub(super) fn encode_ipc(
    vm: &VirtualMachine,
    obj: &PyObjectRef,
    lenient: bool,
    limit: usize,
) -> Result<Vec<u8>, EncodeError> {
    let mut out = LimitedVec {
        bytes: Vec::with_capacity(256),
        limit,
    };
    let mut seen = Vec::new();
    write_value(vm, obj, Mode::Ipc { lenient }, 0, &mut seen, &mut out)?;
    Ok(out.bytes)
}

/// Encode a Python object into an arbitrary `Write` sink (such as `CountedBuffer`)
/// in lenient IPC mode.
pub(super) fn encode_ipc_into<W: Write>(
    vm: &VirtualMachine,
    obj: &PyObjectRef,
    lenient: bool,
    out: &mut W,
) -> Result<(), EncodeError> {
    let mut seen = Vec::new();
    write_value(vm, obj, Mode::Ipc { lenient }, 0, &mut seen, out)
}

impl EncodeError {
    pub(super) fn into_py_err(
        self,
        vm: &VirtualMachine,
    ) -> rustpython_vm::builtins::PyBaseExceptionRef {
        match self {
            Self::PyErr(err) => err,
            Self::Io(err) => vm.new_value_error(err.to_string()),
            Self::Message(msg) => vm.new_value_error(msg),
            Self::Fallback => vm.new_value_error("unsupported value for JSON encoding"),
        }
    }
}

/// Build the `{"op":"done","value":{"value":<raw>[, "stdout":..., "stdout_truncated":...]}}`
/// frame without parsing `<raw>` back into `serde_json::Value`.
pub(super) fn build_done_frame_bytes(
    raw_value_json: &[u8],
    stdout: Option<(&str, bool)>,
) -> Result<Vec<u8>, serde_json::Error> {
    // SAFETY: `raw_value_json` was produced directly by `encode_ipc_into` as valid UTF-8 JSON.
    let raw_str = unsafe { std::str::from_utf8_unchecked(raw_value_json) };
    let raw = RawValue::from_string(raw_str.to_owned())?;
    match stdout {
        Some((stdout, stdout_truncated)) => {
            #[derive(Serialize)]
            struct DonePayload<'a> {
                value: &'a RawValue,
                stdout: &'a str,
                stdout_truncated: bool,
            }
            #[derive(Serialize)]
            struct DoneFrame<'a> {
                op: &'static str,
                value: DonePayload<'a>,
            }
            serde_json::to_vec(&DoneFrame {
                op: "done",
                value: DonePayload {
                    value: &raw,
                    stdout,
                    stdout_truncated,
                },
            })
        }
        None => {
            #[derive(Serialize)]
            struct DonePayload<'a> {
                value: &'a RawValue,
            }
            #[derive(Serialize)]
            struct DoneFrame<'a> {
                op: &'static str,
                value: DonePayload<'a>,
            }
            serde_json::to_vec(&DoneFrame {
                op: "done",
                value: DonePayload { value: &raw },
            })
        }
    }
}

/// Build `{"op":"done","value":<raw>}` for `inspect` without DOM parsing.
pub(super) fn build_inspect_done_frame_bytes(
    raw_value_json: &[u8],
) -> Result<Vec<u8>, serde_json::Error> {
    let raw_str = unsafe { std::str::from_utf8_unchecked(raw_value_json) };
    let raw = RawValue::from_string(raw_str.to_owned())?;
    #[derive(Serialize)]
    struct DoneFrame<'a> {
        op: &'static str,
        value: &'a RawValue,
    }
    serde_json::to_vec(&DoneFrame {
        op: "done",
        value: &raw,
    })
}

struct LimitedVec {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for LimitedVec {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("JSON exceeds the byte limit"));
        }
        self.bytes.extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_json_str<W: Write>(out: &mut W, s: &str) -> Result<(), EncodeError> {
    s.serialize(&mut Serializer::new(out))?;
    Ok(())
}

fn write_f64<W: Write>(out: &mut W, v: f64) -> Result<(), EncodeError> {
    v.serialize(&mut Serializer::new(out))?;
    Ok(())
}

fn write_i64<W: Write>(out: &mut W, v: i64) -> Result<(), EncodeError> {
    v.serialize(&mut Serializer::new(out))?;
    Ok(())
}

fn write_u64<W: Write>(out: &mut W, v: u64) -> Result<(), EncodeError> {
    v.serialize(&mut Serializer::new(out))?;
    Ok(())
}

fn bytes_backslashreplace(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    out.push_str(unsafe { std::str::from_utf8_unchecked(&rest[..valid_len]) });
                }
                let bad_len = err.error_len().unwrap_or(rest.len() - valid_len);
                for &b in &rest[valid_len..valid_len + bad_len] {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\x{b:02x}");
                }
                rest = &rest[valid_len + bad_len..];
            }
        }
    }
    out
}

fn is_tool_error(obj: &PyObject) -> bool {
    let cls = obj.class();
    &*cls.name() == "ToolError"
}

fn is_datetime_like(obj: &PyObject, vm: &VirtualMachine) -> bool {
    let cls = obj.class();
    let module = cls
        .get_attr(vm.ctx.intern_str("__module__"))
        .and_then(|m| m.downcast::<PyStr>().ok());
    let Some(module) = module else {
        return false;
    };
    matches!(module.to_str(), Some("datetime" | "_pydatetime"))
        && cls.has_attr(vm.ctx.intern_str("isoformat"))
}

fn write_value<W: Write>(
    vm: &VirtualMachine,
    obj: &PyObjectRef,
    mode: Mode,
    depth: usize,
    seen: &mut Vec<usize>,
    out: &mut W,
) -> Result<(), EncodeError> {
    let max_depth = match mode {
        Mode::StrictFastDumps => MAX_FAST_DEPTH,
        Mode::Ipc { .. } => MAX_IPC_DEPTH,
    };
    if depth > max_depth {
        return match mode {
            Mode::StrictFastDumps => Err(EncodeError::Fallback),
            Mode::Ipc { lenient: true } => write_json_str(out, "..."),
            Mode::Ipc { lenient: false } => Err(EncodeError::Message(
                "maximum JSON nesting depth exceeded".into(),
            )),
        };
    }

    if vm.is_none(obj) {
        out.write_all(b"null")?;
        return Ok(());
    }
    if obj.fast_isinstance(vm.ctx.types.bool_type) {
        let truthy = obj
            .downcast_ref::<PyInt>()
            .is_some_and(|i| !i.as_bigint().is_zero());
        out.write_all(if truthy { b"true" } else { b"false" })?;
        return Ok(());
    }
    if let Some(s) = obj.downcast_ref::<PyStr>() {
        return match s.to_str() {
            Some(valid) => write_json_str(out, valid),
            None => match mode {
                Mode::StrictFastDumps => Err(EncodeError::Fallback),
                Mode::Ipc { .. } => write_json_str(out, &s.to_string_lossy()),
            },
        };
    }
    if let Some(f) = obj.downcast_ref::<PyFloat>() {
        let val = f.to_f64();
        if !val.is_finite() {
            return match mode {
                Mode::StrictFastDumps => Err(EncodeError::Fallback),
                Mode::Ipc { .. } => {
                    out.write_all(b"null")?;
                    Ok(())
                }
            };
        }
        return write_f64(out, val);
    }
    if let Some(i) = obj.downcast_ref::<PyInt>() {
        let v = i.as_bigint();
        if v.is_positive() {
            if let Some(u) = v.to_u64() {
                return write_u64(out, u);
            }
        } else if let Some(s) = v.to_i64() {
            return write_i64(out, s);
        }
        return match mode {
            Mode::StrictFastDumps => Err(EncodeError::Fallback),
            Mode::Ipc { lenient: true } => write_json_str(out, &v.to_string()),
            Mode::Ipc { lenient: false } => Err(EncodeError::Message(
                "integer exceeds 64-bit JSON range".into(),
            )),
        };
    }

    let lenient = match mode {
        Mode::StrictFastDumps => false,
        Mode::Ipc { lenient } => lenient,
    };

    if let Some(list) = obj.downcast_ref::<PyList>() {
        let ptr = obj.get_id();
        if seen.contains(&ptr) {
            return match mode {
                Mode::StrictFastDumps => Err(EncodeError::Fallback),
                Mode::Ipc { lenient: true } => write_json_str(out, "[...]"),
                Mode::Ipc { lenient: false } => {
                    Err(EncodeError::Message("circular reference detected".into()))
                }
            };
        }
        seen.push(ptr);
        // Clone refs out before dropping the read guard so recursive calls
        // invoking Python (e.g. `isoformat` / `repr` / generators) cannot deadlock.
        let items: Vec<PyObjectRef> = list.borrow_vec().to_vec();
        out.write_all(b"[")?;
        let res = (|| {
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.write_all(b",")?;
                }
                write_value(vm, item, mode, depth + 1, seen, out)?;
            }
            out.write_all(b"]")?;
            Ok(())
        })();
        seen.pop();
        return res;
    }

    if let Some(tuple) = obj.downcast_ref::<PyTuple>() {
        let ptr = obj.get_id();
        if seen.contains(&ptr) {
            return match mode {
                Mode::StrictFastDumps => Err(EncodeError::Fallback),
                Mode::Ipc { lenient: true } => write_json_str(out, "[...]"),
                Mode::Ipc { lenient: false } => {
                    Err(EncodeError::Message("circular reference detected".into()))
                }
            };
        }
        seen.push(ptr);
        out.write_all(b"[")?;
        let res = (|| {
            for (idx, item) in tuple.as_slice().iter().enumerate() {
                if idx > 0 {
                    out.write_all(b",")?;
                }
                write_value(vm, item, mode, depth + 1, seen, out)?;
            }
            out.write_all(b"]")?;
            Ok(())
        })();
        seen.pop();
        return res;
    }

    if let Some(dict) = obj.downcast_ref::<PyDict>() {
        let ptr = obj.get_id();
        if seen.contains(&ptr) {
            return match mode {
                Mode::StrictFastDumps => Err(EncodeError::Fallback),
                Mode::Ipc { lenient: true } => write_json_str(out, "{...}"),
                Mode::Ipc { lenient: false } => {
                    Err(EncodeError::Message("circular reference detected".into()))
                }
            };
        }
        seen.push(ptr);
        let pairs: Vec<(PyObjectRef, PyObjectRef)> = dict.into_iter().collect();
        out.write_all(b"{")?;
        let res = (|| {
            for (idx, (k, v)) in pairs.iter().enumerate() {
                if idx > 0 {
                    out.write_all(b",")?;
                }
                if let Some(ks) = k.downcast_ref::<PyStr>() {
                    match ks.to_str() {
                        Some(valid) => write_json_str(out, valid)?,
                        None => match mode {
                            Mode::StrictFastDumps => return Err(EncodeError::Fallback),
                            Mode::Ipc { .. } => write_json_str(out, &ks.to_string_lossy())?,
                        },
                    }
                } else {
                    match mode {
                        Mode::StrictFastDumps => return Err(EncodeError::Fallback),
                        Mode::Ipc { .. } => {
                            let s = k.str(vm).map_err(EncodeError::PyErr)?;
                            write_json_str(out, &s.to_string_lossy())?;
                        }
                    }
                }
                out.write_all(b":")?;
                write_value(vm, v, mode, depth + 1, seen, out)?;
            }
            out.write_all(b"}")?;
            Ok(())
        })();
        seen.pop();
        return res;
    }

    // Strict fast-dumps stops at pure JSON primitives/containers.
    if mode == Mode::StrictFastDumps {
        return Err(EncodeError::Fallback);
    }

    // IPC-only rich conversions matching Python `plain()`.
    if is_tool_error(obj) {
        let code = obj.get_attr("code", vm).map_err(EncodeError::PyErr)?;
        let message = obj.get_attr("message", vm).map_err(EncodeError::PyErr)?;
        let data = obj.get_attr("data", vm).unwrap_or_else(|_| vm.ctx.none());
        out.write_all(br#"{"error":{"code":"#)?;
        write_value(vm, &code, mode, depth + 1, seen, out)?;
        out.write_all(br#","message":"#)?;
        write_value(vm, &message, mode, depth + 1, seen, out)?;
        out.write_all(br#","data":"#)?;
        write_value(vm, &data, mode, depth + 1, seen, out)?;
        out.write_all(b"}}")?;
        return Ok(());
    }

    if is_datetime_like(obj, vm) {
        let iso = vm
            .call_method(obj, "isoformat", ())
            .map_err(EncodeError::PyErr)?;
        return write_value(vm, &iso, mode, depth + 1, seen, out);
    }

    if let Some(b) = obj.downcast_ref::<PyBytes>() {
        return if lenient {
            write_json_str(out, &bytes_backslashreplace(b.as_bytes()))
        } else {
            Err(EncodeError::Message(
                "bytes objects are not JSON serializable".into(),
            ))
        };
    }

    if let Some(ba) = obj.downcast_ref::<PyByteArray>() {
        return if lenient {
            let text = bytes_backslashreplace(&ba.borrow_buf());
            write_json_str(out, &text)
        } else {
            Err(EncodeError::Message(
                "bytearray objects are not JSON serializable".into(),
            ))
        };
    }

    // Any other iterable (sets, generators, dict views, filter/map, etc.).
    if obj.class().has_attr(vm.ctx.intern_str("__iter__")) {
        let ptr = obj.get_id();
        if seen.contains(&ptr) {
            return if lenient {
                write_json_str(out, "[...]")
            } else {
                Err(EncodeError::Message("circular reference detected".into()))
            };
        }
        seen.push(ptr);
        let iter_res: PyResult<PyIter> = obj.clone().get_iter(vm);
        let res = match iter_res {
            Ok(iter) => (|| {
                out.write_all(b"[")?;
                let mut first = true;
                loop {
                    match iter.next(vm) {
                        Ok(PyIterReturn::Return(item)) => {
                            if !first {
                                out.write_all(b",")?;
                            }
                            first = false;
                            write_value(vm, &item, mode, depth + 1, seen, out)?;
                        }
                        Ok(PyIterReturn::StopIteration(_)) => break,
                        Err(e) => return Err(EncodeError::PyErr(e)),
                    }
                }
                out.write_all(b"]")?;
                Ok(())
            })(),
            Err(e) => Err(EncodeError::PyErr(e)),
        };
        seen.pop();
        return res;
    }

    if lenient {
        let repr = obj.repr(vm).map_err(EncodeError::PyErr)?;
        write_json_str(out, &repr.to_string_lossy())
    } else {
        Err(EncodeError::Message(format!(
            "object of type {} is not JSON serializable",
            obj.class().name()
        )))
    }
}
