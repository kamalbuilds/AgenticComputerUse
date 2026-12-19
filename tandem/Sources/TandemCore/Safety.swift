// Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), app/Sources/FreefallCore/Safety.swift at dc2e9f4. See third_party/freefall/LICENSE.
import Foundation

/// Keycodes the shell reacts to.
public enum Keys {
    public static let escape: UInt16 = 53
    /// Right Option: the push-to-talk key.
    public static let rightOption: UInt16 = 61
    /// NX_DEVICERALTKEYMASK in the raw event flags: set only while the right Option key is down.
    public static let rightOptionDeviceMask: UInt64 = 0x40
}

/// Value the engine writes into kCGEventSourceUserData on events it posts. The tap ignores them.
public enum EngineTag {
    public static let userData: Int64 = 0x4F43_5545
}

/// Esc twice within `window` seconds stops everything. Pure logic.
public struct KillSwitch: Sendable {
    public static let defaultWindow = 1.0

    public var window: Double
    public private(set) var lastEscape: Double?
    public private(set) var reason: String?
    public var stopped: Bool { reason != nil }

    public init(window: Double = KillSwitch.defaultWindow) { self.window = window }

    /// Feed an Esc key-down at time `t` (seconds). True if this one triggers the stop.
    public mutating func onEscape(at t: Double) -> Bool {
        if let last = lastEscape, t - last >= 0, t - last <= window {
            trigger("Esc pressed twice")
            lastEscape = nil
            return true
        }
        lastEscape = t
        return false
    }

    public mutating func trigger(_ why: String) { if reason == nil { reason = why } }
    public mutating func reset() {
        reason = nil
        lastEscape = nil
    }
}

/// What the listen-only tap saw, reduced to what the arbiter needs.
public struct ObservedInput: Equatable, Sendable {
    public enum Kind: String, Sendable { case keyDown, keyUp, flagsChanged, mouseDown, mouseUp, mouseMove, mouseDrag, scroll }
    public var kind: Kind
    public var keyCode: UInt16?
    /// kCGEventSourceUserData of the event; the engine tags what it posts.
    public var userData: Int64
    public var time: Double
    /// Raw CGEventFlags, only read for flagsChanged.
    public var flags: UInt64
    /// Process that receives the event: the frontmost app for keys, the app under the pointer for the mouse.
    /// The tap resolves it only while a task is running.
    public var targetPid: Int32?

    public init(kind: Kind, keyCode: UInt16? = nil, userData: Int64 = 0, time: Double, flags: UInt64 = 0, targetPid: Int32? = nil) {
        self.kind = kind
        self.keyCode = keyCode
        self.userData = userData
        self.time = time
        self.flags = flags
        self.targetPid = targetPid
    }

    public var isOurs: Bool { userData == EngineTag.userData }
}

/// The task the arbiter protects: running or not, and the pid of the app its session drives.
public struct SessionContext: Equatable, Sendable {
    public var busy: Bool
    public var appPid: Int32?
    public init(busy: Bool = false, appPid: Int32? = nil) {
        self.busy = busy
        self.appPid = appPid
    }
}

/// Decides what user input means for a running task.
///
/// - Engine-tagged events are ignored.
/// - Esc twice within the kill window: `.killAll`.
/// - Right Option down and up: `.pttDown` and `.pttUp`.
/// - While a task runs, a key, click, drag or scroll that lands in the session's own app: `.pause`.
///   Input to any other app is the owner working elsewhere and never pauses.
/// - Plain mouse motion in the session app pauses only past `moveThreshold` events inside `moveWindow` seconds.
public struct InputArbiter: Sendable {
    public enum Decision: Equatable, Sendable { case ignore, pause, killAll, pttDown, pttUp }

    public var killSwitch = KillSwitch()
    public var moveThreshold = 3
    public var moveWindow = 0.25
    public private(set) var pttHeld = false
    private var moves: [Double] = []
    public private(set) var lastUserInput: Double?

    public init() {}

    public mutating func observe(_ e: ObservedInput, session: SessionContext) -> Decision {
        if e.isOurs { return .ignore }
        lastUserInput = e.time
        if e.kind == .keyDown, e.keyCode == Keys.escape, killSwitch.onEscape(at: e.time) { return .killAll }
        if e.kind == .flagsChanged, e.keyCode == Keys.rightOption {
            let down = e.flags & Keys.rightOptionDeviceMask != 0
            if down, !pttHeld {
                pttHeld = true
                return .pttDown
            }
            if !down, pttHeld {
                pttHeld = false
                return .pttUp
            }
            return .ignore
        }
        guard session.busy, let pid = session.appPid, e.targetPid == pid else { return .ignore }
        switch e.kind {
        case .keyDown, .mouseDown, .scroll, .mouseDrag:
            return .pause
        case .mouseMove:
            moves = moves.filter { e.time - $0 <= moveWindow } + [e.time]
            return moves.count >= moveThreshold ? .pause : .ignore
        case .keyUp, .mouseUp, .flagsChanged:
            return .ignore
        }
    }

    /// Forget a held push-to-talk key, e.g. after the tap was disabled and re-enabled.
    public mutating func releasePushToTalk() { pttHeld = false }

    public func idleFor(now: Double) -> Double { lastUserInput.map { now - $0 } ?? .infinity }
}

/// Where a confirm answer came from. Only the owner's real hardware input counts.
public enum Provenance: Sendable {
    case owner, injected

    /// CGEventSourceStateID 1 is the HID system state: events from the real keyboard and mouse.
    /// An accessibility press has no event at all, so it arrives as `stateID == nil`.
    public init(stateID: Int64?, userData: Int64) {
        self = (stateID == 1 && userData != EngineTag.userData) ? .owner : .injected
    }
}
