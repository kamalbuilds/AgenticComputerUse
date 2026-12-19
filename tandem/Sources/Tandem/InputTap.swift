// Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), app/Sources/FreefallClient/InputTap.swift at dc2e9f4. See third_party/freefall/LICENSE.
import AppKit
import CoreGraphics
import Foundation
import TandemCore

/// Listen-only CGEventTap. Reports push to talk (right Option), Esc twice, and user input that lands in the
/// session's own app. It never modifies or blocks events. Events the engine posts carry `EngineTag.userData`
/// and are ignored. Input to any other app is the owner working elsewhere and is not reported.
@MainActor
public final class UserInputTap {
    public var onDecision: ((InputArbiter.Decision, ObservedInput) -> Void)?
    /// The running task and the pid of the app its session drives.
    public var session: () -> SessionContext = { SessionContext() }
    public private(set) var arbiter = InputArbiter()
    public private(set) var error: String?
    var tap: CFMachPort?
    var source: CFRunLoopSource?

    public init() {}

    public static let mask: CGEventMask = {
        let types: [CGEventType] = [.keyDown, .keyUp, .flagsChanged, .leftMouseDown, .rightMouseDown, .otherMouseDown,
                                    .leftMouseUp, .mouseMoved, .leftMouseDragged, .rightMouseDragged, .scrollWheel]
        return types.reduce(CGEventMask(0)) { $0 | (CGEventMask(1) << $1.rawValue) }
    }()

    /// Reduce a CGEvent to what the arbiter needs. Pure; tests feed synthetic events.
    /// `targetPid` resolves the receiving app and is only asked for when a task is running.
    public static func observe(_ type: CGEventType, _ event: CGEvent, time: Double,
                               targetPid: (ObservedInput.Kind, CGPoint) -> Int32?) -> ObservedInput? {
        let kind: ObservedInput.Kind
        switch type {
        case .keyDown: kind = .keyDown
        case .keyUp: kind = .keyUp
        case .flagsChanged: kind = .flagsChanged
        case .leftMouseDown, .rightMouseDown, .otherMouseDown: kind = .mouseDown
        case .leftMouseUp, .rightMouseUp, .otherMouseUp: kind = .mouseUp
        case .mouseMoved: kind = .mouseMove
        case .leftMouseDragged, .rightMouseDragged, .otherMouseDragged: kind = .mouseDrag
        case .scrollWheel: kind = .scroll
        default: return nil
        }
        let isKey = kind == .keyDown || kind == .keyUp || kind == .flagsChanged
        let code = isKey ? UInt16(truncatingIfNeeded: event.getIntegerValueField(.keyboardEventKeycode)) : nil
        return ObservedInput(kind: kind, keyCode: code, userData: event.getIntegerValueField(.eventSourceUserData), time: time,
                             flags: event.flags.rawValue, targetPid: targetPid(kind, event.location))
    }

    /// Feed one event through the arbiter (also used by tests).
    @discardableResult
    public func handle(_ input: ObservedInput) -> InputArbiter.Decision {
        let d = arbiter.observe(input, session: session())
        if d != .ignore { onDecision?(d, input) }
        return d
    }

    public func resetKillSwitch() { arbiter.killSwitch.reset() }

    /// Install on the main run loop. Needs Accessibility or Input Monitoring;
    /// returns false (and sets `error`) when the system refuses.
    @discardableResult
    public func start() -> Bool {
        let ref = Unmanaged.passUnretained(self).toOpaque()
        let cb: CGEventTapCallBack = { _, type, event, refcon in
            guard let refcon else { return Unmanaged.passUnretained(event) }
            MainActor.assumeIsolated {
                let me = Unmanaged<UserInputTap>.fromOpaque(refcon).takeUnretainedValue()
                if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
                    if let t = me.tap { CGEvent.tapEnable(tap: t, enable: true) }
                    me.arbiter.releasePushToTalk()
                    return
                }
                let busy = me.session()
                let time = Double(uptimeNanos()) / 1e9
                let resolve: (ObservedInput.Kind, CGPoint) -> Int32? = { kind, point in
                    guard busy.busy else { return nil }
                    switch kind {
                    case .keyDown, .keyUp, .flagsChanged: return NSWorkspace.shared.frontmostApplication?.processIdentifier
                    default: return WindowHit.pid(at: point)
                    }
                }
                if let o = UserInputTap.observe(type, event, time: time, targetPid: resolve) { me.handle(o) }
            }
            return Unmanaged.passUnretained(event)
        }
        guard let t = CGEvent.tapCreate(tap: .cgSessionEventTap, place: .headInsertEventTap, options: .listenOnly,
                                        eventsOfInterest: Self.mask, callback: cb, userInfo: ref)
        else {
            error = "cannot create the input tap (grant Accessibility or Input Monitoring)"
            return false
        }
        tap = t
        source = CFMachPortCreateRunLoopSource(nil, t, 0)
        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
        CGEvent.tapEnable(tap: t, enable: true)
        return true
    }

    public func stop() {
        if let t = tap { CGEvent.tapEnable(tap: t, enable: false) }
        if let s = source { CFRunLoopRemoveSource(CFRunLoopGetMain(), s, .commonModes) }
        tap = nil
        source = nil
    }
}

/// Which app owns the frontmost normal window under a point, in Quartz global coordinates.
public enum WindowHit {
    public static func pid(at point: CGPoint) -> Int32? {
        let own = ProcessInfo.processInfo.processIdentifier
        let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
        return pid(at: point, windows: list, excluding: own)
    }

    /// Windows come front to back. Layer 0 is a normal app window; our own overlay is skipped.
    public static func pid(at point: CGPoint, windows: [[String: Any]], excluding own: Int32) -> Int32? {
        for w in windows {
            guard (w[kCGWindowLayer as String] as? Int) == 0,
                  (w[kCGWindowAlpha as String] as? Double ?? 1) > 0,
                  let pid = w[kCGWindowOwnerPID as String] as? Int32, pid != own,
                  let b = w[kCGWindowBounds as String] as? [String: Double],
                  let x = b["X"], let y = b["Y"], let width = b["Width"], let height = b["Height"],
                  CGRect(x: x, y: y, width: width, height: height).contains(point)
            else { continue }
            return pid
        }
        return nil
    }
}
