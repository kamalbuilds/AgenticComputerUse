// Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), app/Sources/FreefallClient/UI/Overlay.swift at dc2e9f4. See third_party/freefall/LICENSE.
import AppKit
import Carbon.HIToolbox
import Observation
import SwiftUI
import TandemCore

/// Borderless panel that never activates Tandem and stays out of screen capture, so no model that sees the
/// screen ever sees the pill. Sized to its content and parked under the menu bar.
final class OverlayPanel: NSPanel {
    init() {
        super.init(contentRect: NSRect(x: 0, y: 0, width: 10, height: 10), styleMask: [.borderless, .nonactivatingPanel],
                   backing: .buffered, defer: false)
        level = .statusBar
        isOpaque = false
        backgroundColor = .clear
        hasShadow = false
        isReleasedWhenClosed = false
        hidesOnDeactivate = false
        becomesKeyOnlyIfNeeded = true
        collectionBehavior = [.canJoinAllSpaces, .stationary, .fullScreenAuxiliary, .ignoresCycle]
        sharingType = .none
    }

    override var canBecomeKey: Bool { true }  // Return and Esc on the confirm pill
    override var canBecomeMain: Bool { false }
}

/// What the overlay draws. The controller owns it and the callbacks.
@MainActor @Observable
final class PillModel {
    var state: PillState = .idle
    var text = ""
    var bubble: String?
    var confirm: PendingConfirm?
    var confirmTotal = ConfirmQueue.timeout
    /// Wall-clock moment the visible confirm denies itself.
    var confirmDeadline = Date()
    @ObservationIgnored var onStop: () -> Void = {}
    @ObservationIgnored var onResume: () -> Void = {}
    @ObservationIgnored var onAnswer: (_ id: String, _ ok: Bool) -> Void = { _, _ in }

    var visible: Bool { state != .idle || confirm != nil || bubble != nil }
}

struct OverlayRootView: View {
    let model: PillModel

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let b = model.bubble { SpeechBubble(text: b) }
            if let c = model.confirm {
                ConfirmPill(summary: c.what, deadline: model.confirmDeadline, total: model.confirmTotal,
                            onApprove: { model.onAnswer(c.id, true) }, onCancel: { model.onAnswer(c.id, false) })
            } else if model.state != .idle {
                LabelPill(state: model.state, text: model.text, onStop: model.onStop, onResume: model.onResume)
            }
        }
        .padding(10)
    }
}

@MainActor
final class OverlayController {
    let model: PillModel
    private let panel = OverlayPanel()
    private let host: NSHostingView<OverlayRootView>

    init(model: PillModel) {
        self.model = model
        host = NSHostingView(rootView: OverlayRootView(model: model))
        host.sizingOptions = []
        panel.contentView = host
    }

    /// Resize to the content, park top center, show or hide.
    func refresh() {
        guard model.visible else {
            panel.orderOut(nil)
            return
        }
        host.layoutSubtreeIfNeeded()
        let size = host.fittingSize
        guard let screen = NSScreen.main ?? NSScreen.screens.first else { return }
        let f = screen.visibleFrame
        let origin = NSPoint(x: f.midX - size.width / 2, y: f.maxY - size.height - 4)
        panel.setFrame(NSRect(origin: origin, size: size), display: true)
        panel.orderFrontRegardless()
    }
}

// MARK: - Typed command bar

@MainActor @Observable
final class CommandBarModel {
    var line = ""
}

struct CommandBarView: View {
    @Bindable var model: CommandBarModel
    var onSubmit: (String) -> Void
    var onCancel: () -> Void
    @FocusState private var focused: Bool

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "sparkle").foregroundStyle(Theme.Palette.accent)
            TextField("Tell Tandem what to do", text: $model.line)
                .textFieldStyle(.plain)
                .font(Theme.Typography.bar)
                .focused($focused)
                .onSubmit {
                    let t = model.line.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !t.isEmpty { onSubmit(t) }
                }
                .onExitCommand(perform: onCancel)
        }
        .padding(.horizontal, 14)
        .frame(width: 520, height: 44)
        .floatingSurface(Capsule(), material: .regularMaterial)
        .padding(12)
        .onAppear { focused = true }
    }
}

/// One-line command bar on a global hotkey. Enter sends the line as a `text` utterance.
@MainActor
final class CommandBarController {
    private let model = CommandBarModel()
    private let panel = OverlayPanel()
    var onSubmit: (String) -> Void = { _ in }

    init() {
        let host = NSHostingView(rootView: CommandBarView(model: model, onSubmit: { [weak self] line in
            self?.hide()
            self?.onSubmit(line)
        }, onCancel: { [weak self] in self?.hide() }))
        panel.contentView = host
        host.layoutSubtreeIfNeeded()
        panel.setContentSize(host.fittingSize)
        panel.level = .popUpMenu
        panel.becomesKeyOnlyIfNeeded = false
    }

    var isVisible: Bool { panel.isVisible }

    func toggle() { isVisible ? hide() : show() }

    func show() {
        model.line = ""
        guard let screen = NSScreen.main ?? NSScreen.screens.first else { return }
        let f = screen.visibleFrame
        let s = panel.frame.size
        panel.setFrameOrigin(NSPoint(x: f.midX - s.width / 2, y: f.maxY - f.height * 0.28 - s.height / 2))
        panel.makeKeyAndOrderFront(nil)
    }

    func hide() { panel.orderOut(nil) }
}

/// Control + Option + Space, registered with Carbon: needs no permission.
@MainActor
final class GlobalHotKey {
    private var ref: EventHotKeyRef?
    private static var action: (@MainActor () -> Void)?

    func register(keyCode: UInt32 = UInt32(kVK_Space), modifiers: UInt32 = UInt32(controlKey | optionKey),
                  action: @escaping @MainActor () -> Void) -> Bool {
        Self.action = action
        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        let handler: EventHandlerUPP = { _, _, _ in
            DispatchQueue.main.async { MainActor.assumeIsolated { GlobalHotKey.action?() } }
            return noErr
        }
        guard InstallEventHandler(GetApplicationEventTarget(), handler, 1, &spec, nil, nil) == noErr else { return false }
        let id = EventHotKeyID(signature: OSType(0x544E_4452), id: 1)  // 'TNDR'
        return RegisterEventHotKey(keyCode, modifiers, id, GetApplicationEventTarget(), 0, &ref) == noErr
    }
}
