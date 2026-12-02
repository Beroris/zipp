// Settings: what this device is called, who may send to it, your own devices, and history.

import SwiftUI
import UIKit

struct SettingsScreen: View {
    @EnvironmentObject private var store: Store
    @State private var name = ""
    @State private var forgetting: Device?
    @State private var clearing = false
    @FocusState private var naming: Bool

    private var mine: [Device] { store.devices.filter(\.trusted) }

    private var place: String {
        (UIDevice.current.userInterfaceIdiom == .pad ? "On My iPad" : "On My iPhone") + " › Zipp"
    }

    var body: some View {
        Screen(title: "Settings") {
            EmptyView()
        } content: {
            SectionHeader(title: "This device")
            GroupCard {
                HStack(spacing: 12) {
                    Text("Name").font(.geist(15.5, 500)).foregroundStyle(Color.zText)
                    TextField(UIDevice.current.name, text: $name)
                        .font(.geist(15.5))
                        .foregroundStyle(Color.zSecondary)
                        .multilineTextAlignment(.trailing)
                        .submitLabel(.done)
                        .focused($naming)
                        .onSubmit { rename() }
                        .onChange(of: naming) { _, editing in
                            if !editing { rename() }
                        }
                }
                .padding(.horizontal, 14)
                .frame(minHeight: 50)
                Line(label: "ID", value: store.me.id, divider: true)
            }

            SectionHeader(title: "Receive from")
            GroupCard {
                Choice(title: "Everyone", detail: "Asks first, except from your own devices", on: store.me.receive == "everyone", divider: false) {
                    store.set(["receive": "everyone"])
                }
                Choice(title: "Only my devices", detail: "Nobody else can ask", on: store.me.receive == "mine", divider: true) {
                    store.set(["receive": "mine"])
                }
                Choice(title: "Nobody", detail: "This device only sends", on: store.me.receive == "off", divider: true) {
                    store.set(["receive": "off"])
                }
            }
            GroupCard {
                Switch(title: "Show this device nearby", detail: "Off, only your own devices find it", on: store.me.visible) {
                    store.set(["visible": $0])
                }
            }
            .padding(.top, 10)

            if !mine.isEmpty {
                SectionHeader(title: "Your devices")
                GroupCard {
                    ForEach(Array(mine.enumerated()), id: \.element.id) { i, d in
                        Row(glyph: .device(d.kind), title: d.name, subtitle: d.online ? "Nearby" : "Not nearby", divider: i > 0) {
                            Button("Remove") { forgetting = d }
                                .buttonStyle(.plain)
                                .font(.geist(13, 500, relativeTo: .footnote))
                                .foregroundStyle(Color.zSecondary)
                        }
                    }
                }
            }

            SectionHeader(title: "History")
            GroupCard {
                Switch(title: "Keep history", detail: "What was sent and received, on this device only", on: store.me.keepHistory) {
                    store.set(["keep_history": $0])
                }
                Button {
                    clearing = true
                } label: {
                    HStack {
                        Text("Clear history").font(.geist(15.5, 500)).foregroundStyle(Color.zText)
                        Spacer()
                    }
                    .padding(.horizontal, 14)
                    .frame(minHeight: 50)
                    .overlay(alignment: .top) { Rectangle().fill(Color.zLine).frame(height: 1).padding(.leading, 14) }
                    .contentShape(Rectangle())
                }
                .buttonStyle(RowPress())
            }

            SectionHeader(title: "Received files")
            GroupCard {
                Button {
                    Received.showInFiles(store.me.documents)
                } label: {
                    Row(glyph: .folder, title: place, subtitle: "Open in the Files app") { Chevron() }
                }
                .buttonStyle(RowPress())
            }

            Text("Zipp \(store.me.version)")
                .font(.geist(13, relativeTo: .footnote))
                .foregroundStyle(Color.zSecondary)
                .frame(maxWidth: .infinity)
                .padding(.top, 26)
        }
        .scrollDismissesKeyboard(.interactively)
        .onAppear { name = store.me.name }
        .onChange(of: store.me.name) { _, new in
            if !naming { name = new }
        }
        .confirmationDialog(
            "Remove \(forgetting?.name ?? "this device") from your devices?",
            isPresented: Binding(get: { forgetting != nil }, set: { if !$0 { forgetting = nil } }),
            titleVisibility: .visible
        ) {
            Button("Remove", role: .destructive) {
                if let d = forgetting { store.forget(d) }
                forgetting = nil
            }
        } message: {
            Text("It will have to ask before sending to this device, like any other.")
        }
        .confirmationDialog("Clear the history of what was sent and received?", isPresented: $clearing, titleVisibility: .visible) {
            Button("Clear history", role: .destructive) { store.clearHistory() }
        } message: {
            Text("Files you received stay where they are.")
        }
    }

    private func rename() {
        let wanted = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard wanted != store.me.name else { return }
        store.set(["name": wanted])
        name = store.me.name
    }
}

private struct Line: View {
    let label: String
    let value: String
    var divider = false

    var body: some View {
        HStack {
            Text(label).font(.geist(15.5, 500)).foregroundStyle(Color.zText)
            Spacer()
            Text(value).font(.geist(15.5)).foregroundStyle(Color.zSecondary).textSelection(.enabled)
        }
        .padding(.horizontal, 14)
        .frame(minHeight: 50)
        .overlay(alignment: .top) {
            if divider { Rectangle().fill(Color.zLine).frame(height: 1).padding(.leading, 14) }
        }
    }
}

/// One of a few choices; the one in use has a tick.
private struct Choice: View {
    let title: String
    let detail: String
    let on: Bool
    let divider: Bool
    let pick: () -> Void

    var body: some View {
        Button(action: pick) {
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 1) {
                    Text(title).font(.geist(15.5, 500)).foregroundStyle(Color.zText)
                    Text(detail).font(.geist(13, relativeTo: .footnote)).foregroundStyle(Color.zSecondary)
                }
                Spacer(minLength: 8)
                if on {
                    GlyphView(glyph: .check, size: 18).foregroundStyle(Color.zText)
                }
            }
            .padding(.horizontal, 14)
            // Room above and below when the smaller line wraps.
            .padding(.vertical, 8)
            .frame(minHeight: 58)
            .overlay(alignment: .top) {
                if divider { Rectangle().fill(Color.zLine).frame(height: 1).padding(.leading, 14) }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(RowPress())
        .accessibilityAddTraits(on ? .isSelected : [])
    }
}

private struct Switch: View {
    let title: String
    let detail: String
    let on: Bool
    let change: (Bool) -> Void

    var body: some View {
        Toggle(isOn: Binding(get: { on }, set: change)) {
            VStack(alignment: .leading, spacing: 1) {
                Text(title).font(.geist(15.5, 500)).foregroundStyle(Color.zText)
                Text(detail).font(.geist(13, relativeTo: .footnote)).foregroundStyle(Color.zSecondary)
            }
        }
        .tint(Color.zSecondary)
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(minHeight: 58)
    }
}
