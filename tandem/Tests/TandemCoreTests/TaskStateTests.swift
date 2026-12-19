import Testing
@testable import TandemCore

@Suite struct TaskStateTests {
    @Test func typedTaskFlowsToReceipt() {
        var s = TaskState()
        s.submitted("7 plus 1 in Calculator")
        #expect(s.state == .thinking && s.busy)
        s.apply(.session(app: "Calculator", pid: 77), now: 0)
        #expect(s.context == SessionContext(busy: true, appPid: 77))
        s.apply(.step(n: 1, tool: "click", ms: 9, line: "click \"7\""), now: 0)
        #expect(s.state == .working && s.text == "click \"7\"")
        s.apply(.done(ok: true, receipt: "ok  7 plus 1  1 turn"), now: 1)
        #expect(s.state == .done && !s.busy && s.sessionPid == nil)
        #expect(s.text.hasPrefix("ok"))
    }

    @Test func failedReceiptIsAnError() {
        var s = TaskState()
        s.submitted("send it")
        s.apply(.done(ok: false, receipt: "fail step 4/6 click \"Send\": declined by user"), now: 0)
        #expect(s.state == .error)
    }

    @Test func onlyTheOwnerAnswersAConfirm() {
        var s = TaskState()
        s.submitted("email bob")
        s.apply(.confirm(id: "c1", what: "Send the email"), now: 0)
        #expect(s.state == .waiting && s.confirm?.id == "c1")
        #expect(s.answerConfirm(id: "c1", ok: true, by: .injected) == nil)
        #expect(s.confirm?.id == "c1")
        #expect(s.answerConfirm(id: "zzz", ok: true, by: .owner) == nil)
        #expect(s.answerConfirm(id: "c1", ok: true, by: .owner) == .confirm(id: "c1", ok: true))
        #expect(s.confirm == nil && s.state == .working)
    }

    @Test func noAnswerInTwentySecondsDenies() {
        var s = TaskState()
        s.submitted("email bob")
        s.apply(.confirm(id: "c1", what: "Send"), now: 100)
        #expect(s.expireConfirms(now: 119.9).isEmpty)
        #expect(s.expireConfirms(now: 120) == [.confirm(id: "c1", ok: false)])
        #expect(s.confirm == nil)
    }

    @Test func killDeniesWaitingConfirmsAndStops() {
        var s = TaskState()
        s.submitted("email bob")
        s.apply(.confirm(id: "c1", what: "Send"), now: 0)
        s.apply(.confirm(id: "c2", what: "Delete"), now: 0)
        let denials = s.killed(reason: "Esc pressed twice")
        #expect(denials == [.confirm(id: "c1", ok: false), .confirm(id: "c2", ok: false)])
        #expect(!s.busy && s.state == .error && s.confirm == nil)
    }

    @Test func guardChatterWhileIdleDoesNotWakeThePill() {
        var s = TaskState()
        s.apply(.step(n: 1, tool: "click", ms: 1, line: "x"), now: 0)
        s.apply(.confirm(id: "c1", what: "Send"), now: 0)
        #expect(s.state == .idle && s.confirm == nil)
    }

    @Test func pauseAndResume() {
        var s = TaskState()
        s.paused()
        #expect(s.state == .idle)
        s.submitted("x")
        s.paused()
        #expect(s.state == .paused)
        s.resumed()
        #expect(s.state == .working)
    }
}
