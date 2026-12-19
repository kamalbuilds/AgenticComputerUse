import Darwin
import Foundation
import TandemCore

public enum GuardEvent: Equatable, Sendable {
    case message(GuardToApp)
    /// A line the guard sent that is not valid JSON or lacks a field its type needs.
    case malformed(String)
    /// The guard's stdout ended.
    case closed
}

/// The app side of the app <-> guard stdio JSONL protocol. Reads guard lines on a background thread
/// and yields them as `events`; `send` writes one line to the guard.
public final class GuardClient: @unchecked Sendable {
    public let events: AsyncStream<GuardEvent>
    private let continuation: AsyncStream<GuardEvent>.Continuation
    private let reader: FileHandle
    private let writer: FileHandle
    private let writeQueue = DispatchQueue(label: "tandem.guard.write")
    private var process: Process?
    private var closed = false

    /// Talk over an existing pipe pair: `reading` is the guard's stdout, `writing` its stdin.
    public init(reading: FileHandle, writing: FileHandle) {
        signal(SIGPIPE, SIG_IGN)
        reader = reading
        writer = writing
        (events, continuation) = AsyncStream<GuardEvent>.makeStream(bufferingPolicy: .unbounded)
        let cont = continuation
        let handle = reading
        let thread = Thread {
            var buffer = LineBuffer()
            while true {
                let chunk = handle.availableData
                if chunk.isEmpty { break }
                for line in buffer.feed(chunk) {
                    do {
                        cont.yield(.message(try JSONL.decodeGuardToApp(line)))
                    } catch {
                        cont.yield(.malformed(String(decoding: line, as: UTF8.self)))
                    }
                }
            }
            cont.yield(.closed)
            cont.finish()
        }
        thread.name = "tandem.guard.read"
        thread.start()
    }

    /// Spawn `ocu-guard agent` as a child with stdin and stdout piped; stderr goes to `stderr` (or the app's own).
    public static func spawn(executable: URL, arguments: [String] = ["agent"], environment: [String: String],
                             stderr: FileHandle? = nil) throws -> GuardClient {
        let p = Process()
        p.executableURL = executable
        p.arguments = arguments
        p.environment = environment
        let toGuard = Pipe()
        let fromGuard = Pipe()
        p.standardInput = toGuard
        p.standardOutput = fromGuard
        p.standardError = stderr ?? FileHandle.standardError
        try p.run()
        let client = GuardClient(reading: fromGuard.fileHandleForReading, writing: toGuard.fileHandleForWriting)
        client.process = p
        return client
    }

    public var isRunning: Bool { process?.isRunning ?? !closed }

    /// Write one message. False when the guard's stdin is gone.
    @discardableResult
    public func send(_ message: AppToGuard) -> Bool {
        guard let line = try? JSONL.encode(message) else { return false }
        return writeQueue.sync {
            guard !closed else { return false }
            do {
                try writer.write(contentsOf: line)
                return true
            } catch {
                return false
            }
        }
    }

    /// Close the guard's stdin so it exits, then stop the child if there is one.
    public func close() {
        writeQueue.sync {
            guard !closed else { return }
            closed = true
            try? writer.close()
        }
        if let p = process, p.isRunning { p.terminate() }
    }

    deinit { close() }
}

/// The engine child, `opencomputeruse agent --background`, on a private socket. The app owns it so Esc twice
/// can SIGKILL it (no input can post from a dead process) and start a fresh one.
public final class EngineProcess: @unchecked Sendable {
    public let executable: URL
    public let arguments: [String]
    public let environment: [String: String]
    private let lock = NSLock()
    private var process: Process?

    public init(executable: URL, arguments: [String] = ["agent", "--background"], environment: [String: String]) {
        self.executable = executable
        self.arguments = arguments
        self.environment = environment
    }

    public var pid: Int32? {
        lock.lock(); defer { lock.unlock() }
        guard let p = process, p.isRunning else { return nil }
        return p.processIdentifier
    }

    @discardableResult
    public func start() throws -> Int32 {
        lock.lock(); defer { lock.unlock() }
        if let p = process, p.isRunning { return p.processIdentifier }
        let p = Process()
        p.executableURL = executable
        p.arguments = arguments
        p.environment = environment
        p.standardInput = FileHandle.nullDevice
        p.standardOutput = FileHandle.nullDevice
        try p.run()
        process = p
        return p.processIdentifier
    }

    /// SIGKILL the running engine and wait for it to be gone.
    public func kill() {
        lock.lock()
        let p = process
        process = nil
        lock.unlock()
        guard let p, p.isRunning else { return }
        Darwin.kill(p.processIdentifier, SIGKILL)
        p.waitUntilExit()
    }

    @discardableResult
    public func killAndRespawn() throws -> Int32 {
        kill()
        return try start()
    }
}

/// ~/Library/Application Support/Tandem, mode 0700: the private engine socket and the guard's control socket live here.
public enum SupportDirectory {
    public static func url() -> URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("Tandem")
    }

    @discardableResult
    public static func ensure(_ dir: URL = url()) throws -> URL {
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
        return dir
    }

    public static func engineSocket(_ dir: URL = url()) -> String { dir.appendingPathComponent("engine.sock").path }
}
