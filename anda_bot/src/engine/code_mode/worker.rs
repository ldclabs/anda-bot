//! The worker has no engine, identity, filesystem mounts or daemon connection.
//! Its only host capability is the framed stdin/stdout tool protocol.
use super::sandbox;
use anda_core::BoxError;
use base64::{Engine, prelude::BASE64_STANDARD};
use rustpython_vm::{
    AsObject, Interpreter, PyObjectRef, PyResult, VirtualMachine,
    builtins::{PyBaseExceptionRef, PyBytesRef, PyDict, PyList, PyStr, PyStrRef, PyTuple},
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
/// CPU time a script gets. Its process may use a little more to report.
pub(super) const CPU_SECONDS: u64 = 5;
pub(super) const OUTPUT_LIMIT: usize = 32 * 1024;
pub(super) const STDOUT_LIMIT: usize = 4096;
pub(super) const SOURCE_LIMIT: usize = 64 * 1024;
/// How much of an oversized result comes back with the error.
const PREVIEW_LIMIT: usize = 8 * 1024;
/// Error data and declarations.
const DATA_LIMIT: usize = 512 * 1024;
pub(crate) const ARG: &str = "--internal-code-mode-worker";
pub(super) const ALLOCATOR_OPTION: &str = "MIMALLOC_DISALLOW_ARENA_ALLOC";

thread_local! {
    /// What the script and the saved functions it calls printed.
    static STDOUT: RefCell<Printed> = const { RefCell::new(Printed { text: String::new(), truncated: false }) };
}
struct Printed {
    text: String,
    truncated: bool,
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

/// `json.loads` without options, or `None` where Python's own decoder has to
/// decide: invalid JSON, `NaN`, and integers beyond 64 bits.
fn loads(text: PyStrRef, vm: &VirtualMachine) -> Option<PyObjectRef> {
    let text = text.to_str()?;
    (!has_big_integer(text))
        .then(|| parse(text, vm).ok())
        .flatten()
}

fn dumps(value: PyObjectRef, vm: &VirtualMachine) -> PyResult<String> {
    String::from_utf8(encode(vm, &value, FRAME_LIMIT).map_err(|e| py_error(vm, e))?)
        .map_err(|e| py_error(vm, e))
}

fn print(text: PyStrRef) {
    let text = text.to_string_lossy();
    STDOUT.with_borrow_mut(|out| {
        let room = STDOUT_LIMIT - out.text.len();
        out.truncated |= text.len() > room;
        out.text.push_str(&text[..text.floor_char_boundary(room)]);
    });
}

fn b64encode(data: PyBytesRef) -> String {
    BASE64_STANDARD.encode(data.as_bytes())
}

fn sha256(data: PyBytesRef) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn b64decode(text: PyStrRef, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
    BASE64_STANDARD
        .decode(text.as_bytes())
        .map_err(|e| py_error(vm, e))
}

fn exchange_with_code(
    request: PyObjectRef,
    guest_code: &rustpython_vm::PyRef<rustpython_vm::builtins::PyCode>,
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
                let result = evaluate(vm, guest_code, request);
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
fn finished(vm: &VirtualMachine, value: &PyObjectRef) -> Result<Value, BoxError> {
    let mut out = CountedBuffer {
        bytes: Vec::new(),
        limit: OUTPUT_LIMIT,
        total: 0,
    };
    py_serde::serialize(vm, value, &mut serde_json::Serializer::new(&mut out))?;
    if out.total <= OUTPUT_LIMIT {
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
        // The text itself reads better than its JSON escapes.
        preview = v.to_string_lossy().into_owned();
        ("string", None)
    } else {
        ("value", None)
    };
    preview.truncate(preview.floor_char_boundary(PREVIEW_LIMIT));
    Ok(json!({"op":"failed","code":"resource_limit",
        "message":format!("the result is {} bytes of JSON, over the 32 KiB limit; preview holds its beginning. Calls that completed took effect, so do not repeat them", out.total),
        "output_shape":{"type":kind,"items":items,"bytes":out.total},"preview":preview}))
}

/// A VM without RustPython's standard library: its built-in modules, `math`
/// and the pure Python modules frozen from `pylib`. The guest's allowlist
/// decides which of them scripts import.
fn interpreter() -> io::Result<Interpreter> {
    let builder = Interpreter::builder(Default::default());
    #[cfg(unix)]
    let builder = {
        let interrupts = cpu_limit::install()?;
        builder.init_hook(|vm| vm.set_user_signal_channel(interrupts))
    };
    let math = super::math::module_def(&builder.ctx);
    Ok(builder
        .add_native_module(math)
        .add_frozen_modules(rustpython_vm::py_freeze!(dir = "pylib"))
        .build())
}

fn evaluate(
    vm: &VirtualMachine,
    guest_code: &rustpython_vm::PyRef<rustpython_vm::builtins::PyCode>,
    request: Value,
) -> Value {
    let inspecting = request["op"] == "inspect";
    let result: PyResult<PyObjectRef> = (|| {
        let scope = vm.new_scope_with_builtins();
        let nested_code = guest_code.clone();
        let exchange =
            move |req: PyObjectRef, vm: &VirtualMachine| exchange_with_code(req, &nested_code, vm);
        for (name, function) in [
            ("_exchange", vm.new_function("_exchange", exchange)),
            ("_loads", vm.new_function("_loads", loads)),
            ("_dumps", vm.new_function("_dumps", dumps)),
            ("_print", vm.new_function("_print", print)),
            ("_sha256", vm.new_function("_sha256", sha256)),
            ("_b64encode", vm.new_function("_b64encode", b64encode)),
            ("_b64decode", vm.new_function("_b64decode", b64decode)),
        ] {
            scope.globals.set_item(name, function.into(), vm)?;
        }
        vm.run_code_obj(guest_code.clone(), scope.clone())?;
        let f = scope.globals.get_item("evaluate", vm)?;
        f.call((from_json(request, vm)?,), vm)
    })();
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
                // The end names the error, the beginning where it started.
                let end = trace.ceil_char_boundary(trace.len() - 3000);
                let start = trace.floor_char_boundary(1000);
                trace = format!("{}\n...\n{}", &trace[..start], &trace[end..]);
            }
            return if inspecting {
                failed("invalid_source", trace)
            } else if e.fast_isinstance(vm.ctx.exceptions.keyboard_interrupt) {
                failed(
                    "resource_limit",
                    format!("the script used up its {CPU_SECONDS} s of CPU time\n{trace}"),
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
        .and_then(|value| finished(vm, &value))
        .unwrap_or_else(|e| failed("script_error", e.to_string()))
}

/// The script's frame with what it printed. A saved function called by a
/// script prints to the same output, which the script itself reports.
fn with_stdout(mut frame: Value, inspecting: bool) -> Value {
    if !inspecting {
        let printed = STDOUT.with_borrow_mut(
            |out| json!({"stdout":std::mem::take(&mut out.text),"stdout_truncated":out.truncated}),
        );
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

/// The CPU limit's first signal becomes an exception, so the script can still
/// report where it was. The second one kills a script that goes on.
#[cfg(unix)]
mod cpu_limit {
    use rustpython_vm::{VirtualMachine, signal};
    use std::{io, mem::MaybeUninit, sync::OnceLock};

    static INTERRUPT: OnceLock<signal::UserSignalSender> = OnceLock::new();

    extern "C" fn interrupt(_signal: libc::c_int) {
        if let Some(sender) = INTERRUPT.get() {
            // Neither this closure nor a message after the first allocates,
            // which a signal handler must not do.
            let _ = sender.send(Box::new(|vm: &VirtualMachine| {
                Err(vm.new_exception_empty(vm.ctx.exceptions.keyboard_interrupt.to_owned()))
            }));
        }
        // Linux signals again every second. macOS does not even enforce the
        // hard limit, so ask for the second signal there.
        #[cfg(target_os = "macos")]
        let _ = super::sandbox::limit_cpu(super::CPU_SECONDS + 1);
    }

    pub(super) fn install() -> io::Result<signal::UserSignalReceiver> {
        let (sender, receiver) = signal::user_signal_channel();
        let _ = sender.send(Box::new(|_: &VirtualMachine| Ok(())));
        let _ = INTERRUPT.set(sender);
        let mut action = unsafe { MaybeUninit::<libc::sigaction>::zeroed().assume_init() };
        action.sa_sigaction = interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // The next signal finds the default action, which ends the process.
        action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        // The zeroed mask blocks no other signal, and the handler only uses
        // memory that exists by now.
        if unsafe { libc::sigaction(libc::SIGXCPU, &action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(receiver)
    }
}

pub(crate) fn main() -> Result<(), BoxError> {
    #[cfg(unix)]
    if std::env::var_os(ALLOCATOR_OPTION).as_deref() != Some(std::ffi::OsStr::new("1")) {
        return Err("Code Mode worker requires its bounded allocator launch configuration".into());
    }
    let executable = std::env::current_exe()?;
    if let Err(err) = sandbox::enter() {
        let _ = write_frame(
            &json!({"op":"failed","code":"sandbox_unavailable","message":err.to_string()}),
        );
        return Err(err);
    }
    // Pre-initialize the Python VM and compile `guest.py` immediately after
    // entering the OS sandbox (before blocking on `read_frame()`), so a warm
    // standby worker is ready to evaluate user code the instant the first
    // request frame arrives on stdin.
    let execute = move || -> Result<(), BoxError> {
        let vm = interpreter()?;
        let precompiled = vm.enter(|vm| {
            vm.compile(
                include_str!("guest.py"),
                rustpython_vm::compiler::Mode::Exec,
                "<anda>",
            )
            .map_err(|e| e.to_string())
        });
        let request: Value = serde_json::from_slice(&read_frame()?)?;
        if request["op"] == "check_isolation" {
            // The host supplies a readable, empty sentinel outside the worker cwd.
            // Only the result of these checks crosses the boundary.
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
        let result = match precompiled {
            Ok(guest_code) => vm.enter(|vm| {
                let inspecting = request["op"] == "inspect";
                with_stdout(evaluate(vm, &guest_code, request), inspecting)
            }),
            Err(message) => json!({"op":"failed","code":"script_error","message":message}),
        };
        write_frame(&result)
    };
    #[cfg(windows)]
    {
        // RustPython's import initialization needs more than the PE main thread's stack.
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(execute)?
            .join()
            .map_err(|_| "Code Mode interpreter thread panicked")?
    }
    #[cfg(not(windows))]
    execute()
}
