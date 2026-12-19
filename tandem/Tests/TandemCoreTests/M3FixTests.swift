import Testing
@testable import TandemCore

@Suite struct M3FixTests {
    @Test func confirmRaisesThePillWhenIdle() {
        var s = TaskState()
        s.apply(.confirm(id: "c1", what: "Send the email"), now: 0)
        #expect(s.state == .waiting && s.confirm?.id == "c1" && s.busy)
    }

    @Test func childrenGetBundleFlag() {
        let env = childEnvironment(base: ["PATH": "/bin"], socket: "/tmp/s", supportDir: "/tmp/d")
        #expect(env["OCU_BUNDLE"] == "1" && env["OCU_SOCKET"] == "/tmp/s" && env["PATH"] == "/bin")
    }

    @Test func emptyReleaseResumesTheGuard() {
        var s = TaskState()
        s.listening()
        #expect(s.cancelListening() == .resume)
        #expect(s.state == .idle)
        #expect(s.cancelListening() == nil)
    }
}
