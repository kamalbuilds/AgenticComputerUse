import Testing
@testable import TandemCore

private func key(_ code: UInt16, at t: Double, pid: Int32? = nil, tag: Int64 = 0) -> ObservedInput {
    ObservedInput(kind: .keyDown, keyCode: code, userData: tag, time: t, targetPid: pid)
}

@Suite struct KillSwitchTests {
    @Test func escTwiceAtZeroAndPointNineKills() {
        var k = KillSwitch()
        #expect(k.onEscape(at: 0.0) == false)
        #expect(k.onEscape(at: 0.9) == true)
        #expect(k.stopped)
    }

    @Test func escTwiceAtOnePointOneDoesNotKill() {
        var k = KillSwitch()
        #expect(k.onEscape(at: 0.0) == false)
        #expect(k.onEscape(at: 1.1) == false)
        #expect(!k.stopped)
        // the second press starts a new window
        #expect(k.onEscape(at: 1.5) == true)
    }

    @Test func arbiterKillsOnTwoEscAtDefaultWindow() {
        var a = InputArbiter()
        let idle = SessionContext()
        #expect(a.observe(key(Keys.escape, at: 10.0), session: idle) == .ignore)
        #expect(a.observe(key(Keys.escape, at: 10.9), session: idle) == .killAll)
        var b = InputArbiter()
        #expect(b.observe(key(Keys.escape, at: 10.0), session: idle) == .ignore)
        #expect(b.observe(key(Keys.escape, at: 11.1), session: idle) == .ignore)
    }

    @Test func defaultWindowIsOneSecond() {
        #expect(KillSwitch().window == 1.0)
    }
}

@Suite struct InputArbiterTests {
    let session = SessionContext(busy: true, appPid: 4242)

    @Test func taggedInputIsIgnored() {
        var a = InputArbiter()
        let tag = EngineTag.userData
        // two tagged Escs never kill
        #expect(a.observe(key(Keys.escape, at: 0.0, pid: 4242, tag: tag), session: session) == .ignore)
        #expect(a.observe(key(Keys.escape, at: 0.5, pid: 4242, tag: tag), session: session) == .ignore)
        // a tagged key into the session app never pauses
        #expect(a.observe(key(0, at: 0.6, pid: 4242, tag: tag), session: session) == .ignore)
        // the same untagged key does
        #expect(a.observe(key(0, at: 0.7, pid: 4242), session: session) == .pause)
        // a tagged right Option never starts push to talk
        let ptt = ObservedInput(kind: .flagsChanged, keyCode: Keys.rightOption, userData: tag, time: 1, flags: Keys.rightOptionDeviceMask)
        #expect(a.observe(ptt, session: session) == .ignore)
        #expect(!a.pttHeld)
    }

    @Test func inputToAnotherAppDoesNotPause() {
        var a = InputArbiter()
        #expect(a.observe(key(0, at: 0, pid: 999), session: session) == .ignore)
        let click = ObservedInput(kind: .mouseDown, time: 1, targetPid: 999)
        #expect(a.observe(click, session: session) == .ignore)
        let scroll = ObservedInput(kind: .scroll, time: 2, targetPid: nil)
        #expect(a.observe(scroll, session: session) == .ignore)
    }

    @Test func inputToTheSessionAppPauses() {
        var a = InputArbiter()
        #expect(a.observe(key(0, at: 0, pid: 4242), session: session) == .pause)
        #expect(a.observe(ObservedInput(kind: .mouseDown, time: 1, targetPid: 4242), session: session) == .pause)
        #expect(a.observe(ObservedInput(kind: .scroll, time: 2, targetPid: 4242), session: session) == .pause)
        #expect(a.observe(ObservedInput(kind: .mouseDrag, time: 3, targetPid: 4242), session: session) == .pause)
        #expect(a.observe(ObservedInput(kind: .keyUp, keyCode: 0, time: 4, targetPid: 4242), session: session) == .ignore)
    }

    @Test func nothingPausesWhenIdleOrWithoutASessionApp() {
        var a = InputArbiter()
        #expect(a.observe(key(0, at: 0, pid: 4242), session: SessionContext(busy: false, appPid: 4242)) == .ignore)
        #expect(a.observe(key(0, at: 1, pid: 4242), session: SessionContext(busy: true, appPid: nil)) == .ignore)
        #expect(a.observe(key(0, at: 2, pid: nil), session: session) == .ignore)
    }

    @Test func mouseMotionPausesOnlyInABurst() {
        var a = InputArbiter()
        func move(_ t: Double) -> ObservedInput { ObservedInput(kind: .mouseMove, time: t, targetPid: 4242) }
        #expect(a.observe(move(0.00), session: session) == .ignore)
        #expect(a.observe(move(0.10), session: session) == .ignore)
        #expect(a.observe(move(0.20), session: session) == .pause)
        var b = InputArbiter()
        #expect(b.observe(move(0.0), session: session) == .ignore)
        #expect(b.observe(move(1.0), session: session) == .ignore)
        #expect(b.observe(move(2.0), session: session) == .ignore)
    }

    @Test func rightOptionIsPushToTalk() {
        var a = InputArbiter()
        func flags(_ f: UInt64, code: UInt16 = Keys.rightOption, at t: Double) -> ObservedInput {
            ObservedInput(kind: .flagsChanged, keyCode: code, time: t, flags: f)
        }
        let idle = SessionContext()
        #expect(a.observe(flags(Keys.rightOptionDeviceMask | 0x80000, at: 0), session: idle) == .pttDown)
        #expect(a.pttHeld)
        #expect(a.observe(flags(Keys.rightOptionDeviceMask | 0x80000, at: 0.1), session: idle) == .ignore)
        #expect(a.observe(flags(0, at: 0.5), session: idle) == .pttUp)
        #expect(!a.pttHeld)
        // left Option (keycode 58) is not push to talk
        #expect(a.observe(flags(0x20 | 0x80000, code: 58, at: 1), session: idle) == .ignore)
        // releasing right Option while left Option stays down still ends the key
        _ = a.observe(flags(Keys.rightOptionDeviceMask | 0x20 | 0x80000, at: 2), session: idle)
        #expect(a.observe(flags(0x20 | 0x80000, at: 2.5), session: idle) == .pttUp)
    }

    @Test func pushToTalkWorksWhileATaskRuns() {
        var a = InputArbiter()
        let down = ObservedInput(kind: .flagsChanged, keyCode: Keys.rightOption, time: 0, flags: Keys.rightOptionDeviceMask, targetPid: 4242)
        #expect(a.observe(down, session: session) == .pttDown)
    }
}

@Suite struct ProvenanceTests {
    @Test func onlyHardwareStateCountsAsOwner() {
        #expect(Provenance(stateID: 1, userData: 0) == .owner)
        #expect(Provenance(stateID: 0, userData: 0) == .injected)
        #expect(Provenance(stateID: -1, userData: 0) == .injected)
        #expect(Provenance(stateID: nil, userData: 0) == .injected)
        #expect(Provenance(stateID: 1, userData: EngineTag.userData) == .injected)
    }
}
