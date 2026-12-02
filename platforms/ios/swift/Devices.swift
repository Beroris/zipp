// Home: your own devices first, then anything else nearby, then what moved lately. Tapping a
// device asks what to send it.

import SwiftUI
import UIKit

struct DevicesScreen: View {
    @EnvironmentObject private var store: Store

    private var mine: [Device] { store.devices.filter(\.trusted) }
    private var nearby: [Device] { store.devices.filter { !$0.trusted && $0.online } }

    private var receiving: String {
        switch store.me.receive {
        case "off": return "Not receiving"
        case "mine": return "Receiving from your devices as \(store.me.name)"
        default: return "Receiving as \(store.me.name)"
        }
    }

    var body: some View {
        Screen(title: "Zipp") {
            RoundButton(glyph: .plus, label: "Add a device") { store.sheet = .add }
        } content: {
            Text(receiving)
                .font(.geist(13.5, relativeTo: .subheadline))
                .foregroundStyle(Color.zSecondary)
                .padding(.horizontal, 20)
                .padding(.top, 2)

            if let page = store.page {
                PageCard(page: page)
            }

            if mine.isEmpty, nearby.isEmpty {
                NoDevices()
            }
            if !mine.isEmpty {
                SectionHeader(title: "Your devices")
                GroupCard {
                    ForEach(Array(mine.enumerated()), id: \.element.id) { i, d in
                        DeviceRow(device: d, divider: i > 0)
                    }
                }
            }
            if !nearby.isEmpty {
                SectionHeader(title: "Nearby")
                GroupCard {
                    ForEach(Array(nearby.enumerated()), id: \.element.id) { i, d in
                        DeviceRow(device: d, divider: i > 0)
                    }
                }
            }

            let recent = Array(store.entries.prefix(3))
            if !recent.isEmpty {
                SectionHeader(title: "Recent", action: "See all") { store.tab = 1 }
                GroupCard {
                    ForEach(Array(recent.enumerated()), id: \.element.id) { i, e in
                        EntryRow(entry: e, divider: i > 0)
                    }
                }
            }
        }
    }
}

private struct DeviceRow: View {
    @EnvironmentObject private var store: Store
    let device: Device
    let divider: Bool

    /// A web page only opens on one of your own devices.
    private var blocked: Bool { store.page != nil && !device.trusted }

    private var status: String {
        if store.page != nil {
            return device.trusted ? "Open it here" : "Only your own devices open pages"
        }
        if !device.online { return "Not nearby" }
        return device.trusted ? "Nearby" : "Asks before receiving"
    }

    var body: some View {
        Button {
            if let page = store.page {
                store.open(page, on: device)
            } else {
                store.sheet = .send(.device(device))
            }
        } label: {
            Row(glyph: .device(device.kind), title: device.name, subtitle: status, dim: !device.online || blocked, divider: divider) {
                Chevron()
            }
        }
        .buttonStyle(RowPress())
        .disabled(blocked)
        .accessibilityHint(store.page != nil ? "Opens the web page on this device" : "Chooses what to send")
    }
}

/// A web page shared to Zipp, waiting for a device to open it on.
private struct PageCard: View {
    @EnvironmentObject private var store: Store
    let page: Page

    var body: some View {
        GroupCard {
            Row(glyph: .web, title: page.title, subtitle: "Choose a device to open it on") {
                RoundButton(glyph: .close, label: "Don't send this page") { store.page = nil }
            }
        }
        .padding(.top, 18)
    }
}

private struct NoDevices: View {
    @EnvironmentObject private var store: Store

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("No devices nearby yet")
                .font(.geist(17, 600, relativeTo: .headline))
                .foregroundStyle(Color.zText)
            Text("Open Zipp on another device on this Wi-Fi and it shows up here. To make it one of your own, add it with its code.")
                .font(.geist(14, relativeTo: .subheadline))
                .foregroundStyle(Color.zSecondary)
                .fixedSize(horizontal: false, vertical: true)
            Button("Add a device") { store.sheet = .add }
                .buttonStyle(BigButton(kind: .second))
                .padding(.top, 12)
        }
        .padding(18)
        .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(Color.zCard))
        .overlay(RoundedRectangle(cornerRadius: 16, style: .continuous).strokeBorder(Color.zLine, lineWidth: 1))
        .padding(.horizontal, 14)
        .padding(.top, 22)
    }
}

/// Something finished, in a list. Tapping it opens what arrived, the page, or offers to send
/// again.
struct EntryRow: View {
    @EnvironmentObject private var store: Store
    let entry: Entry
    let divider: Bool
    @State private var preview: URL?

    private var files: [URL] {
        if let t = entry.transfer {
            return t.incoming ? Received.files(t.saved) : []
        }
        if let h = entry.past, h.incoming, let dir = h.saved {
            return Received.files(h.items.map { (dir as NSString).appendingPathComponent($0) })
        }
        return []
    }

    private var link: URL? {
        (entry.transfer?.link ?? entry.past?.link).flatMap { URL(string: $0) }
    }

    private var canRetry: Bool {
        guard let t = entry.transfer else { return false }
        return !t.incoming && !t.done
    }

    /// It didn't go through, so the line under the title says why and is shown whole.
    private var failed: Bool {
        entry.transfer.map { !$0.done } ?? !(entry.past?.ok ?? true)
    }

    var body: some View {
        Button {
            if let t = entry.transfer, t.incoming, t.done, t.link == nil {
                store.sheet = .arrival(t.id)
            } else if let first = files.first {
                preview = first
            } else if let link {
                UIApplication.shared.open(link)
            } else if canRetry, let t = entry.transfer {
                store.retry(t)
            }
        } label: {
            Row(glyph: entry.glyph, title: entry.title, subtitle: entry.subtitle, height: 52, divider: divider, lines: failed ? 3 : 1) {
                if canRetry {
                    Text("Send again").font(.geist(13, 600, relativeTo: .footnote)).foregroundStyle(Color.zOrangeText)
                } else {
                    TimelineView(.periodic(from: .now, by: 30)) { _ in
                        Meta(text: shortTime(entry.when))
                    }
                }
            }
        }
        .buttonStyle(RowPress())
        .quickLookPreview($preview, in: files)
    }
}

/// What was received and is still where it was saved.
enum Received {
    /// The files among `paths`, and the files directly inside any folders among them.
    static func files(_ paths: [String]) -> [URL] {
        let fm = FileManager.default
        var out: [URL] = []
        for p in paths {
            var dir: ObjCBool = false
            guard fm.fileExists(atPath: p, isDirectory: &dir) else { continue }
            if dir.boolValue {
                let inside = (try? fm.contentsOfDirectory(at: URL(fileURLWithPath: p), includingPropertiesForKeys: [.isRegularFileKey], options: [.skipsHiddenFiles])) ?? []
                out += inside.filter { (try? $0.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true }.sorted { $0.lastPathComponent < $1.lastPathComponent }
            } else {
                out.append(URL(fileURLWithPath: p))
            }
        }
        return out
    }

    /// Opens the Files app at one of Zipp's own folders.
    static func showInFiles(_ path: String) {
        let encoded = path.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? path
        if let url = URL(string: "shareddocuments://" + encoded) {
            UIApplication.shared.open(url)
        }
    }
}
