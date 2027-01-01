// Activity: what's moving now, then everything that finished, by day. Also the two sheets that
// come up by themselves: someone asking to send, and something that has arrived.

import QuickLook
import SwiftUI
import UIKit

struct ActivityScreen: View {
    @EnvironmentObject private var store: Store

    /// Finished things, grouped by the day they finished.
    private var days: [(name: String, entries: [Entry])] {
        var out: [(name: String, entries: [Entry])] = []
        for e in store.entries {
            let name = dayName(e.when)
            if out.last?.name == name {
                out[out.count - 1].entries.append(e)
            } else {
                out.append((name, [e]))
            }
        }
        return out
    }

    var body: some View {
        Screen(title: "Activity") {
            EmptyView()
        } content: {
            let live = store.live
            if live.isEmpty, store.entries.isEmpty {
                Text("Nothing has been sent or received yet. Pick a device on the Devices tab to send something.")
                    .font(.geist(14, relativeTo: .subheadline))
                    .foregroundStyle(Color.zSecondary)
                    .padding(.horizontal, 20)
                    .padding(.top, 10)
            }
            if !live.isEmpty {
                SectionHeader(title: "Now")
                VStack(spacing: 10) {
                    ForEach(live) { t in
                        LiveCard(transfer: t)
                    }
                }
            }
            ForEach(days, id: \.name) { day in
                SectionHeader(title: day.name)
                GroupCard {
                    ForEach(Array(day.entries.enumerated()), id: \.element.id) { i, e in
                        EntryRow(entry: e, divider: i > 0)
                    }
                }
            }
        }
    }
}

/// A transfer that's still going: what and who, a bar, and how far along.
private struct LiveCard: View {
    @EnvironmentObject private var store: Store
    let transfer: Transfer

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                let media = transfer.incoming ? store.media(of: transfer.id) : []
                if media.isEmpty {
                    GlyphTile(glyph: transfer.glyph, size: 46)
                } else {
                    Thumbs(urls: Array(media.suffix(3)), size: 46)
                }
                VStack(alignment: .leading, spacing: 1) {
                    Text(transfer.label).font(.geist(15.5, 500)).tracking(-0.15).foregroundStyle(Color.zText).lineLimit(1)
                    Text(transfer.peerLine).font(.geist(13, relativeTo: .footnote)).foregroundStyle(Color.zSecondary).lineLimit(1)
                }
                Spacer(minLength: 0)
            }
            ProgressView(value: transfer.progress)
                .progressViewStyle(Bar())
                .padding(.top, 12)
                .padding(.bottom, 9)
            HStack(alignment: .firstTextBaseline) {
                Text(transfer.status).lineLimit(2)
                Spacer(minLength: 12)
                if !transfer.left.isEmpty {
                    Text(transfer.left).monospacedDigit()
                }
                Button("Cancel") { store.cancel(transfer) }
                    .buttonStyle(.plain)
                    .foregroundStyle(Color.zText)
                    .padding(.leading, 6)
            }
            .font(.geist(13, relativeTo: .footnote))
            .foregroundStyle(Color.zSecondary)
        }
        .padding(14)
        .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(Color.zCard))
        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(Color.zLine, lineWidth: 1))
        .padding(.horizontal, 14)
        .accessibilityElement(children: .combine)
    }
}

/// A thin bar in the icon's orange.
private struct Bar: ProgressViewStyle {
    func makeBody(configuration: Configuration) -> some View {
        GeometryReader { box in
            ZStack(alignment: .leading) {
                Capsule().fill(Color.zLine)
                Capsule().fill(Color.zOrange).frame(width: max(4, box.size.width * (configuration.fractionCompleted ?? 0)))
            }
        }
        .frame(height: 4)
        .animation(.easeOut(duration: 0.25), value: configuration.fractionCompleted)
    }
}

/// Small previews of photos and videos, side by side.
struct Thumbs: View {
    let urls: [URL]
    var size: CGFloat = 46

    var body: some View {
        HStack(spacing: 6) {
            ForEach(urls, id: \.self) { url in
                Thumb(url: url).frame(width: size, height: size).clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            }
        }
    }
}

/// A preview of one photo or video, made off the main thread.
struct Thumb: View {
    let url: URL
    @State private var image: UIImage?

    var body: some View {
        // The picture fills the frame it's given and is cut to it: it doesn't set the size.
        Color.zRaised
            .overlay {
                if let image {
                    Image(uiImage: image).resizable().aspectRatio(contentMode: .fill)
                }
            }
            .clipped()
            .task(id: url) {
                let url = url
                image = await Task.detached(priority: .utility) {
                    cgThumbnail(url, video: Media.isVideo(url.path), px: 360).map { UIImage(cgImage: $0) }
                }.value
            }
            .accessibilityHidden(true)
    }
}

// MARK: - Someone wants to send

struct RequestSheet: View {
    @EnvironmentObject private var store: Store
    let request: Request

    private var headline: String {
        let what = request.files == 1 ? request.title : "\(request.files) files"
        return "\(request.peer) wants to send you \(what)"
    }

    var body: some View {
        SheetBody {
            HStack(alignment: .top, spacing: 12) {
                GlyphTile(glyph: .device(request.device), size: 44)
                Text(headline)
                    .font(.geist(19, 600, relativeTo: .title3))
                    .tracking(-0.3)
                    .foregroundStyle(Color.zText)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
            }

            GroupCard(inset: 0, fill: .zRaised, edge: false) {
                ForEach(Array(request.names.prefix(3).enumerated()), id: \.offset) { i, name in
                    Row(glyph: .item(title: name, files: 1, photos: 0, videos: 0, link: false), title: name, subtitle: "", height: 46, divider: i > 0, tile: .zCard) {
                        EmptyView()
                    }
                }
                Row(glyph: .folder, title: summary, subtitle: request.resumes ? "Carries on from where it stopped" : "", height: 46, divider: true, tile: .zCard) {
                    EmptyView()
                }
            }
            .padding(.top, 18)

            VStack(spacing: 6) {
                if let code = request.code {
                    Text(code)
                        .font(.code(30))
                        .foregroundStyle(Color.zText)
                        .accessibilityLabel("Code " + code.filter(\.isNumber).map(String.init).joined(separator: " "))
                } else {
                    Text("Update Zipp on \(request.peer)")
                        .font(.geist(15, 600, relativeTo: .body))
                        .foregroundStyle(Color.zText)
                        .multilineTextAlignment(.center)
                }
                Text(request.code == nil
                    ? "Its version has no code to compare, so it can't be added to your devices here. You can still accept this."
                    : "If it's yours and shows all 8 digits, choose \"It's mine\" and it won't ask again.")
                    .font(.geist(13, relativeTo: .footnote))
                    .foregroundStyle(Color.zSecondary)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity)
            .padding(.horizontal, 10)
            .padding(.top, 22)

            Spacer(minLength: 16)
            VStack(spacing: 10) {
                Button("Accept") { store.answer(request, accept: true) }.buttonStyle(BigButton(kind: .main))
                if request.code != nil {
                    Button("It's mine, accept") { store.answer(request, accept: true, mine: true) }.buttonStyle(BigButton(kind: .second))
                }
                Button("Decline") { store.answer(request, accept: false) }.buttonStyle(BigButton(kind: .plain))
            }
            .padding(.bottom, 8)
        }
        .presentationDetents([.height(600), .large])
        // Only once it's on screen does the sender show the code.
        .task(id: request.id) { Core.call("asking", ["id": request.id]) }
        // It has to be answered: swiping it away would leave the sender waiting.
        .interactiveDismissDisabled()
    }

    private var summary: String {
        let more = Int(request.files) - min(3, request.names.count)
        let count = more > 0 && request.names.count >= 3 ? "and \(more) more · " : ""
        return count + request.size + " in all"
    }

}

// MARK: - Something arrived

struct ArrivalSheet: View {
    @EnvironmentObject private var store: Store
    let id: UInt64
    @State private var preview: URL?
    @State private var saving = false

    private var transfer: Transfer? { store.transfer(id) }
    private var media: [URL] { store.media(of: id).filter { FileManager.default.fileExists(atPath: $0.path) } }
    private var files: [URL] { Received.files(transfer?.saved ?? []) }

    var body: some View {
        SheetBody {
            if let t = transfer {
                HStack(alignment: .top, spacing: 12) {
                    GlyphTile(glyph: t.glyph, size: 44)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(t.label)
                            .font(.geist(19, 600, relativeTo: .title3))
                            .tracking(-0.3)
                            .foregroundStyle(Color.zText)
                            .lineLimit(2)
                        Text([t.peerLine, t.status].filter { !$0.isEmpty }.joined(separator: " · "))
                            .font(.geist(13, relativeTo: .footnote))
                            .foregroundStyle(Color.zSecondary)
                    }
                    Spacer(minLength: 8)
                    RoundButton(glyph: .close, label: "Close") { store.sheet = nil }
                }

                let shots = media
                let saved = files
                if !shots.isEmpty {
                    let shown = Array(shots.prefix(6))
                    LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 6), count: 3), spacing: 6) {
                        ForEach(Array(shown.enumerated()), id: \.element) { i, url in
                            Button {
                                preview = url
                            } label: {
                                Thumb(url: url)
                                    .aspectRatio(1, contentMode: .fit)
                                    .overlay {
                                        if i == shown.count - 1, shots.count > shown.count {
                                            ZStack {
                                                Color.black.opacity(0.55)
                                                Text("+\(shots.count - shown.count + 1)").font(.geist(17, 600)).foregroundStyle(.white)
                                            }
                                        }
                                    }
                                    .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                            }
                            .buttonStyle(Fade())
                        }
                    }
                    .padding(.top, 18)
                }

                Spacer(minLength: 16)
                VStack(spacing: 10) {
                    if !shots.isEmpty {
                        Button(saving ? "Saving" : "Save to Photos") { save(shots) }
                            .buttonStyle(BigButton(kind: .main))
                            .disabled(saving)
                        if let first = saved.first {
                            Button("Open") { preview = first }.buttonStyle(BigButton(kind: .second))
                        }
                    } else if let first = saved.first {
                        Button("Open") { preview = first }.buttonStyle(BigButton(kind: .main))
                    }
                    if !saved.isEmpty {
                        ShareLink(items: saved) { Text("Share") }.buttonStyle(BigButton(kind: .second))
                    }
                    Button("Show in Files") {
                        Received.showInFiles(t.saved.first.map { ($0 as NSString).deletingLastPathComponent } ?? store.me.documents)
                    }
                    .buttonStyle(BigButton(kind: .plain))
                }
                .padding(.bottom, 8)
                .quickLookPreview($preview, in: saved.isEmpty ? shots : saved)
            }
        }
        .presentationDetents([.large])
    }

    private func save(_ urls: [URL]) {
        saving = true
        ZippKit.save(urls) { saved, failed, denied in
            saving = false
            if denied {
                store.say("Zipp isn't allowed to add to Photos. You can allow it in Settings.")
            } else if failed > 0 {
                store.say("Saved \(saved) to Photos. \(failed) couldn't be saved.")
            } else {
                store.sheet = nil
                store.say(saved == 1 ? "Saved to Photos" : "Saved \(saved) to Photos")
            }
        }
    }
}
