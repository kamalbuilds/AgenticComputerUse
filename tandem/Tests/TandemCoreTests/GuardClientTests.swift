import Foundation
import Testing
import TandemCore
@testable import Tandem

/// The guard end of an in-process pipe pair: reads what the client wrote, writes what the guard would say.
final class PipeGuard: @unchecked Sendable {
    let toClient = Pipe()
    let fromClient = Pipe()
    let client: GuardClient
    private let lines: AsyncStream<Data>

    init() {
        client = GuardClient(reading: toClient.fileHandleForReading, writing: fromClient.fileHandleForWriting)
        let (stream, cont) = AsyncStream<Data>.makeStream()
        lines = stream
        let h = fromClient.fileHandleForReading
        let t = Thread {
            var b = LineBuffer()
            while true {
                let chunk = h.availableData
                if chunk.isEmpty { break }
                for l in b.feed(chunk) { cont.yield(l) }
            }
            cont.finish()
        }
        t.start()
    }

    func say(_ m: GuardToApp) throws { try toClient.fileHandleForWriting.write(contentsOf: JSONL.encode(m)) }
    func raw(_ s: String) throws { try toClient.fileHandleForWriting.write(contentsOf: Data(s.utf8)) }
    func hangUp() { try? toClient.fileHandleForWriting.close() }

    /// The next line the client wrote, or nil after 5 s.
    func heard() async -> AppToGuard? {
        await withTaskGroup(of: AppToGuard?.self) { g in
            g.addTask { for await l in self.lines { return try? JSONL.decodeAppToGuard(l) }; return nil }
            g.addTask { try? await Task.sleep(for: .seconds(5)); return nil }
            let first = await g.next() ?? nil
            g.cancelAll()
            return first
        }
    }

    func next(of events: AsyncStream<GuardEvent>) async -> GuardEvent? {
        await withTaskGroup(of: GuardEvent?.self) { g in
            g.addTask { var it = events.makeAsyncIterator(); return await it.next() }
            g.addTask { try? await Task.sleep(for: .seconds(5)); return nil }
            let first = await g.next() ?? nil
            g.cancelAll()
            return first
        }
    }
}

@Suite struct GuardClientTests {
    @Test func everyAppMessageReachesTheGuard() async {
        let g = PipeGuard()
        for m in allAppMessages {
            #expect(g.client.send(m))
            #expect(await g.heard() == m)
        }
    }

    @Test func everyGuardMessageReachesTheApp() async throws {
        let g = PipeGuard()
        var it = g.client.events.makeAsyncIterator()
        for m in allGuardMessages {
            try g.say(m)
            let e = await it.next()
            #expect(e == .message(m))
        }
    }

    @Test func aLineSplitAcrossWritesStillArrives() async throws {
        let g = PipeGuard()
        var it = g.client.events.makeAsyncIterator()
        try g.raw(#"{"t":"say","te"#)
        try await Task.sleep(for: .milliseconds(50))
        try g.raw("xt\":\"hi\"}\n")
        #expect(await it.next() == .message(.say("hi")))
    }

    @Test func malformedAndUnknownLinesDoNotEndTheStream() async throws {
        let g = PipeGuard()
        var it = g.client.events.makeAsyncIterator()
        try g.raw("not json\n")
        try g.raw(#"{"t":"step","n":1}"# + "\n")
        try g.raw(#"{"t":"telemetry"}"# + "\n")
        try g.say(.say("still here"))
        #expect(await it.next() == .malformed("not json"))
        #expect(await it.next() == .malformed(#"{"t":"step","n":1}"#))
        #expect(await it.next() == .message(.unknown("telemetry")))
        #expect(await it.next() == .message(.say("still here")))
    }

    @Test func guardHangUpYieldsClosedAndSendFailsAfterClose() async {
        let g = PipeGuard()
        var it = g.client.events.makeAsyncIterator()
        g.hangUp()
        #expect(await it.next() == .closed)
        g.client.close()
        #expect(g.client.send(.pause) == false)
    }

    @Test func spawnedChildSpeaksTheProtocolOverRealPipes() async throws {
        // /bin/cat echoes every line back, so the app's "pause" returns as a guard line of an unknown type
        // and the app's confirm returns as a guard confirm that lacks its "what" field.
        let c = try GuardClient.spawn(executable: URL(fileURLWithPath: "/bin/cat"), arguments: [], environment: [:])
        defer { c.close() }
        #expect(c.isRunning)
        var it = c.events.makeAsyncIterator()
        #expect(c.send(.pause))
        #expect(await it.next() == .message(.unknown("pause")))
        #expect(c.send(.confirm(id: "c9", ok: true)))
        #expect(await it.next() == .malformed(#"{"id":"c9","ok":true,"t":"confirm"}"#))
        c.close()
        #expect(await it.next() == .closed)
    }
}

@Suite struct EngineProcessTests {
    @Test func killIsImmediateAndRespawnGivesANewPid() throws {
        let e = EngineProcess(executable: URL(fileURLWithPath: "/bin/sleep"), arguments: ["30"], environment: [:])
        let first = try e.start()
        #expect(e.pid == first)
        #expect(kill(first, 0) == 0)
        let t0 = ContinuousClock.now
        e.kill()
        let took = ContinuousClock.now - t0
        #expect(took < .milliseconds(100))
        #expect(e.pid == nil)
        #expect(kill(first, 0) == -1)
        let second = try e.killAndRespawn()
        #expect(second != first)
        #expect(kill(second, 0) == 0)
        e.kill()
        #expect(kill(second, 0) == -1)
    }
}

@Suite struct SupportDirectoryTests {
    @Test func directoryIsPrivate() throws {
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("tandem-test-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: tmp) }
        try SupportDirectory.ensure(tmp)
        let mode = try FileManager.default.attributesOfItem(atPath: tmp.path)[.posixPermissions] as? Int
        #expect(mode == 0o700)
        #expect(SupportDirectory.engineSocket(tmp) == tmp.appendingPathComponent("engine.sock").path)
    }
}
