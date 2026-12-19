import AppKit
import CoreGraphics
import Foundation
import SwiftUI
import Testing
import TandemCore
@testable import Tandem

private func cgKey(_ code: CGKeyCode, tag: Int64 = 0) throws -> CGEvent {
    let e = try #require(CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true))
    if tag != 0 { e.setIntegerValueField(.eventSourceUserData, value: tag) }
    return e
}

@MainActor
@Suite struct InputTapTests {
    @Test func cgEventReducesToObservedInput() throws {
        let e = try cgKey(53)
        let o = try #require(UserInputTap.observe(.keyDown, e, time: 1.5) { _, _ in 123 })
        #expect(o.kind == .keyDown && o.keyCode == 53 && o.userData == 0 && o.time == 1.5 && o.targetPid == 123)
    }

    @Test func engineTaggedEventIsIgnoredByTheTap() throws {
        let tap = UserInputTap()
        tap.session = { SessionContext(busy: true, appPid: 50) }
        var seen: [InputArbiter.Decision] = []
        tap.onDecision = { d, _ in seen.append(d) }
        let tagged = try cgKey(53, tag: EngineTag.userData)
        for t in [0.0, 0.2] {
            let o = try #require(UserInputTap.observe(.keyDown, tagged, time: t) { _, _ in 50 })
            #expect(o.isOurs)
            #expect(tap.handle(o) == .ignore)
        }
        #expect(seen.isEmpty)
        // the same events untagged: first Esc pauses (input to the session app), the second kills
        let plain = try cgKey(53)
        let a = try #require(UserInputTap.observe(.keyDown, plain, time: 5.0) { _, _ in 50 })
        let b = try #require(UserInputTap.observe(.keyDown, plain, time: 5.4) { _, _ in 50 })
        #expect(tap.handle(a) == .pause)
        #expect(tap.handle(b) == .killAll)
        #expect(seen == [.pause, .killAll])
    }

    @Test func rightOptionFlagsChangeIsPushToTalk() throws {
        let tap = UserInputTap()
        let down = try #require(CGEvent(keyboardEventSource: nil, virtualKey: 61, keyDown: true))
        down.type = .flagsChanged
        down.flags = CGEventFlags(rawValue: Keys.rightOptionDeviceMask | 0x80000)
        let up = try #require(CGEvent(keyboardEventSource: nil, virtualKey: 61, keyDown: false))
        up.type = .flagsChanged
        up.flags = []
        let d = try #require(UserInputTap.observe(.flagsChanged, down, time: 0) { _, _ in nil })
        let u = try #require(UserInputTap.observe(.flagsChanged, up, time: 0.4) { _, _ in nil })
        #expect(d.keyCode == 61)
        #expect(tap.handle(d) == .pttDown)
        #expect(tap.handle(u) == .pttUp)
    }

    @Test func pointerOwnerIsTheFrontmostNormalWindowUnderIt() {
        func win(_ pid: Int32, layer: Int, _ x: Double, _ y: Double, _ w: Double, _ h: Double, alpha: Double = 1) -> [String: Any] {
            [kCGWindowOwnerPID as String: pid, kCGWindowLayer as String: layer, kCGWindowAlpha as String: alpha,
             kCGWindowBounds as String: ["X": x, "Y": y, "Width": w, "Height": h]]
        }
        let windows = [
            win(900, layer: 25, 0, 0, 2000, 40),             // menu bar layer
            win(7, layer: 0, 100, 100, 50, 50),             // our own overlay
            win(31, layer: 0, 0, 0, 400, 400),              // frontmost app window
            win(32, layer: 0, 0, 0, 2000, 2000),            // behind it
        ]
        #expect(WindowHit.pid(at: CGPoint(x: 120, y: 120), windows: windows, excluding: 7) == 31)
        #expect(WindowHit.pid(at: CGPoint(x: 1500, y: 1500), windows: windows, excluding: 7) == 32)
        #expect(WindowHit.pid(at: CGPoint(x: 1500, y: 1500), windows: [], excluding: 7) == nil)
        #expect(WindowHit.pid(at: CGPoint(x: 10, y: 10), windows: [win(40, layer: 0, 0, 0, 100, 100, alpha: 0)], excluding: 7) == nil)
    }

    @Test func pillViewsRenderToPixels() throws {
        let now = Date()
        let views: [(String, AnyView)] = [
            ("label", AnyView(LabelPill(state: .working, text: "click \"7\"", onStop: {}))),
            ("paused", AnyView(LabelPill(state: .paused, text: "", onStop: {}))),
            ("confirm", AnyView(ConfirmPill(summary: "Send the email to Bob", deadline: now.addingTimeInterval(14), total: 20,
                                            onApprove: {}, onCancel: {}))),
            ("bubble", AnyView(SpeechBubble(text: "Which account, work or home?"))),
        ]
        for (name, v) in views {
            let r = ImageRenderer(content: v.environment(\.colorScheme, .light).padding(12))
            r.scale = 2
            let img = try #require(r.nsImage, "\(name) did not render")
            #expect(img.size.width > 40 && img.size.height > 20, "\(name) rendered empty")
            if let tiff = img.tiffRepresentation, let rep = NSBitmapImageRep(data: tiff),
               let png = rep.representation(using: .png, properties: [:]) {
                try png.write(to: URL(fileURLWithPath: "/tmp/tandem-m3-\(name).png"))
            }
        }
    }
}
