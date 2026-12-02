// How Zipp looks on a phone: its greys, its one orange, Geist, and the few pieces every screen
// is built from (grouped cards, rows, buttons).

import CoreText
import SwiftUI
import UIKit

// MARK: - Colours

private func dynamic(_ dark: UInt32, _ light: UInt32, darkAlpha: CGFloat = 1, lightAlpha: CGFloat = 1) -> Color {
    func ui(_ hex: UInt32, _ alpha: CGFloat) -> UIColor {
        UIColor(red: CGFloat((hex >> 16) & 0xff) / 255, green: CGFloat((hex >> 8) & 0xff) / 255, blue: CGFloat(hex & 0xff) / 255, alpha: alpha)
    }
    return Color(UIColor { $0.userInterfaceStyle == .dark ? ui(dark, darkAlpha) : ui(light, lightAlpha) })
}

extension Color {
    /// The dark greys are pure grey, with no blue in them.
    static let zBackground = dynamic(0x0c0c0c, 0xf6f6f4)
    static let zCard = dynamic(0x161616, 0xffffff)
    static let zRaised = dynamic(0x1f1f1f, 0xefefec)
    static let zLine = dynamic(0xffffff, 0x000000, darkAlpha: 0.075, lightAlpha: 0.075)
    static let zText = dynamic(0xededed, 0x1a1a1c)
    static let zSecondary = dynamic(0x8c8c8c, 0x6b6b72)
    /// Chevrons and other marks that aren't read.
    static let zFaint = dynamic(0x5c5c5c, 0xa3a3a9)
    /// The icon's orange: progress, and the one main button on a screen.
    static let zOrange = dynamic(0xf97316, 0xea580c)
    static let zOrangeText = dynamic(0xfdba74, 0xc2410c)
    static let zOnOrange = dynamic(0x160c04, 0xffffff)
    static let zScrim = dynamic(0x000000, 0x141418, darkAlpha: 0.45, lightAlpha: 0.22)
}

// MARK: - Geist

enum Geist {
    /// Geist is built into the app (GeistVariable.ttf) and kept to this process.
    static let loaded: Bool = {
        if let url = Bundle.main.url(forResource: "GeistVariable", withExtension: "ttf") {
            CTFontManagerRegisterFontsForURL(url as CFURL, .process, nil)
        }
        return !UIFont.fontNames(forFamilyName: "Geist").isEmpty
    }()

    static func font(_ size: CGFloat, _ weight: CGFloat) -> UIFont {
        guard loaded else {
            return .systemFont(ofSize: size, weight: weight >= 600 ? .semibold : weight >= 500 ? .medium : .regular)
        }
        // 'wght', the variable font's weight axis.
        let axis = NSNumber(value: 0x7767_6874)
        let variation = UIFontDescriptor.AttributeName(rawValue: kCTFontVariationAttribute as String)
        let descriptor = UIFontDescriptor(fontAttributes: [.family: "Geist", variation: [axis: NSNumber(value: Double(weight))]])
        return UIFont(descriptor: descriptor, size: size)
    }
}

extension Font {
    /// Geist at `size` points and `weight` (400 regular, 500 medium, 600 semibold), growing
    /// with the person's text size up to half as large again.
    static func geist(_ size: CGFloat, _ weight: CGFloat = 400, relativeTo style: UIFont.TextStyle = .body) -> Font {
        let scaled = UIFontMetrics(forTextStyle: style).scaledFont(for: Geist.font(size, weight), maximumPointSize: size * 1.5)
        return Font(scaled as CTFont)
    }

    /// The check code: digits of one width.
    static func code(_ size: CGFloat) -> Font {
        .system(size: size, weight: .medium, design: .monospaced)
    }
}

// MARK: - Pieces

struct SectionHeader: View {
    let title: String
    var action: String?
    var run: (() -> Void)?

    var body: some View {
        HStack {
            Text(title)
            Spacer()
            if let action, let run {
                Button(action, action: run).buttonStyle(.plain)
            }
        }
        .font(.geist(13, relativeTo: .footnote))
        .foregroundStyle(Color.zSecondary)
        .padding(.horizontal, 22)
        .padding(.top, 22)
        .padding(.bottom, 7)
    }
}

/// A rounded group of rows with a hairline edge.
struct GroupCard<Content: View>: View {
    var inset: CGFloat = 14
    var fill: Color = .zCard
    var edge = true
    @ViewBuilder var content: Content

    var body: some View {
        VStack(spacing: 0) { content }
            .background(fill)
            .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
            .overlay {
                if edge {
                    RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(Color.zLine, lineWidth: 1)
                }
            }
            .padding(.horizontal, inset)
    }
}

struct GlyphTile: View {
    let glyph: Glyph
    var size: CGFloat = 32
    var fill: Color = .zRaised

    var body: some View {
        RoundedRectangle(cornerRadius: size * 0.28, style: .continuous)
            .fill(fill)
            .frame(width: size, height: size)
            .overlay(GlyphView(glyph: glyph, size: size * 0.56).foregroundStyle(Color.zText))
    }
}

/// A glyph, a title over a quieter line, and something at the end.
struct Row<Trailing: View>: View {
    let glyph: Glyph
    let title: String
    let subtitle: String
    var dim = false
    var height: CGFloat = 58
    var divider = false
    var tile: Color = .zRaised
    /// How many lines the quieter line may take: more than one for a reason something failed.
    var lines = 1
    @ViewBuilder var trailing: Trailing

    var body: some View {
        HStack(spacing: 12) {
            GlyphTile(glyph: glyph, fill: tile).opacity(dim ? 0.45 : 1)
            VStack(alignment: .leading, spacing: 1) {
                Text(title)
                    .font(.geist(15.5, 500))
                    .tracking(-0.15)
                    .foregroundStyle(Color.zText)
                    .opacity(dim ? 0.45 : 1)
                    .lineLimit(1)
                if !subtitle.isEmpty {
                    Text(subtitle)
                        .font(.geist(13, relativeTo: .footnote))
                        .foregroundStyle(Color.zSecondary)
                        .lineLimit(lines)
                        .multilineTextAlignment(.leading)
                }
            }
            Spacer(minLength: 8)
            trailing
        }
        .padding(.horizontal, 14)
        .padding(.vertical, lines > 1 ? 7 : 0)
        .frame(minHeight: height)
        .overlay(alignment: .top) {
            if divider {
                Rectangle().fill(Color.zLine).frame(height: 1).padding(.leading, 58)
            }
        }
        .contentShape(Rectangle())
    }
}

struct Chevron: View {
    var body: some View {
        GlyphView(glyph: .chevron, size: 14).foregroundStyle(Color.zFaint)
    }
}

struct Meta: View {
    let text: String
    var body: some View {
        Text(text).font(.geist(13, relativeTo: .footnote)).foregroundStyle(Color.zSecondary)
    }
}

/// A row that darkens a little while it's held.
struct RowPress: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label.background(configuration.isPressed ? Color.zRaised : Color.clear)
    }
}

struct RoundButton: View {
    let glyph: Glyph
    let label: String
    var fill: Color = .zRaised
    let run: () -> Void

    var body: some View {
        Button(action: run) {
            Circle().fill(fill).frame(width: 34, height: 34).overlay(GlyphView(glyph: glyph, size: 18).foregroundStyle(Color.zText))
        }
        .buttonStyle(Fade())
        .accessibilityLabel(label)
    }
}

struct Fade: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label.opacity(configuration.isPressed ? 0.6 : 1).animation(.easeOut(duration: 0.15), value: configuration.isPressed)
    }
}

/// The big buttons at the bottom of a sheet. Only one on a screen is `.main`.
struct BigButton: ButtonStyle {
    enum Kind { case main, second, plain }
    var kind: Kind = .second
    @Environment(\.isEnabled) private var enabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.geist(16, kind == .main ? 600 : 500))
            .foregroundStyle(kind == .main ? Color.zOnOrange : kind == .second ? Color.zText : Color.zSecondary)
            .frame(maxWidth: .infinity)
            .frame(height: kind == .plain ? 44 : 50)
            .background {
                if kind != .plain {
                    Capsule().fill(kind == .main ? Color.zOrange : Color.zRaised)
                }
            }
            .opacity(configuration.isPressed ? 0.7 : enabled ? 1 : 0.4)
            .animation(.easeOut(duration: 0.15), value: configuration.isPressed)
            .contentShape(Capsule())
    }
}

/// The handle at the top of a sheet and its padding.
struct SheetBody<Content: View>: View {
    @ViewBuilder var content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 0) { content }
            .padding(.horizontal, 18)
            .padding(.top, 26)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            .presentationDragIndicator(.visible)
            .presentationBackground(Color.zCard)
            .presentationCornerRadius(30)
    }
}

/// A short line that shows for a moment above the tab bar.
struct ToastView: View {
    @EnvironmentObject private var store: Store

    var body: some View {
        if let text = store.toast {
            Text(text)
                .font(.geist(14, 500, relativeTo: .subheadline))
                .foregroundStyle(Color.zText)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 16)
                .padding(.vertical, 11)
                .background(Capsule().fill(Color.zRaised))
                .overlay(Capsule().strokeBorder(Color.zLine, lineWidth: 1))
                .padding(.horizontal, 24)
                .padding(.bottom, 84)
                .transition(.opacity)
                .accessibilityAddTraits(.isStaticText)
        }
    }
}
