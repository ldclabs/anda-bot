// Anda Computer Use — Signed Native macOS Executor (`anda-computer-helper`)
//
// Security & Lifecycle Contract:
// - Never acts as a general-purpose standalone CLI: requires `--stdio-rpc --parent-pid <pid>`
//   from a non-TTY inherited pipe spawned by Anda Desktop Main.
// - Watches parent PID exit via `DispatchSource.makeProcessSource` and immediately releases
//   all held synthetic modifier keys / mouse buttons (`ActiveInputState.releaseAll()`).
// - Tags all synthetic CGEvents with `kCGEventSourceUserData = 0x414E4441` and monitors
//   untagged physical HID events via a read-only `CGEventTap` to abort in <15ms on human takeover.
// - Enforces live WindowServer Z-Order hit-test + `AXUIElementCopyElementAtPosition` right
//   before foreground mouse injection so occluded windows are never clicked through.

import Cocoa
import ApplicationServices
import CoreGraphics
import CryptoKit
import ImageIO
import ScreenCaptureKit
import Security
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

    @discardableResult
    func setMonitoring(_ enabled: Bool) -> Bool {
        lock.lock()
        active = enabled
        anchorPoint = enabled ? (CGEvent(source: nil)?.location) : nil
        if enabled && tap == nil {
            startTapLocked()
        }
        if enabled, let tap { CGEvent.tapEnable(tap: tap, enable: true) }
        let ready = !enabled || tap.map { CGEvent.tapIsEnabled(tap: $0) } == true
        if !ready { active = false }
        lock.unlock()
        return ready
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

let MAX_IMAGE_BYTES = 1024 * 1024
let MAX_WAIT_MS = 10_000

struct HelperError: Error {
    let message: String
}

struct AxTree {
    var nodes: [[String: Any]] = []
    var elements: [String: AXUIElement] = [:]
    var focusedRef: String?
    var modalOpen = false
    var passwordRects: [CGRect] = []
    var root: AXUIElement?
}

struct CachedObservation {
    let leaseId: String
    let windowSlot: Int
    let frameId: String?
    let layoutEpoch: UInt64
    let windowId: CGWindowID
    let pid: pid_t
    let windowBounds: CGRect
    let root: AXUIElement?
    let nodes: [[String: Any]]
    let axElements: [String: AXUIElement]
    let focusedRef: String?
    let dHash: UInt64?
}

final class HelperEngine: @unchecked Sendable {
    private let lock = NSLock()
    private var obsCounter: UInt64 = 0
    private var layoutEpoch: UInt64 = 1
    private var observations: [String: CachedObservation] = [:]
    private var latestObservationByWindow: [CGWindowID: String] = [:]
    private var lastSeqByLease: [String: UInt64] = [:]
    private var receiptsByKey: [String: (String, [String: Any])] = [:]

    func handleRpc(method: String, params: [String: Any]) -> Result<Any, HelperError> {
        // Electron can miss the lock event when started in an already locked session.
        // WindowServer sometimes includes an additional lock flag. Only treat a positive
        // flag as a veto. Its absence proves nothing about access to the target.
        if ["list_windows", "observe", "apply"].contains(method),
           let session = CGSessionCopyCurrentDictionary() as? [String: Any],
           session[kCGSessionOnConsoleKey] as? Bool == false || session["CGSSessionScreenIsLocked"] as? Bool == true {
            return .failure(HelperError(message: "Desktop is locked or inactive. Wait for the user to return."))
        }
        switch method {
        case "displays":
            return .success(displayGeometry())
        case "doctor":
            return .success(doctorReport())
        case "request_permission":
            return .success(requestPermission(params: params))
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
            latestObservationByWindow.removeAll()
            lastSeqByLease.removeAll()
            receiptsByKey.removeAll()
            lock.unlock()
            return .success(["stopped": true])
        default:
            return .failure(HelperError(message: "Unknown helper method: \(method)"))
        }
    }

    private func requestPermission(params: [String: Any]) -> [String: Any] {
        let kind = (params["kind"] as? String) ?? "accessibility"
        if kind == "screen_recording" {
            if CGPreflightScreenCaptureAccess() {
                return ["kind": "screen_recording", "granted": true]
            }
            let granted = CGRequestScreenCaptureAccess()
            return ["kind": "screen_recording", "granted": granted]
        }
        if AXIsProcessTrusted() {
            return ["kind": "accessibility", "granted": true]
        }
        let opts = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        let granted = AXIsProcessTrustedWithOptions(opts)
        return ["kind": "accessibility", "granted": granted]
    }

    private func displayGeometry() -> [[String: Any]] {
        let screens = NSScreen.screens
        let primaryTop = screens.first?.frame.maxY ?? 0
        return screens.enumerated().map { idx, scr in
            var notchTop: CGFloat = 0
            var notchWidth: CGFloat = 0
            if #available(macOS 12.0, *) {
                notchTop = scr.safeAreaInsets.top
                if notchTop > 0,
                   let left = scr.auxiliaryTopLeftArea,
                   let right = scr.auxiliaryTopRightArea {
                    notchWidth = max(0, scr.frame.size.width - left.width - right.width)
                }
            }
            return [
                "index": idx,
                "originX": scr.frame.origin.x,
                // Electron uses the top left of the primary display as its origin.
                "originY": primaryTop - scr.frame.maxY,
                "width": scr.frame.size.width,
                "height": scr.frame.size.height,
                "backingScale": scr.backingScaleFactor,
                "notchTop": notchTop,
                "notchWidth": notchWidth,
            ]
        }
    }

    private func doctorReport() -> [String: Any] {
        #if arch(x86_64)
        let arch = "x86_64"
        #else
        let arch = "arm64"
        #endif
        return [
            "capabilities": [
                "protocolVersion": 1,
                "platform": "macos",
                "arch": arch,
                "helperVersion": "0.19.0",
                "axTree": true,
                "backgroundAxWrite": true,
                "localOcr": true,
                "singleWindowCapture": true,
                "foregroundInput": true,
                "interruptibleInput": true,
                "virtualDisplay": false,
                "sandboxGuest": false,
            ],
            "accessibilityGranted": AXIsProcessTrusted(),
            "screenRecordingGranted": CGPreflightScreenCaptureAccess(),
            "osVersion": ProcessInfo.processInfo.operatingSystemVersionString,
            "displays": displayGeometry(),
        ]
    }

    private func listPickableWindows() -> [[String: Any]] {
        guard let infoList = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
            return []
        }
        var results: [[String: Any]] = []
        for entry in infoList {
            let layer = entry[kCGWindowLayer as String] as? Int ?? 0
            if layer != 0 { continue }
            guard let wid = entry[kCGWindowNumber as String] as? UInt32,
                  let pidVal = entry[kCGWindowOwnerPID as String] as? Int32,
                  let boundsDict = entry[kCGWindowBounds as String] as? [String: Any],
                  let bounds = CGRect(dictionaryRepresentation: boundsDict as CFDictionary),
                  bounds.width >= 80, bounds.height >= 60,
                  let startMs = processStartMs(pidVal) else { continue }

            // NSWorkspace's application list only updates in a run loop, which the RPC loop never enters.
            let app = NSRunningApplication(processIdentifier: pidVal)
            let bundleId = (app?.bundleIdentifier ?? "").lowercased()
            if pidVal == getppid() || FORBIDDEN_BUNDLES.contains(bundleId) { continue }
            let appName = (entry[kCGWindowOwnerName as String] as? String) ?? app?.localizedName ?? "Unknown"
            // A picker should not issue AX requests to every app on the desktop. A missing
            // title stays empty until the user selects a window. The daemon checks it again.
            let title = entry[kCGWindowName as String] as? String ?? ""
            results.append([
                "windowId": String(wid),
                "appId": bundleId.isEmpty ? appName.lowercased() : bundleId,
                "appName": appName,
                "title": title,
                "pid": pidVal,
                "processStartMs": startMs,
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
            let title = entry[kCGWindowName as String] as? String ?? ""
            return (pidVal, bounds, bundleId.isEmpty ? appName.lowercased() : bundleId, appName, title)
        }
        return nil
    }

    private func canAccess(_ pid: pid_t) -> Bool {
        #if compiler(>=6.4.4)
        if #available(macOS 27.3, *),
           let id = NSRunningApplication(processIdentifier: pid)?.bundleIdentifier {
            // Basic trust can mean access to just one application. Never prompt here.
            return AXIsProcessTrustedWithOptions([
                kAXTrustedCheckOptionTargetBundleIdentifier as String: id
            ] as CFDictionary)
        }
        #endif
        return AXIsProcessTrusted()
    }

    private func observeWindow(params: [String: Any], precollectedTree: AxTree? = nil) -> Result<Any, HelperError> {
        guard let leaseId = params["leaseId"] as? String,
              let windowIdStr = params["windowId"] as? String,
              let windowId = UInt32(windowIdStr) else {
            return .failure(HelperError(message: "observe requires numeric windowId"))
        }
        let mode = (params["mode"] as? String) ?? "ax"
        let windowSlot = (params["windowSlot"] as? Int) ?? 0
        let maxImageEdge = (params["maxImageEdge"] as? Int) ?? 1280
        let zoomRegion = params["zoomRegion"] as? [Int]

        guard var info = findWindowInfo(windowId: windowId) else {
            return .failure(HelperError(message: "Target window \(windowId) no longer exists"))
        }
        guard matchesSelection(params, info.pid, info.appId, windowId) else {
            return .failure(HelperError(message: "Leased window or process changed"))
        }
        if FORBIDDEN_BUNDLES.contains(info.appId) {
            return .failure(HelperError(message: "Target application \(info.appId) is forbidden"))
        }
        // Accessibility is required across all modes so `AXSecureTextField` rects are
        // always discovered and masked before any screenshot or local OCR runs.
        guard canAccess(info.pid) else {
            return .failure(HelperError(message: "Anda needs Accessibility access to the selected app. Check System Settings > Privacy & Security > Accessibility."))
        }

        var changed = true
        var waitedTree: AxTree?
        if mode == "wait_change" {
            lock.lock()
            let base = ((params["diffFrom"] as? String) ?? latestObservationByWindow[windowId]).flatMap { observations[$0] }
            lock.unlock()
            let baseline = base?.leaseId == leaseId && base?.windowId == windowId && base?.windowSlot == windowSlot ? base?.nodes : nil
            let waitRes = waitForChange(
                windowId: windowId,
                from: baseline ?? collectAxTree(pid: info.pid, targetWindowBounds: info.bounds, targetTitle: info.title).nodes,
                timeoutMs: (params["waitMs"] as? Int) ?? 0
            )
            changed = waitRes.changed
            waitedTree = waitRes.tree
            guard let now = findWindowInfo(windowId: windowId), now.pid == info.pid else {
                return .failure(HelperError(message: "Target window \(windowId) no longer exists"))
            }
            if now.bounds != info.bounds || now.title != info.title {
                waitedTree = nil
            }
            info = now
        }

        // Reuse an already-settled AX tree when valid to avoid redundant cross-process AX walks.
        let tree = precollectedTree ?? waitedTree ?? collectAxTree(
            pid: info.pid,
            targetWindowBounds: info.bounds,
            targetTitle: info.title
        )

        let scale = backingScaleForRect(info.bounds)
        var ocrNodes: [[String: Any]] = []
        var imageBase64: String?
        var imageMime: String?
        var frameId: String?
        var effectiveZoom: [Int] = [0, 0, 1000, 1000]
        var encodedWidth = Int(info.bounds.width * scale)
        var encodedHeight = Int(info.bounds.height * scale)
        var dHash: UInt64?

        if mode == "ocr" || mode == "hybrid" || mode == "zoom" {
            guard let rawImg = captureSingleWindow(windowId: windowId) else {
                return .failure(HelperError(message: CGPreflightScreenCaptureAccess()
                    ? "Could not capture the window image; observe again or use mode=ax"
                    : "Screen Recording permission is not granted to Anda; use mode=ax or ask the user to grant it in System Settings > Privacy & Security"))
            }
            guard let masked = maskPasswordRects(in: rawImg, windowBounds: info.bounds, passwordRects: tree.passwordRects) else {
                return .failure(HelperError(message: "Could not redact secure fields"))
            }
            dHash = computeDHash(masked)
            if mode == "ocr" || mode == "hybrid" {
                ocrNodes = runLocalVisionOcr(image: masked)
            }
            var encoded: (data: Data, mime: String, image: CGImage)?
            if mode == "hybrid" {
                encoded = encodeWithinLimit(resizeImage(masked, maxEdge: maxImageEdge), lossless: false)
            } else if mode == "zoom" {
                guard let roi = zoomRegion, roi.count == 4, let cropped = cropNormalizedRoi(masked, roi: roi) else {
                    return .failure(HelperError(message: "Invalid zoom region"))
                }
                effectiveZoom = roi
                encoded = encodeWithinLimit(cropped, lossless: true)
            }
            if let encoded {
                imageBase64 = encoded.data.base64EncodedString()
                imageMime = encoded.mime
                encodedWidth = encoded.image.width
                encodedHeight = encoded.image.height
            } else if mode != "ocr" {
                return .failure(HelperError(message: "Could not encode the window image"))
            }
        }

        guard let after = findWindowInfo(windowId: windowId), after.pid == info.pid,
              after.bounds == info.bounds, after.title == info.title else {
            return .failure(HelperError(message: "Window changed while observing; observe again"))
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
            latestObservationByWindow.removeAll()
        }
        observations[obsId] = CachedObservation(
            leaseId: leaseId,
            windowSlot: windowSlot,
            frameId: frameId,
            layoutEpoch: currentEpoch,
            windowId: windowId,
            pid: info.pid,
            windowBounds: info.bounds,
            root: tree.root,
            nodes: tree.nodes,
            axElements: tree.elements,
            focusedRef: tree.focusedRef,
            dHash: dHash
        )
        latestObservationByWindow[windowId] = obsId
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
                "title": info.title.isEmpty ? (tree.root.flatMap { axStringAttr($0, kAXTitleAttribute) } ?? "") : info.title,
                "pid": info.pid,
                "focusedRef": tree.focusedRef as Any,
                "modalOpen": tree.modalOpen,
                "nodes": tree.nodes,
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
            "effectDetected": changed,
        ]
        if let frameId { payload["frameId"] = frameId }
        if let imageMime { payload["imageMime"] = imageMime }
        if let imageBase64 { payload["imageBase64"] = imageBase64 }
        return .success(payload)
    }

    /// Polls until semantic controls (including focus and values, excluding ticking clocks/progress)
    /// differ from `baseline` and hold still, or until the timeout / unchanged-early-exit budget.
    private func waitForChange(
        windowId: CGWindowID,
        from baseline: [[String: Any]],
        timeoutMs: Int,
        stopEarlyIfUnchangedMs: Int? = nil
    ) -> (changed: Bool, tree: AxTree?) {
        let start = Date()
        let clampedMs = timeoutMs.clamped(to: 0...MAX_WAIT_MS)
        let deadline = start.addingTimeInterval(Double(clampedMs) / 1000.0)
        let earlyUnchangedDeadline = stopEarlyIfUnchangedMs.map {
            start.addingTimeInterval(Double(min(clampedMs, max(0, $0))) / 1000.0)
        }
        let baseControls = settleControls(baseline)
        let useRawFallback = baseControls.isEmpty
        let baseSig = useRawFallback ? baseline : baseControls
        var previousSig: [[String: Any]]?
        var changed = false
        var lastTree: AxTree?
        var lastBounds: CGRect?
        var lastTitle: String?
        while true {
            guard let info = findWindowInfo(windowId: windowId) else { return (true, nil) }
            let tree = collectAxTree(pid: info.pid, targetWindowBounds: info.bounds, targetTitle: info.title)
            let sig = (useRawFallback && settleControls(tree.nodes).isEmpty) ? tree.nodes : settleControls(tree.nodes)
            changed = !NSArray(array: baseSig).isEqual(to: sig)
            lastTree = tree
            lastBounds = info.bounds
            lastTitle = info.title
            if changed, let previousSig, NSArray(array: previousSig).isEqual(to: sig) {
                return (true, tree)
            }
            previousSig = sig
            let now = Date()
            if now >= deadline { break }
            if !changed, let early = earlyUnchangedDeadline, now >= early { break }
            Thread.sleep(forTimeInterval: 0.08)
        }
        if let info = findWindowInfo(windowId: windowId), info.bounds == lastBounds, info.title == lastTitle {
            return (changed, lastTree)
        }
        return (changed, nil)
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
        let hudId = (params["hudWindowId"] as? String).flatMap(UInt32.init)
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
        lastSeqByLease[seqKey] = seq
        guard let cached = observations[obsId], cached.leaseId == leaseId,
              cached.windowSlot == params["windowSlot"] as? Int,
              String(cached.windowId) == params["windowId"] as? String,
              cached.frameId == params["frameId"] as? String else {
            lock.unlock()
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "Observation expired"))
        }
        if cached.layoutEpoch != expectedLayoutEpoch || cached.layoutEpoch != layoutEpoch {
            lock.unlock()
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "layout_epoch changed before dispatch"))
        }
        // Consume this generation, including on a partial or failed batch.
        layoutEpoch += 1
        observations.removeAll()
        latestObservationByWindow.removeAll()
        lock.unlock()

        guard let live = findWindowInfo(windowId: cached.windowId), live.pid == cached.pid,
              live.bounds == cached.windowBounds,
              matchesSelection(params, live.pid, live.appId, cached.windowId),
              !FORBIDDEN_BUNDLES.contains(live.appId) else {
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "Window changed since observation"))
        }
        guard let original = cached.root else {
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "unsupported_background_action", message: "The window exposes no accessibility controls, so input cannot be checked"))
        }
        guard canAccess(live.pid) else {
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "privilege_boundary", message: "Accessibility access to the selected app is unavailable"))
        }
        let current = collectAxTree(pid: live.pid, targetWindowBounds: live.bounds, targetTitle: live.title)
        guard let root = current.root, CFEqual(root, original),
              NSArray(array: stableControls(cached.nodes)).isEqual(to: stableControls(current.nodes)) else {
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "Window controls changed; observe again"))
        }

        ActiveInputState.shared.resetInterrupt()
        if allowForeground {
            // Creating an event tap or posting an event can trigger a system request. Reject
            // before changing focus if either input or safe interruption is unavailable.
            guard CGPreflightPostEventAccess(), CGPreflightListenEventAccess(),
                  HumanInterruptMonitor.shared.setMonitoring(true) else {
                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "privilege_boundary", message: "Foreground input needs Accessibility and input monitoring. Use AX controls or hand off."))
            }
        }
        defer {
            HumanInterruptMonitor.shared.setMonitoring(false)
            ActiveInputState.shared.releaseAll()
        }

        // Only foreground input needs to activate the leased window.
        if allowForeground && !bringToFront(cached.pid, root) {
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "focus_lost", message: "Could not bring the leased window to the front"))
        }

        // Pre-validate keyboard focus before executing step 0 so mixed batches like
        // `[ax_set_value, press_key("Tab")]` reject cleanly with `executedSteps == 0`
        // instead of mutating step 0 and failing mid-batch with `unknown`.
        var clickPreceded = false
        var keyboardPreceded = false
        for step in steps {
            let op = (step["op"] as? String) ?? ""
            if ["click", "double_click"].contains(op) {
                clickPreceded = true
            } else if ["type_ref", "press_key", "hotkey"].contains(op) && !clickPreceded {
                let checkRef = op == "type_ref" ? (step["targetRef"] as? String) : nil
                if !keyboardTargetIsCurrent(cached, checkRef) {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "focus_lost", message: "Leased window does not have keyboard focus", executed: 0, abortedAt: 0))
                }
                // The daemon judged risk against the observed focus. When `observe` ran while
                // Anda Desktop was frontmost, `cached.focusedRef` is often `nil` until `bringToFront`
                // restores the window's firstResponder; only force a re-observe then if the newly
                // active control would have altered overwrite or Space-activation risk checks.
                if !keyboardPreceded && checkRef == nil {
                    if let expectedFocus = cached.focusedRef {
                        if focusedRefNow(cached) != expectedFocus {
                            Thread.sleep(forTimeInterval: 0.06)
                            if focusedRefNow(cached) != expectedFocus {
                                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "focus_lost", message: "Keyboard focus changed since the observation; observe again", executed: 0, abortedAt: 0))
                            }
                        }
                    } else if let nowRef = focusedRefNow(cached),
                              let node = cached.nodes.first(where: { ($0["r"] as? String) == nowRef }) {
                        let valLen = (node["valueLen"] as? Int) ?? 0
                        let acts = (node["actions"] as? [String]) ?? []
                        let chord = ((step["keyOrChord"] as? String) ?? "").trimmingCharacters(in: .whitespaces).lowercased()
                        let riskyActivationFocus = (op == "type_ref" && valLen > 0)
                            || (["press_key", "hotkey"].contains(op) && chord.hasSuffix("space") && acts.contains("press"))
                        if riskyActivationFocus {
                            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "focus_lost", message: "Window activation focused an existing control; observe again", executed: 0, abortedAt: 0))
                        }
                    }
                }
                keyboardPreceded = true
            }
        }

        var executed = 0
        var sawWriteStep = false
        var allWritesVerified = true
        var sawNonWriteStep = false
        var sawClickInBatch = false
        var writeEvidence: [String: Any]?

        for (idx, step) in steps.enumerated() {
            if ActiveInputState.shared.isInterrupted() {
                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "human_interrupt", message: "Human physical input detected; halted immediately", executed: executed, abortedAt: idx))
            }
            let op = (step["op"] as? String) ?? ""
            let targetRef = step["targetRef"] as? String
            let value = step["value"] as? String
            let valueIsSecret = (step["valueIsSecret"] as? Bool) ?? false

            guard let now = findWindowInfo(windowId: cached.windowId), now.pid == cached.pid, now.bounds == live.bounds else {
                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "Window moved or closed", executed: executed, abortedAt: idx))
            }
            if ["type_ref", "press_key", "hotkey"].contains(op) {
                let checkRef = (op == "type_ref" && !sawClickInBatch) ? targetRef : nil
                if !keyboardTargetIsCurrent(cached, checkRef) {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "focus_lost", message: "Leased window does not have keyboard focus", executed: executed, abortedAt: idx))
                }
            }
            switch op {
            case "ax_set_value":
                sawWriteStep = true
                guard let ref = targetRef, let elem = cached.axElements[ref], let text = value,
                      !isSecureField(elem), !valueIsSecret, belongsToWindow(elem, root) else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "AX control not found for ax_set_value", executed: executed, abortedAt: idx))
                }
                let err = AXUIElementSetAttributeValue(elem, kAXValueAttribute as CFString, text as CFTypeRef)
                if err != .success {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: err == .cannotComplete ? "stale_target" : "unsupported_background_action", message: "AXSetValue failed with code \(err.rawValue)", executed: executed, abortedAt: idx, uncertain: err == .cannotComplete))
                }
                var readbackRef: CFTypeRef?
                guard AXUIElementCopyAttributeValue(elem, kAXValueAttribute as CFString, &readbackRef) == .success,
                      let actual = readbackRef as? String, actual.utf8.elementsEqual(text.utf8) else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "AX readback failed or differed", executed: executed + 1, abortedAt: idx))
                }
                writeEvidence = [
                    "kind": "value_readback",
                    "matched": true,
                    "actual_len": actual.unicodeScalars.count,
                    "expected_len": text.unicodeScalars.count,
                ]
                executed += 1

            case "ax_press":
                sawNonWriteStep = true
                guard let ref = targetRef, let elem = cached.axElements[ref], belongsToWindow(elem, root), !isSecureField(elem) else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_target", message: "AX control not found for ax_press", executed: executed, abortedAt: idx))
                }
                let err = AXUIElementPerformAction(elem, kAXPressAction as CFString)
                if err != .success {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: err == .cannotComplete ? "stale_target" : "unsupported_background_action", message: "AXPress failed with code \(err.rawValue)", executed: executed, abortedAt: idx, uncertain: err == .cannotComplete))
                }
                executed += 1

            case "click", "double_click", "right_click", "hover", "scroll":
                sawNonWriteStep = true
                guard allowForeground else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Foreground input not granted", executed: executed, abortedAt: idx))
                }
                let center = op == "scroll" ? 500 : nil
                guard let nx = (step["x"] as? Int) ?? center, let ny = (step["y"] as? Int) ?? center,
                      nx >= 0, nx <= 1000, ny >= 0, ny <= 1000 else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "stale_frame", message: "Missing or out-of-bounds coordinates", executed: executed, abortedAt: idx))
                }
                let pt = CGPoint(
                    x: cached.windowBounds.origin.x + cached.windowBounds.width * (Double(nx) / 1000.0),
                    y: cached.windowBounds.origin.y + cached.windowBounds.height * (Double(ny) / 1000.0)
                )
                if !verifyTopmostWindowAt(point: pt, cached: cached, hudId: hudId) {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "occluded_by_window", message: "Target point is occluded by another window", executed: executed, abortedAt: idx))
                }
                if op == "scroll" {
                    let dy = Int32(clamping: (step["scrollDy"] as? Int) ?? 0)
                    let dx = Int32(clamping: (step["scrollDx"] as? Int) ?? 0)
                    guard let ev = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2, wheel1: dy, wheel2: dx, wheel3: 0) else {
                        return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Cannot create scroll event", executed: executed, abortedAt: idx))
                    }
                    ev.location = pt
                    ev.setIntegerValueField(.eventSourceUserData, value: ANDA_EVENT_MAGIC)
                    ev.post(tap: .cghidEventTap)
                } else {
                    performMouseAction(op: op, point: pt)
                    if ["click", "double_click"].contains(op) {
                        sawClickInBatch = true
                        if idx + 1 < steps.count {
                            Thread.sleep(forTimeInterval: 0.03)
                        }
                    }
                }
                executed += 1

            case "type_ref":
                sawWriteStep = true
                guard allowForeground, let text = value else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Foreground typing not granted or missing text", executed: executed, abortedAt: idx))
                }
                let candidateElem: AXUIElement? = {
                    if let ref = targetRef, let el = cached.axElements[ref], belongsToWindow(el, root), !isSecureField(el) {
                        return el
                    }
                    return currentFocusedElement(cached)
                }()
                let preVal = candidateElem.flatMap { axStringAttr($0, kAXValueAttribute) }
                let enforceRef = sawClickInBatch ? nil : targetRef
                if text.utf16.count <= 64 && !text.contains("\n") {
                    injectUnicodeString(text, cached: cached, targetRef: enforceRef)
                } else if allowClipboardPaste && !valueIsSecret {
                    guardedClipboardPaste(text)
                } else {
                    injectUnicodeString(text, cached: cached, targetRef: enforceRef)
                }
                if ActiveInputState.shared.isInterrupted() {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "human_interrupt", message: "Input interrupted during typing", executed: executed, abortedAt: idx, uncertain: true))
                }
                if !valueIsSecret {
                    Thread.sleep(forTimeInterval: 0.035)
                    let readElem = candidateElem ?? currentFocusedElement(cached)
                    if let readElem, !isSecureField(readElem), let postVal = axStringAttr(readElem, kAXValueAttribute) {
                        let matched: Bool = if preVal == nil || preVal == "" {
                            postVal.utf8.elementsEqual(text.utf8)
                        } else if let pre = preVal {
                            postVal.utf8.elementsEqual((pre + text).utf8) || postVal.utf8.elementsEqual(text.utf8)
                        } else {
                            false
                        }
                        if matched {
                            writeEvidence = [
                                "kind": "value_readback",
                                "matched": true,
                                "actual_len": postVal.unicodeScalars.count,
                                "expected_len": postVal.unicodeScalars.count,
                            ]
                        } else {
                            allWritesVerified = false
                        }
                    } else {
                        allWritesVerified = false
                    }
                } else {
                    allWritesVerified = false
                }
                executed += 1

            case "press_key", "hotkey":
                sawNonWriteStep = true
                guard allowForeground, let chord = step["keyOrChord"] as? String else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Foreground key input not granted", executed: executed, abortedAt: idx))
                }
                guard injectKeyChord(chord) else {
                    return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Unsupported shortcut", executed: executed, abortedAt: idx))
                }
                executed += 1

            default:
                return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "policy_denied", message: "Unsupported op \(op)", executed: executed, abortedAt: idx))
            }
        }

        if ActiveInputState.shared.isInterrupted() {
            return .success(makeReject(leaseId: leaseId, epoch: epoch, seq: seq, code: "human_interrupt", message: "Input interrupted", executed: executed, abortedAt: max(0, executed - 1)))
        }

        var latestObservation: [String: Any]?
        var focusShifted = false
        if let mode = params["observeAfter"] as? String, mode != "none" {
            HumanInterruptMonitor.shared.setMonitoring(false)
            let hasAsyncUiStep = sawNonWriteStep || steps.contains(where: { ($0["op"] as? String) == "type_ref" })
            var settledTree: AxTree?
            if hasAsyncUiStep {
                if cached.nodes.count < 5 {
                    Thread.sleep(forTimeInterval: 0.12)
                } else {
                    let settleMs = (params["settleTimeoutMs"] as? Int) ?? 1500
                    settledTree = waitForChange(
                        windowId: cached.windowId,
                        from: cached.nodes,
                        timeoutMs: min(settleMs, 750),
                        stopEarlyIfUnchangedMs: 240
                    ).tree
                }
            }
            var request = params
            request["mode"] = mode == "hybrid" ? "hybrid" : "ax"
            if case .success(let result) = observeWindow(params: request, precollectedTree: settledTree),
               var observation = result as? [String: Any],
               let id = observation["observationId"] as? String, let latest = observations[id] {
                let delta: Int
                if let before = cached.dHash, let after = latest.dHash {
                    delta = (before ^ after).nonzeroBitCount * 1000 / 64
                } else {
                    delta = 0
                }
                focusShifted = cached.focusedRef != latest.focusedRef
                observation["visualDeltaPermille"] = delta
                observation["effectDetected"] = delta > 15 || !NSArray(array: cached.nodes).isEqual(to: latest.nodes)
                latestObservation = observation
            }
        }

        let writesVerified = sawWriteStep && allWritesVerified
        let verified = writesVerified && (!sawNonWriteStep || focusShifted)
        let evidence: [String: Any] = if writesVerified, let writeEvidence {
            writeEvidence
        } else {
            ["kind": "unverified", "reason": "Input dispatched without readback"]
        }
        var receipt: [String: Any] = [
            "leaseId": leaseId,
            "epoch": epoch,
            "seq": seq,
            "state": verified ? "verified" : "dispatched",
            "executedSteps": executed,
            "writesVerified": writesVerified,
            "message": verified ? "Value readback matched" : (writesVerified ? "Write verified; trailing input dispatched" : "Input dispatched; observe again"),
            "evidence": evidence,
        ]
        // Keep media out of the replay ledger.
        lock.lock()
        receiptsByKey[receiptKey] = (argsDigest, receipt)
        lock.unlock()
        if let latestObservation {
            receipt["latestObservation"] = latestObservation
        }
        return .success(receipt)
    }

    private func makeReject(
        leaseId: String,
        epoch: UInt64,
        seq: UInt64,
        code: String,
        message: String,
        executed: Int = 0,
        abortedAt: Int = 0,
        uncertain: Bool = false
    ) -> [String: Any] {
        [
            "leaseId": leaseId,
            "epoch": epoch,
            "seq": seq,
            "state": (uncertain || executed > 0) ? "unknown" : "rejected",
            "executedSteps": executed,
            "writesVerified": false,
            "abortedAt": abortedAt,
            "rejectCode": code,
            "message": message,
            "evidence": ["kind": "unverified", "reason": message],
        ]
    }

    // MARK: - Live WindowServer Z-Order Occlusion Hit-Test

    private func matchesSelection(_ params: [String: Any], _ pid: pid_t, _ appId: String, _ windowId: CGWindowID) -> Bool {
        guard let win = params["window"] as? [String: Any],
              win["windowId"] as? String == String(windowId),
              win["pid"] as? Int32 == pid, win["appId"] as? String == appId,
              let startMs = processStartMs(pid) else { return false }
        return win["processStartMs"] as? UInt64 == startMs
    }

    private func isSecureField(_ element: AXUIElement) -> Bool {
        axStringAttr(element, kAXSubroleAttribute) == "AXSecureTextField" ||
        axStringAttr(element, kAXRoleAttribute) == "AXSecureTextField"
    }

    private func belongsToWindow(_ element: AXUIElement, _ window: AXUIElement) -> Bool {
        if CFEqual(element, window) { return true }
        var parent: CFTypeRef?
        if AXUIElementCopyAttributeValue(element, kAXWindowAttribute as CFString, &parent) == .success,
           let parent, CFEqual(parent, window) {
            return true
        }
        var current: AXUIElement = element
        for _ in 0..<64 {
            guard let next = axElementAttr(current, kAXParentAttribute) else { break }
            if CFEqual(next, window) { return true }
            current = next
        }
        return false
    }

    private func currentFocusedElement(_ cached: CachedObservation) -> AXUIElement? {
        let app = AXUIElementCreateApplication(cached.pid)
        guard axBoolAttr(app, kAXFrontmostAttribute) == true, let root = cached.root,
              let element = axElementAttr(app, kAXFocusedUIElementAttribute) else { return nil }
        guard belongsToWindow(element, root), !isSecureField(element) else { return nil }
        return element
    }

    private func keyboardTargetIsCurrent(_ cached: CachedObservation, _ targetRef: String?) -> Bool {
        let app = AXUIElementCreateApplication(cached.pid)
        guard axBoolAttr(app, kAXFrontmostAttribute) == true, let root = cached.root else { return false }
        if let targetRef {
            guard let element = currentFocusedElement(cached),
                  let target = cached.axElements[targetRef], CFEqual(target, element) else { return false }
            return true
        }
        if let focused = axElementAttr(app, kAXFocusedUIElementAttribute) {
            if isSecureField(focused) { return false }
            if CFEqual(focused, app) {
                return axElementAttr(app, kAXFocusedWindowAttribute).map { CFEqual($0, root) } ?? false
            }
            return belongsToWindow(focused, root)
        }
        // Windows with no focused child control (e.g. Preview PDFs, Finder, custom canvases)
        // still legitimately receive window-level shortcuts and foreground keys when focused.
        return axElementAttr(app, kAXFocusedWindowAttribute).map { CFEqual($0, root) } ?? false
    }

    private func focusedRefNow(_ cached: CachedObservation) -> String? {
        guard let element = currentFocusedElement(cached) else { return nil }
        return cached.axElements.first(where: { CFEqual($0.value, element) })?.key
    }

    /// Semantic controls used for UI settle detection: keeps focus and input values, while
    /// ignoring static text labels (clocks/timers) and animated progress indicators.
    private func settleControls(_ nodes: [[String: Any]]) -> [[String: Any]] {
        nodes.compactMap { node in
            guard let role = node["role"] as? String, role != "text" else { return nil }
            var node = node
            node["r"] = nil
            if ["progressindicator", "levelindicator", "busyindicator"].contains(role) {
                for key in ["value", "valueLen", "valueSha256"] { node[key] = nil }
            }
            return node
        }
    }

    /// The controls an action relies on. Labels, clocks and progress change on their own, and
    /// focus is checked separately because a confirmation dialog moves it to Anda and back.
    private func stableControls(_ nodes: [[String: Any]]) -> [[String: Any]] {
        nodes.compactMap { node in
            guard let role = node["role"] as? String, role != "text" else { return nil }
            var node = node
            node["r"] = nil
            node["states"] = (node["states"] as? [String])?.filter { $0 != "focused" }
            if ["slider", "scrollbar", "valueindicator", "progressindicator", "levelindicator"].contains(role) {
                for key in ["value", "valueLen", "valueSha256"] { node[key] = nil }
            }
            return node
        }
    }

    /// Activates the leased window. The caller checks occlusion and focus afterwards.
    private func bringToFront(_ pid: pid_t, _ window: AXUIElement) -> Bool {
        let app = AXUIElementCreateApplication(pid)
        func isFront() -> Bool {
            guard axBoolAttr(app, kAXFrontmostAttribute) == true else { return false }
            return axElementAttr(app, kAXFocusedWindowAttribute).map { CFEqual($0, window) } ?? false
        }
        if isFront() { return true }
        AXUIElementSetAttributeValue(app, kAXFrontmostAttribute as CFString, kCFBooleanTrue)
        AXUIElementSetAttributeValue(window, kAXMainAttribute as CFString, kCFBooleanTrue)
        AXUIElementPerformAction(window, kAXRaiseAction as CFString)
        for _ in 0..<25 {
            Thread.sleep(forTimeInterval: 0.02)
            if isFront() { return true }
        }
        // Some applications report no focused window; their focused control is checked later.
        return axBoolAttr(app, kAXFrontmostAttribute) == true
    }

    private func verifyTopmostWindowAt(point: CGPoint, cached: CachedObservation, hudId: CGWindowID?) -> Bool {
        guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
            return false
        }
        for entry in list {
            guard let wid = entry[kCGWindowNumber as String] as? UInt32,
                  let boundsDict = entry[kCGWindowBounds as String] as? [String: Any],
                  let rect = CGRect(dictionaryRepresentation: boundsDict as CFDictionary) else { continue }
            if rect.contains(point) {
                if wid == hudId && entry[kCGWindowOwnerPID as String] as? Int32 == getppid() { continue }
                guard wid == cached.windowId, let root = cached.root else { return false }
                var hit: AXUIElement?
                guard AXUIElementCopyElementAtPosition(AXUIElementCreateSystemWide(), Float(point.x), Float(point.y), &hit) == .success,
                      let hit else { return false }
                return belongsToWindow(hit, root) && !isSecureField(hit)
            }
        }
        return false
    }

    // MARK: - Accessibility Tree Traversal (Pruned + Password Redaction)

    /// Matches the window deterministically by bounds, then by title.
    private func findAxWindow(pid: pid_t, bounds: CGRect, title: String) -> AXUIElement? {
        var windowsRef: CFTypeRef?
        guard AXUIElementCopyAttributeValue(AXUIElementCreateApplication(pid), kAXWindowsAttribute as CFString, &windowsRef) == .success,
              let windows = windowsRef as? [AXUIElement] else { return nil }
        let matches = windows.filter { win in
            guard let rect = axElementFrame(win) else { return false }
            return abs(rect.minX - bounds.minX) < 2 && abs(rect.minY - bounds.minY) < 2
                && abs(rect.width - bounds.width) < 2 && abs(rect.height - bounds.height) < 2
        }
        let candidates = matches.count <= 1 || title.isEmpty ? matches
            : matches.filter { axStringAttr($0, kAXTitleAttribute) == title }
        return candidates.count == 1 ? candidates.first : nil
    }

    private func collectAxTree(
        pid: pid_t,
        targetWindowBounds: CGRect,
        targetTitle: String
    ) -> AxTree {
        var tree = AxTree()
        guard let rootWindow = findAxWindow(pid: pid, bounds: targetWindowBounds, title: targetTitle) else {
            return tree
        }
        tree.root = rootWindow
        // The live focus check reads the same attribute, so both name the same control.
        let focusedElement = axElementAttr(AXUIElementCreateApplication(pid), kAXFocusedUIElementAttribute)
        var visited = 0
        var textCount = 0

        // Web content nests deeply, so the number of visited elements bounds the walk.
        func visit(_ elem: AXUIElement, depth: Int, parentName: String) {
            visited += 1
            if depth > 60 || visited > 1500 || tree.nodes.count >= 250 { return }
            let rawRole = axStringAttr(elem, kAXRoleAttribute) ?? ""
            let subrole = axStringAttr(elem, kAXSubroleAttribute) ?? ""
            if rawRole == "AXSheet" || subrole == "AXDialog" {
                tree.modalOpen = true
            }
            // Icon buttons have an empty title and keep their name in the description.
            var name = nonEmptyAttr(elem, kAXTitleAttribute) ?? nonEmptyAttr(elem, kAXDescriptionAttribute) ?? ""
            let isPassword = (subrole == "AXSecureTextField" || rawRole == "AXSecureTextField")
            let isStaticText = rawRole == "AXStaticText"
            if isStaticText && name.isEmpty { name = nonEmptyAttr(elem, kAXValueAttribute) ?? "" }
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
                tree.passwordRects.append(rect)
            }

            var semantic = !actionNames.isEmpty || !name.isEmpty || isPassword
                || ["AXButton", "AXTextField", "AXTextArea", "AXCheckBox", "AXPopUpButton", "AXMenuItem", "AXTab", "AXLink"].contains(rawRole)
            if isStaticText {
                // Links and buttons repeat their name as text. Long pages must not crowd out controls.
                semantic = !name.isEmpty && name != parentName && textCount < 120
            }

            if semantic, let rect, rect.width > 1, rect.height > 1 {
                if isStaticText { textCount += 1 }
                let r = "e\(tree.nodes.count + 1)"
                tree.elements[r] = elem

                let focused = focusedElement.map { CFEqual($0, elem) } ?? (axBoolAttr(elem, kAXFocusedAttribute) ?? false)
                if focused { tree.focusedRef = r }
                var states: [String] = []
                if focused { states.append("focused") }
                if axBoolAttr(elem, kAXEnabledAttribute) == false { states.append("disabled") }
                if settable.boolValue { states.append("editable") }

                var rawVal = isPassword ? nil : axStringAttr(elem, kAXValueAttribute)
                if isStaticText && rawVal == name && name.count <= 120 { rawVal = nil }
                if !isPassword, rawVal == nil, let number = axNumberAttr(elem, kAXValueAttribute) {
                    if ["AXCheckBox", "AXRadioButton"].contains(rawRole) {
                        states.append(number.intValue == 0 ? "unchecked" : number.intValue == 1 ? "checked" : "mixed")
                    } else {
                        rawVal = number.stringValue
                    }
                }
                let bbox = normalizeRect(rect, inside: targetWindowBounds)
                var nodeDict: [String: Any] = [
                    "r": r,
                    "role": mapAxRole(rawRole, isPassword: isPassword),
                    "name": String(name.prefix(120)),
                    "valueLen": isPassword ? 0 : (rawVal?.unicodeScalars.count ?? 0),
                    "isPassword": isPassword,
                    "states": states,
                    "bbox": bbox,
                    "actions": actionNames,
                    "depth": depth,
                ]
                if isPassword {
                    nodeDict["value"] = "[REDACTED]"
                } else if let rawVal {
                    nodeDict["value"] = String(rawVal.unicodeScalars.prefix(512))
                    if let digest = sha256Hex(rawVal) {
                        nodeDict["valueSha256"] = digest
                    }
                }
                tree.nodes.append(nodeDict)
            }

            var childrenRef: CFTypeRef?
            if AXUIElementCopyAttributeValue(elem, kAXChildrenAttribute as CFString, &childrenRef) == .success,
               let children = childrenRef as? [AXUIElement] {
                for child in children {
                    if visited > 1500 || tree.nodes.count >= 250 { break }
                    visit(child, depth: depth + 1, parentName: name)
                }
            }
        }

        visit(rootWindow, depth: 0, parentName: "")
        return tree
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
                cfg.ignoreShadowsSingleWindow = true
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

    private func maskPasswordRects(in image: CGImage, windowBounds: CGRect, passwordRects: [CGRect]) -> CGImage? {
        if passwordRects.isEmpty { return image }
        guard let ctx = CGContext(
                  data: nil,
                  width: image.width,
                  height: image.height,
                  bitsPerComponent: 8,
                  bytesPerRow: 0,
                  space: CGColorSpaceCreateDeviceRGB(),
                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else { return nil }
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
        return ctx.makeImage()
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

    /// The daemon drops larger images, so step down from lossless to JPEG to a smaller JPEG.
    private func encodeWithinLimit(_ image: CGImage, lossless: Bool) -> (data: Data, mime: String, image: CGImage)? {
        if lossless, let data = encodePng(image), data.count <= MAX_IMAGE_BYTES {
            return (data, "image/png", image)
        }
        if let data = encodeJpeg(image, quality: 0.78), data.count <= MAX_IMAGE_BYTES {
            return (data, "image/jpeg", image)
        }
        let smaller = resizeImage(image, maxEdge: 1280)
        guard let data = encodeJpeg(smaller, quality: 0.6), data.count <= MAX_IMAGE_BYTES else { return nil }
        return (data, "image/jpeg", smaller)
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

    private func injectUnicodeString(_ text: String, cached: CachedObservation, targetRef: String?) {
        let utf16 = Array(text.utf16)
        var offset = 0
        while offset < utf16.count {
            if ActiveInputState.shared.isInterrupted() { return }
            guard keyboardTargetIsCurrent(cached, targetRef) else {
                ActiveInputState.shared.markInterrupted()
                return
            }
            var end = min(offset + 16, utf16.count)
            if end < utf16.count && (0xD800...0xDBFF).contains(utf16[end-1]) { end -= 1 }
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
        // Items become invalid once the pasteboard changes, so copy every type of each one.
        let saved = (pb.pasteboardItems ?? []).map { item in
            let copy = NSPasteboardItem()
            for type in item.types {
                if let data = item.data(forType: type) { copy.setData(data, forType: type) }
            }
            return copy
        }
        pb.clearContents()
        pb.setString(text, forType: .string)
        let afterSetChangeCount = pb.changeCount
        injectKeyChord("Command+V")
        Thread.sleep(forTimeInterval: 0.08)
        // Only restore clipboard if the user did not copy something concurrently.
        if pb.changeCount == afterSetChangeCount {
            pb.clearContents()
            if !saved.isEmpty { pb.writeObjects(saved) }
        }
    }

    @discardableResult
    private func injectKeyChord(_ chord: String) -> Bool {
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
                guard keyCode == nil, let code = ansiKeyCode(part) else { return false }
                keyCode = code
            }
        }
        guard let code = keyCode, !ActiveInputState.shared.isInterrupted() else { return false }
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
            return true
        }
        return false
    }
}

// MARK: - AX & Geometry Utilities

func sha256Hex(_ text: String) -> String? {
    let utf8 = text.utf8
    guard utf8.count <= 4 * 1024 * 1024 else { return nil }
    let digest = SHA256.hash(data: Data(utf8))
    return digest.map { String(format: "%02x", $0) }.joined()
}

func axStringAttr(_ elem: AXUIElement, _ attr: String) -> String? {
    var val: CFTypeRef?
    guard AXUIElementCopyAttributeValue(elem, attr as CFString, &val) == .success else { return nil }
    return val as? String
}

func nonEmptyAttr(_ elem: AXUIElement, _ attr: String) -> String? {
    guard let text = axStringAttr(elem, attr)?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty else { return nil }
    return text
}

func axNumberAttr(_ elem: AXUIElement, _ attr: String) -> NSNumber? {
    var val: CFTypeRef?
    guard AXUIElementCopyAttributeValue(elem, attr as CFString, &val) == .success else { return nil }
    return val as? NSNumber
}

func axElementAttr(_ elem: AXUIElement, _ attr: String) -> AXUIElement? {
    var val: CFTypeRef?
    guard AXUIElementCopyAttributeValue(elem, attr as CFString, &val) == .success,
          let val, CFGetTypeID(val) == AXUIElementGetTypeID() else { return nil }
    return (val as! AXUIElement)
}

/// The kernel's start time exists for every process, unlike `NSRunningApplication.launchDate`.
func processStartMs(_ pid: pid_t) -> UInt64? {
    var info = proc_bsdinfo()
    let size = Int32(MemoryLayout<proc_bsdinfo>.size)
    guard proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size) == size else { return nil }
    return info.pbi_start_tvsec * 1000 + info.pbi_start_tvusec / 1000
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

// A release helper accepts only an Anda parent signed by the same Developer ID
// team. Ad-hoc builds still require the companion executable in the same bundle
// or the project's Electron executable for local development.
func validDesktopParent(_ pid: pid_t) -> Bool {
    guard pid > 1, pid == getppid() else { return false }

    var ownCode: SecCode?
    var ownStatic: SecStaticCode?
    var info: CFDictionary?
    let flags = SecCSFlags(rawValue: 0)
    guard SecCodeCopySelf(flags, &ownCode) == errSecSuccess, let ownCode,
          SecCodeCopyStaticCode(ownCode, flags, &ownStatic) == errSecSuccess, let ownStatic,
          SecCodeCopySigningInformation(ownStatic, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess,
          let signing = info as? [String: Any] else { return false }

    if let team = signing[kSecCodeInfoTeamIdentifier as String] as? String {
        let rule = "identifier \"org.ldclabs.anda.desktop\" and anchor apple generic and certificate leaf[subject.OU] = \"\(team)\""
        var requirement: SecRequirement?
        var parent: SecCode?
        let attributes = [kSecGuestAttributePid as String: pid] as CFDictionary
        guard SecRequirementCreateWithString(rule as CFString, flags, &requirement) == errSecSuccess,
              let requirement, SecCodeCopyGuestWithAttributes(nil, attributes, flags, &parent) == errSecSuccess,
              let parent else { return false }
        return SecCodeCheckValidity(parent, flags, requirement) == errSecSuccess
    }
    // A parent may start the helper before AppKit registers the application.
    var path = [CChar](repeating: 0, count: 4 * Int(MAXPATHLEN))
    guard proc_pidpath(pid, &path, UInt32(path.count)) > 0 else { return false }
    let parentURL = URL(fileURLWithFileSystemRepresentation: path, isDirectory: false, relativeTo: nil)
        .resolvingSymlinksInPath()
    let root = URL(fileURLWithPath: CommandLine.arguments[0]).resolvingSymlinksInPath()
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    if root.lastPathComponent == "Contents" {
        return parentURL.path == root.appendingPathComponent("MacOS/Anda").path
    }
    let electron = root.appendingPathComponent("node_modules/electron/dist/Electron.app/Contents/MacOS/Electron")
    return parentURL.path == electron.resolvingSymlinksInPath().path
}

guard stdioMode && isatty(STDIN_FILENO) == 0 && validDesktopParent(parentPid) else {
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

// SIGTERM from Desktop bypasses the serial RPC queue on stop or screen lock.
signal(SIGTERM, SIG_IGN)
let stopSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .global(qos: .userInteractive))
stopSource.setEventHandler {
    ActiveInputState.shared.markInterrupted()
    exit(0)
}
stopSource.resume()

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
