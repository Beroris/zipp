// Zipp's own line icons, drawn on a 24-point grid with one stroke width, so every glyph in the
// app is from the same hand.

import SwiftUI
import UIKit

enum Glyph {
    case desktop, laptop, phone, tablet
    case devices, activity, settings
    case plus, close, chevron, check
    case photos, file, camera, folder, web, archive, video
    case scan, retry, share, save
}

extension Glyph {
    /// The glyph for a kind of device, as the engine names it.
    static func device(_ kind: String) -> Glyph {
        switch kind {
        case "laptop": return .laptop
        case "phone": return .phone
        case "tablet": return .tablet
        default: return .desktop
        }
    }

    /// The glyph for something sent or received, by what it is.
    static func item(title: String, files: UInt64, photos: UInt64, videos: UInt64, link: Bool) -> Glyph {
        if link { return .web }
        if files > 0, photos + videos == files { return videos == files ? .video : .photos }
        if files > 1 { return .folder }
        switch (title as NSString).pathExtension.lowercased() {
        case "zip", "7z", "rar", "tar", "gz", "tgz", "xz", "bz2": return .archive
        case "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "dng": return .photos
        case "mov", "mp4", "m4v", "avi", "mkv", "webm", "3gp", "wmv": return .video
        default: return .file
        }
    }
}

struct GlyphShape: Shape {
    let glyph: Glyph

    func path(in rect: CGRect) -> Path {
        var p = Path()
        func box(_ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat, _ r: CGFloat) {
            p.addRoundedRect(in: CGRect(x: x, y: y, width: w, height: h), cornerSize: CGSize(width: r, height: r), style: .continuous)
        }
        func line(_ points: (CGFloat, CGFloat)...) {
            guard let first = points.first else { return }
            p.move(to: CGPoint(x: first.0, y: first.1))
            for q in points.dropFirst() {
                p.addLine(to: CGPoint(x: q.0, y: q.1))
            }
        }
        func circle(_ x: CGFloat, _ y: CGFloat, _ r: CGFloat) {
            p.addEllipse(in: CGRect(x: x - r, y: y - r, width: r * 2, height: r * 2))
        }
        /// A corner of the scan frame: from `a` round `corner` to `b`.
        func corner(_ a: (CGFloat, CGFloat), _ c: (CGFloat, CGFloat), _ b: (CGFloat, CGFloat)) {
            p.move(to: CGPoint(x: a.0, y: a.1))
            p.addArc(tangent1End: CGPoint(x: c.0, y: c.1), tangent2End: CGPoint(x: b.0, y: b.1), radius: 1.6)
            p.addLine(to: CGPoint(x: b.0, y: b.1))
        }
        switch glyph {
        case .desktop:
            box(3, 4.5, 18, 12, 2)
            line((9, 20), (15, 20))
            line((12, 16.5), (12, 20))
        case .laptop:
            box(5, 5.5, 14, 10, 1.6)
            line((3, 18.5), (21, 18.5))
        case .phone:
            box(7.5, 3, 9, 18, 2.2)
            line((11, 18), (13, 18))
        case .tablet:
            box(5, 3, 14, 18, 2)
            line((11, 18), (13, 18))
        case .devices:
            box(3, 5, 12, 9.5, 1.6)
            box(17, 9, 4.5, 10.5, 1.4)
            line((6, 18.5), (12, 18.5))
        case .activity:
            line((8, 4.5), (8, 19.5))
            line((4.5, 16), (8, 19.5), (11.5, 16))
            line((16, 19.5), (16, 4.5))
            line((12.5, 8), (16, 4.5), (19.5, 8))
        case .settings:
            line((4, 8), (13, 8))
            line((17, 8), (20, 8))
            line((4, 16), (7, 16))
            line((11, 16), (20, 16))
            circle(15, 8, 2)
            circle(9, 16, 2)
        case .plus:
            line((12, 5), (12, 19))
            line((5, 12), (19, 12))
        case .close:
            line((7, 7), (17, 17))
            line((17, 7), (7, 17))
        case .chevron:
            line((9, 5.5), (15.5, 12), (9, 18.5))
        case .check:
            line((5.5, 12.5), (10, 17), (18.5, 7.5))
        case .photos:
            box(4, 4, 7, 7, 1.6)
            box(13, 4, 7, 7, 1.6)
            box(4, 13, 7, 7, 1.6)
            box(13, 13, 7, 7, 1.6)
        case .file:
            line((13.5, 3.5), (6.5, 3.5), (6.5, 20.5), (17.5, 20.5), (17.5, 7.5), (13.5, 3.5), (13.5, 7.5), (17.5, 7.5))
        case .camera:
            box(3.5, 6.5, 17, 13, 3)
            circle(12, 13, 3.5)
            line((9, 6.5), (10, 4.5), (14, 4.5), (15, 6.5))
        case .folder:
            p.move(to: CGPoint(x: 3.5, y: 7))
            p.addArc(tangent1End: CGPoint(x: 3.5, y: 5.5), tangent2End: CGPoint(x: 5, y: 5.5), radius: 1.5)
            p.addLine(to: CGPoint(x: 9, y: 5.5))
            p.addLine(to: CGPoint(x: 11, y: 7.5))
            p.addLine(to: CGPoint(x: 19, y: 7.5))
            p.addArc(tangent1End: CGPoint(x: 20.5, y: 7.5), tangent2End: CGPoint(x: 20.5, y: 9), radius: 1.5)
            p.addLine(to: CGPoint(x: 20.5, y: 17.5))
            p.addArc(tangent1End: CGPoint(x: 20.5, y: 19), tangent2End: CGPoint(x: 19, y: 19), radius: 1.5)
            p.addLine(to: CGPoint(x: 5, y: 19))
            p.addArc(tangent1End: CGPoint(x: 3.5, y: 19), tangent2End: CGPoint(x: 3.5, y: 17.5), radius: 1.5)
            p.closeSubpath()
        case .web:
            circle(12, 12, 8.5)
            p.addEllipse(in: CGRect(x: 8.4, y: 3.5, width: 7.2, height: 17))
            line((3.5, 12), (20.5, 12))
        case .archive:
            box(6.5, 3.5, 11, 17, 1.2)
            line((12, 3.5), (12, 5.5))
            line((12, 7.5), (12, 9.5))
            line((12, 11.5), (12, 13.5))
        case .video:
            box(3.5, 6.5, 12, 11, 2.5)
            line((15.5, 10.5), (20.5, 7.5), (20.5, 16.5), (15.5, 13.5))
        case .scan:
            corner((4, 9), (4, 4), (9, 4))
            corner((15, 4), (20, 4), (20, 9))
            corner((20, 15), (20, 20), (15, 20))
            corner((9, 20), (4, 20), (4, 15))
        case .retry:
            p.addArc(center: CGPoint(x: 12, y: 12), radius: 7.5, startAngle: .degrees(-50), endAngle: .degrees(-100), clockwise: false)
            line((14.5, 2.5), (10.7, 4.6), (12.8, 8.4))
        case .share:
            line((12, 3.5), (12, 14.5))
            line((8, 7.5), (12, 3.5), (16, 7.5))
            line((6, 12), (6, 19.5), (18, 19.5), (18, 12))
        case .save:
            line((12, 4), (12, 15))
            line((8, 11), (12, 15), (16, 11))
            line((5, 19.5), (19, 19.5))
        }
        let scale = min(rect.width, rect.height) / 24
        return p.applying(CGAffineTransform(scaleX: scale, y: scale))
    }
}

struct GlyphView: View {
    let glyph: Glyph
    var size: CGFloat = 18

    var body: some View {
        GlyphShape(glyph: glyph)
            .stroke(style: StrokeStyle(lineWidth: max(1.2, size / 24 * 1.6), lineCap: .round, lineJoin: .round))
            .frame(width: size, height: size)
            .accessibilityHidden(true)
    }
}

/// The glyphs as images, for the system's tab bar, which only takes images.
@MainActor
enum TabIcon {
    static let devices = image(.devices)
    static let activity = image(.activity)
    static let settings = image(.settings)

    private static func image(_ glyph: Glyph) -> Image {
        let renderer = ImageRenderer(content: GlyphView(glyph: glyph, size: 25).foregroundStyle(.black).frame(width: 27, height: 27))
        renderer.scale = UIScreen.main.scale
        guard let ui = renderer.uiImage else { return Image(systemName: "circle") }
        return Image(uiImage: ui.withRenderingMode(.alwaysTemplate))
    }
}
