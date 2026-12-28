#!/usr/bin/env python3
"""
Anda Computer Use — Linux Desktop / Container Guest Helper (`anda-computer-helper`)

Diagnostics only. Advertise no window operations until an AT-SPI/portal driver is connected.
"""

import json
import os
import signal
import sys
import threading
import time

SESSION_TYPE = os.environ.get("XDG_SESSION_TYPE", "unknown").lower()


def doctor_report(guest_mode: bool) -> dict:
    return {
        "capabilities": {
            "protocolVersion": 1,
            "platform": "linux",
            "arch": os.uname().machine,
            "helperVersion": "0.17.1",
            "axTree": False,
            "backgroundAxWrite": False,
            "localOcr": False,
            "singleWindowCapture": False,
            "foregroundInput": False,
            "interruptibleInput": False,
            "virtualDisplay": False,
            "sandboxGuest": False,
        },
        "accessibilityGranted": False,
        "screenRecordingGranted": False,
        "sessionType": SESSION_TYPE,
    }


def watch_parent(parent_pid: int) -> None:
    while True:
        time.sleep(0.5)
        try:
            os.kill(parent_pid, 0)
        except OSError:
            os._exit(0)


def handle_rpc(method: str, params: dict, guest_mode: bool) -> dict:
    if method == "doctor":
        return doctor_report(guest_mode)
    if method == "list_windows":
        return []
    if method == "observe":
        raise RuntimeError("No window-scoped Linux observation backend is available")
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
            "writesVerified": False,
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

    if not (stdio_mode or guest_mode) or (stdio_mode and (parent_pid <= 1 or parent_pid != os.getppid() or sys.stdin.isatty())):
        sys.stderr.write("anda-computer-helper refuses standalone CLI/TTY invocation.\n")
        return 2

    if parent_pid > 1:
        threading.Thread(target=watch_parent, args=(parent_pid,), daemon=True).start()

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
            result = handle_rpc(req.get("method", ""), req.get("params") or {}, guest_mode)
            reply = {"jsonrpc": "2.0", "id": req_id, "result": result}
        except Exception as exc:
            reply = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": str(exc)}}
        sys.stdout.write(json.dumps(reply) + "\n")
        sys.stdout.flush()
    return 0


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: os._exit(0))
    sys.exit(main())
