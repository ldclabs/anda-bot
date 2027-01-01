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

#[cfg(windows)]
const MAX_WAIT_MS: u64 = 10_000;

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
    observations: HashMap<u64, Value>,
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
                "helperVersion": "0.18.2",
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
                match params["mode"].as_str().unwrap_or("ax") {
                    // This helper reads no controls, so it can only give the UI time to settle.
                    "wait_change" => {
                        let ms = params["waitMs"].as_u64().unwrap_or(0).min(MAX_WAIT_MS);
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                    }
                    "ax" => {}
                    mode => {
                        return Err(format!(
                            "mode={mode} is not available on Windows: this helper has no screenshots or OCR"
                        ));
                    }
                }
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
            state.observations.clear();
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
        "writesVerified": false,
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
        AttachThreadInput, GetCurrentThreadId, GetProcessTimes, INFINITE, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
        WaitForSingleObject,
    };
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_ESCAPE,
        VK_LEFT, VK_LWIN, VK_MENU, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, ES_PASSWORD, EnumWindows, GA_ROOT, GUITHREADINFO, GWL_STYLE, GetAncestor,
        GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics, GetWindowLongW,
        GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SW_RESTORE, SendMessageTimeoutW, SetForegroundWindow,
        ShowWindowAsync, WM_GETTEXT, WM_GETTEXTLENGTH, WindowFromPoint,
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
        let slot = params["windowSlot"].as_u64().ok_or("missing windowSlot")?;
        state.observations.insert(
            slot,
            json!([
                params["leaseId"],
                params["windowId"],
                obs_id,
                state.layout_epoch,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom
            ]),
        );

        Ok(json!({
            "observationId": format!("obs_{}", state.obs_counter),
            "layoutEpoch": state.layout_epoch,
            "windowSlot": slot,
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
        // Observing B must not evict A. Input consumes the whole layout generation.
        let observations = std::mem::take(&mut state.observations);
        let observed = params["windowSlot"]
            .as_u64()
            .and_then(|slot| observations.get(&slot));
        if observed != Some(&key) || !matches_selection(hwnd, params) {
            return reject(
                lease_id,
                epoch,
                seq,
                "stale_target",
                "Window or observation changed",
            );
        }
        let steps = params["steps"].as_array().cloned().unwrap_or_default();

        // The lease and confirmation dialogs leave Anda in front of the leased window.
        if allow_foreground && !bring_to_front(hwnd) {
            return reject(
                lease_id,
                epoch,
                seq,
                "focus_lost",
                "Could not bring the leased window to the front",
            );
        }

        // Pre-validate foreground focus and password controls before step 0 so
        // mixed batches fail cleanly with `executedSteps == 0` instead of `unknown`.
        let mut click_preceded = false;
        for step in &steps {
            let op = step["op"].as_str().unwrap_or("");
            if matches!(op, "click" | "double_click") {
                click_preceded = true;
            } else if matches!(op, "type_ref" | "press_key" | "hotkey") && !click_preceded {
                if let Err(code) = inspect_focused_win32_edit(hwnd) {
                    return reject(
                        lease_id,
                        epoch,
                        seq,
                        code,
                        "Keyboard focus invalid or secure field",
                    );
                }
            }
        }

        let mut executed = 0usize;
        let mut saw_write = false;
        let mut all_writes_verified = true;
        let mut saw_non_write = false;
        let mut write_evidence: Option<Value> = None;

        for (idx, step) in steps.iter().enumerate() {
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
                    saw_non_write = true;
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
                    if matches!(op, "click" | "double_click") && idx + 1 < steps.len() {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    executed += 1;
                }
                "type_ref" if allow_foreground => {
                    saw_write = true;
                    let Some(text) = step["value"].as_str() else {
                        return failed("policy_denied", "Missing input text", false);
                    };
                    let is_secret = step["valueIsSecret"].as_bool().unwrap_or(false);
                    let edit_hwnd = match inspect_focused_win32_edit(hwnd) {
                        Ok(edit) => edit,
                        Err(code) => {
                            return failed(code, "Keyboard focus lost or password control", false);
                        }
                    };
                    // Edit controls store a line break as CRLF whatever was typed.
                    let text = text.replace("\r\n", "\n");
                    let read_text =
                        |edit| read_win32_edit_text(edit).map(|t| t.replace("\r\n", "\n"));
                    let pre_text = edit_hwnd.and_then(read_text);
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
                    if !is_secret && let Some(edit) = edit_hwnd {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        if let Some(post_text) = read_text(edit) {
                            let matched = match pre_text.as_deref() {
                                None | Some("") => post_text == text,
                                Some(pre) => {
                                    post_text == text || post_text == format!("{pre}{text}")
                                }
                            };
                            if matched {
                                let len = post_text.chars().count();
                                write_evidence = Some(json!({
                                    "kind": "value_readback",
                                    "matched": true,
                                    "actual_len": len,
                                    "expected_len": len
                                }));
                            } else {
                                all_writes_verified = false;
                            }
                        } else {
                            all_writes_verified = false;
                        }
                    } else {
                        all_writes_verified = false;
                    }
                    executed += 1;
                }
                "press_key" | "hotkey" if allow_foreground => {
                    saw_non_write = true;
                    let Some(chord) = step["keyOrChord"].as_str() else {
                        return failed("policy_denied", "Missing keyOrChord", false);
                    };
                    if let Err(code) = inspect_focused_win32_edit(hwnd) {
                        return failed(code, "Keyboard focus changed or password control", false);
                    }
                    match send_key_chord(chord) {
                        Ok(true) => {}
                        Ok(false) => {
                            return failed(
                                "privilege_boundary",
                                "Key chord injection incomplete",
                                true,
                            );
                        }
                        Err(msg) => return failed("policy_denied", msg, false),
                    }
                    executed += 1;
                }
                _ => return failed("policy_denied", "Unsupported or unauthorized op", false),
            }
        }
        state.layout_epoch += 1;
        let writes_verified = saw_write && all_writes_verified;
        let verified = writes_verified && !saw_non_write;
        let evidence = if writes_verified && let Some(ev) = write_evidence {
            ev
        } else {
            json!({ "kind": "unverified", "reason": "No UI readback" })
        };
        json!({
            "leaseId": lease_id,
            "epoch": epoch,
            "seq": seq,
            "state": if verified { "verified" } else { "dispatched" },
            "executedSteps": executed,
            "writesVerified": writes_verified,
            "message": if verified {
                "Value readback matched"
            } else if writes_verified {
                "Write verified; trailing input dispatched"
            } else {
                "Input dispatched without UI readback"
            },
            "evidence": evidence
        })
    }

    /// Restores and activates the leased window across the Win32 Foreground Lock
    /// (needed after Anda Desktop's Electron main process took focus for a lease/confirm dialog).
    /// Never taps `VK_MENU` (`Alt`) so classic Win32 menu bars are never accidentally activated.
    fn bring_to_front(hwnd: HWND) -> bool {
        unsafe {
            if IsIconic(hwnd) != 0 {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            if GetForegroundWindow() == hwnd {
                return true;
            }
            let _ = SetForegroundWindow(hwnd);
            if GetForegroundWindow() == hwnd {
                return true;
            }

            // Share foreground input state briefly with the current foreground thread (typically
            // Anda Desktop right after `dialog.showMessageBox`), activate `hwnd`, and detach immediately.
            let fg = GetForegroundWindow();
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, std::ptr::null_mut())
            } else {
                0
            };
            let attached =
                fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(cur_tid, fg_tid, 0);
            }
            if GetForegroundWindow() == hwnd {
                return true;
            }

            // Zero-delta mouse move fallback (0 px displacement, 0 keystrokes, tagged with magic)
            // satisfies the active-input stream check when `fg` was null or shell-owned.
            let noop_move = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: ANDA_EVENT_MAGIC,
                    },
                },
            };
            let _ = SendInput(1, &noop_move, std::mem::size_of::<INPUT>() as i32);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);

            for _ in 0..25 {
                if GetForegroundWindow() == hwnd {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            GetForegroundWindow() == hwnd
        }
    }

    /// Checks that `root_hwnd` owns foreground focus, blocks Win32 `ES_PASSWORD` controls,
    /// and returns `Some(edit_hwnd)` only when focus is on a genuine Win32 Edit/RichEdit child
    /// control (never top-level windows whose `WM_GETTEXT` returns the window caption).
    fn inspect_focused_win32_edit(root_hwnd: HWND) -> Result<Option<HWND>, &'static str> {
        unsafe {
            if GetForegroundWindow() != root_hwnd {
                return Err("focus_lost");
            }
            let mut pid = 0u32;
            let tid = GetWindowThreadProcessId(root_hwnd, &mut pid);
            if tid == 0 {
                return Ok(None);
            }
            let mut gti = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(tid, &mut gti) == 0 || gti.hwndFocus.is_null() {
                return Ok(None);
            }
            let focus = gti.hwndFocus;
            if focus != root_hwnd && GetAncestor(focus, GA_ROOT) != root_hwnd {
                return Err("focus_lost");
            }
            if focus == root_hwnd {
                return Ok(None);
            }
            let mut class_buf = [0u16; 128];
            let class_len = GetClassNameW(focus, class_buf.as_mut_ptr(), class_buf.len() as i32);
            if class_len <= 0 {
                return Ok(None);
            }
            let class_name =
                String::from_utf16_lossy(&class_buf[..class_len as usize]).to_ascii_lowercase();
            if class_name == "edit" || class_name.contains("richedit") {
                let style = GetWindowLongW(focus, GWL_STYLE);
                if (style & ES_PASSWORD) != 0 {
                    return Err("forbidden_target");
                }
                return Ok(Some(focus));
            }
            Ok(None)
        }
    }

    fn read_win32_edit_text(edit_hwnd: HWND) -> Option<String> {
        unsafe {
            let mut char_len: usize = 0;
            if SendMessageTimeoutW(
                edit_hwnd,
                WM_GETTEXTLENGTH,
                0,
                0,
                SMTO_ABORTIFHUNG,
                150,
                &mut char_len,
            ) == 0
                || char_len > 1_048_576
            {
                return None;
            }
            let mut buf = vec![0u16; char_len + 1];
            let mut copied: usize = 0;
            if SendMessageTimeoutW(
                edit_hwnd,
                WM_GETTEXT,
                buf.len(),
                buf.as_mut_ptr() as LPARAM,
                SMTO_ABORTIFHUNG,
                250,
                &mut copied,
            ) == 0
            {
                return None;
            }
            Some(String::from_utf16_lossy(&buf[..copied.min(char_len)]))
        }
    }

    fn send_key_chord(chord: &str) -> Result<bool, &'static str> {
        let mut mods: Vec<VIRTUAL_KEY> = Vec::new();
        let mut main_vk: Option<VIRTUAL_KEY> = None;
        for raw_part in chord.split('+') {
            let part = raw_part.trim().to_ascii_lowercase();
            match part.as_str() {
                "ctrl" | "control" | "cmd" | "command" | "commandorcontrol" => {
                    if !mods.contains(&VK_CONTROL) {
                        mods.push(VK_CONTROL);
                    }
                }
                "alt" | "option" => {
                    if !mods.contains(&VK_MENU) {
                        mods.push(VK_MENU);
                    }
                }
                "shift" => {
                    if !mods.contains(&VK_SHIFT) {
                        mods.push(VK_SHIFT);
                    }
                }
                "meta" | "super" | "win" => {
                    if !mods.contains(&VK_LWIN) {
                        mods.push(VK_LWIN);
                    }
                }
                other => {
                    if main_vk.is_some() {
                        return Err("Multiple non-modifier keys in chord");
                    }
                    let vk: VIRTUAL_KEY = match other {
                        "tab" => VK_TAB,
                        "return" | "enter" => VK_RETURN,
                        "escape" | "esc" => VK_ESCAPE,
                        "backspace" => VK_BACK,
                        "delete" => VK_DELETE,
                        "space" => VK_SPACE,
                        "left" => VK_LEFT,
                        "right" => VK_RIGHT,
                        "up" => VK_UP,
                        "down" => VK_DOWN,
                        s if s.len() == 1 => {
                            let b = s.as_bytes()[0];
                            if b.is_ascii_lowercase() {
                                u16::from(b.to_ascii_uppercase())
                            } else if b.is_ascii_digit() {
                                u16::from(b)
                            } else {
                                return Err("Unsupported key in chord");
                            }
                        }
                        _ => return Err("Unsupported key in chord"),
                    };
                    main_vk = Some(vk);
                }
            }
        }
        let Some(vk) = main_vk else {
            return Err("Missing primary key in chord");
        };
        let mut inputs: Vec<INPUT> = Vec::with_capacity(mods.len() * 2 + 2);
        let mk_key = |code: VIRTUAL_KEY, up: bool| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: code,
                    wScan: 0,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: ANDA_EVENT_MAGIC,
                },
            },
        };
        for &m in &mods {
            inputs.push(mk_key(m, false));
        }
        inputs.push(mk_key(vk, false));
        inputs.push(mk_key(vk, true));
        for &m in mods.iter().rev() {
            inputs.push(mk_key(m, true));
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        Ok(sent == inputs.len() as u32)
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
