// The sheet that comes up when a device is tapped: what to send it. Each choice opens the
// system's own picker, and what's picked is sent straight away.

import PhotosUI
import SwiftUI
import UIKit
import UniformTypeIdentifiers

struct SendSheet: View {
    @EnvironmentObject private var store: Store
    let target: SendTarget

    private enum Picker: String, Identifiable {
        case photos, files, folder, camera
        var id: String { rawValue }
    }

    @State private var picker: Picker?
    /// Copying what was picked out of the photo library.
    @State private var preparing = false
    @State private var copied = UIPasteboard.general.hasURLs

    private var device: Device? {
        if case .device(let d) = target { return d }
        return nil
    }

    private var detail: String {
        switch target {
        case .once: return "Receives one transfer from you"
        case .device(let d):
            if !d.online { return "Not nearby · Zipp will try where it was last" }
            return d.trusted ? "Nearby · sends without asking" : "Nearby · asks before receiving"
        }
    }

    var body: some View {
        SheetBody {
            HStack(spacing: 12) {
                GlyphTile(glyph: target.glyph, size: 44)
                VStack(alignment: .leading, spacing: 1) {
                    Text(target.name)
                        .font(.geist(19, 600, relativeTo: .title3))
                        .tracking(-0.3)
                        .foregroundStyle(Color.zText)
                        .lineLimit(1)
                    Text(detail)
                        .font(.geist(13, relativeTo: .footnote))
                        .foregroundStyle(Color.zSecondary)
                        .lineLimit(2)
                }
                Spacer(minLength: 8)
                RoundButton(glyph: .close, label: "Close") { store.sheet = nil }
            }
            .padding(.bottom, 18)

            if preparing {
                HStack(spacing: 10) {
                    ProgressView()
                    Text("Getting them ready to send").font(.geist(15)).foregroundStyle(Color.zSecondary)
                }
                .frame(maxWidth: .infinity, minHeight: 194)
            } else {
                Grid(horizontalSpacing: 10, verticalSpacing: 10) {
                    GridRow {
                        Tile(glyph: .photos, title: "Photos & videos") { picker = .photos }
                        Tile(glyph: .file, title: "Files") { picker = .files }
                    }
                    GridRow {
                        if UIImagePickerController.isSourceTypeAvailable(.camera) {
                            Tile(glyph: .camera, title: "Take a photo") { picker = .camera }
                        }
                        Tile(glyph: .folder, title: "A folder") { picker = .folder }
                    }
                }
            }

            // A web page only opens on one of your own devices.
            if let device, device.trusted, copied {
                Text("From your clipboard")
                    .font(.geist(13, relativeTo: .footnote))
                    .foregroundStyle(Color.zSecondary)
                    .padding(.horizontal, 4)
                    .padding(.top, 20)
                    .padding(.bottom, 7)
                GroupCard(inset: 0, fill: .zRaised, edge: false) {
                    Button {
                        paste(on: device)
                    } label: {
                        Row(glyph: .web, title: "A copied web address", subtitle: "Opens in \(device.name)'s browser", tile: .zCard) {
                            Text("Open").font(.geist(13, 600, relativeTo: .footnote)).foregroundStyle(Color.zOrangeText)
                        }
                    }
                    .buttonStyle(Fade())
                }
            }
        }
        .presentationDetents([.height(copied && device?.trusted == true ? 440 : 330), .large])
        .sheet(item: $picker) { which in
            switch which {
            case .photos:
                PhotoPicker(start: { preparing = true }, done: picked).ignoresSafeArea()
            case .files:
                DocumentPicker(folder: false, done: picked).ignoresSafeArea()
            case .folder:
                DocumentPicker(folder: true, done: picked).ignoresSafeArea()
            case .camera:
                CameraPicker(done: picked).ignoresSafeArea()
            }
        }
    }

    private func picked(_ urls: [URL]) {
        picker = nil
        preparing = false
        store.send(urls, to: target)
    }

    private func paste(on device: Device) {
        // Reading the clipboard is what makes iOS ask, so it's only read on this tap.
        let text = UIPasteboard.general.url?.absoluteString ?? UIPasteboard.general.string ?? ""
        let answer = Core.call("read", ["text": text])
        guard answer["kind"] as? String == "web", let url = answer["url"] as? String else {
            store.say("That isn't a web address")
            return
        }
        store.open(Page(url: url, title: answer["title"] as? String ?? url), on: device)
    }
}

private struct Tile: View {
    let glyph: Glyph
    let title: String
    let run: () -> Void

    var body: some View {
        Button(action: run) {
            VStack(alignment: .leading) {
                GlyphView(glyph: glyph, size: 22)
                Spacer(minLength: 0)
                Text(title).font(.geist(15, 500)).tracking(-0.15)
            }
            .foregroundStyle(Color.zText)
            .padding(14)
            .frame(maxWidth: .infinity, minHeight: 92, maxHeight: 92, alignment: .leading)
            .background(RoundedRectangle(cornerRadius: 16, style: .continuous).fill(Color.zRaised))
        }
        .buttonStyle(Fade())
    }
}

// MARK: - The system's pickers

/// The photo library's picker. It needs no permission: it hands over only what's chosen.
private struct PhotoPicker: UIViewControllerRepresentable {
    let start: () -> Void
    let done: ([URL]) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeUIViewController(context: Context) -> PHPickerViewController {
        var config = PHPickerConfiguration()
        config.selectionLimit = 0
        // HEIC photos arrive as JPEG and HEVC videos as H.264, which every computer can open.
        config.preferredAssetRepresentationMode = .compatible
        let picker = PHPickerViewController(configuration: config)
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ controller: PHPickerViewController, context: Context) {}

    final class Coordinator: NSObject, PHPickerViewControllerDelegate {
        let parent: PhotoPicker
        init(_ parent: PhotoPicker) { self.parent = parent }

        func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
            guard !results.isEmpty else {
                parent.done([])
                return
            }
            parent.start()
            let batch = Outbox.batch()
            let group = DispatchGroup()
            let lock = NSLock()
            var copies = [URL?](repeating: nil, count: results.count)
            for (i, result) in results.enumerated() {
                let provider = result.itemProvider
                func has(_ type: UTType) -> Bool { provider.hasItemConformingToTypeIdentifier(type.identifier) }
                // A HEIC photo is asked for as a JPEG; anything else comes as it is (a screenshot
                // stays a lossless PNG).
                let type: UTType = has(.movie) ? .movie : (has(.heic) || has(.heif)) ? .jpeg : .image
                guard has(type) || type == .jpeg else { continue }
                group.enter()
                provider.loadFileRepresentation(forTypeIdentifier: type.identifier) { url, _ in
                    defer { group.leave() }
                    // The file is only there until this returns.
                    guard let url else { return }
                    let ext = url.pathExtension
                    let stem = provider.suggestedName ?? url.deletingPathExtension().lastPathComponent
                    lock.lock()
                    let copy = Outbox.free(batch, ext.isEmpty ? stem : "\(stem).\(ext)")
                    let ok = (try? FileManager.default.copyItem(at: url, to: copy)) != nil
                    if ok { copies[i] = copy }
                    lock.unlock()
                }
            }
            group.notify(queue: .main) {
                self.parent.done(copies.compactMap { $0 })
            }
        }
    }
}

/// The Files picker. Files come as copies; a folder is used where it is.
private struct DocumentPicker: UIViewControllerRepresentable {
    let folder: Bool
    let done: ([URL]) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeUIViewController(context: Context) -> UIDocumentPickerViewController {
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [folder ? .folder : .item], asCopy: !folder)
        picker.allowsMultipleSelection = !folder
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ controller: UIDocumentPickerViewController, context: Context) {}

    final class Coordinator: NSObject, UIDocumentPickerDelegate {
        let parent: DocumentPicker
        init(_ parent: DocumentPicker) { self.parent = parent }

        func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
            if parent.folder {
                // Keep access to the folder while the app runs: it's read as it's sent.
                for url in urls { _ = url.startAccessingSecurityScopedResource() }
            }
            parent.done(urls)
        }

        func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
            parent.done([])
        }
    }
}

/// The camera, for a photo or a video to send.
private struct CameraPicker: UIViewControllerRepresentable {
    let done: ([URL]) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeUIViewController(context: Context) -> UIImagePickerController {
        let picker = UIImagePickerController()
        picker.sourceType = .camera
        picker.mediaTypes = [UTType.image.identifier, UTType.movie.identifier]
        picker.videoQuality = .typeHigh
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ controller: UIImagePickerController, context: Context) {}

    final class Coordinator: NSObject, UIImagePickerControllerDelegate, UINavigationControllerDelegate {
        let parent: CameraPicker
        init(_ parent: CameraPicker) { self.parent = parent }

        func imagePickerController(_ picker: UIImagePickerController, didFinishPickingMediaWithInfo info: [UIImagePickerController.InfoKey: Any]) {
            let batch = Outbox.batch()
            if let movie = info[.mediaURL] as? URL {
                let copy = Outbox.free(batch, "Video \(Outbox.stamp()).\(movie.pathExtension.isEmpty ? "mov" : movie.pathExtension)")
                let ok = (try? FileManager.default.copyItem(at: movie, to: copy)) != nil
                parent.done(ok ? [copy] : [])
            } else if let image = info[.originalImage] as? UIImage, let data = image.jpegData(compressionQuality: 0.92) {
                let copy = Outbox.free(batch, "Photo \(Outbox.stamp()).jpg")
                let ok = (try? data.write(to: copy)) != nil
                parent.done(ok ? [copy] : [])
            } else {
                parent.done([])
            }
        }

        func imagePickerControllerDidCancel(_ picker: UIImagePickerController) {
            parent.done([])
        }
    }
}
