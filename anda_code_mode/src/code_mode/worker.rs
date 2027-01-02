//! The worker has no engine, identity, filesystem mounts or daemon connection.
//! Its only host capability is the framed stdin/stdout tool protocol.
use super::sandbox;
use anda_core::BoxError;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE as BASE64_URL_SAFE},
};
use num_traits::{Signed, ToPrimitive};
use rustpython_vm::{
    AsObject, Interpreter, PyObject, PyObjectRef, PyResult, VirtualMachine,
    builtins::{
        PyBaseExceptionRef, PyBytesRef, PyDict, PyFloat, PyInt, PyList, PyStr, PyStrRef, PyTuple,
    },
    frozen::{FrozenCodeObject, FrozenLib},
    py_serde,
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    cell::RefCell,
    io::{self, Read, Write},
};

pub(super) const FRAME_LIMIT: usize = 8 * 1024 * 1024;
pub(super) const VERSION: u8 = 1;
/// Default CPU time a script gets. Its process may use a little more to report.
pub(super) const CPU_SECONDS: u64 = 5;
pub(super) const OUTPUT_LIMIT: usize = 32 * 1024;
pub(super) const STDOUT_LIMIT: usize = 4096;
pub(super) const SOURCE_LIMIT: usize = 64 * 1024;
/// How much of an oversized result comes back with the error.
const PREVIEW_LIMIT: usize = 8 * 1024;
/// Error data and declarations.
const DATA_LIMIT: usize = 512 * 1024;
pub const ARG: &str = "--internal-code-mode-worker";
pub const ALLOCATOR_OPTION: &str = "MIMALLOC_DISALLOW_ARENA_ALLOC";
pub(super) const CPU_LIMIT_ENV: &str = "ANDA_CODE_MODE_CPU_SECONDS";

const FROZEN_PYLIB: &FrozenLib =
    FrozenLib::from_ref(include_bytes!(concat!(env!("OUT_DIR"), "/pylib.frozen")));
const FROZEN_GUEST: FrozenCodeObject<&'static [u8]> = FrozenCodeObject {
    bytes: include_bytes!(concat!(env!("OUT_DIR"), "/guest.frozen")),
};

thread_local! {
    /// What the script and the saved functions it calls printed.
    static STDOUT: RefCell<Printed> = const {
        RefCell::new(Printed {
            text: String::new(),
            truncated: false,
            limit: STDOUT_LIMIT,
        })
    };
}
struct Printed {
    text: String,
    truncated: bool,
    limit: usize,
}

#[rustpython_vm::pymodule]
mod unicodedata {
    use core::str::FromStr;
    use rustpython_unicode::{
        NormalizeForm, is_normalized as unicode_is_normalized, normalize as unicode_normalize,
    };
    use rustpython_vm::{PyResult, VirtualMachine, builtins::PyStrRef};

    fn parse_form(form: &PyStrRef, vm: &VirtualMachine) -> PyResult<NormalizeForm> {
        form.to_str()
            .and_then(|s| NormalizeForm::from_str(s).ok())
            .ok_or_else(|| vm.new_value_error("invalid normalization form"))
    }

    #[pyfunction]
    fn normalize(form: PyStrRef, unistr: PyStrRef, vm: &VirtualMachine) -> PyResult<PyStrRef> {
        let form = parse_form(&form, vm)?;
        Ok(vm.ctx.new_str(unicode_normalize(form, unistr.as_wtf8())))
    }

    #[pyfunction]
    fn is_normalized(form: PyStrRef, unistr: PyStrRef, vm: &VirtualMachine) -> PyResult<bool> {
        let form = parse_form(&form, vm)?;
        Ok(unicode_is_normalized(form, unistr.as_wtf8()))
    }
}

fn read_frame() -> Result<Vec<u8>, BoxError> {
    let mut input = io::stdin().lock();
    let mut version = [0];
    input.read_exact(&mut version)?;
    if version != [VERSION] {
        return Err("unsupported Code Mode protocol version".into());
    }
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > FRAME_LIMIT {
        return Err("IPC frame exceeds the byte limit".into());
    }
    let mut data = vec![0; size];
    input.read_exact(&mut data)?;
    Ok(data)
}

fn write_raw_frame(bytes: &[u8]) -> Result<(), BoxError> {
    if bytes.len() > FRAME_LIMIT {
        return Err("IPC frame exceeds the byte limit".into());
    }
    let mut out = io::stdout().lock();
    out.write_all(&[VERSION])?;
    out.write_all(&(bytes.len() as u32).to_be_bytes())?;
    out.write_all(bytes)?;
    out.flush()?;
    Ok(())
}

fn write_frame(value: &Value) -> Result<(), BoxError> {
    let bytes = serde_json::to_vec(value)?;
    write_raw_frame(&bytes)
}

struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for LimitedBuffer {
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

fn encode(vm: &VirtualMachine, obj: &PyObjectRef, limit: usize) -> Result<Vec<u8>, BoxError> {
    let mut writer = LimitedBuffer {
        bytes: Vec::new(),
        limit,
    };
    py_serde::serialize(vm, obj, &mut serde_json::Serializer::new(&mut writer))?;
    Ok(writer.bytes)
}

fn py_error(vm: &VirtualMachine, message: impl ToString) -> PyBaseExceptionRef {
    vm.new_value_error(message.to_string())
}

fn from_json(value: Value, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
    py_serde::deserialize(vm, value).map_err(|e| py_error(vm, e))
}

/// Builds the Python objects while parsing, without a JSON tree in between.
fn parse(text: &str, vm: &VirtualMachine) -> serde_json::Result<PyObjectRef> {
    let mut json = serde_json::Deserializer::from_str(text);
    let value = py_serde::deserialize(vm, &mut json)?;
    json.end()?;
    Ok(value)
}

/// Whether the text has an integer that serde_json would turn into a float.
fn has_big_integer(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < bytes.len()
                    && matches!(bytes[i], b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E')
                {
                    i += 1;
                }
                let number = &text[start..i];
                if number == "-0"
                    || (number.len() > 18
                        && !number.contains(['.', 'e', 'E'])
                        && number.parse::<i64>().is_err()
                        && number.parse::<u64>().is_err())
                {
                    return true;
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// `json.loads` without options, returning a 1-tuple `(value,)` on fast-path
/// success (including JSON `null`), or `None` where Python's own decoder must
/// decide: invalid JSON, `NaN`/`Infinity`, and integers beyond 64 bits.
fn loads(text: PyStrRef, vm: &VirtualMachine) -> Option<(PyObjectRef,)> {
    let text = text.to_str()?;
    (!has_big_integer(text))
        .then(|| parse(text, vm).ok().map(|v| (v,)))
        .flatten()
}

/// Checks whether `obj` is purely composed of finite JSON values with `str`
/// dict keys and 64-bit integers so `py_serde` matches Python's `json.dumps`.
fn can_fast_dump(obj: &PyObject, vm: &VirtualMachine, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    if vm.is_none(obj) || obj.fast_isinstance(vm.ctx.types.bool_type) {
        return true;
    }
    if let Some(s) = obj.downcast_ref::<PyStr>() {
        return s.to_str().is_some();
    }
    if let Some(f) = obj.downcast_ref::<PyFloat>() {
        return f.to_f64().is_finite();
    }
    if let Some(i) = obj.downcast_ref::<PyInt>() {
        let v = i.as_bigint();
        return if v.is_positive() {
            v.to_u64().is_some()
        } else {
            v.to_i64().is_some()
        };
    }
    if let Some(list) = obj.downcast_ref::<PyList>() {
        return list
            .borrow_vec()
            .iter()
            .all(|item| can_fast_dump(item, vm, depth + 1));
    }
    if let Some(tuple) = obj.downcast_ref::<PyTuple>() {
        return tuple
            .as_slice()
            .iter()
            .all(|item| can_fast_dump(item, vm, depth + 1));
    }
    if let Some(dict) = obj.downcast_ref::<PyDict>() {
        return dict.into_iter().all(|(k, v)| {
            k.downcast_ref::<PyStr>()
                .is_some_and(|s| s.to_str().is_some())
                && can_fast_dump(&v, vm, depth + 1)
        });
    }
    false
}

fn dumps(value: PyObjectRef, vm: &VirtualMachine) -> Option<String> {
    if !can_fast_dump(&value, vm, 0) {
        return None;
    }
    encode(vm, &value, FRAME_LIMIT)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

fn print(text: PyStrRef) {
    let text = text.to_string_lossy();
    STDOUT.with_borrow_mut(|out| {
        let room = out.limit.saturating_sub(out.text.len());
        out.truncated |= text.len() > room;
        out.text.push_str(&text[..text.floor_char_boundary(room)]);
    });
}

fn b64encode(data: PyBytesRef, urlsafe: bool) -> String {
    if urlsafe {
        BASE64_URL_SAFE.encode(data.as_bytes())
    } else {
        BASE64_STANDARD.encode(data.as_bytes())
    }
}

fn sha256(data: PyBytesRef) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn hash_digest(alg: PyStrRef, data: PyBytesRef, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
    use sha2::Digest;
    let bytes = data.as_bytes();
    match alg.to_str().unwrap_or_default() {
        "sha224" => Ok(sha2::Sha224::digest(bytes).to_vec()),
        "sha256" => Ok(sha2::Sha256::digest(bytes).to_vec()),
        "sha384" => Ok(sha2::Sha384::digest(bytes).to_vec()),
        "sha512" => Ok(sha2::Sha512::digest(bytes).to_vec()),
        "sha3_224" => Ok(sha3::Sha3_224::digest(bytes).to_vec()),
        "sha3_256" => Ok(sha3::Sha3_256::digest(bytes).to_vec()),
        "sha3_384" => Ok(sha3::Sha3_384::digest(bytes).to_vec()),
        "sha3_512" => Ok(sha3::Sha3_512::digest(bytes).to_vec()),
        other => Err(vm.new_value_error(format!("unsupported hash type {other}"))),
    }
}

fn b64decode(text: PyStrRef, urlsafe: bool, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
    let raw = text.as_bytes();
    let decoded = if urlsafe {
        BASE64_URL_SAFE
            .decode(raw)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw))
    } else {
        BASE64_STANDARD.decode(raw)
    };
    decoded.map_err(|e| py_error(vm, e))
}

fn exchange_with_eval(
    request: PyObjectRef,
    evaluate_fn: &PyObjectRef,
    cpu_seconds: u64,
    vm: &VirtualMachine,
) -> PyResult<PyObjectRef> {
    #[derive(Deserialize)]
    struct Reply<'a> {
        op: String,
        #[serde(borrow)]
        items: Option<&'a RawValue>,
    }
    let bytes = encode(vm, &request, FRAME_LIMIT).map_err(|e| py_error(vm, e))?;
    write_raw_frame(&bytes).map_err(|e| py_error(vm, e))?;
    loop {
        let frame = read_frame().map_err(|e| py_error(vm, e))?;
        let reply: Reply = serde_json::from_slice(&frame).map_err(|e| py_error(vm, e))?;
        match (reply.op.as_str(), reply.items) {
            ("results", Some(items)) => {
                return parse(items.get(), vm).map_err(|e| py_error(vm, e));
            }
            ("invoke" | "inspect", _) => {
                let request = serde_json::from_slice(&frame).map_err(|e| py_error(vm, e))?;
                let result = evaluate(vm, evaluate_fn, request, cpu_seconds);
                write_frame(&result).map_err(|e| py_error(vm, e))?;
            }
            _ => return Err(py_error(vm, "unexpected worker response")),
        }
    }
}

/// Keeps the first `limit` bytes and counts the rest.
struct CountedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    total: usize,
}
impl Write for CountedBuffer {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let room = self.limit - self.bytes.len();
        self.bytes.extend_from_slice(&b[..b.len().min(room)]);
        self.total += b.len();
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The frame for a script's value. One over the limit fails with its size,
/// shape and beginning: the script's calls ran, so it should not run again.
fn finished(
    vm: &VirtualMachine,
    value: &PyObjectRef,
    output_limit: usize,
) -> Result<Value, BoxError> {
    let mut out = CountedBuffer {
        bytes: Vec::new(),
        limit: output_limit,
        total: 0,
    };
    py_serde::serialize(vm, value, &mut serde_json::Serializer::new(&mut out))?;
    if out.total <= output_limit {
        let value: Value = serde_json::from_slice(&out.bytes)?;
        return Ok(json!({"op":"done","value":{"value":value}}));
    }
    let mut preview = String::from_utf8_lossy(&out.bytes).into_owned();
    let (kind, items) = if let Some(v) = value.downcast_ref::<PyList>() {
        ("array", Some(v.borrow_vec().len()))
    } else if let Some(v) = value.downcast_ref::<PyTuple>() {
        ("array", Some(v.as_slice().len()))
    } else if let Some(v) = value.downcast_ref::<PyDict>() {
        ("object", Some(v.size().used))
    } else if let Some(v) = value.downcast_ref::<PyStr>() {
        preview = v.to_string_lossy().into_owned();
        ("string", None)
    } else {
        ("value", None)
    };
    preview.truncate(preview.floor_char_boundary(PREVIEW_LIMIT));
    let kib = output_limit / 1024;
    Ok(json!({"op":"failed","code":"resource_limit",
        "message":format!("the result is {} bytes of JSON, over the {kib} KiB limit; preview holds its beginning. Calls that completed took effect, so do not repeat them", out.total),
        "output_shape":{"type":kind,"items":items,"bytes":out.total},"preview":preview}))
}

fn interpreter(cpu_seconds: u64) -> io::Result<Interpreter> {
    #[cfg(not(unix))]
    let _ = cpu_seconds;
    let builder = Interpreter::builder(Default::default());
    #[cfg(unix)]
    let builder = {
        let interrupts = cpu_limit::install(cpu_seconds)?;
        builder.init_hook(|vm| vm.set_user_signal_channel(interrupts))
    };
    let math = super::math::module_def(&builder.ctx);
    let ucd = unicodedata::module_def(&builder.ctx);
    Ok(builder
        .add_native_module(math)
        .add_native_module(ucd)
        .add_frozen_modules(FROZEN_PYLIB)
        .build())
}

fn evaluate(
    vm: &VirtualMachine,
    evaluate_fn: &PyObjectRef,
    request: Value,
    cpu_seconds: u64,
) -> Value {
    let inspecting = request["op"] == "inspect";
    let output_limit = request["limits"]["max_output_bytes"]
        .as_u64()
        .map_or(OUTPUT_LIMIT, |n| n as usize);
    let result = from_json(request, vm).and_then(|req_obj| evaluate_fn.call((req_obj,), vm));
    let failed = |code: &str, message: String| json!({"op":"failed","code":code,"message":message});
    let obj = match result {
        Ok(obj) => obj,
        Err(e) if e.fast_isinstance(vm.ctx.exceptions.memory_error) => {
            return failed("resource_limit", "worker memory budget exceeded".into());
        }
        Err(e) => {
            let mut trace = String::new();
            let _ = vm.write_exception(&mut trace, &e);
            if trace.len() > 4000 {
                let end = trace.ceil_char_boundary(trace.len() - 3000);
                let start = trace.floor_char_boundary(1000);
                trace = format!("{}\n...\n{}", &trace[..start], &trace[end..]);
            }
            return if inspecting {
                failed("invalid_source", trace)
            } else if e.fast_isinstance(vm.ctx.exceptions.keyboard_interrupt) {
                failed(
                    "resource_limit",
                    format!("the script used up its {cpu_seconds} s of CPU time\n{trace}"),
                )
            } else {
                failed("script_error", trace)
            };
        }
    };
    let field = |object: &PyObjectRef, key: &str| {
        object
            .downcast_ref::<PyDict>()
            .and_then(|dict| dict.get_item(key, vm).ok())
    };
    let decoded = |object: &PyObjectRef, limit| {
        encode(vm, object, limit).and_then(|b| Ok(serde_json::from_slice::<Value>(&b)?))
    };
    if inspecting {
        return match decoded(&obj, DATA_LIMIT) {
            Ok(value) => json!({"op":"done","value":value}),
            Err(e) => failed("invalid_source", e.to_string()),
        };
    }
    if let Some(error) = field(&obj, "tool_error") {
        let part = |key, limit| {
            field(&error, key)
                .and_then(|value| decoded(&value, limit).ok())
                .unwrap_or_default()
        };
        let text = |key, fallback: &str| match part(key, 64 * 1024) {
            Value::String(text) => text,
            _ => fallback.to_owned(),
        };
        let mut frame = failed(&text("code", "tool_error"), text("message", "tool failed"));
        frame["data"] = part("data", DATA_LIMIT);
        frame["line"] = part("line", 64);
        return frame;
    }
    field(&obj, "value")
        .ok_or_else(|| "missing script value".into())
        .and_then(|value| finished(vm, &value, output_limit))
        .unwrap_or_else(|e| failed("script_error", e.to_string()))
}

fn with_stdout(mut frame: Value, inspecting: bool) -> Value {
    if !inspecting {
        let printed = STDOUT.with_borrow_mut(|out| {
            let truncated = std::mem::replace(&mut out.truncated, false);
            json!({"stdout": std::mem::take(&mut out.text), "stdout_truncated": truncated})
        });
        let target = if frame["op"] == "done" {
            &mut frame["value"]
        } else {
            &mut frame
        };
        for (key, value) in printed.as_object().into_iter().flatten() {
            target[key] = value.clone();
        }
    }
    frame
}

#[cfg(unix)]
mod cpu_limit {
    use rustpython_vm::{VirtualMachine, signal};
    use std::{
        io,
        mem::MaybeUninit,
        sync::{
            OnceLock,
            atomic::{AtomicU64, Ordering},
        },
    };

    static INTERRUPT: OnceLock<signal::UserSignalSender> = OnceLock::new();
    static CONFIGURED_CPU_SECONDS: AtomicU64 = AtomicU64::new(super::CPU_SECONDS);

    extern "C" fn interrupt(_signal: libc::c_int) {
        if let Some(sender) = INTERRUPT.get() {
            let _ = sender.send(Box::new(|vm: &VirtualMachine| {
                Err(vm.new_exception_empty(vm.ctx.exceptions.keyboard_interrupt.to_owned()))
            }));
        }
        #[cfg(target_os = "macos")]
        {
            let secs = CONFIGURED_CPU_SECONDS.load(Ordering::Relaxed);
            let _ = super::sandbox::limit_cpu(secs + 1, secs + 2);
        }
    }

    pub(super) fn install(cpu_seconds: u64) -> io::Result<signal::UserSignalReceiver> {
        CONFIGURED_CPU_SECONDS.store(cpu_seconds, Ordering::Relaxed);
        let (sender, receiver) = signal::user_signal_channel();
        let _ = sender.send(Box::new(|_: &VirtualMachine| Ok(())));
        let _ = INTERRUPT.set(sender);
        let mut action = unsafe { MaybeUninit::<libc::sigaction>::zeroed().assume_init() };
        action.sa_sigaction = interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        if unsafe { libc::sigaction(libc::SIGXCPU, &action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(receiver)
    }
}

fn configured_cpu_seconds() -> u64 {
    std::env::var(CPU_LIMIT_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(CPU_SECONDS, |secs| secs.clamp(1, 300))
}

pub fn main() -> Result<(), BoxError> {
    #[cfg(unix)]
    if std::env::var_os(ALLOCATOR_OPTION).as_deref() != Some(std::ffi::OsStr::new("1")) {
        return Err("Code Mode worker requires its bounded allocator launch configuration".into());
    }
    let cpu_seconds = configured_cpu_seconds();
    let executable = std::env::current_exe()?;
    if let Err(err) = sandbox::enter(cpu_seconds) {
        let _ = write_frame(
            &json!({"op":"failed","code":"sandbox_unavailable","message":err.to_string()}),
        );
        return Err(err);
    }
    // Pre-initialize the VM, decode pre-compiled `guest.py`, and pre-import
    // core stdlib modules into `sys.modules` right after entering the OS
    // sandbox (before blocking on `read_frame()`), so a warm standby worker
    // runs user scripts with sub-millisecond startup and import overhead.
    let execute = move || -> Result<(), BoxError> {
        let vm = interpreter(cpu_seconds)?;
        let prepared: Result<PyObjectRef, String> = vm.enter(|vm| {
            let result: PyResult<PyObjectRef> = (|| {
                let scope = vm.new_scope_with_builtins();
                let eval_holder: std::rc::Rc<RefCell<Option<PyObjectRef>>> =
                    std::rc::Rc::new(RefCell::new(None));
                let holder_for_exchange = eval_holder.clone();
                let exchange = move |req: PyObjectRef, vm: &VirtualMachine| {
                    let eval_fn = holder_for_exchange
                        .borrow()
                        .clone()
                        .ok_or_else(|| py_error(vm, "guest bootstrap incomplete"))?;
                    exchange_with_eval(req, &eval_fn, cpu_seconds, vm)
                };
                for (name, function) in [
                    ("_exchange", vm.new_function("_exchange", exchange)),
                    ("_loads", vm.new_function("_loads", loads)),
                    ("_dumps", vm.new_function("_dumps", dumps)),
                    ("_print", vm.new_function("_print", print)),
                    ("_sha256", vm.new_function("_sha256", sha256)),
                    ("_hash_digest", vm.new_function("_hash_digest", hash_digest)),
                    ("_b64encode", vm.new_function("_b64encode", b64encode)),
                    ("_b64decode", vm.new_function("_b64decode", b64decode)),
                ] {
                    scope.globals.set_item(name, function.into(), vm)?;
                }
                let guest_code = vm.ctx.new_code(FROZEN_GUEST);
                vm.run_code_obj(guest_code, scope.clone())?;
                let evaluate_fn = scope.globals.get_item("evaluate", vm)?;
                *eval_holder.borrow_mut() = Some(evaluate_fn.clone());
                let warmup_fn = scope.globals.get_item("_warmup", vm)?;
                warmup_fn.call((), vm)?;
                Ok(evaluate_fn)
            })();
            result.map_err(|e| {
                let mut trace = String::new();
                let _ = vm.write_exception(&mut trace, &e);
                trace
            })
        });

        let request: Value = serde_json::from_slice(&read_frame()?)?;
        if request["op"] == "check_isolation" {
            let path = request["file"]
                .as_str()
                .ok_or("missing isolation sentinel")?;
            let file_denied = std::fs::File::open(path).is_err();
            #[cfg(windows)]
            let network_denied = sandbox::network_denied();
            #[cfg(not(windows))]
            let network_denied = std::net::TcpListener::bind(("127.0.0.1", 0)).is_err();
            let process_denied = std::process::Command::new(executable)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_err();
            return write_frame(
                &json!({"op":if file_denied && network_denied && process_denied {"isolated"}else{"isolation_failed"}}),
            );
        }
        if let Some(stdout_limit) = request["limits"]["max_stdout_bytes"].as_u64() {
            STDOUT.with_borrow_mut(|out| out.limit = stdout_limit as usize);
        }
        let result = match prepared {
            Ok(evaluate_fn) => vm.enter(|vm| {
                let inspecting = request["op"] == "inspect";
                with_stdout(evaluate(vm, &evaluate_fn, request, cpu_seconds), inspecting)
            }),
            Err(message) => json!({"op":"failed","code":"script_error","message":message}),
        };
        write_frame(&result)
    };
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(execute)?
            .join()
            .map_err(|_| "Code Mode interpreter thread panicked")?
    }
    #[cfg(not(windows))]
    execute()
}
