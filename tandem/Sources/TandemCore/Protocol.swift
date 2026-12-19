import Foundation

/// Nanosecond stamp on CLOCK_UPTIME_RAW, the clock the guard stamps with too.
public func uptimeNanos() -> UInt64 { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) }

/// app -> guard, one JSON object per line, discriminated by "t".
public enum AppToGuard: Equatable, Sendable {
    case pttDown(tsNs: UInt64)
    case partial(text: String, tsNs: UInt64)
    case final(text: String, tsNs: UInt64)
    case text(String, tsNs: UInt64)
    case pause
    case resume
    case kill(reason: String)
    case confirm(id: String, ok: Bool)
}

/// guard -> app.
public enum GuardToApp: Equatable, Sendable {
    case stage(name: String, tsNs: UInt64)
    case step(n: Int, tool: String, ms: Double, line: String)
    case confirm(id: String, what: String)
    case say(String)
    case done(ok: Bool, receipt: String)
    /// The app and pid the task's session drives, so the tap knows whose input pauses it.
    case session(app: String, pid: Int32)
    /// A type this build does not know: kept so a newer guard never breaks an older app.
    case unknown(String)
}

public enum ProtocolError: Error, Equatable {
    case notAnObject
    case missing(type: String, field: String)
}

/// Flat wire shape; the "t" tag picks which fields a message uses.
struct Wire: Codable {
    var t: String
    var text: String?
    var tsNs: UInt64?
    var reason: String?
    var id: String?
    var ok: Bool?
    var name: String?
    var n: Int?
    var tool: String?
    var ms: Double?
    var line: String?
    var what: String?
    var receipt: String?
    var app: String?
    var pid: Int32?

    enum CodingKeys: String, CodingKey {
        case t, text, reason, id, ok, name, n, tool, ms, line, what, receipt, app, pid
        case tsNs = "ts_ns"
    }

    init(_ t: String) { self.t = t }

    func need<V>(_ v: V?, _ field: String) throws -> V {
        guard let v else { throw ProtocolError.missing(type: t, field: field) }
        return v
    }
}

extension AppToGuard {
    var wire: Wire {
        switch self {
        case .pttDown(let ts):
            var w = Wire("ptt_down"); w.tsNs = ts; return w
        case .partial(let text, let ts):
            var w = Wire("partial"); w.text = text; w.tsNs = ts; return w
        case .final(let text, let ts):
            var w = Wire("final"); w.text = text; w.tsNs = ts; return w
        case .text(let text, let ts):
            var w = Wire("text"); w.text = text; w.tsNs = ts; return w
        case .pause: return Wire("pause")
        case .resume: return Wire("resume")
        case .kill(let reason):
            var w = Wire("kill"); w.reason = reason; return w
        case .confirm(let id, let ok):
            var w = Wire("confirm"); w.id = id; w.ok = ok; return w
        }
    }

    init(wire w: Wire) throws {
        switch w.t {
        case "ptt_down": self = .pttDown(tsNs: try w.need(w.tsNs, "ts_ns"))
        case "partial": self = .partial(text: try w.need(w.text, "text"), tsNs: try w.need(w.tsNs, "ts_ns"))
        case "final": self = .final(text: try w.need(w.text, "text"), tsNs: try w.need(w.tsNs, "ts_ns"))
        case "text": self = .text(try w.need(w.text, "text"), tsNs: try w.need(w.tsNs, "ts_ns"))
        case "pause": self = .pause
        case "resume": self = .resume
        case "kill": self = .kill(reason: try w.need(w.reason, "reason"))
        case "confirm": self = .confirm(id: try w.need(w.id, "id"), ok: try w.need(w.ok, "ok"))
        default: throw ProtocolError.missing(type: w.t, field: "t")
        }
    }
}

extension GuardToApp {
    var wire: Wire {
        switch self {
        case .stage(let name, let ts):
            var w = Wire("stage"); w.name = name; w.tsNs = ts; return w
        case .step(let n, let tool, let ms, let line):
            var w = Wire("step"); w.n = n; w.tool = tool; w.ms = ms; w.line = line; return w
        case .confirm(let id, let what):
            var w = Wire("confirm"); w.id = id; w.what = what; return w
        case .say(let text):
            var w = Wire("say"); w.text = text; return w
        case .done(let ok, let receipt):
            var w = Wire("done"); w.ok = ok; w.receipt = receipt; return w
        case .session(let app, let pid):
            var w = Wire("session"); w.app = app; w.pid = pid; return w
        case .unknown(let t): return Wire(t)
        }
    }

    init(wire w: Wire) throws {
        switch w.t {
        case "stage": self = .stage(name: try w.need(w.name, "name"), tsNs: try w.need(w.tsNs, "ts_ns"))
        case "step":
            self = .step(n: try w.need(w.n, "n"), tool: try w.need(w.tool, "tool"), ms: try w.need(w.ms, "ms"),
                         line: try w.need(w.line, "line"))
        case "confirm": self = .confirm(id: try w.need(w.id, "id"), what: try w.need(w.what, "what"))
        case "say": self = .say(try w.need(w.text, "text"))
        case "done": self = .done(ok: try w.need(w.ok, "ok"), receipt: try w.need(w.receipt, "receipt"))
        case "session": self = .session(app: try w.need(w.app, "app"), pid: try w.need(w.pid, "pid"))
        default: self = .unknown(w.t)
        }
    }
}

/// JSON Lines codec: one object per line, no embedded newlines.
public enum JSONL {
    static let encoder: JSONEncoder = {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        return e
    }()

    public static func encode(_ m: AppToGuard) throws -> Data { try line(m.wire) }
    public static func encode(_ m: GuardToApp) throws -> Data { try line(m.wire) }

    static func line(_ w: Wire) throws -> Data {
        var d = try encoder.encode(w)
        d.append(0x0A)
        return d
    }

    public static func decodeAppToGuard(_ line: Data) throws -> AppToGuard {
        try AppToGuard(wire: JSONDecoder().decode(Wire.self, from: line))
    }

    public static func decodeGuardToApp(_ line: Data) throws -> GuardToApp {
        try GuardToApp(wire: JSONDecoder().decode(Wire.self, from: line))
    }
}

/// Splits a byte stream into lines. Chunks may end mid-line.
public struct LineBuffer: Sendable {
    private var pending = Data()
    public init() {}

    public mutating func feed(_ chunk: Data) -> [Data] {
        pending.append(chunk)
        var out: [Data] = []
        while let nl = pending.firstIndex(of: 0x0A) {
            let line = pending[pending.startIndex..<nl]
            if !line.isEmpty { out.append(Data(line)) }
            pending = Data(pending[pending.index(after: nl)...])
        }
        return out
    }
}
