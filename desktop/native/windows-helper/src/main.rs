//! Anda Computer Use — Windows Native Executor (`anda-computer-helper.exe`)
//!
//! Security & Lifecycle Contract:
//! - Refuses standalone TTY invocation; expects `--stdio-rpc --parent-pid <pid>` from Anda Desktop.
//! - Runs Per-Monitor DPI Aware v2, checks the foreground process and window,
//!   watches the parent process handle to stop on exit,
//!   and checks `WindowFromPoint` Z-order occlusion right before `SendInput` (`dwExtraInfo = 0x414E4441`).

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const ANDA_EVENT_MAGIC: usize = 0x414E4441;

const FORBIDDEN_EXES: &[&str] = &[
    "anda.exe",
    "anda-computer-helper.exe",
    "consent.exe",
    "winlogon.exe",
    "logonui.exe",
    "credwiz.exe",
    "credentialuibroker.exe",
    "1password.exe",
    "bitwarden.exe",
    "keepassxc.exe",
];

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let stdio_mode = args.iter().any(|a| a == "--stdio-rpc");
    let parent_pid: u32 = args
        .windows(2)
        .find(|w| w[0] == "--parent-pid")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(0);

    if !stdio_mode || parent_pid <= 1 || io::stdin().is_terminal() {
        eprintln!("anda-computer-helper refuses standalone invocation; launch via Anda Desktop.");
        std::process::exit(2);
    }

    let interrupted = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    platform::init_dpi_and_parent_watchdog(parent_pid, interrupted.clone());

    let mut state = HelperState::default();
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = req.get("id").cloned() else {
            continue;
        };
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let reply = match handle_rpc(&mut state, method, &params, &interrupted) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": message } })
            }
        };
        let _ = writeln!(stdout, "{reply}");
        let _ = stdout.flush();
    }
}

#[derive(Default)]
struct HelperState {
    obs_counter: u64,
    observation: Option<Value>,
    layout_epoch: u64,
    last_seq: HashMap<String, u64>,
    receipts: HashMap<String, (String, Value)>,
}

fn handle_rpc(
    state: &mut HelperState,
    method: &str,
    params: &Value,
    interrupted: &AtomicBool,
) -> Result<Value, String> {
    match method {
        "doctor" => Ok(json!({
            "capabilities": {
                "protocolVersion": 1,
                "platform": "windows",
                "arch": std::env::consts::ARCH,
                "helperVersion": "0.17.1",
                "axTree": false,
                "backgroundAxWrite": false,
                "localOcr": false,
                "singleWindowCapture": false,
                "foregroundInput": true,
                "interruptibleInput": false,
                "virtualDisplay": false,
                "sandboxGuest": false
            },
            "accessibilityGranted": false,
            "screenRecordingGranted": false
        })),
        "list_windows" => {
            #[cfg(windows)]
            {
                Ok(Value::Array(platform::list_pickable_windows()))
            }
            #[cfg(not(windows))]
            {
                Ok(Value::Array(Vec::new()))
            }
        }
        "observe" => {
            state.obs_counter += 1;
            if state.layout_epoch == 0 {
                state.layout_epoch = 1;
            }
            #[cfg(windows)]
            {
                platform::observe_window(state, params)
            }
            #[cfg(not(windows))]
            {
                let _ = params;
                Err("Windows helper must run on Windows".into())
            }
        }
        "apply" => {
            let lease_id = params["leaseId"].as_str().ok_or("missing leaseId")?;
            let epoch = params["epoch"].as_u64().ok_or("missing epoch")?;
            let seq = params["seq"].as_u64().ok_or("missing seq")?;
            let args_digest = params["argsDigest"].as_str().ok_or("missing argsDigest")?;
            let key = format!("{lease_id}:{epoch}:{seq}");
            let seq_key = format!("{lease_id}:{epoch}");

            if let Some((saved_digest, receipt)) = state.receipts.get(&key) {
                if saved_digest != args_digest {
                    return Ok(reject(
                        lease_id,
                        epoch,
                        seq,
                        "sequence_mismatch",
                        "args_digest mismatch",
                    ));
                }
                return Ok(receipt.clone());
            }
            let expected = state.last_seq.get(&seq_key).copied().unwrap_or(0) + 1;
            if seq != expected {
                return Ok(reject(
                    lease_id,
                    epoch,
                    seq,
                    "sequence_mismatch",
                    "out-of-order seq",
                ));
            }
            state.last_seq.insert(seq_key, seq);
            interrupted.store(false, Ordering::SeqCst);

            #[cfg(windows)]
            {
                let receipt = platform::apply_steps(state, params, interrupted);
                state
                    .receipts
                    .insert(key, (args_digest.to_string(), receipt.clone()));
                Ok(receipt)
            }
            #[cfg(not(windows))]
            {
                let _ = interrupted;
                Err("Windows helper must run on Windows".into())
            }
        }
        "stop" => {
            interrupted.store(true, Ordering::SeqCst);
            state.last_seq.clear();
            state.receipts.clear();
            state.observation = None;
            Ok(json!({ "stopped": true }))
        }
        other => Err(format!("Unknown Windows helper method: {other}")),
    }
}

fn reject(lease_id: &str, epoch: u64, seq: u64, code: &str, msg: &str) -> Value {
    json!({
        "leaseId": lease_id,
        "epoch": epoch,
        "seq": seq,
        "state": "rejected",
        "executedSteps": 0,
        "abortedAt": 0,
        "rejectCode": code,
        "message": msg,
        "evidence": { "kind": "unverified", "reason": msg }
    })
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEINPUT, SendInput,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GA_ROOT, GetAncestor, GetForegroundWindow, GetSystemMetrics, GetWindowRect,
        GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        WindowFromPoint,
    };
    use windows_sys::core::BOOL;

    pub fn init_dpi_and_parent_watchdog(parent_pid: u32, interrupted: Arc<AtomicBool>) {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        std::thread::spawn(move || unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid);
            if !handle.is_null() {
                WaitForSingleObject(handle, INFINITE);
                CloseHandle(handle);
            }
            interrupted.store(true, Ordering::SeqCst);
            std::process::exit(0);
        });
    }

    // A title can change and is not a process identity. Bind HWND to the executable
    // and process start time at selection, observation and input.
    fn identity(hwnd: HWND) -> Option<(u32, String, u64)> {
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let mut path = vec![0u16; 32768];
            let mut len = path.len() as u32;
            let [mut start, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
            let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) != 0
                && GetProcessTimes(process, &mut start, &mut exit, &mut kernel, &mut user) != 0;
            CloseHandle(process);
            if !ok {
                return None;
            }
            let path = String::from_utf16_lossy(&path[..len as usize]);
            let exe = std::path::Path::new(&path)
                .file_name()?
                .to_str()?
                .to_ascii_lowercase();
            if FORBIDDEN_EXES.contains(&exe.as_str()) {
                return None;
            }
            let ticks = (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime);
            Some((pid, path, (ticks / 10000).checked_sub(11644473600000)?))
        }
    }

    fn matches_selection(hwnd: HWND, params: &Value) -> bool {
        let win = &params["window"];
        identity(hwnd).is_some_and(|(pid, exe, start)| {
            win["pid"] == pid
                && win["appId"] == exe
                && win["processStartMs"] == start
                && win["windowId"] == params["windowId"]
        })
    }

    pub fn list_pickable_windows() -> Vec<Value> {
        unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                if IsWindowVisible(hwnd) == 0 {
                    return 1;
                }
                let len = GetWindowTextLengthW(hwnd);
                if len <= 0 {
                    return 1;
                }
                let mut buf = vec![0u16; (len + 1) as usize];
                let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                let title = OsString::from_wide(&buf[..copied as usize])
                    .to_string_lossy()
                    .into_owned();
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(hwnd, &mut rect) == 0
                    || (rect.right - rect.left) < 80
                    || (rect.bottom - rect.top) < 60
                {
                    return 1;
                }
                let Some((pid, app_id, start)) = identity(hwnd) else {
                    return 1;
                };
                let out = &mut *(lparam as *mut Vec<Value>);
                out.push(json!({
                    "windowId": (hwnd as isize).to_string(),
                    "appId": app_id,
                    "appName": std::path::Path::new(&app_id).file_name().unwrap_or_default().to_string_lossy(),
                    "title": title,
                    "pid": pid,
                    "processStartMs": start,
                }));
                1
            }
        }
        let mut results: Vec<Value> = Vec::new();
        unsafe {
            EnumWindows(Some(callback), (&mut results as *mut Vec<Value>) as LPARAM);
        }
        results
    }

    pub fn observe_window(state: &mut HelperState, params: &Value) -> Result<Value, String> {
        let wid: isize = params["windowId"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or("invalid HWND windowId")?;
        let hwnd = wid as HWND;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return Err("Window no longer exists".into());
        }
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let scale = f64::from(dpi) / 96.0;
        let width = f64::from((rect.right - rect.left).max(1));
        let height = f64::from((rect.bottom - rect.top).max(1));
        if !matches_selection(hwnd, params) {
            return Err("Window identity changed".into());
        }
        let obs_id = format!("obs_{}", state.obs_counter);
        state.observation = Some(json!([
            params["leaseId"],
            params["windowId"],
            obs_id,
            state.layout_epoch,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom
        ]));

        Ok(json!({
            "observationId": format!("obs_{}", state.obs_counter),
            "layoutEpoch": state.layout_epoch,
            "windowSlot": params["windowSlot"].as_u64().unwrap_or(0),
            "capturedAtMs": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),
            "snapshot": {
                "windowId": wid.to_string(),
                "appId": params["window"]["appId"],
                "appName": params["window"]["appName"],
                "title": params["window"]["title"],
                "pid": params["window"]["pid"],
                "modalOpen": false,
                "nodes": []
            },
            "ocrNodes": [],
            "transform": {
                "windowOriginX": f64::from(rect.left),
                "windowOriginY": f64::from(rect.top),
                "windowWidth": width,
                "windowHeight": height,
                "zoomRegion": [0, 0, 1000, 1000],
                "backingScale": scale,
                "imageWidthPx": width as u32,
                "imageHeightPx": height as u32
            },
            "visualDeltaPermille": 0,
            "effectDetected": false
        }))
    }

    pub fn apply_steps(state: &mut HelperState, params: &Value, interrupted: &AtomicBool) -> Value {
        let lease_id = params["leaseId"].as_str().unwrap_or("");
        let epoch = params["epoch"].as_u64().unwrap_or(1);
        let seq = params["seq"].as_u64().unwrap_or(1);
        let wid: isize = params["windowId"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let hwnd = wid as HWND;
        let allow_foreground = params["allowForeground"].as_bool().unwrap_or(false);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return reject(lease_id, epoch, seq, "stale_target", "HWND disappeared");
        }

        let key = json!([
            lease_id,
            params["windowId"],
            params["observationId"],
            params["layoutEpoch"],
            rect.left,
            rect.top,
            rect.right,
            rect.bottom
        ]);
        if state.observation.take().as_ref() != Some(&key) || !matches_selection(hwnd, params) {
            return reject(
                lease_id,
                epoch,
                seq,
                "stale_target",
                "Window or observation changed",
            );
        }
        let steps = params["steps"].as_array().cloned().unwrap_or_default();
        let mut executed = 0usize;
        for step in &steps {
            let failed = |code, msg, uncertain| {
                let mut receipt = reject(lease_id, epoch, seq, code, msg);
                if uncertain || executed > 0 {
                    receipt["state"] = json!("unknown");
                    receipt["executedSteps"] = json!(executed);
                    receipt["abortedAt"] = json!(executed);
                }
                receipt
            };
            if !matches_selection(hwnd, params) {
                return failed("stale_target", "Window or process changed", false);
            }
            if interrupted.load(Ordering::SeqCst) {
                return failed("human_interrupt", "Interrupted", false);
            }
            let op = step["op"].as_str().unwrap_or("");
            match op {
                "click" | "right_click" | "double_click" if allow_foreground => {
                    let nx = step["x"].as_i64().unwrap_or(-1);
                    let ny = step["y"].as_i64().unwrap_or(-1);
                    if !(0..=1000).contains(&nx) || !(0..=1000).contains(&ny) {
                        return failed("stale_frame", "Out-of-bounds point", false);
                    }
                    let px = rect.left + (((rect.right - rect.left) as i64 * nx) / 1000) as i32;
                    let py = rect.top + (((rect.bottom - rect.top) as i64 * ny) / 1000) as i32;
                    let count = if op == "double_click" { 2 } else { 1 };
                    for i in 0..count {
                        let hit = unsafe { WindowFromPoint(POINT { x: px, y: py }) };
                        if hit != hwnd && unsafe { GetAncestor(hit, GA_ROOT) } != hwnd {
                            return failed("occluded_by_window", "Target is occluded", i > 0);
                        }
                        if !send_mouse_click(px, py, op == "right_click") {
                            return failed("privilege_boundary", "Mouse input incomplete", true);
                        }
                    }
                    executed += 1;
                }
                "type_ref" if allow_foreground => {
                    let Some(text) = step["value"].as_str() else {
                        return failed("policy_denied", "Missing input text", false);
                    };
                    for (i, unit) in text.encode_utf16().enumerate() {
                        if unsafe { GetForegroundWindow() } != hwnd
                            || interrupted.load(Ordering::SeqCst)
                        {
                            return failed("focus_lost", "Keyboard focus changed", i > 0);
                        }
                        if !send_unicode_unit(unit) {
                            return failed("privilege_boundary", "Keyboard input incomplete", true);
                        }
                    }
                    executed += 1;
                }
                _ => return failed("policy_denied", "Unsupported or unauthorized op", false),
            }
        }
        state.layout_epoch += 1;
        json!({
            "leaseId": lease_id,
            "epoch": epoch,
            "seq": seq,
            "state": "dispatched",
            "executedSteps": executed,
            "message": "Input dispatched without UI readback",
            "evidence": { "kind": "unverified", "reason": "No UI readback" }
        })
    }

    fn send_mouse_click(px: i32, py: i32, right: bool) -> bool {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let ax = ((px - vx) * 65535) / vw;
            let ay = ((py - vy) * 65535) / vh;
            let (down, up) = if right {
                (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
            } else {
                (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
            };
            let inputs = [
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: ax,
                            dy: ay,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            time: 0,
                            dwExtraInfo: ANDA_EVENT_MAGIC,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: ax,
                            dy: ay,
                            mouseData: 0,
                            dwFlags: down | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                            time: 0,
                            dwExtraInfo: ANDA_EVENT_MAGIC,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: ax,
                            dy: ay,
                            mouseData: 0,
                            dwFlags: up | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                            time: 0,
                            dwExtraInfo: ANDA_EVENT_MAGIC,
                        },
                    },
                },
            ];
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            ) == inputs.len() as u32
        }
    }

    fn send_unicode_unit(unit: u16) -> bool {
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: ANDA_EVENT_MAGIC,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: ANDA_EVENT_MAGIC,
                    },
                },
            },
        ];
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            ) == inputs.len() as u32
        }
    }
}
