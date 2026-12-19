import Foundation
import Testing
@testable import TandemCore

let allAppMessages: [AppToGuard] = [
    .pttDown(tsNs: 111),
    .partial(text: "open calc", tsNs: 222),
    .final(text: "open Calculator", tsNs: 333),
    .text("7 plus 1 in Calculator", tsNs: 444),
    .pause,
    .resume,
    .kill(reason: "Esc pressed twice"),
    .confirm(id: "c1", ok: true),
    .confirm(id: "c2", ok: false),
]

let allGuardMessages: [GuardToApp] = [
    .stage(name: "digest", tsNs: 555),
    .step(n: 3, tool: "click", ms: 12.5, line: "click \"7\""),
    .confirm(id: "c1", what: "Send the email"),
    .say("Which account?"),
    .done(ok: true, receipt: "ok  7 plus 1\nread e4 \"8\""),
    .done(ok: false, receipt: "fail step 4/6"),
    .session(app: "Calculator", pid: 4242),
]

@Suite struct ProtocolTests {
    @Test func everyAppMessageRoundTrips() throws {
        for m in allAppMessages {
            let data = try JSONL.encode(m)
            #expect(data.last == 0x0A)
            #expect(data.dropLast().contains(0x0A) == false)
            #expect(try JSONL.decodeAppToGuard(data.dropLast()) == m)
        }
    }

    @Test func everyGuardMessageRoundTrips() throws {
        for m in allGuardMessages {
            let data = try JSONL.encode(m)
            #expect(data.dropLast().contains(0x0A) == false)
            #expect(try JSONL.decodeGuardToApp(data.dropLast()) == m)
        }
    }

    @Test func wireShapeIsStable() throws {
        #expect(String(decoding: try JSONL.encode(AppToGuard.confirm(id: "c1", ok: true)), as: UTF8.self)
            == "{\"id\":\"c1\",\"ok\":true,\"t\":\"confirm\"}\n")
        #expect(String(decoding: try JSONL.encode(AppToGuard.pttDown(tsNs: 5)), as: UTF8.self)
            == "{\"t\":\"ptt_down\",\"ts_ns\":5}\n")
        #expect(String(decoding: try JSONL.encode(GuardToApp.step(n: 1, tool: "click", ms: 2, line: "x")), as: UTF8.self)
            == "{\"line\":\"x\",\"ms\":2,\"n\":1,\"t\":\"step\",\"tool\":\"click\"}\n")
    }

    @Test func unknownGuardTypeIsKeptNotFatal() throws {
        #expect(try JSONL.decodeGuardToApp(Data(#"{"t":"telemetry","x":1}"#.utf8)) == .unknown("telemetry"))
    }

    @Test func missingFieldThrows() {
        #expect(throws: ProtocolError.self) { try JSONL.decodeGuardToApp(Data(#"{"t":"step","n":1}"#.utf8)) }
        #expect(throws: ProtocolError.self) { try JSONL.decodeAppToGuard(Data(#"{"t":"confirm","id":"c1"}"#.utf8)) }
        #expect(throws: ProtocolError.self) { try JSONL.decodeAppToGuard(Data(#"{"t":"nope"}"#.utf8)) }
    }

    @Test func lineBufferHandlesSplitAndJoinedChunks() {
        var b = LineBuffer()
        #expect(b.feed(Data("{\"t\":\"pa".utf8)).isEmpty)
        let lines = b.feed(Data("use\"}\n{\"t\":\"resume\"}\n{\"t\":".utf8))
        #expect(lines.map { String(decoding: $0, as: UTF8.self) } == [#"{"t":"pause"}"#, #"{"t":"resume"}"#])
        #expect(b.feed(Data("\"kill\"}\n\n".utf8)).count == 1)
    }
}
