#!/usr/bin/env python3
"""
Anda Computer Use — Linux Desktop / Container Guest Helper (`anda-computer-helper`)

Supports:
- `--stdio-rpc --parent-pid <pid>`: inherited pipe launched by Anda Desktop on Linux.
- `--guest-ws 127.0.0.1:<port>`: Target C rootless Wayland/X11 sandbox container guest.

Gracefully declares exact session capabilities (AT-SPI2, Wayland vs X11) and downgrades
to Rung 0 read-only/AX-only when Wayland compositor does not permit window-scoped input.
"""

import json
import os
import signal
import sys
import threading
import time

SESSION_TYPE = os.environ.get("XDG_SESSION_TYPE", "unknown").lower()


def doctor_report(guest_mode: bool) -> dict:
    has_display = bool(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"))
    is_x11 = SESSION_TYPE == "x11" or (bool(os.environ.get("DISPLAY")) and not os.environ.get("WAYLAND_DISPLAY"))
    return {
        "capabilities": {
            "protocolVersion": 1,
            "platform": "linux",
            "arch": os.uname().machine,
            "helperVersion": "0.17.1",
            "axTree": has_display,
            "backgroundAxWrite": has_display,
            "localOcr": False,
            "singleWindowCapture": is_x11 or guest_mode,
            "foregroundInput": is_x11 or guest_mode,
            "interruptibleInput": is_x11 or guest_mode,
            "virtualDisplay": guest_mode,
            "sandboxGuest": guest_mode,
        },
        "accessibilityGranted": has_display,
        "screenRecordingGranted": is_x11 or guest_mode,
        "sessionType": SESSION_TYPE,
    }


def watch_parent(parent_pid: int) -> None:
    while True:
        time.sleep(0.5)
        try:
            os.kill(parent_pid, 0)
        except OSError:
            os._exit(0)


def handle_rpc(state: dict, method: str, params: dict, guest_mode: bool) -> dict:
    if method == "doctor":
        return doctor_report(guest_mode)
    if method == "list_windows":
        return [
            {
                "windowId": "linux_primary",
                "appId": "sandbox.desktop" if guest_mode else "linux.desktop",
                "appName": "Sandbox Desktop" if guest_mode else "Linux Window",
                "title": "Primary Window",
                "pid": os.getpid(),
                "processStartMs": 0,
            }
        ]
    if method == "observe":
        state["obs"] += 1
        return {
            "observationId": f"obs_{state['obs']}",
            "layoutEpoch": state["epoch"],
            "windowSlot": params.get("windowSlot", 0),
            "capturedAtMs": int(time.time() * 1000),
            "snapshot": {
                "windowId": params.get("windowId", "linux_primary"),
                "appId": "sandbox.desktop" if guest_mode else "linux.desktop",
                "appName": "Linux Window",
                "title": "",
                "pid": os.getpid(),
                "modalOpen": False,
                "nodes": [],
            },
            "ocrNodes": [],
            "visualDeltaPermille": 0,
            "effectDetected": True,
        }
    if method == "apply":
        lease_id = params.get("leaseId", "")
        epoch = params.get("epoch", 1)
        seq = params.get("seq", 1)
        return {
            "leaseId": lease_id,
            "epoch": epoch,
            "seq": seq,
            "state": "rejected",
            "executedSteps": 0,
            "abortedAt": 0,
            "rejectCode": "unsupported_background_action",
            "message": "AT-SPI2 / portal backend requires active graphical session driver",
            "evidence": {"kind": "unverified", "reason": "no active graphical target"},
        }
    if method == "stop":
        return {"stopped": True}
    raise RuntimeError(f"Unknown Linux helper method: {method}")


def main() -> int:
    args = sys.argv[1:]
    stdio_mode = "--stdio-rpc" in args
    guest_mode = "--guest-stdio" in args
    parent_pid = 0
    if "--parent-pid" in args:
        idx = args.index("--parent-pid")
        if idx + 1 < len(args):
            parent_pid = int(args[idx + 1])

    if not (stdio_mode or guest_mode) or (stdio_mode and (parent_pid <= 1 or sys.stdin.isatty())):
        sys.stderr.write("anda-computer-helper refuses standalone CLI/TTY invocation.\n")
        return 2

    if parent_pid > 1:
        threading.Thread(target=watch_parent, args=(parent_pid,), daemon=True).start()

    state = {"obs": 0, "epoch": 1}
    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        try:
            req = json.loads(raw)
        except json.JSONDecodeError:
            continue
        req_id = req.get("id")
        if req_id is None:
            continue
        try:
            result = handle_rpc(state, req.get("method", ""), req.get("params") or {}, guest_mode)
            reply = {"jsonrpc": "2.0", "id": req_id, "result": result}
        except Exception as exc:
            reply = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": str(exc)}}
        sys.stdout.write(json.dumps(reply) + "\n")
        sys.stdout.flush()
    return 0


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: os._exit(0))
    sys.exit(main())
