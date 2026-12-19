import Foundation

public enum PillState: String, CaseIterable, Sendable {
    case idle, listening, thinking, working, waiting, paused, error, done

    public var word: String {
        switch self {
        case .idle: return ""
        case .listening: return "Listening"
        case .thinking: return "Thinking"
        case .working: return "Working"
        case .waiting: return "Waiting for you"
        case .paused: return "Paused"
        case .error: return "Stopped"
        case .done: return "Done"
        }
    }
}

/// Environment for the engine and guard children. OCU_BUNDLE=1 switches on the guards that only hold for an installed app.
public func childEnvironment(base: [String: String], socket: String, supportDir: String) -> [String: String] {
    var env = base
    env["OCU_SOCKET"] = socket
    env["TANDEM_SUPPORT_DIR"] = supportDir
    env["OCU_BUNDLE"] = "1"
    return env
}

public struct PendingConfirm: Equatable, Sendable {
    public var id: String
    public var what: String
    public var deadline: Double
}

/// Risky steps wait here for the owner. A pill answer counts only from real hardware input,
/// and no answer inside `timeout` seconds denies.
public struct ConfirmQueue: Sendable {
    public static let timeout = 20.0

    public private(set) var pending: [PendingConfirm] = []
    public init() {}

    public var current: PendingConfirm? { pending.first }

    public mutating func present(id: String, what: String, now: Double) {
        guard !pending.contains(where: { $0.id == id }) else { return }
        pending.append(PendingConfirm(id: id, what: what, deadline: now + Self.timeout))
    }

    /// The reply for the guard, or nil when the answer is not accepted (wrong id, not the visible one, not the owner).
    public mutating func answer(id: String, ok: Bool, by who: Provenance) -> AppToGuard? {
        guard who == .owner, current?.id == id else { return nil }
        pending.removeFirst()
        return .confirm(id: id, ok: ok)
    }

    public mutating func expire(now: Double) -> [AppToGuard] {
        let late = pending.filter { $0.deadline <= now }
        pending.removeAll { $0.deadline <= now }
        return late.map { .confirm(id: $0.id, ok: false) }
    }

    public mutating func denyAll() -> [AppToGuard] {
        defer { pending.removeAll() }
        return pending.map { .confirm(id: $0.id, ok: false) }
    }
}

/// What the pill and bubble show, derived from guard messages and local input.
public struct TaskState: Sendable {
    public private(set) var state: PillState = .idle
    public private(set) var text = ""
    public private(set) var bubble: String?
    public private(set) var busy = false
    public private(set) var sessionPid: Int32?
    public private(set) var confirms = ConfirmQueue()

    public init() {}

    public var context: SessionContext { SessionContext(busy: busy, appPid: sessionPid) }
    public var confirm: PendingConfirm? { confirms.current }

    public mutating func listening() {
        state = .listening
        text = ""
        bubble = nil
    }

    /// Push to talk ended with nothing said: nothing runs. Returns the resume owed to the guard,
    /// which paused when the key went down, or nil when we were not listening.
    @discardableResult
    public mutating func cancelListening() -> AppToGuard? {
        guard state == .listening else { return nil }
        state = busy ? .working : .idle
        return .resume
    }

    /// An utterance (voice final or typed line) went to the guard.
    public mutating func submitted(_ utterance: String) {
        busy = true
        state = .thinking
        text = Self.clip(utterance)
        bubble = nil
    }

    public mutating func paused() {
        guard busy else { return }
        state = .paused
    }

    public mutating func resumed() {
        guard busy, state == .paused else { return }
        state = .working
    }

    /// Esc twice. Returns the denials owed to the guard for confirms that were waiting.
    public mutating func killed(reason: String) -> [AppToGuard] {
        let denials = confirms.denyAll()
        busy = false
        sessionPid = nil
        state = .error
        text = reason
        bubble = nil
        return denials
    }

    public mutating func clear() {
        state = .idle
        text = ""
        bubble = nil
    }

    public mutating func apply(_ m: GuardToApp, now: Double) {
        switch m {
        case .stage:
            break
        case .step(_, _, _, let line):
            guard busy else { return }
            if state != .paused, state != .waiting { state = .working }
            text = Self.clip(line)
        case .confirm(let id, let what):
            busy = true
            confirms.present(id: id, what: what, now: now)
            state = .waiting
        case .say(let s):
            bubble = s
        case .done(let ok, let receipt):
            busy = false
            sessionPid = nil
            _ = confirms.denyAll()
            state = ok ? .done : .error
            text = Self.clip(receipt, 90)
            bubble = nil
        case .session(_, let pid):
            sessionPid = pid
        case .unknown:
            break
        }
    }

    /// Owner answered the visible confirm. Returns what to send, or nil if the answer was refused.
    public mutating func answerConfirm(id: String, ok: Bool, by who: Provenance) -> AppToGuard? {
        let reply = confirms.answer(id: id, ok: ok, by: who)
        if reply != nil, confirms.current == nil, state == .waiting { state = .working }
        return reply
    }

    public mutating func expireConfirms(now: Double) -> [AppToGuard] {
        let denied = confirms.expire(now: now)
        if !denied.isEmpty, confirms.current == nil, state == .waiting { state = .working }
        return denied
    }

    static func clip(_ s: String, _ n: Int = 60) -> String {
        let one = s.split(whereSeparator: \.isNewline).joined(separator: " ")
        return one.count <= n ? one : String(one.prefix(n - 1)) + "…"
    }
}
