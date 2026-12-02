// The parts of iOS around the screens: the Live Activity of a transfer, the notification when
// something has arrived, saving to Photos, previews of photos and videos, and a little time to
// finish a transfer once Zipp leaves the screen.
//
// Everything here runs on the main thread except the thumbnail helpers.

import AVFoundation
import ActivityKit
import Foundation
import ImageIO
import Photos
import UIKit
import UniformTypeIdentifiers
import UserNotifications

/// Shows a transfer in Zipp: its notification was tapped.
private var onShow: ((UInt64) -> Void)?

private func isMovie(_ url: URL) -> Bool {
    guard let t = UTType(filenameExtension: url.pathExtension.lowercased()) else { return false }
    return t.conforms(to: .movie) || t.conforms(to: .video)
}

enum ZippKit {
    /// Called as the app starts, so a notification that launched Zipp is still heard.
    static func start(show: @escaping (UInt64) -> Void) {
        onShow = show
        let center = UNUserNotificationCenter.current()
        center.delegate = Notifications.shared
        let save = UNNotificationAction(identifier: "save", title: "Save to Photos", options: [], icon: UNNotificationActionIcon(systemImageName: "square.and.arrow.down"))
        let open = UNNotificationAction(identifier: "show", title: "Show in Zipp", options: [.foreground], icon: UNNotificationActionIcon(systemImageName: "arrow.up.forward.app"))
        center.setNotificationCategories([
            UNNotificationCategory(identifier: "arrived-media", actions: [save, open], intentIdentifiers: []),
            UNNotificationCategory(identifier: "arrived", actions: [open], intentIdentifiers: []),
        ])
        Lives.endLeftovers()
    }

    /// A transfer's latest state, for its Live Activity and, once something has arrived while
    /// Zipp is off screen, a notification. `media` is every photo and video of it so far.
    static func live(_ t: Transfer, media: [String]) {
        let phase = t.done ? 2 : t.over ? 3 : (t.state == "moving" || t.state == "reconnecting") ? 1 : 0
        // Something coming in shows once it moves: before that, Zipp is on screen asking.
        if t.incoming, phase == 0 { return }
        let o: [String: Any] = [
            "id": NSNumber(value: t.id),
            "incoming": t.incoming,
            "peer": t.peer ?? "",
            "title": t.label,
            "progress": t.progress,
            "moved": phase == 3 ? t.status : t.moved,
            "left": t.left,
            "phase": phase,
            "thumb": media.last { !Media.isVideo($0) } ?? "",
            "headline": "Sent you \(t.label)",
            "media": media,
        ]
        Lives.update(o)
        if phase == 2, t.incoming {
            Notifications.arrived(o)
        }
    }

    /// Whether anything is moving. While something is, leaving Zipp gets it a little more time
    /// (iOS decides how long, usually under a minute) instead of stopping at once.
    static func busy(_ on: Bool) {
        let app = UIApplication.shared
        if on, background == .invalid, app.applicationState == .active {
            background = app.beginBackgroundTask(withName: "Transfers") {
                Lives.pauseAll()
                app.endBackgroundTask(background)
                background = .invalid
            }
        } else if !on, background != .invalid {
            app.endBackgroundTask(background)
            background = .invalid
        }
    }

    /// Adds photos and videos to the library. `done` gets how many were saved, how many
    /// weren't, and whether Zipp isn't allowed to add to Photos; on the main thread.
    static func save(_ urls: [URL], done: @escaping (Int, Int, Bool) -> Void) {
        saveToPhotos(urls.map(\.path)) { saved, failed, denied in
            DispatchQueue.main.async { done(saved, failed, denied) }
        }
    }
}

private var background: UIBackgroundTaskIdentifier = .invalid

// MARK: - A transfer, as the system shows it

private enum Lives {
    static var running: [UInt64: Activity<ZippTransferAttributes>] = [:]
    static var sent: [UInt64: (at: Date, phase: Int)] = [:]
    static var moved: Set<UInt64> = []
    static var thumbs: [String: Data] = [:]

    static func update(_ o: [String: Any]) {
        guard let id = (o["id"] as? NSNumber)?.uint64Value else { return }
        let phase = o["phase"] as? Int ?? 0
        let state = ZippTransferAttributes.ContentState(
            phase: phase,
            progress: o["progress"] as? Double ?? 0,
            title: o["title"] as? String ?? "",
            moved: o["moved"] as? String ?? "",
            left: o["left"] as? String ?? "",
            thumb: thumb(o["thumb"] as? String)
        )
        let final = phase == 2 || phase == 3
        if phase == 1 {
            moved.insert(id)
        }
        if let a = running[id] {
            // About once a second is plenty, and keeps within what iOS allows.
            if !final, let last = sent[id], last.phase == phase, Date().timeIntervalSince(last.at) < 1 {
                return
            }
            sent[id] = (Date(), phase)
            let content = ActivityContent(state: state, staleDate: nil)
            if final {
                running[id] = nil
                sent[id] = nil
                // One that never got going (nobody answered) goes straight away; one that did
                // stays on the Lock Screen for a while.
                let policy: ActivityUIDismissalPolicy = moved.remove(id) == nil ? .immediate : .after(Date().addingTimeInterval(phase == 2 ? 15 * 60 : 5 * 60))
                Task { await a.end(content, dismissalPolicy: policy) }
            } else {
                Task { await a.update(content) }
            }
            return
        }
        guard !final, ActivityAuthorizationInfo().areActivitiesEnabled else {
            if final { moved.remove(id) }
            return
        }
        Notifications.ask()
        let attributes = ZippTransferAttributes(incoming: o["incoming"] as? Bool ?? true, peer: o["peer"] as? String ?? "")
        if let a = try? Activity.request(attributes: attributes, content: ActivityContent(state: state, staleDate: nil), pushType: nil) {
            running[id] = a
            sent[id] = (Date(), phase)
        }
    }

    /// iOS is about to stop Zipp in the background: say so, rather than showing a frozen bar.
    static func pauseAll() {
        let list = Array(running.values)
        guard !list.isEmpty else { return }
        let done = DispatchSemaphore(value: 0)
        Task.detached {
            for a in list {
                var s = a.content.state
                s.phase = 4
                s.left = ""
                await a.update(ActivityContent(state: s, staleDate: nil))
            }
            done.signal()
        }
        _ = done.wait(timeout: .now() + 1.5)
    }

    /// Activities from before Zipp was last stopped: their transfers are gone.
    static func endLeftovers() {
        Task {
            for a in Activity<ZippTransferAttributes>.activities {
                await a.end(nil, dismissalPolicy: .immediate)
            }
        }
    }

    /// A Live Activity's state has to fit in 4 KB, so the photo goes in as a tiny JPEG.
    static func thumb(_ path: String?) -> Data? {
        guard let path, !path.isEmpty else { return nil }
        if let d = thumbs[path] {
            return d
        }
        guard let image = cgThumbnail(URL(fileURLWithPath: path), video: false, px: 96) else { return nil }
        var quality = 0.6
        var data = jpeg(image, quality: quality)
        while let d = data, d.count > 2400, quality > 0.2 {
            quality -= 0.15
            data = jpeg(image, quality: quality)
        }
        guard let d = data, d.count <= 2400 else { return nil }
        thumbs = [path: d]
        return d
    }
}

// MARK: - Notifications

private final class Notifications: NSObject, UNUserNotificationCenterDelegate {
    static let shared = Notifications()
    static var asked = false

    static func ask() {
        guard !asked else { return }
        asked = true
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { _, _ in }
    }

    /// Something arrived while Zipp wasn't on screen. (On screen, its own sheet shows it.)
    static func arrived(_ o: [String: Any]) {
        guard UIApplication.shared.applicationState != .active, let id = (o["id"] as? NSNumber)?.uint64Value else { return }
        let media = Array((o["media"] as? [String] ?? []).prefix(500))
        let content = UNMutableNotificationContent()
        content.title = o["peer"] as? String ?? "Zipp"
        content.body = o["headline"] as? String ?? ""
        content.sound = .default
        content.threadIdentifier = "arrived"
        content.categoryIdentifier = media.isEmpty ? "arrived" : "arrived-media"
        content.userInfo = ["id": NSNumber(value: id), "media": media]
        if let p = o["thumb"] as? String, let a = attachment(p) {
            content.attachments = [a]
        }
        let request = UNNotificationRequest(identifier: "arrived-\(id)-\(Int(Date().timeIntervalSince1970))", content: content, trigger: nil)
        UNUserNotificationCenter.current().add(request)
    }

    /// The system moves an attachment into its own store, so it gets a copy of its own.
    static func attachment(_ path: String) -> UNNotificationAttachment? {
        guard let image = cgThumbnail(URL(fileURLWithPath: path), video: false, px: 1200), let data = jpeg(image, quality: 0.8) else { return nil }
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("zipp-preview-\(UUID().uuidString).jpg")
        guard (try? data.write(to: url)) != nil else { return nil }
        return try? UNNotificationAttachment(identifier: "preview", url: url, options: nil)
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification, withCompletionHandler done: @escaping (UNNotificationPresentationOptions) -> Void) {
        done([])
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse, withCompletionHandler done: @escaping () -> Void) {
        let info = response.notification.request.content.userInfo
        let id = (info["id"] as? NSNumber)?.uint64Value ?? 0
        switch response.actionIdentifier {
        case "save":
            // Done from the notification, without opening Zipp.
            saveToPhotos(info["media"] as? [String] ?? []) { _, _, _ in done() }
        case UNNotificationDismissActionIdentifier:
            done()
        default:
            DispatchQueue.main.async {
                onShow?(id)
                done()
            }
        }
    }
}

// MARK: - Photos

private func saveToPhotos(_ paths: [String], done: @escaping (Int, Int, Bool) -> Void) {
    PHPhotoLibrary.requestAuthorization(for: .addOnly) { status in
        guard status == .authorized || status == .limited else {
            done(0, paths.count, true)
            return
        }
        var saved = 0
        var failed = 0
        // One at a time, so one the library won't take doesn't stop the rest.
        func next(_ i: Int) {
            guard i < paths.count else {
                done(saved, failed, false)
                return
            }
            let url = URL(fileURLWithPath: paths[i])
            PHPhotoLibrary.shared().performChanges({
                let options = PHAssetResourceCreationOptions()
                options.originalFilename = url.lastPathComponent
                PHAssetCreationRequest.forAsset().addResource(with: isMovie(url) ? .video : .photo, fileURL: url, options: options)
            }) { ok, _ in
                if ok { saved += 1 } else { failed += 1 }
                next(i + 1)
            }
        }
        next(0)
    }
}

// MARK: - Previews

func cgThumbnail(_ url: URL, video: Bool, px: Int) -> CGImage? {
    if video {
        let generator = AVAssetImageGenerator(asset: AVURLAsset(url: url))
        generator.appliesPreferredTrackTransform = true
        generator.maximumSize = CGSize(width: px, height: px)
        return try? generator.copyCGImage(at: CMTime(seconds: 0.3, preferredTimescale: 600), actualTime: nil)
    }
    // Read by its contents, so a photo still named .zipp-part works too.
    guard let source = CGImageSourceCreateWithURL(url as CFURL, nil) else { return nil }
    let options: [CFString: Any] = [
        kCGImageSourceCreateThumbnailFromImageAlways: true,
        kCGImageSourceCreateThumbnailWithTransform: true,
        kCGImageSourceShouldCacheImmediately: true,
        kCGImageSourceThumbnailMaxPixelSize: px,
    ]
    return CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
}

func jpeg(_ image: CGImage, quality: Double) -> Data? {
    let data = NSMutableData()
    guard let dest = CGImageDestinationCreateWithData(data, UTType.jpeg.identifier as CFString, 1, nil) else { return nil }
    CGImageDestinationAddImage(dest, image, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary)
    return CGImageDestinationFinalize(dest) ? data as Data : nil
}
