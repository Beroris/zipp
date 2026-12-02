// Zipp's Live Activity: a transfer on the Lock Screen and in the Dynamic Island while it moves,
// and what arrived once it's done. The app starts and updates it (platforms/ios/swift).

import ActivityKit
import SwiftUI
import WidgetKit

@main
struct ZippWidgets: WidgetBundle {
    var body: some Widget {
        ZippTransferLive()
    }
}

private let orange = Color(red: 0.976, green: 0.451, blue: 0.086)

private struct Look {
    let a: ZippTransferAttributes
    let s: ZippTransferAttributes.ContentState

    var heading: String { a.incoming ? "From \(a.peer)" : "To \(a.peer)" }
    var percent: Int { Int((s.progress * 100).rounded(.down)) }
    var moving: Bool { s.phase == 0 || s.phase == 1 }
    var image: UIImage? { s.thumb.flatMap { UIImage(data: $0) } }
    var line: String {
        switch s.phase {
        case 2: return a.incoming ? "Arrived · tap to see them" : "Sent"
        case 3: return s.moved
        case 4: return "Paused · open Zipp to finish"
        default: return s.moved
        }
    }
}

/// Zipp's mark: an arrow on orange (down for arriving, up for sending).
private struct Mark: View {
    let incoming: Bool
    var size: CGFloat = 38
    var body: some View {
        RoundedRectangle(cornerRadius: size * 0.27, style: .continuous)
            .fill(LinearGradient(colors: [orange, Color(red: 0.918, green: 0.345, blue: 0.047)], startPoint: .top, endPoint: .bottom))
            .frame(width: size, height: size)
            .overlay(Image(systemName: incoming ? "arrow.down" : "arrow.up").font(.system(size: size * 0.5, weight: .semibold)).foregroundStyle(.white))
    }
}

private struct Thumb: View {
    let image: UIImage
    var size: CGFloat = 38
    var body: some View {
        Image(uiImage: image)
            .resizable()
            .aspectRatio(contentMode: .fill)
            .frame(width: size, height: size)
            .clipShape(RoundedRectangle(cornerRadius: size * 0.24, style: .continuous))
    }
}

private struct Ring: View {
    let progress: Double
    var size: CGFloat = 20
    var body: some View {
        ZStack {
            Circle().stroke(Color.white.opacity(0.22), lineWidth: 3)
            Circle().trim(from: 0, to: max(0.02, progress)).stroke(Color.white, style: StrokeStyle(lineWidth: 3, lineCap: .round)).rotationEffect(.degrees(-90))
        }
        .frame(width: size, height: size)
    }
}

private struct Bar: View {
    let progress: Double
    var body: some View {
        GeometryReader { g in
            ZStack(alignment: .leading) {
                Capsule().fill(Color.primary.opacity(0.14))
                Capsule().fill(Color.primary).frame(width: max(6, g.size.width * progress))
            }
        }
        .frame(height: 6)
    }
}

private struct LockScreen: View {
    let l: Look
    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 11) {
                Mark(incoming: l.a.incoming)
                VStack(alignment: .leading, spacing: 1) {
                    Text(l.heading).font(.system(size: 15, weight: .semibold)).lineLimit(1)
                    Text(l.s.title).font(.system(size: 13)).foregroundStyle(.secondary).lineLimit(1)
                }
                Spacer(minLength: 8)
                if l.moving {
                    Text("\(l.percent)%").font(.system(size: 26)).monospacedDigit()
                } else if let image = l.image {
                    Thumb(image: image)
                }
            }
            if l.moving {
                Bar(progress: l.s.progress).padding(.top, 14)
                HStack {
                    Text(l.s.moved).lineLimit(1)
                    Spacer()
                    Text(l.s.left)
                }
                .font(.system(size: 12.5))
                .monospacedDigit()
                .foregroundStyle(.secondary)
                .padding(.top, 8)
            } else {
                HStack(spacing: 6) {
                    Image(systemName: l.s.phase == 2 ? "checkmark" : l.s.phase == 4 ? "pause.fill" : "exclamationmark.triangle")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(.primary)
                    Text(l.line).lineLimit(2)
                }
                .font(.system(size: 13))
                .foregroundStyle(.secondary)
                .padding(.top, 12)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 15)
    }
}

struct ZippTransferLive: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: ZippTransferAttributes.self) { context in
            LockScreen(l: Look(a: context.attributes, s: context.state))
        } dynamicIsland: { context in
            let l = Look(a: context.attributes, s: context.state)
            return DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    Group {
                        if let image = l.image {
                            Thumb(image: image, size: 44)
                        } else {
                            Mark(incoming: l.a.incoming, size: 44)
                        }
                    }
                    .padding(.leading, 4)
                }
                DynamicIslandExpandedRegion(.trailing) {
                    Group {
                        if l.moving {
                            Text("\(l.percent)%").font(.system(size: 26)).monospacedDigit()
                        } else {
                            Image(systemName: l.s.phase == 2 ? "checkmark.circle.fill" : l.s.phase == 4 ? "pause.circle.fill" : "exclamationmark.circle.fill")
                                .font(.system(size: 26))
                        }
                    }
                    .padding(.trailing, 4)
                }
                DynamicIslandExpandedRegion(.center) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(l.heading).font(.system(size: 15, weight: .semibold)).lineLimit(1)
                        Text(l.s.title).font(.system(size: 12.5)).foregroundStyle(.white.opacity(0.6)).lineLimit(1)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                DynamicIslandExpandedRegion(.bottom) {
                    VStack(spacing: 8) {
                        if l.moving {
                            Bar(progress: l.s.progress).environment(\.colorScheme, .dark)
                            HStack {
                                Text(l.s.moved).lineLimit(1)
                                Spacer()
                                Text(l.s.left)
                            }
                        } else {
                            Text(l.line).frame(maxWidth: .infinity, alignment: .leading).lineLimit(2)
                        }
                    }
                    .font(.system(size: 12))
                    .monospacedDigit()
                    .foregroundStyle(.white.opacity(0.6))
                    .padding(.horizontal, 4)
                    .padding(.top, 6)
                }
            } compactLeading: {
                if let image = l.image {
                    Thumb(image: image, size: 22).clipShape(Circle())
                } else {
                    Circle().fill(orange).frame(width: 22, height: 22)
                        .overlay(Image(systemName: l.a.incoming ? "arrow.down" : "arrow.up").font(.system(size: 11, weight: .bold)).foregroundStyle(.white))
                }
            } compactTrailing: {
                if l.moving {
                    Ring(progress: l.s.progress)
                } else {
                    Image(systemName: l.s.phase == 2 ? "checkmark" : l.s.phase == 4 ? "pause.fill" : "exclamationmark")
                        .font(.system(size: 13, weight: .bold))
                        .foregroundStyle(l.s.phase == 2 ? orange : .white)
                }
            } minimal: {
                if l.moving {
                    Ring(progress: l.s.progress)
                } else {
                    Image(systemName: l.s.phase == 2 ? "checkmark" : "exclamationmark").font(.system(size: 12, weight: .bold)).foregroundStyle(orange)
                }
            }
            .keylineTint(orange)
        }
    }
}
