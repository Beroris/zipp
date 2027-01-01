// The engine, from Swift's side. The Rust half (src/bridge.rs) runs it and speaks JSON: a
// command goes in through `Core.call`, and events come back through `zipp_app_event`. `Store`
// keeps what the screens show.

import Foundation
import SwiftUI
import UIKit

private var coreCall: (@convention(c) (UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>?)?
private var coreFree: (@convention(c) (UnsafeMutablePointer<CChar>?) -> Void)?

/// Called by the Rust `main` with the engine's two ends. Runs the app; doesn't come back.
@_cdecl("zipp_app_main")
public func zippAppMain(
    _ call: @convention(c) (UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>?,
    _ free: @convention(c) (UnsafeMutablePointer<CChar>?) -> Void
) {
    coreCall = call
    coreFree = free
    ZippApp.main()
}

/// An event from the engine, on one of its threads.
@_cdecl("zipp_app_event")
public func zippAppEvent(_ text: UnsafePointer<CChar>) {
    let data = Data(bytes: text, count: strlen(text))
    DispatchQueue.main.async {
        MainActor.assumeIsolated {
            Store.shared.event(data)
        }
    }
}

enum Core {
    static let decoder: JSONDecoder = {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }()

    /// Runs one command. The answer has an "error" if it didn't work.
    @discardableResult
    static func call(_ cmd: String, _ args: [String: Any] = [:]) -> [String: Any] {
        var command = args
        command["cmd"] = cmd
        guard let call = coreCall,
              let data = try? JSONSerialization.data(withJSONObject: command),
              let text = String(data: data, encoding: .utf8)
        else { return ["error": "Zipp isn't running"] }
        guard let out = text.withCString({ call($0) }) else { return ["error": "Zipp didn't answer"] }
        defer { coreFree?(out) }
        let answer = Data(bytes: out, count: strlen(out))
        return ((try? JSONSerialization.jsonObject(with: answer)) as? [String: Any]) ?? [:]
    }

    static func decode<T: Decodable>(_ value: Any?) -> T? {
        guard let value, JSONSerialization.isValidJSONObject(value), let data = try? JSONSerialization.data(withJSONObject: value) else { return nil }
        return try? decoder.decode(T.self, from: data)
    }
}

// MARK: - What the engine tells us

struct Me: Codable, Equatable {
    var name = "iPhone"
    var id = ""
    /// "everyone", "mine" or "off".
    var receive = "everyone"
    var visible = true
    var keepHistory = true
    var documents = ""
    var version = ""
}

struct Device: Codable, Identifiable, Equatable {
    let id: String
    let name: String
    /// "desktop", "laptop", "phone", "tablet" or "unknown".
    let kind: String
    let online: Bool
    /// One of this person's own devices: it sends, and is sent to, without asking.
    let trusted: Bool
}

struct Transfer: Codable, Identifiable, Equatable {
    let id: UInt64
    let incoming: Bool
    let peer: String?
    let title: String
    let files: UInt64
    let photos: UInt64
    let videos: UInt64
    let total: UInt64
    let progress: Double
    /// "preparing", "connecting", "waiting", "moving", "reconnecting", "done", "failed",
    /// "cancelled" or "declined".
    let state: String
    let over: Bool
    let status: String
    let moved: String
    let left: String
    let code: String?
    let link: String?
    let saved: [String]

    var done: Bool { state == "done" }

    /// "12 photos", "3 videos", "12 photos and videos", or the title the engine gave it.
    var label: String {
        guard files > 1, photos + videos == files else { return title }
        if videos == 0 { return "\(files) photos" }
        if photos == 0 { return "\(files) videos" }
        return "\(files) photos and videos"
    }

    var glyph: Glyph { .item(title: title, files: files, photos: photos, videos: videos, link: link != nil) }
    var peerLine: String { peer.map { (incoming ? "From " : "To ") + $0 } ?? "" }
}

struct Request: Codable, Identifiable, Equatable {
    let id: UInt64
    let peer: String
    let device: String
    let title: String
    let files: UInt64
    let size: String
    let names: [String]
    let resumes: Bool
    /// The eight digits both devices show. None when the sender's Zipp is too old to make them.
    let code: String?
}

struct Past: Codable, Equatable {
    let when: Int64
    let incoming: Bool
    let peer: String
    let title: String
    let files: UInt64
    let size: String
    let outcome: String
    let ok: Bool
    /// The folder it was saved in.
    let saved: String?
    let items: [String]
    let link: String?
}

/// One event, whichever it is: `e` says which fields are there.
private struct Happened: Decodable {
    let e: String
    let devices: [Device]?
    let t: Transfer?
    let r: Request?
    let id: UInt64?
    let history: [Past]?
    let ok: Bool?
    let name: String?
    let error: String?
    let purpose: String?
    let paths: [String]?
    let moves: [[String]]?
    let text: String?
}

// MARK: - What the screens show

/// A web page waiting for a device to open it on.
struct Page: Equatable {
    let url: String
    let title: String
}

/// A Zipp code that was scanned, pasted or opened.
struct Found: Codable, Equatable {
    /// "pair" or "once".
    let kind: String
    let name: String
    let device: String
    let detail: String
    let code: String
}

enum SendTarget: Equatable {
    case device(Device)
    /// A device that showed a receive-once code.
    case once(Found)

    var name: String {
        switch self {
        case .device(let d): return d.name
        case .once(let f): return f.name
        }
    }

    var glyph: Glyph {
        switch self {
        case .device(let d): return .device(d.kind)
        case .once(let f): return .device(f.device)
        }
    }
}

enum Sheet: Identifiable, Equatable {
    case send(SendTarget)
    case add
    case request(Request)
    case arrival(UInt64)
    case found(Found)

    var id: String {
        switch self {
        case .send(let t): return "send-\(t.name)"
        case .add: return "add"
        case .request(let r): return "request-\(r.id)"
        case .arrival(let id): return "arrival-\(id)"
        case .found(let f): return "found-\(f.code)"
        }
    }
}

/// Something finished, for the lists: from this session or from the saved history.
struct Entry: Identifiable {
    let id: String
    let glyph: Glyph
    let title: String
    let subtitle: String
    let when: Date
    let transfer: Transfer?
    let past: Past?
}

enum Pairing: Equatable {
    case idle, busy
    case failed(String)
}

@MainActor
final class Store: ObservableObject {
    static let shared = Store()

    @Published var me = Me()
    @Published var devices: [Device] = []
    /// This session's transfers, newest first.
    @Published var transfers: [Transfer] = []
    @Published var history: [Past] = []
    @Published var tab = 0
    @Published var sheet: Sheet?
    @Published var page: Page?
    @Published var toast: String?
    @Published var pairing = Pairing.idle

    /// Requests waiting for an answer, and arrivals waiting to be shown.
    private var requests: [Request] = []
    private var arrivals: [UInt64] = []
    private var finished: [UInt64: Date] = [:]
    /// The photos and videos of each transfer received this session.
    private var media: [UInt64: [String]] = [:]
    private var toastTask: Task<Void, Never>?
    private var started: Date?

    // MARK: Starting

    func start() {
        guard started == nil else { return }
        started = Date()
        Outbox.clear()
        ZippKit.start(show: { id in Store.shared.show(arrival: id) })
        let device = UIDevice.current
        let answer = Core.call("start", ["name": device.name, "pad": device.userInterfaceIdiom == .pad])
        if let error = answer["error"] as? String {
            say("Zipp couldn't start: \(error)")
            return
        }
        apply(answer)
    }

    private func apply(_ snapshot: [String: Any]) {
        if let me: Me = Core.decode(snapshot["me"]) { self.me = me }
        if let devices: [Device] = Core.decode(snapshot["devices"]) { self.devices = devices }
        if let history: [Past] = Core.decode(snapshot["history"]) { self.history = history }
    }

    /// Back on screen: iOS takes back a suspended app's sockets, so listen afresh.
    func wake() {
        guard started != nil else { return }
        Core.call("wake")
    }

    // MARK: Events

    func event(_ data: Data) {
        guard let e = try? Core.decoder.decode(Happened.self, from: data) else { return }
        switch e.e {
        case "devices":
            devices = e.devices ?? []
        case "transfer":
            if let t = e.t { changed(t) }
        case "incoming":
            if let r = e.r {
                requests.append(r)
                showNext()
            }
        case "withdrawn":
            guard let id = e.id else { return }
            requests.removeAll { $0.id == id }
            if case .request(let r) = sheet, r.id == id {
                sheet = nil
                say("\(r.peer) cancelled")
            }
        case "history":
            history = e.history ?? []
        case "paired":
            if e.ok == true {
                pairing = .idle
                if case .found = sheet { sheet = nil }
                say("\(e.name ?? "It") is now one of your devices")
            } else {
                pairing = .failed(e.error ?? "That didn't work")
            }
        case "code_used":
            if case .add = sheet { sheet = nil }
            if e.purpose == "pair" {
                say("\(e.name ?? "It") is now one of your devices")
            } else {
                tab = 1
            }
        case "landed":
            if let id = e.id {
                media[id, default: []] += (e.paths ?? []).filter(Media.isMedia)
            }
        case "placed":
            guard let id = e.id, let moves = e.moves else { return }
            media[id] = (media[id] ?? []).map { Media.moved($0, moves) }
        case "problem":
            if let text = e.text { say(text) }
        default:
            break
        }
    }

    private func changed(_ t: Transfer) {
        if let i = transfers.firstIndex(where: { $0.id == t.id }) {
            transfers[i] = t
        } else {
            transfers.insert(t, at: 0)
        }
        if t.over, finished[t.id] == nil {
            finished[t.id] = Date()
            if t.incoming, t.done {
                if let link = t.link {
                    // A web page from one of your own devices: open it.
                    if let url = URL(string: link) { UIApplication.shared.open(url) }
                } else {
                    arrivals.append(t.id)
                    showNext()
                }
            }
        }
        if t.link == nil {
            ZippKit.live(t, media: media[t.id] ?? [])
        }
        ZippKit.busy(transfers.contains { !$0.over })
    }

    // MARK: Sheets

    /// Shows what's waiting, once nothing else is up: a request first (it can time out).
    func showNext() {
        guard sheet == nil else {
            // A request doesn't wait behind an arrival that's on screen.
            if case .arrival = sheet, let r = requests.first { sheet = .request(r) }
            return
        }
        if let r = requests.first {
            sheet = .request(r)
        } else if !arrivals.isEmpty {
            sheet = .arrival(arrivals.removeFirst())
        }
    }

    func show(arrival id: UInt64) {
        arrivals.removeAll { $0 == id }
        tab = 1
        if transfers.contains(where: { $0.id == id }) {
            sheet = .arrival(id)
        }
    }

    func answer(_ r: Request, accept: Bool, mine: Bool = false) {
        requests.removeAll { $0.id == r.id }
        if mine {
            Core.call("accept_mine", ["id": r.id])
        } else {
            Core.call("respond", ["id": r.id, "accept": accept])
        }
        sheet = nil
        if accept { tab = 1 }
    }

    func say(_ text: String) {
        toastTask?.cancel()
        withAnimation(.easeOut(duration: 0.2)) { toast = text }
        toastTask = Task {
            try? await Task.sleep(nanoseconds: 3_200_000_000)
            guard !Task.isCancelled else { return }
            withAnimation(.easeOut(duration: 0.3)) { toast = nil }
        }
    }

    // MARK: Sending

    func send(_ urls: [URL], to target: SendTarget) {
        guard !urls.isEmpty else { return }
        let paths = urls.map(\.path)
        let answer: [String: Any]
        switch target {
        case .device(let d): answer = Core.call("send", ["to": d.id, "paths": paths])
        case .once(let f): answer = Core.call("send_once", ["code": f.code, "paths": paths])
        }
        if let error = answer["error"] as? String {
            say(error)
            return
        }
        sheet = nil
        tab = 1
    }

    /// Opens a web page on one of this person's own devices.
    func open(_ page: Page, on device: Device) {
        let answer = Core.call("send_link", ["to": device.id, "url": page.url])
        if let error = answer["error"] as? String {
            say(error)
            return
        }
        if self.page == page { self.page = nil }
        sheet = nil
        tab = 1
    }

    func cancel(_ t: Transfer) {
        Core.call("cancel", ["id": t.id])
    }

    func retry(_ t: Transfer) {
        let answer = Core.call("retry", ["id": t.id])
        if answer["id"] is NSNull || answer["id"] == nil {
            say("That can't be sent again from here")
        }
    }

    // MARK: Codes

    /// Text that was scanned, pasted, or opened from another app as a zipp:// link.
    func open(text: String) {
        start()
        let answer = Core.call("read", ["text": text])
        switch answer["kind"] as? String {
        case "link":
            guard let url = answer["url"] as? String else { return }
            page = Page(url: url, title: answer["title"] as? String ?? url)
            sheet = nil
            tab = 0
        case "pair", "once":
            guard let found: Found = Core.decode(answer) else { return }
            pairing = .idle
            sheet = .found(found)
        case "own":
            say("That's this device's own code")
        default:
            say("That isn't a Zipp code")
        }
    }

    func pair(_ found: Found) {
        pairing = .busy
        let answer = Core.call("pair", ["code": found.code])
        if let error = answer["error"] as? String {
            pairing = .failed(error)
        }
    }

    // MARK: Settings

    func set(_ changes: [String: Any]) {
        let answer = Core.call("set", changes)
        if let error = answer["error"] as? String {
            say(error)
        } else if let me: Me = Core.decode(answer["me"]) {
            self.me = me
        }
    }

    func forget(_ d: Device) {
        Core.call("forget", ["id": d.id])
    }

    func clearHistory() {
        Core.call("clear_history")
        // What finished this session goes too.
        transfers.removeAll { $0.over }
    }

    // MARK: For the lists

    func transfer(_ id: UInt64) -> Transfer? {
        transfers.first { $0.id == id }
    }

    func media(of id: UInt64) -> [URL] {
        (media[id] ?? []).map { URL(fileURLWithPath: $0) }
    }

    /// Still going, newest first. A request waiting for an answer isn't listed: it's on screen.
    var live: [Transfer] {
        transfers.filter { !$0.over && !($0.incoming && $0.state == "waiting") }
    }

    /// Everything finished, newest first: this session's, then the saved history from before.
    var entries: [Entry] {
        let began = started ?? Date()
        let session: [Entry] = transfers.compactMap { t in
            // Something you declined yourself isn't worth a line.
            guard t.over, !(t.incoming && t.state == "declined") else { return nil }
            let subtitle = t.done && t.link == nil ? [t.peerLine, t.status].filter { !$0.isEmpty }.joined(separator: " · ") : t.status
            return Entry(id: "t\(t.id)", glyph: t.glyph, title: t.label, subtitle: subtitle, when: finished[t.id] ?? began, transfer: t, past: nil)
        }
        let before: [Entry] = history.enumerated().compactMap { i, h in
            let when = Date(timeIntervalSince1970: TimeInterval(h.when))
            guard when < began else { return nil }
            let who = (h.incoming ? "From " : "To ") + h.peer
            let subtitle: String
            if !h.ok {
                subtitle = h.outcome
            } else if h.link != nil {
                subtitle = h.incoming ? "Opened here" : "Opened on \(h.peer)"
            } else {
                subtitle = "\(who) · \(h.size)"
            }
            let glyph = Glyph.item(title: h.title, files: h.files, photos: 0, videos: 0, link: h.link != nil)
            return Entry(id: "h\(i)-\(h.when)", glyph: glyph, title: h.title, subtitle: subtitle, when: when, transfer: nil, past: h)
        }
        return session + before
    }
}

// MARK: - Files

enum Media {
    private static let photos: Set<String> = ["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "dng"]
    private static let videos: Set<String> = ["mov", "mp4", "m4v", "avi", "mkv", "webm", "3gp", "wmv"]

    /// A file still arriving is called "x.jpg.zipp-part".
    private static func ext(_ path: String) -> String {
        var name = (path as NSString).lastPathComponent
        if name.hasSuffix(".zipp-part") { name = String(name.dropLast(10)) }
        return (name as NSString).pathExtension.lowercased()
    }

    static func isVideo(_ path: String) -> Bool { videos.contains(ext(path)) }
    static func isMedia(_ path: String) -> Bool { photos.contains(ext(path)) || isVideo(path) }

    /// Where `path` is once the transfer's items are moved into place: each `[from, to]` turns
    /// a top-level path, and everything under it, into its final one.
    static func moved(_ path: String, _ moves: [[String]]) -> String {
        for m in moves where m.count == 2 {
            if path == m[0] { return m[1] }
            if path.hasPrefix(m[0] + "/") { return m[1] + path.dropFirst(m[0].count) }
        }
        return path
    }
}

/// Photos and videos from the library and the camera are handed over only for a moment, so
/// what's picked is copied here and sent from here.
enum Outbox {
    private static var root: URL { FileManager.default.temporaryDirectory.appendingPathComponent("Outbox", isDirectory: true) }

    /// Copies from sends that are long over. Called when the app starts.
    static func clear() {
        try? FileManager.default.removeItem(at: root)
    }

    /// A folder of its own for one pick, so two photos called IMG_0001 don't meet.
    static func batch() -> URL {
        let dir = root.appendingPathComponent(String(UInt64(Date().timeIntervalSince1970 * 1_000_000)), isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// `name` in `dir`, or "name (2)" and so on if that's taken.
    static func free(_ dir: URL, _ name: String) -> URL {
        let ext = (name as NSString).pathExtension
        let stem = (name as NSString).deletingPathExtension
        var url = dir.appendingPathComponent(name)
        var n = 2
        while FileManager.default.fileExists(atPath: url.path) {
            url = dir.appendingPathComponent(ext.isEmpty ? "\(stem) (\(n))" : "\(stem) (\(n)).\(ext)")
            n += 1
        }
        return url
    }

    /// "2026-11-14 at 14.10.22", the way iOS names screenshots.
    static func stamp() -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd 'at' HH.mm.ss"
        return f.string(from: Date())
    }
}

/// "now", "5m", "14:02", "Yesterday", "Mon", "3 Nov".
func shortTime(_ date: Date, now: Date = Date()) -> String {
    let seconds = now.timeIntervalSince(date)
    if seconds < 60 { return "now" }
    if seconds < 3600 { return "\(Int(seconds / 60))m" }
    let calendar = Calendar.current
    if calendar.isDateInToday(date) { return date.formatted(date: .omitted, time: .shortened) }
    if calendar.isDateInYesterday(date) { return "Yesterday" }
    if seconds < 6 * 86400 { return date.formatted(.dateTime.weekday(.abbreviated)) }
    return date.formatted(.dateTime.day().month(.abbreviated))
}

/// "Today", "Yesterday", "Monday", "3 November".
func dayName(_ date: Date, now: Date = Date()) -> String {
    let calendar = Calendar.current
    if calendar.isDateInToday(date) { return "Today" }
    if calendar.isDateInYesterday(date) { return "Yesterday" }
    if now.timeIntervalSince(date) < 6 * 86400 { return date.formatted(.dateTime.weekday(.wide)) }
    return date.formatted(.dateTime.day().month(.wide))
}
