import AppKit
import Darwin
import Foundation
import TandemCore
import TandemVoice

/// Where the bundled children live: next to this executable (Tandem.app/Contents/MacOS), or TANDEM_BIN_DIR in a dev tree.
enum Siblings {
    static var dir: URL? {
        if let d = ProcessInfo.processInfo.environment["TANDEM_BIN_DIR"] { return URL(fileURLWithPath: d, isDirectory: true) }
        return Bundle.main.executableURL?.deletingLastPathComponent()
    }

    static func url(_ name: String) -> URL? {
        guard let u = dir?.appendingPathComponent(name), FileManager.default.isExecutableFile(atPath: u.path) else { return nil }
        return u
    }
}

/// Owns the guard child, the engine child, the tap and the overlay, and routes between them.
@MainActor
final class TandemController {
    private(set) var task = TaskState()
    private let model = PillModel()
    private lazy var overlay = OverlayController(model: model)
    private let bar = CommandBarController()
    private let tap = UserInputTap()
    private let hotKey = GlobalHotKey()
    private var client: GuardClient?
    private var engine: EngineProcess?
    private var eventTask: Task<Void, Never>?
    private var confirmTimer: Timer?
    private var clearWork: DispatchWorkItem?
    private(set) var startupNote = "Starting"

    /// Set by the voice lane: called with true on push to talk down and false on up. While nil, releasing the key
    /// with nothing said simply ends the listening state.
    var onPushToTalk: ((Bool) -> Void)?
    var onStatusChange: ((String) -> Void)?

    var now: Double { Double(uptimeNanos()) / 1e9 }

    func start() {
        model.onStop = { [weak self] in self?.stopTask("Stopped") }
        model.onResume = { [weak self] in self?.resume() }
        model.onAnswer = { [weak self] id, ok in self?.answerConfirm(id: id, ok: ok) }
        bar.onSubmit = { [weak self] line in self?.submit(text: line) }
        tap.session = { [weak self] in self?.task.context ?? SessionContext() }
        tap.onDecision = { [weak self] d, _ in self?.handle(decision: d) }

        var notes: [String] = []
        if !tap.start() { notes.append(tap.error ?? "input tap off") }
        if !hotKey.register(action: { [weak self] in self?.bar.toggle() }) { notes.append("command bar hotkey unavailable") }
        notes.append(contentsOf: launchChildren())
        startupNote = notes.isEmpty ? "Ready" : notes.joined(separator: "; ")
        onStatusChange?(startupNote)

        confirmTimer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.tickConfirms() }
        }
    }

    func shutdown() {
        tap.stop()
        eventTask?.cancel()
        client?.close()
        engine?.kill()
    }

    // MARK: children

    /// Start the engine on its private socket and the guard in agent mode. Returns what could not start.
    private func launchChildren() -> [String] {
        var problems: [String] = []
        do {
            let dir = try SupportDirectory.ensure()
            let env = childEnvironment(base: ProcessInfo.processInfo.environment,
                                       socket: SupportDirectory.engineSocket(dir), supportDir: dir.path)
            if let e = Siblings.url("opencomputeruse") {
                let proc = EngineProcess(executable: e, environment: env)
                try proc.start()
                engine = proc
            } else {
                problems.append("opencomputeruse not found next to Tandem")
            }
            if let g = Siblings.url("ocu-guard") {
                let c = try GuardClient.spawn(executable: g, environment: env)
                client = c
                eventTask = Task { [weak self] in
                    for await e in c.events { self?.handle(guardEvent: e) }
                }
            } else {
                problems.append("ocu-guard not found next to Tandem")
            }
        } catch {
            problems.append("could not start children: \(error.localizedDescription)")
        }
        return problems
    }

    // MARK: guard -> app

    private func handle(guardEvent e: GuardEvent) {
        switch e {
        case .message(let m):
            let before = task.confirm?.id
            task.apply(m, now: now)
            if let c = task.confirm, c.id != before {
                model.confirmDeadline = Date(timeIntervalSinceNow: ConfirmQueue.timeout)
            }
            if case .done = m { scheduleClear(after: 4) }
            render()
        case .malformed(let line):
            FileHandle.standardError.write(Data("tandem: malformed guard line: \(line.prefix(200))\n".utf8))
        case .closed:
            _ = task.killed(reason: "Guard stopped")
            client = nil
            onStatusChange?("Guard stopped")
            scheduleClear(after: 6)
            render()
        }
    }

    // MARK: input

    private func handle(decision d: InputArbiter.Decision) {
        switch d {
        case .ignore:
            break
        case .pttDown:
            clearWork?.cancel()
            task.listening()
            client?.send(.pttDown(tsNs: uptimeNanos()))
            onPushToTalk?(true)
        case .pttUp:
            if let hook = onPushToTalk { hook(false) } else if let r = task.cancelListening() { client?.send(r) }
        case .pause:
            guard task.busy, task.state != .paused else { break }
            client?.send(.pause)
            task.paused()
        case .killAll:
            guard task.busy else { break }
            stopTask("Esc pressed twice")
        }
        render()
    }

    /// Stop everything: kill the engine first (no input can post from a dead process), then tell the guard.
    func stopTask(_ reason: String) {
        engine?.kill()
        client?.send(.kill(reason: reason))
        for denial in task.killed(reason: reason) { client?.send(denial) }
        tap.resetKillSwitch()
        scheduleClear(after: 4)
        render()
        if let e = engine {
            Task.detached { _ = try? e.start() }
        }
    }

    func resume() {
        guard task.state == .paused else { return }
        client?.send(.resume)
        task.resumed()
        render()
    }

    /// A voice final or a typed line: both reach the guard as the same utterance event.
    func submit(text: String) {
        send(utterance: text, .text(text, tsNs: uptimeNanos()))
    }

    func submit(final text: String) {
        send(utterance: text, .final(text: text, tsNs: uptimeNanos()))
    }

    func submit(partial text: String) {
        client?.send(.partial(text: text, tsNs: uptimeNanos()))
    }

    private func send(utterance: String, _ m: AppToGuard) {
        clearWork?.cancel()
        if utterance.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            if let r = task.cancelListening() { client?.send(r) }
            render()
            return
        }
        guard let c = client, c.send(m) else {
            _ = task.killed(reason: "Guard is not running")
            scheduleClear(after: 4)
            render()
            return
        }
        task.submitted(utterance)
        render()
    }

    // MARK: confirms

    /// The pill's Allow and Cancel. Counts only when the click or key came from the real keyboard or mouse.
    private func answerConfirm(id: String, ok: Bool) {
        let cg = NSApp.currentEvent?.cgEvent
        let who = Provenance(stateID: cg?.getIntegerValueField(.eventSourceStateID),
                             userData: cg?.getIntegerValueField(.eventSourceUserData) ?? 0)
        if let reply = task.answerConfirm(id: id, ok: ok, by: who) { client?.send(reply) }
        render()
    }

    private func tickConfirms() {
        let denied = task.expireConfirms(now: now)
        guard !denied.isEmpty else { return }
        for d in denied { client?.send(d) }
        render()
    }

    // MARK: display

    private func scheduleClear(after seconds: Double) {
        clearWork?.cancel()
        let w = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self, !self.task.busy else { return }
                self.task.clear()
                self.render()
            }
        }
        clearWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds, execute: w)
    }

    private func render() {
        model.state = task.state
        model.text = task.text
        model.bubble = task.bubble
        model.confirm = task.confirm
        overlay.refresh()
    }

    func toggleCommandBar() { bar.toggle() }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    let controller = TandemController()
    private var item: NSStatusItem?
    private let statusLine = NSMenuItem(title: "Starting", action: nil, keyEquivalent: "")

    func applicationDidFinishLaunching(_ note: Notification) {
        NSApp.setActivationPolicy(.accessory)
        let it = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        it.button?.image = NSImage(systemSymbolName: "sparkle", accessibilityDescription: "Tandem")
        let menu = NSMenu()
        statusLine.isEnabled = false
        menu.addItem(statusLine)
        menu.addItem(.separator())
        menu.addItem(item("Command bar", #selector(openBar)))
        menu.addItem(item("Resume task", #selector(resumeTask)))
        menu.addItem(item("Stop task", #selector(stopTask)))
        menu.addItem(.separator())
        let quit = NSMenuItem(title: "Quit Tandem", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        menu.addItem(quit)
        it.menu = menu
        item = it
        controller.onStatusChange = { [weak self] s in self?.statusLine.title = s }
        controller.start()
        statusLine.title = controller.startupNote
    }

    func applicationWillTerminate(_ note: Notification) { controller.shutdown() }

    private func item(_ title: String, _ action: Selector) -> NSMenuItem {
        let i = NSMenuItem(title: title, action: action, keyEquivalent: "")
        i.target = self
        return i
    }

    @objc private func openBar() { controller.toggleCommandBar() }
    @objc private func resumeTask() { controller.resume() }
    @objc private func stopTask() { controller.stopTask("Stopped") }
}

@main
enum TandemMain {
    static func main() {
        // Upstream launch_agent runs `open -g -a Tandem --args agent --background`; this bundle's engine is the
        // sibling opencomputeruse, so become it with the same arguments.
        let args = CommandLine.arguments
        if args.count > 1, args[1] == "agent" {
            guard let engine = Siblings.url("opencomputeruse") else {
                FileHandle.standardError.write(Data("tandem: opencomputeruse not found next to Tandem\n".utf8))
                exit(1)
            }
            var argv: [UnsafeMutablePointer<CChar>?] = ([engine.path] + args.dropFirst()).map { strdup($0) } + [nil]
            execv(engine.path, &argv)
            FileHandle.standardError.write(Data("tandem: exec failed: \(String(cString: strerror(errno)))\n".utf8))
            exit(1)
        }
        MainActor.assumeIsolated {
            let app = NSApplication.shared
            let delegate = AppDelegate()
            app.delegate = delegate
            app.run()
        }
    }
}
