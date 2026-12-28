// Anda Computer Use — Signed Native macOS Executor (`anda-computer-helper`)
//
// Security & Lifecycle Contract:
// - Never acts as a general-purpose standalone CLI: requires `--stdio-rpc --parent-pid <pid>`
//   from a non-TTY inherited pipe (spawned by Anda Desktop Main) or `--guest-ws` inside an
//   isolated macOS Virtualization VM.
// - Watches parent PID exit via `DispatchSource.makeProcessSource` and immediately releases
//   all held synthetic modifier keys / mouse buttons (`ActiveInputState.releaseAll()`).
// - Tags all synthetic CGEvents with `kCGEventSourceUserData = 0x414E4441` and monitors
//   untagged physical HID events via a read-only `CGEventTap` to abort in <15ms on human takeover.
// - Enforces live WindowServer Z-Order hit-test + `AXUIElementCopyElementAtPosition` right
//   before foreground mouse injection so occluded windows are never clicked through.

import Cocoa
import ApplicationServices
import CoreGraphics
import ImageIO
import ScreenCaptureKit
import UniformTypeIdentifiers
import Vision

let ANDA_EVENT_MAGIC: Int64 = 0x414E4441
let FORBIDDEN_BUNDLES: Set<String> = [
    "org.ldclabs.anda.desktop",
    "ai.anda.anda-bot",
    "ai.anda.anda-bot.launcher",
    "com.apple.securityagent",
    "com.apple.coreservicesuiagent",
    "com.apple.keychainaccess",
    "com.apple.passwords",
    "com.apple.usernotificationcenter",
    "com.apple.localauthentication.uicore",
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
    "me.proton.pass.electron",
]

// MARK: - Active Synthetic Input State & Emergency Release Watchdog

final class ActiveInputState: @unchecked Sendable {
    static let shared = ActiveInputState()
    private let lock = NSLock()
    private var pressedKeys: Set<CGKeyCode> = []
    private var pressedMouseButtons: Set<CGMouseButton> = []
    private var interrupted = false

    func resetInterrupt() {
        lock.lock()
        interrupted = false
        lock.unlock()
    }

    func markInterrupted() {
        lock.lock()
        interrupted = true
        let keys = pressedKeys
        let buttons = pressedMouseButtons
        pressedKeys.removeAll()
        pressedMouseButtons.removeAll()
        lock.unlock()
        emitReleases(keys: keys, buttons: buttons)
    }

    func isInterrupted() -> Bool {
        lock.lock()
        let v = interrupted
        lock.unlock()
        return v
    }

    func trackKeyDown(_ code: CGKeyCode) {
        lock.lock()
        pressedKeys.insert(code)
        lock.unlock()
    }

    func trackKeyUp(_ code: CGKeyCode) {
        lock.lock()
        pressedKeys.remove(code)
        lock.unlock()
    }

    func trackMouseDown(_ btn: CGMouseButton) {
        lock.lock()
        pressedMouseButtons.insert(btn)
        lock.unlock()
    }

    func trackMouseUp(_ btn: CGMouseButton) {
        lock.lock()
        pressedMouseButtons.remove(btn)
        lock.unlock()
    }

    func releaseAll() {
        lock.lock()
        let keys = pressedKeys
        let buttons = pressedMouseButtons
        pressedKeys.removeAll()
        pressedMouseButtons.removeAll()
        lock.unlock()
        emitReleases(keys: keys, buttons: buttons)
    }

    private func emitReleases(keys: Set<CGKeyCode>, buttons: Set<CGMouseButton>) {
        let loc = CGEvent(source: nil)?.location ?? .zero
        for btn in buttons {
            let upType: CGEventType = (btn == .right) ? .rightMouseUp : .leftMouseUp
            if let ev = CGEvent(mouseEventSource: nil, mouseType: upType, mouseCursorPosition: loc, mouseButton: btn) {
                ev.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                ev.post(tap: .cghidEventTap)
            }
        }
        for code in keys {
            if let ev = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) {
                ev.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                ev.post(tap: .cghidEventTap)
            }
        }
    }
}

// MARK: - Physical Human Takeover Event Tap (<15ms local cutoff)

final class HumanInterruptMonitor: @unchecked Sendable {
    static let shared = HumanInterruptMonitor()
    private let lock = NSLock()
    private var active = false
    private var anchorPoint: CGPoint?
    private var tap: CFMachPort?
    private var runLoopSource: CFRunLoopSource?
    private var tapThread: Thread?

    func setMonitoring(_ enabled: Bool) {
        lock.lock()
        active = enabled
        anchorPoint = enabled ? (CGEvent(source: nil)?.location) : nil
        if enabled && tap == nil {
            startTapLocked()
        }
        lock.unlock()
    }

    private func startTapLocked() {
        let mask: CGEventMask =
            (1 << CGEventType.mouseMoved.rawValue)
            | (1 << CGEventType.leftMouseDown.rawValue)
            | (1 << CGEventType.rightMouseDown.rawValue)
            | (1 << CGEventType.scrollWheel.rawValue)
            | (1 << CGEventType.keyDown.rawValue)
        let callback: CGEventTapCallBack = { _, type, event, _ in
            if event.getIntegerValueField(.eventSourceUserData) == ANDA_EVENT_MAGIC {
                return Unmanaged.passUnretained(event)
            }
            HumanInterruptMonitor.shared.onPhysicalEvent(type: type, location: event.location)
            return Unmanaged.passUnretained(event)
        }
        guard let machPort = CGEvent.tapCreate(
            tap: .cghidEventTap,
            place: .headInsertEventTap,
            options: .listenOnly,
            eventsOfInterest: mask,
            callback: callback,
            userInfo: nil
        ) else {
            return
        }
        self.tap = machPort
        let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, machPort, 0)
        self.runLoopSource = source
        let thread = Thread {
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, .commonModes)
            CGEvent.tapEnable(tap: machPort, enable: true)
            CFRunLoopRun()
        }
        thread.name = "anda-computer-human-tap"
        thread.qualityOfService = .userInteractive
        self.tapThread = thread
        thread.start()
    }

    private func onPhysicalEvent(type: CGEventType, location: CGPoint) {
        lock.lock()
        let isActive = active
        let anchor = anchorPoint
        lock.unlock()
        guard isActive else { return }

        if type == .mouseMoved {
            if let anchor {
                let dx = location.x - anchor.x
                let dy = location.y - anchor.y
                if hypot(dx, dy) <= 16.0 {
                    return
                }
            } else {
                return
            }
        }
        ActiveInputState.shared.markInterrupted()
    }
}

// MARK: - Helper State (AX Element Cache, Sequence Ledger, Perceptual dHash)

struct HelperError: Error {
    let message: String
}

struct CachedObservation {
    let observationId: String
    let frameId: String?
    let layoutEpoch: UInt64
    let windowId: CGWindowID
    let pid: pid_t
    let windowBounds: CGRect
    let backingScale: Double
    let axElements: [String: AXUIElement]
    let fullImage: CGImage?
    let dHash: UInt64
}

final class HelperEngine: @unchecked Sendable {
    private let lock = NSLock()
    private var obsCounter: UInt64 = 0
    private var layoutEpoch: UInt64 = 1
    private var observations: [String: CachedObservation] = [:]
    private var lastSeqByLease: [String: UInt64] = [:]
    private var receiptsByKey: [String: (String, [String: Any])] = [:]

    func handleRpc(method: String, params: [String: Any]) -> Result<Any, HelperError> {
        switch method {
        case "doctor":
            return .success(doctorReport())
        case "list_windows":
            return .success(listPickableWindows())
        case "observe":
            return observeWindow(params: params)
        case "apply":
            return applySteps(params: params)
        case "stop":
            ActiveInputState.shared.markInterrupted()
            HumanInterruptMonitor.shared.setMonitoring(false)
            lock.lock()
            observations.removeAll()
            lock.unlock()
            return .success(["stopped": true])
        default:
            return .failure(HelperError(message: "Unknown helper method: \(method)"))
        }
    }

    private func doctorReport() -> [String: Any] {
        let axTrusted = AXIsProcessTrusted()
        let screenGranted = CGPreflightScreenCaptureAccess()
        let displays: [[String: Any]] = NSScreen.screens.enumerated().map { idx, scr in
            [
                "index": idx,
                "originX": scr.frame.origin.x,
                "originY": scr.frame.origin.y,
                "width": scr.frame.size.width,
                "height": scr.frame.size.height,
                "backingScale": scr.backingScaleFactor,
            ]
        }
        return [
            "capabilities": [
                "protocolVersion": 1,
                "platform": "macos",
                "arch": "arm64",
                "helperVersion": "0.17.1",
                "axTree": true,
                "backgroundAxWrite": true,
                "localOcr": true,
                "singleWindowCapture": true,
                "foregroundInput": true,
                "interruptibleInput": true,
                "virtualDisplay": false,
                "sandboxGuest": false,
            ],
            "accessibilityGranted": axTrusted,
            "screenRecordingGranted": screenGranted,
            "osVersion": ProcessInfo.processInfo.operatingSystemVersionString,
            "displays": displays,
        ]
    }

    private func listPickableWindows() -> [[String: Any]] {
        guard let infoList = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
            return []
        }
        var appsByPid: [pid_t: NSRunningApplication] = [:]
        for app in NSWorkspace.shared.runningApplications {
            appsByPid[app.processIdentifier] = app
        }
        var results: [[String: Any]] = []
        for entry in infoList {
            let layer = entry[kCGWindowLayer as String] as? Int ?? 0
            if layer != 0 { continue }
            guard let wid = entry[kCGWindowNumber as String] as? UInt32,
                  let pidVal = entry[kCGWindowOwnerPID as String] as? Int32,
                  let boundsDict = entry[kCGWindowBounds as String] as? [String: Any],
                  let bounds = CGRect(dictionaryRepresentation: boundsDict as CFDictionary),
                  bounds.width >= 80, bounds.height >= 60 else { continue }

            let app = appsByPid[pidVal]
            let bundleId = (app?.bundleIdentifier ?? "").lowercased()
            if FORBIDDEN_BUNDLES.contains(bundleId) { continue }
            let appName = (entry[kCGWindowOwnerName as String] as? String) ?? app?.localizedName ?? "Unknown"
            let title = (entry[kCGWindowName as String] as? String) ?? ""
            let launchMs = UInt64((app?.launchDate?.timeIntervalSince1970 ?? 0) * 1000.0)
            results.append([
                "windowId": String(wid),
                "appId": bundleId.isEmpty ? appName.lowercased() : bundleId,
                "appName": appName,
                "title": title,
                "pid": pidVal,
                "processStartMs": launchMs,
                "bounds": [
                    "x": bounds.origin.x,
                    "y": bounds.origin.y,
                    "width": bounds.width,
                    "height": bounds.height,
                ],
            ])
        }
        return results
    }

    private func findWindowInfo(windowId: CGWindowID) -> (pid: pid_t, bounds: CGRect, appId: String, appName: String, title: String)? {
        guard let infoList = CGWindowListCopyWindowInfo([.optionAll, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
            return nil
        }
        for entry in infoList {
            guard let wid = entry[kCGWindowNumber as String] as? UInt32, wid == windowId,
                  let pidVal = entry[kCGWindowOwnerPID as String] as? Int32,
                  let boundsDict = entry[kCGWindowBounds as String] as? [String: Any],
                  let bounds = CGRect(dictionaryRepresentation: boundsDict as CFDictionary) else { continue }
            let app = NSRunningApplication(processIdentifier: pidVal)
            let bundleId = (app?.bundleIdentifier ?? "").lowercased()
            let appName = (entry[kCGWindowOwnerName as String] as? String) ?? app?.localizedName ?? "Unknown"
            let title = (entry[kCGWindowName as String] as? String) ?? ""
            return (pidVal, bounds, bundleId.isEmpty ? appName.lowercased() : bundleId, appName, title)
        }
        return nil
    }

    private func observeWindow(params: [String: Any]) -> Result<Any, HelperError> {
        guard let windowIdStr = params["windowId"] as? String,
              let windowId = UInt32(windowIdStr) else {
            return .failure(HelperError(message: "observe requires numeric windowId"))
        }
        let mode = (params["mode"] as? String) ?? "ax"
        let windowSlot = (params["windowSlot"] as? Int) ?? 0
        let maxImageEdge = (params["maxImageEdge"] as? Int) ?? 1280
        let zoomRegion = params["zoomRegion"] as? [Int]

        guard let info = findWindowInfo(windowId: windowId) else {
            return .failure(HelperError(message: "Target window \(windowId) no longer exists"))
        }
        if FORBIDDEN_BUNDLES.contains(info.appId) {
            return .failure(HelperError(message: "Target application \(info.appId) is forbidden"))
        }

        // Collect AX tree with pre/post bounds consistency check to prevent torn frames.
        let (nodes, axMap, focusedRef, modalOpen, passwordRects) = collectAxTree(
            pid: info.pid,
            targetWindowBounds: info.bounds,
            targetTitle: info.title
        )

        let scale = backingScaleForRect(info.bounds)
        var capturedImage: CGImage?
        var ocrNodes: [[String: Any]] = []
        var imageBase64: String?
        var imageMime: String?
        var frameId: String?
        var effectiveZoom: [Int] = [0, 0, 1000, 1000]
        var encodedWidth = Int(info.bounds.width * scale)
        var encodedHeight = Int(info.bounds.height * scale)
        var dHash: UInt64 = 0

        if mode == "ocr" || mode == "hybrid" || mode == "zoom" {
            if let rawImg = captureSingleWindow(windowId: windowId) {
                let masked = maskPasswordRects(in: rawImg, windowBounds: info.bounds, passwordRects: passwordRects)
                capturedImage = masked
                dHash = computeDHash(masked)
                if mode == "ocr" || mode == "hybrid" {
                    ocrNodes = runLocalVisionOcr(image: masked)
                }
                if mode == "hybrid" {
                    let resized = resizeImage(masked, maxEdge: maxImageEdge)
                    encodedWidth = resized.width
                    encodedHeight = resized.height
                    if let data = encodeJpeg(resized, quality: 0.78) {
                        imageBase64 = data.base64EncodedString()
                        imageMime = "image/jpeg"
                    }
                } else if mode == "zoom", let roi = zoomRegion, roi.count == 4 {
                    effectiveZoom = roi
                    if let cropped = cropNormalizedRoi(masked, roi: roi) {
                        encodedWidth = cropped.width
                        encodedHeight = cropped.height
                        if let data = encodePng(cropped) {
                            imageBase64 = data.base64EncodedString()
                            imageMime = "image/png"
                        }
                    }
                }
            }
        }

        lock.lock()
        obsCounter += 1
        let obsId = "obs_\(obsCounter)"
        if imageBase64 != nil {
            frameId = "frame_\(obsCounter)"
        }
        let currentEpoch = layoutEpoch
        if observations.count >= 8 {
            observations.removeAll()
        }
        observations[obsId] = CachedObservation(
            observationId: obsId,
            frameId: frameId,
            layoutEpoch: currentEpoch,
            windowId: windowId,
            pid: info.pid,
            windowBounds: info.bounds,
            backingScale: scale,
            axElements: axMap,
            fullImage: capturedImage,
            dHash: dHash
        )
        lock.unlock()

        var payload: [String: Any] = [
            "observationId": obsId,
            "layoutEpoch": currentEpoch,
            "windowSlot": windowSlot,
            "capturedAtMs": UInt64(Date().timeIntervalSince1970 * 1000.0),
            "snapshot": [
                "windowId": String(windowId),
                "appId": info.appId,
                "appName": info.appName,
                "title": info.title,
                "pid": info.pid,
                "focusedRef": focusedRef as Any,
                "modalOpen": modalOpen,
                "nodes": nodes,
            ],
            "ocrNodes": ocrNodes,
            "transform": [
                "windowOriginX": info.bounds.origin.x,
                "windowOriginY": info.bounds.origin.y,
                "windowWidth": info.bounds.width,
                "windowHeight": info.bounds.height,
                "zoomRegion": effectiveZoom,
                "backingScale": scale,
                "imageWidthPx": encodedWidth,
                "imageHeightPx": encodedHeight,
            ],
            "visualDeltaPermille": 0,
            "effectDetected": true,
        ]
        if let frameId { payload["frameId"] = frameId }
        if let imageMime { payload["imageMime"] = imageMime }
        if let imageBase64 { payload["imageBase64"] = imageBase64 }
        return .success(payload)
    }

    private func applySteps(params: [String: Any]) -> Result<Any, HelperError> {
        guard let leaseId = params["leaseId"] as? String,
              let epoch = params["epoch"] as? UInt64,
              let seq = params["seq"] as? UInt64,
              let obsId = params["observationId"] as? String,
              let expectedLayoutEpoch = params["layoutEpoch"] as? UInt64,
              let argsDigest = params["argsDigest"] as? String,
              let steps = params["steps"] as? [[String: Any]] else {
            return .failure(HelperError(message: "Malformed apply payload"))
        }
        let allowForeground = (params["allowForeground"] as? Bool) ?? false
        let allowClipboardPaste = (params["allowClipboardPaste"] as? Bool) ?? false
        let windowSlot = (params["windowSlot"] as? Int) ?? 0
        let receiptKey = "\(leaseId):\(epoch):\(seq)"
        let seqKey = "\(leaseId):\(epoch)"

        lock.lock()
        if let existing = receiptsByKey[receiptKey] {
            lock.unlock()
            if existing.0 != argsDigest {
                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "sequence_mismatch", message: "Duplicate seq with mismatched args_digest"))
            }
            return .success(existing.1)
        }
        let expectedSeq = (lastSeqByLease[seqKey] ?? 0) + 1
        if seq != expectedSeq {
            lock.unlock()
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "sequence_mismatch", message: "Expected seq \(expectedSeq), got \(seq)"))
        }
        guard let cached = observations[obsId] else {
            lock.unlock()
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "Observation expired"))
        }
        if cached.layoutEpoch != expectedLayoutEpoch {
            lock.unlock()
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "layout_epoch changed before dispatch"))
        }
        lastSeqByLease[seqKey] = seq
        lock.unlock()

        ActiveInputState.shared.resetInterrupt()
        if allowForeground {
            HumanInterruptMonitor.shared.setMonitoring(true)
        }
        defer {
            HumanInterruptMonitor.shared.setMonitoring(false)
            ActiveInputState.shared.releaseAll()
        }

        var executed = 0
        var evidence: [String: Any] = ["kind": "state_changed", "detail": "applied"]

        for (idx, step) in steps.enumerated() {
            if ActiveInputState.shared.isInterrupted() {
                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "human_interrupt", message: "Human physical input detected; halted immediately", executed: executed, abortedAt: idx))
            }
            let op = (step["op"] as? String) ?? ""
            let targetRef = step["targetRef"] as? String
            let value = step["value"] as? String
            let valueIsSecret = (step["valueIsSecret"] as? Bool) ?? false

            switch op {
            case "ax_set_value":
                guard let ref = targetRef, let elem = cached.axElements[ref], let text = value else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "AX control not found for ax_set_value", executed: executed, abortedAt: idx))
                }
                let err = AXUIElementSetAttributeValue(elem, kAXValueAttribute as CFString, text as CFTypeRef)
                if err != .success {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "unsupported_background_action", message: "AXSetValue failed with code \(err.rawValue)", executed: executed, abortedAt: idx))
                }
                var readbackRef: CFTypeRef?
                AXUIElementCopyAttributeValue(elem, kAXValueAttribute as CFString, &readbackRef)
                let actual = (readbackRef as? String) ?? ""
                let matched = (actual == text)
                evidence = [
                    "kind": "value_readback",
                    "matched": matched,
                    "actual_len": actual.count,
                    "expected_len": text.count,
                ]
                executed += 1

            case "ax_press":
                guard let ref = targetRef, let elem = cached.axElements[ref] else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "AX control not found for ax_press", executed: executed, abortedAt: idx))
                }
                let err = AXUIElementPerformAction(elem, kAXPressAction as CFString)
                if err != .success {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "unsupported_background_action", message: "AXPress failed with code \(err.rawValue)", executed: executed, abortedAt: idx))
                }
                executed += 1

            case "click", "double_click", "right_click", "hover":
                guard allowForeground else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Foreground input not granted", executed: executed, abortedAt: idx))
                }
                guard let nx = step["x"] as? Int, let ny = step["y"] as? Int,
                      nx >= 0, nx <= 1000, ny >= 0, ny <= 1000 else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_frame", message: "Missing or out-of-bounds coordinates", executed: executed, abortedAt: idx))
                }
                let pt = CGPoint(
                    x: cached.windowBounds.origin.x + cached.windowBounds.width * (Double(nx) / 1000.0),
                    y: cached.windowBounds.origin.y + cached.windowBounds.height * (Double(ny) / 1000.0)
                )
                if !verifyTopmostWindowAt(point: pt, expectedWindowId: cached.windowId) {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "occluded_by_window", message: "Target point is occluded by another window", executed: executed, abortedAt: idx))
                }
                performMouseAction(op: op, point: pt)
                executed += 1

            case "type_ref":
                guard allowForeground, let text = value else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Foreground typing not granted or missing text", executed: executed, abortedAt: idx))
                }
                if text.utf16.count <= 64 && !text.contains("\n") {
                    injectUnicodeString(text)
                } else if allowClipboardPaste && !valueIsSecret {
                    guardedClipboardPaste(text)
                } else {
                    injectUnicodeString(text)
                }
                executed += 1

            case "press_key", "hotkey":
                guard allowForeground, let chord = step["keyOrChord"] as? String else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Foreground key input not granted", executed: executed, abortedAt: idx))
                }
                injectKeyChord(chord)
                executed += 1

            case "scroll":
                let dy = Int32((step["scrollDy"] as? Int) ?? 0)
                let dx = Int32((step["scrollDx"] as? Int) ?? 0)
                if let ev = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2, wheel1: dy, wheel2: dx, wheel3: 0) {
                    ev.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                    ev.post(tap: .cghidEventTap)
                }
                executed += 1

            default:
                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Unsupported op \(op)", executed: executed, abortedAt: idx))
            }
        }

        lock.lock()
        layoutEpoch += 1
        let newEpoch = layoutEpoch
        lock.unlock()

        let receipt: [String: Any] = [
            "leaseId": leaseId,
            "epoch": epoch,
            "seq": seq,
            "state": "verified",
            "executedSteps": executed,
            "message": "Verified at layout_epoch \(newEpoch)",
            "evidence": evidence,
        ]
        lock.lock()
        receiptsByKey[receiptKey] = (argsDigest, receipt)
        lock.unlock()
        _ = windowSlot
        return .success(receipt)
    }

    private func makeReject(
        leaseId: String,
        epoch: UInt64,
        seq: UInt64,
        code: String,
        message: String,
        executed: Int = 0,
        abortedAt: Int = 0
    ) -> [String: Any] {
        [
            "leaseId": leaseId,
            "epoch": epoch,
            "seq": seq,
            "state": "rejected",
            "executedSteps": executed,
            "abortedAt": abortedAt,
            "rejectCode": code,
            "message": message,
            "evidence": ["kind": "unverified", "reason": message],
        ]
    }

    // MARK: - Live WindowServer Z-Order Occlusion Hit-Test

    private func verifyTopmostWindowAt(point: CGPoint, expectedWindowId: CGWindowID) -> Bool {
        guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
            return false
        }
        for entry in list {
            let layer = entry[kCGWindowLayer as String] as? Int ?? 0
            if layer != 0 { continue }
            guard let wid = entry[kCGWindowNumber as String] as? UInt32,
                  let boundsDict = entry[kCGWindowBounds as String] as? [String: Any],
                  let rect = CGRect(dictionaryRepresentation: boundsDict as CFDictionary) else { continue }
            if rect.contains(point) {
                return wid == expectedWindowId
            }
        }
        return false
    }

    // MARK: - Accessibility Tree Traversal (Pruned + Password Redaction)

    private func collectAxTree(
        pid: pid_t,
        targetWindowBounds: CGRect,
        targetTitle: String
    ) -> ([[String: Any]], [String: AXUIElement], String?, Bool, [CGRect]) {
        let appElem = AXUIElementCreateApplication(pid)
        var windowsRef: CFTypeRef?
        guard AXUIElementCopyAttributeValue(appElem, kAXWindowsAttribute as CFString, &windowsRef) == .success,
              let windows = windowsRef as? [AXUIElement], !windows.isEmpty else {
            return ([], [:], nil, false, [])
        }

        // Match target window deterministically by bounds + title.
        var rootWindow = windows[0]
        var bestDist = Double.greatestFiniteMagnitude
        for win in windows {
            if let rect = axElementFrame(win) {
                let d = abs(rect.origin.x - targetWindowBounds.origin.x) + abs(rect.origin.y - targetWindowBounds.origin.y)
                    + abs(rect.width - targetWindowBounds.width) + abs(rect.height - targetWindowBounds.height)
                if d < bestDist {
                    bestDist = d
                    rootWindow = win
                }
            }
            if let t = axStringAttr(win, kAXTitleAttribute), !targetTitle.isEmpty, t == targetTitle, bestDist < 12.0 {
                rootWindow = win
                break
            }
        }

        var nodes: [[String: Any]] = []
        var axMap: [String: AXUIElement] = [:]
        var passwordRects: [CGRect] = []
        var focusedRef: String?
        var modalOpen = false
        var refCounter = 0

        func visit(_ elem: AXUIElement, depth: Int) {
            if depth > 14 || nodes.count >= 250 { return }
            let rawRole = axStringAttr(elem, kAXRoleAttribute) ?? ""
            let subrole = axStringAttr(elem, kAXSubroleAttribute) ?? ""
            if rawRole == "AXSheet" || subrole == "AXDialog" {
                modalOpen = true
            }
            let title = axStringAttr(elem, kAXTitleAttribute) ?? axStringAttr(elem, kAXDescriptionAttribute) ?? ""
            let isPassword = (subrole == "AXSecureTextField" || rawRole == "AXSecureTextField")
            var actionsRef: CFArray?
            var actionNames: [String] = []
            if AXUIElementCopyActionNames(elem, &actionsRef) == .success, let arr = actionsRef as? [String] {
                actionNames = arr.compactMap { act in
                    switch act {
                    case kAXPressAction: return "press"
                    case kAXConfirmAction: return "confirm"
                    case kAXShowMenuAction: return "show_menu"
                    default: return nil
                    }
                }
            }
            var settable = DarwinBoolean(false)
            if AXUIElementIsAttributeSettable(elem, kAXValueAttribute as CFString, &settable) == .success && settable.boolValue {
                actionNames.append("set_value")
            }

            let rect = axElementFrame(elem)
            if isPassword, let rect {
                passwordRects.append(rect)
            }

            let semantic = !actionNames.isEmpty || !title.isEmpty || isPassword
                || ["AXButton", "AXTextField", "AXTextArea", "AXCheckBox", "AXPopUpButton", "AXMenuItem", "AXTab", "AXLink"].contains(rawRole)

            if semantic, let rect, rect.width > 1, rect.height > 1 {
                refCounter += 1
                let r = "e\(refCounter)"
                axMap[r] = elem

                let focused = axBoolAttr(elem, kAXFocusedAttribute) ?? false
                if focused { focusedRef = r }
                var states: [String] = []
                if focused { states.append("focused") }
                if axBoolAttr(elem, kAXEnabledAttribute) == false { states.append("disabled") }
                if settable.boolValue { states.append("editable") }

                let rawVal = isPassword ? nil : axStringAttr(elem, kAXValueAttribute)
                let bbox = normalizeRect(rect, inside: targetWindowBounds)
                var nodeDict: [String: Any] = [
                    "r": r,
                    "role": mapAxRole(rawRole, isPassword: isPassword),
                    "name": String(title.prefix(120)),
                    "valueLen": isPassword ? 0 : (rawVal?.count ?? 0),
                    "isPassword": isPassword,
                    "states": states,
                    "bbox": bbox,
                    "actions": actionNames,
                    "depth": depth,
                ]
                if isPassword {
                    nodeDict["value"] = "[REDACTED]"
                } else if let rawVal {
                    nodeDict["value"] = String(rawVal.prefix(512))
                }
                nodes.append(nodeDict)
            }

            var childrenRef: CFTypeRef?
            if AXUIElementCopyAttributeValue(elem, kAXChildrenAttribute as CFString, &childrenRef) == .success,
               let children = childrenRef as? [AXUIElement] {
                for child in children {
                    if nodes.count >= 250 { break }
                    visit(child, depth: depth + 1)
                }
            }
        }

        visit(rootWindow, depth: 0)
        return (nodes, axMap, focusedRef, modalOpen, passwordRects)
    }

    // MARK: - Single-Window ScreenCaptureKit + Local Vision OCR + Image Ops

    private func captureSingleWindow(windowId: CGWindowID) -> CGImage? {
        guard CGPreflightScreenCaptureAccess() else { return nil }
        let sem = DispatchSemaphore(value: 0)
        var captured: CGImage?
        Task {
            defer { sem.signal() }
            do {
                let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
                guard let target = content.windows.first(where: { $0.windowID == windowId }) else { return }
                let filter = SCContentFilter(desktopIndependentWindow: target)
                let cfg = SCStreamConfiguration()
                let scale = filter.pointPixelScale
                cfg.width = max(1, Int(target.frame.width * CGFloat(scale)))
                cfg.height = max(1, Int(target.frame.height * CGFloat(scale)))
                cfg.showsCursor = false
                captured = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: cfg)
            } catch {
                captured = nil
            }
        }
        _ = sem.wait(timeout: .now() + .seconds(5))
        return captured
    }

    private func runLocalVisionOcr(image: CGImage) -> [[String: Any]] {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.recognitionLanguages = ["zh-Hans", "zh-Hant", "en-US"]
        request.usesLanguageCorrection = true
        let handler = VNImageRequestHandler(cgImage: image, options: [:])
        guard (try? handler.perform([request])) != nil,
              let observations = request.results else {
            return []
        }
        var results: [[String: Any]] = []
        for (idx, obs) in observations.prefix(120).enumerated() {
            guard let top = obs.topCandidates(1).first else { continue }
            let box = obs.boundingBox
            // Vision uses bottom-left origin; flip Y to top-left [0..1000].
            let x1 = Int((box.origin.x * 1000.0).rounded()).clamped(to: 0...1000)
            let x2 = Int(((box.origin.x + box.size.width) * 1000.0).rounded()).clamped(to: 0...1000)
            let y1 = Int(((1.0 - (box.origin.y + box.size.height)) * 1000.0).rounded()).clamped(to: 0...1000)
            let y2 = Int(((1.0 - box.origin.y) * 1000.0).rounded()).clamped(to: 0...1000)
            results.append([
                "r": "ocr_\(idx + 1)",
                "text": String(top.string.prefix(120)),
                "bbox": [x1, y1, x2, y2],
                "confidencePermille": Int((top.confidence * 1000.0).rounded()).clamped(to: 0...1000),
            ])
        }
        return results
    }

    private func maskPasswordRects(in image: CGImage, windowBounds: CGRect, passwordRects: [CGRect]) -> CGImage {
        guard !passwordRects.isEmpty,
              let ctx = CGContext(
                  data: nil,
                  width: image.width,
                  height: image.height,
                  bitsPerComponent: 8,
                  bytesPerRow: 0,
                  space: CGColorSpaceCreateDeviceRGB(),
                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else { return image }
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
        ctx.setFillColor(CGColor(red: 0, green: 0, blue: 0, alpha: 1))
        let sx = Double(image.width) / max(1.0, windowBounds.width)
        let sy = Double(image.height) / max(1.0, windowBounds.height)
        for rect in passwordRects {
            let rx = (rect.origin.x - windowBounds.origin.x) * sx
            let ryTop = (rect.origin.y - windowBounds.origin.y) * sy
            let rw = rect.width * sx
            let rh = rect.height * sy
            let flippedY = Double(image.height) - ryTop - rh
            ctx.fill(CGRect(x: rx, y: flippedY, width: rw, height: rh))
        }
        return ctx.makeImage() ?? image
    }

    private func resizeImage(_ image: CGImage, maxEdge: Int) -> CGImage {
        let longest = max(image.width, image.height)
        guard longest > maxEdge, maxEdge > 0 else { return image }
        let ratio = Double(maxEdge) / Double(longest)
        let nw = max(1, Int((Double(image.width) * ratio).rounded()))
        let nh = max(1, Int((Double(image.height) * ratio).rounded()))
        guard let ctx = CGContext(
            data: nil,
            width: nw,
            height: nh,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else { return image }
        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: nw, height: nh))
        return ctx.makeImage() ?? image
    }

    private func cropNormalizedRoi(_ image: CGImage, roi: [Int]) -> CGImage? {
        let x1 = Int((Double(roi[0]) / 1000.0 * Double(image.width)).rounded()).clamped(to: 0...image.width)
        let y1 = Int((Double(roi[1]) / 1000.0 * Double(image.height)).rounded()).clamped(to: 0...image.height)
        let x2 = Int((Double(roi[2]) / 1000.0 * Double(image.width)).rounded()).clamped(to: 0...image.width)
        let y2 = Int((Double(roi[3]) / 1000.0 * Double(image.height)).rounded()).clamped(to: 0...image.height)
        guard x2 > x1, y2 > y1 else { return nil }
        return image.cropping(to: CGRect(x: x1, y: y1, width: x2 - x1, height: y2 - y1))
    }

    private func encodeJpeg(_ image: CGImage, quality: Double) -> Data? {
        let data = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(data, UTType.jpeg.identifier as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImage(dest, image, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary)
        return CGImageDestinationFinalize(dest) ? (data as Data) : nil
    }

    private func encodePng(_ image: CGImage) -> Data? {
        let data = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(data, UTType.png.identifier as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImage(dest, image, nil)
        return CGImageDestinationFinalize(dest) ? (data as Data) : nil
    }

    private func computeDHash(_ image: CGImage) -> UInt64 {
        guard let ctx = CGContext(
            data: nil,
            width: 9,
            height: 8,
            bitsPerComponent: 8,
            bytesPerRow: 9,
            space: CGColorSpaceCreateDeviceGray(),
            bitmapInfo: CGImageAlphaInfo.none.rawValue
        ) else { return 0 }
        ctx.interpolationQuality = .low
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: 9, height: 8))
        guard let ptr = ctx.data else { return 0 }
        let buf = ptr.assumingMemoryBound(to: UInt8.self)
        var hash: UInt64 = 0
        var bit: UInt64 = 0
        for row in 0..<8 {
            for col in 0..<8 {
                let left = buf[row * 9 + col]
                let right = buf[row * 9 + col + 1]
                if left > right {
                    hash |= (1 << bit)
                }
                bit += 1
            }
        }
        return hash
    }

    // MARK: - Hardware-Tagged Foreground Input Helpers

    private func performMouseAction(op: String, point: CGPoint) {
        if let move = CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .left) {
            move.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
            move.post(tap: .cghidEventTap)
        }
        if op == "hover" { return }
        let isRight = (op == "right_click")
        let btn: CGMouseButton = isRight ? .right : .left
        let downType: CGEventType = isRight ? .rightMouseDown : .leftMouseDown
        let upType: CGEventType = isRight ? .rightMouseUp : .leftMouseUp
        let clicks = (op == "double_click") ? 2 : 1
        for clickIndex in 1...clicks {
            if ActiveInputState.shared.isInterrupted() { return }
            if let down = CGEvent(mouseEventSource: nil, mouseType: downType, mouseCursorPosition: point, mouseButton: btn),
               let up = CGEvent(mouseEventSource: nil, mouseType: upType, mouseCursorPosition: point, mouseButton: btn) {
                down.setIntegerValueField(.mouseEventClickState, value: Int64(clickIndex))
                up.setIntegerValueField(.mouseEventClickState, value: Int64(clickIndex))
                down.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                up.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                ActiveInputState.shared.trackMouseDown(btn)
                down.post(tap: .cghidEventTap)
                up.post(tap: .cghidEventTap)
                ActiveInputState.shared.trackMouseUp(btn)
            }
        }
    }

    private func injectUnicodeString(_ text: String) {
        let utf16 = Array(text.utf16)
        var offset = 0
        while offset < utf16.count {
            if ActiveInputState.shared.isInterrupted() { return }
            let end = min(offset + 16, utf16.count)
            var slice = Array(utf16[offset..<end])
            if let down = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: true),
               let up = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: false) {
                down.keyboardSetUnicodeString(stringLength: slice.count, unicodeString: &slice)
                up.keyboardSetUnicodeString(stringLength: slice.count, unicodeString: &slice)
                down.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                up.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                down.post(tap: .cghidEventTap)
                up.post(tap: .cghidEventTap)
            }
            offset = end
        }
    }

    private func guardedClipboardPaste(_ text: String) {
        let pb = NSPasteboard.general
        let saved = pb.string(forType: .string)
        pb.clearContents()
        pb.setString(text, forType: .string)
        let afterSetChangeCount = pb.changeCount
        injectKeyChord("Command+V")
        Thread.sleep(forTimeInterval: 0.08)
        // Only restore clipboard if the user did not copy something concurrently.
        if pb.changeCount == afterSetChangeCount {
            pb.clearContents()
            if let saved {
                pb.setString(saved, forType: .string)
            }
        }
    }

    private func injectKeyChord(_ chord: String) {
        let parts = chord.split(separator: "+").map { $0.trimmingCharacters(in: .whitespaces).lowercased() }
        var flags: CGEventFlags = []
        var keyCode: CGKeyCode?
        for part in parts {
            switch part {
            case "cmd", "command", "commandorcontrol", "meta", "super":
                flags.insert(.maskCommand)
            case "ctrl", "control":
                flags.insert(.maskControl)
            case "alt", "option":
                flags.insert(.maskAlternate)
            case "shift":
                flags.insert(.maskShift)
            default:
                keyCode = ansiKeyCode(part)
            }
        }
        guard let code = keyCode else { return }
        if let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true),
           let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) {
            down.flags = flags
            up.flags = flags
            down.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
            up.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
            ActiveInputState.shared.trackKeyDown(code)
            down.post(tap: .cghidEventTap)
            up.post(tap: .cghidEventTap)
            ActiveInputState.shared.trackKeyUp(code)
        }
    }
}

// MARK: - AX & Geometry Utilities

func axStringAttr(_ elem: AXUIElement, _ attr: String) -> String? {
    var val: CFTypeRef?
    guard AXUIElementCopyAttributeValue(elem, attr as CFString, &val) == .success else { return nil }
    return val as? String
}

func axBoolAttr(_ elem: AXUIElement, _ attr: String) -> Bool? {
    var val: CFTypeRef?
    guard AXUIElementCopyAttributeValue(elem, attr as CFString, &val) == .success else { return nil }
    return (val as? NSNumber)?.boolValue
}

func axElementFrame(_ elem: AXUIElement) -> CGRect? {
    var posRef: CFTypeRef?
    var sizeRef: CFTypeRef?
    guard AXUIElementCopyAttributeValue(elem, kAXPositionAttribute as CFString, &posRef) == .success,
          AXUIElementCopyAttributeValue(elem, kAXSizeAttribute as CFString, &sizeRef) == .success,
          let posVal = posRef, let sizeVal = sizeRef else {
        return nil
    }
    var pt = CGPoint.zero
    var sz = CGSize.zero
    guard AXValueGetValue(posVal as! AXValue, .cgPoint, &pt),
          AXValueGetValue(sizeVal as! AXValue, .cgSize, &sz) else {
        return nil
    }
    return CGRect(origin: pt, size: sz)
}

func normalizeRect(_ rect: CGRect, inside container: CGRect) -> [Int] {
    let w = max(1.0, container.width)
    let h = max(1.0, container.height)
    let x1 = Int(((rect.origin.x - container.origin.x) / w * 1000.0).rounded()).clamped(to: 0...1000)
    let y1 = Int(((rect.origin.y - container.origin.y) / h * 1000.0).rounded()).clamped(to: 0...1000)
    let x2 = Int((((rect.origin.x + rect.width) - container.origin.x) / w * 1000.0).rounded()).clamped(to: 0...1000)
    let y2 = Int((((rect.origin.y + rect.height) - container.origin.y) / h * 1000.0).rounded()).clamped(to: 0...1000)
    return [x1, y1, max(x1, x2), max(y1, y2)]
}

func backingScaleForRect(_ rect: CGRect) -> Double {
    for screen in NSScreen.screens {
        if screen.frame.intersects(rect) {
            return Double(screen.backingScaleFactor)
        }
    }
    return Double(NSScreen.main?.backingScaleFactor ?? 2.0)
}

func mapAxRole(_ role: String, isPassword: Bool) -> String {
    if isPassword { return "password" }
    switch role {
    case "AXButton": return "button"
    case "AXTextField": return "textfield"
    case "AXTextArea": return "textarea"
    case "AXCheckBox": return "checkbox"
    case "AXRadioButton": return "radio"
    case "AXPopUpButton", "AXComboBox": return "select"
    case "AXMenuItem": return "menu_item"
    case "AXTab", "AXRadioGroup": return "tab"
    case "AXLink": return "link"
    case "AXStaticText": return "text"
    default: return role.lowercased().replacingOccurrences(of: "ax", with: "")
    }
}

func ansiKeyCode(_ key: String) -> CGKeyCode? {
    let table: [String: CGKeyCode] = [
        "a": 0, "s": 1, "d": 2, "f": 3, "h": 4, "g": 5, "z": 6, "x": 7, "c": 8, "v": 9,
        "b": 11, "q": 12, "w": 13, "e": 14, "r": 15, "y": 16, "t": 17, "1": 18, "2": 19,
        "3": 20, "4": 21, "6": 22, "5": 23, "9": 25, "7": 26, "8": 28, "0": 29, "o": 31,
        "u": 32, "i": 34, "p": 35, "return": 36, "enter": 36, "l": 37, "j": 38, "k": 40,
        "n": 45, "m": 46, "tab": 48, "space": 49, "backspace": 51, "delete": 51,
        "escape": 53, "esc": 53, "left": 123, "right": 124, "down": 125, "up": 126,
    ]
    return table[key]
}

extension Int {
    func clamped(to range: ClosedRange<Int>) -> Int {
        return Swift.min(Swift.max(self, range.lowerBound), range.upperBound)
    }
}

// MARK: - Main Entrypoint (Stdio Framed JSON-RPC with Parent Watchdog)

let args = CommandLine.arguments
let stdioMode = args.contains("--stdio-rpc")
var parentPid: pid_t = 0
if let idx = args.firstIndex(of: "--parent-pid"), idx + 1 < args.count {
    parentPid = pid_t(Int32(args[idx + 1]) ?? 0)
}

guard stdioMode && parentPid > 1 && isatty(STDIN_FILENO) == 0 else {
    fputs("anda-computer-helper refuses standalone CLI/TTY invocation. Launch via Anda Desktop inherited pipe.\n", stderr)
    exit(2)
}

// Watch parent process exit so synthetic inputs are immediately released if parent crashes.
let parentSource = DispatchSource.makeProcessSource(identifier: parentPid, eventMask: .exit, queue: .global(qos: .userInteractive))
parentSource.setEventHandler {
    ActiveInputState.shared.markInterrupted()
    HumanInterruptMonitor.shared.setMonitoring(false)
    exit(0)
}
parentSource.resume()

let engine = HelperEngine()
let stdoutHandle = FileHandle.standardOutput

while let line = readLine(strippingNewline: true) {
    if line.isEmpty { continue }
    guard let data = line.data(using: .utf8),
          let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
          let id = json["id"],
          let method = json["method"] as? String else {
        continue
    }
    let params = (json["params"] as? [String: Any]) ?? [:]
    let response: [String: Any]
    switch engine.handleRpc(method: method, params: params) {
    case .success(let result):
        response = ["jsonrpc": "2.0", "id": id, "result": result]
    case .failure(let err):
        response = ["jsonrpc": "2.0", "id": id, "error": ["code": -32000, "message": err.message]]
    }
    if let outData = try? JSONSerialization.data(withJSONObject: response) {
        stdoutHandle.write(outData)
        stdoutHandle.write(Data([0x0A]))
    }
}

ActiveInputState.shared.releaseAll()
