// Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), app/Sources/FreefallClient/UI/BuddyViews.swift at dc2e9f4. See third_party/freefall/LICENSE.
// Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), app/Sources/FreefallClient/UI/Theme.swift at dc2e9f4. See third_party/freefall/LICENSE.
import AppKit
import SwiftUI
import TandemCore

/// Design tokens for the pill, confirm and bubble.
enum Theme {
    static func dynamic(_ light: UInt32, _ dark: UInt32, la: CGFloat = 1, da: CGFloat = 1) -> Color {
        Color(nsColor: NSColor(name: nil) { app in
            let isDark = app.bestMatch(from: [.darkAqua, .vibrantDark, .accessibilityHighContrastDarkAqua]) != nil
            return isDark ? NSColor(hex: dark, alpha: da) : NSColor(hex: light, alpha: la)
        })
    }

    enum Palette {
        static let accent = dynamic(0xFF6233, 0xFF7246)
        static let sky = dynamic(0x5E9BFF, 0x7EAFFF)
        static let hold = dynamic(0xF2A600, 0xFFBB2E)
        static let stop = dynamic(0xE3365A, 0xFF5577)
        static let landed = dynamic(0x1FA971, 0x38C98B)
        static let ink = dynamic(0x15171C, 0xF3F4F7)
        static let ink2 = dynamic(0x5A606C, 0xA4A9B5)
        static let hairline = dynamic(0x15171C, 0xFFFFFF, la: 0.10, da: 0.09)
        static let hairlineStrong = dynamic(0x15171C, 0xFFFFFF, la: 0.16, da: 0.16)
        static let surface = dynamic(0xFFFFFF, 0x1D1F26)
        static let materialTint = dynamic(0xFFFFFF, 0x1E2028, la: 0.72, da: 0.78)
    }

    enum Typography {
        static let bubble = Font.system(size: 13.5, weight: .medium)
        static let label = Font.system(size: 12, weight: .semibold)
        static let callout = Font.system(size: 12)
        static let monoStrong = Font.system(size: 11, weight: .semibold, design: .monospaced)
        static let bar = Font.system(size: 17)
    }

    enum Radius {
        static let bubble: CGFloat = 14
    }

    enum Motion {
        static var reduce: Bool { NSWorkspace.shared.accessibilityDisplayShouldReduceMotion }
    }

    enum Accessibility {
        static var increaseContrast: Bool { NSWorkspace.shared.accessibilityDisplayShouldIncreaseContrast }
        static var reduceTransparency: Bool { NSWorkspace.shared.accessibilityDisplayShouldReduceTransparency }
    }
}

extension NSColor {
    convenience init(hex: UInt32, alpha: CGFloat = 1) {
        self.init(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
                  blue: CGFloat(hex & 0xFF) / 255, alpha: alpha)
    }
}

extension PillState {
    var dot: Color {
        switch self {
        case .waiting, .paused: return Theme.Palette.hold
        case .error: return Theme.Palette.stop
        case .done: return Theme.Palette.landed
        default: return Theme.Palette.accent
        }
    }
}

/// Material that honours Reduce Transparency and Increase Contrast.
struct FloatingSurface<S: Shape>: ViewModifier {
    let shape: S
    let material: Material
    func body(content: Content) -> some View {
        let solid = Theme.Accessibility.reduceTransparency || Theme.Accessibility.increaseContrast
        content
            .background {
                if solid {
                    shape.fill(Theme.Palette.surface)
                } else {
                    shape.fill(material).overlay(shape.fill(Theme.Palette.materialTint))
                }
            }
            .overlay(shape.stroke(Theme.Accessibility.increaseContrast ? Theme.Palette.ink.opacity(0.35) : Theme.Palette.hairline,
                                  lineWidth: Theme.Accessibility.increaseContrast ? 1 : 0.5))
            .shadow(color: .black.opacity(0.16), radius: 9, y: 6)
            .shadow(color: .black.opacity(0.10), radius: 1, y: 1)
    }
}

extension View {
    func floatingSurface<S: Shape>(_ shape: S, material: Material = .ultraThinMaterial) -> some View {
        modifier(FloatingSurface(shape: shape, material: material))
    }
}

/// Capsule: state dot, the running step or receipt, Stop (or Resume while paused).
struct LabelPill: View {
    let state: PillState
    let text: String
    var onStop: () -> Void
    var onResume: () -> Void = {}

    var body: some View {
        HStack(spacing: 7) {
            TimelineView(.animation(minimumInterval: 1.0 / 30, paused: state != .listening || Theme.Motion.reduce)) { ctx in
                let t = ctx.date.timeIntervalSinceReferenceDate
                Circle().fill(state.dot).frame(width: 6, height: 6)
                    .opacity(state == .listening && !Theme.Motion.reduce ? 0.55 + 0.45 * cos(2 * .pi * t / 1.2) : 1)
            }
            Text(text.isEmpty ? state.word : "\(state.word) · \(text)")
                .font(Theme.Typography.label)
                .foregroundStyle(Theme.Palette.ink)
                .lineLimit(1)
                .frame(maxWidth: 420, alignment: .leading)
            if state == .paused {
                Button("Resume", action: onResume)
                    .buttonStyle(PillTextButton(color: Theme.Palette.accent, filled: false))
            }
            if state != .done, state != .error, state != .idle {
                Button(action: onStop) {
                    ZStack {
                        Circle().fill(Theme.Palette.ink.opacity(0.10))
                        RoundedRectangle(cornerRadius: 1.5).fill(Theme.Palette.ink).frame(width: 7, height: 7)
                    }
                    .frame(width: 18, height: 18)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Stop task")
            }
        }
        .padding(.leading, 10)
        .padding(.trailing, 4)
        .frame(height: 26)
        .floatingSurface(Capsule(), material: .ultraThinMaterial)
        .fixedSize()
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Tandem, \(state.word) \(text)")
    }
}

/// Countdown ring, what is about to happen, Cancel and Now. Replaces the label pill. Only the owner's real
/// click or key counts; the controller refuses answers that carry no hardware event.
struct ConfirmPill: View {
    let summary: String
    let deadline: Date
    let total: Double
    var onApprove: () -> Void
    var onCancel: () -> Void

    var body: some View {
        TimelineView(.periodic(from: .now, by: 0.25)) { ctx in
            let remaining = max(0, deadline.timeIntervalSince(ctx.date))
            let secs = Int(remaining.rounded(.up))
            HStack(spacing: 8) {
                ZStack {
                    Circle().stroke(Theme.Palette.ink.opacity(0.12), lineWidth: 2.2)
                    Circle().trim(from: 0, to: total > 0 ? remaining / total : 0)
                        .stroke(Theme.Palette.hold, style: StrokeStyle(lineWidth: 2.2, lineCap: .round))
                        .rotationEffect(.degrees(-90))
                    Text("\(secs)").font(Theme.Typography.monoStrong).foregroundStyle(Theme.Palette.ink)
                }
                .frame(width: 22, height: 22)
                Text(summary).font(Theme.Typography.label).foregroundStyle(Theme.Palette.ink).lineLimit(1)
                    .frame(maxWidth: 360, alignment: .leading)
                Rectangle().fill(Theme.Palette.hairlineStrong).frame(width: 0.5, height: 18)
                Button("Cancel", action: onCancel)
                    .buttonStyle(PillTextButton(color: Theme.Palette.ink, filled: true))
                    .keyboardShortcut(.cancelAction)
                Button("Allow", action: onApprove)
                    .buttonStyle(PillTextButton(color: Theme.Palette.accent, filled: false))
                    .keyboardShortcut(.defaultAction)
            }
            .padding(.horizontal, 6)
            .frame(height: 34)
            .floatingSurface(Capsule(), material: .ultraThinMaterial)
            .fixedSize()
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Tandem wants to \(summary.lowercased()), denied in \(secs) seconds")
        }
    }
}

struct PillTextButton: ButtonStyle {
    let color: Color
    let filled: Bool
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Theme.Typography.label)
            .foregroundStyle(color)
            .padding(.horizontal, 9)
            .frame(height: 22)
            .background(Capsule().fill(filled ? Theme.Palette.ink.opacity(configuration.isPressed ? 0.14 : 0.07) : .clear))
            .contentShape(Capsule())
    }
}

/// Rounded bubble with a tail.
struct BubbleShape: Shape {
    var tailOnLeft: Bool
    func path(in r: CGRect) -> Path {
        let tail: CGFloat = 8
        let rect = CGRect(x: tailOnLeft ? r.minX + tail : r.minX, y: r.minY, width: r.width - tail, height: r.height)
        var p = Path(roundedRect: rect, cornerRadius: min(Theme.Radius.bubble, rect.height / 2), style: .continuous)
        let cy = r.midY
        if tailOnLeft {
            p.move(to: CGPoint(x: rect.minX + 1, y: cy - 5))
            p.addQuadCurve(to: CGPoint(x: r.minX, y: cy), control: CGPoint(x: rect.minX - 2, y: cy - 1))
            p.addQuadCurve(to: CGPoint(x: rect.minX + 1, y: cy + 5), control: CGPoint(x: rect.minX - 2, y: cy + 1))
        } else {
            p.move(to: CGPoint(x: rect.maxX - 1, y: cy - 5))
            p.addQuadCurve(to: CGPoint(x: r.maxX, y: cy), control: CGPoint(x: rect.maxX + 2, y: cy - 1))
            p.addQuadCurve(to: CGPoint(x: rect.maxX - 1, y: cy + 5), control: CGPoint(x: rect.maxX + 2, y: cy + 1))
        }
        return p
    }
}

/// A reply or question from the guard (`say`).
struct SpeechBubble: View {
    let text: String
    var tailOnLeft = true

    var body: some View {
        Text(text)
            .font(Theme.Typography.bubble)
            .foregroundStyle(Theme.Palette.ink)
            .lineLimit(4)
            .frame(maxWidth: 240 - 24, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
            .padding(.vertical, 9)
            .padding(.leading, 12 + (tailOnLeft ? 8 : 0))
            .padding(.trailing, 12 + (tailOnLeft ? 0 : 8))
            .floatingSurface(BubbleShape(tailOnLeft: tailOnLeft), material: .regularMaterial)
            .accessibilityLabel(text)
    }
}
