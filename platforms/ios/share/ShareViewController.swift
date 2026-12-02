// Zipp in the share sheet. Takes the web page being shared (a URL, or the first http(s) link
// in shared text) and opens Zipp with zipp://send?u=<page>, which stages it on the Send page
// to open on another of your devices. No UI of its own unless there's no page to send.

import UIKit
import UniformTypeIdentifiers

@objc(ZippShareViewController)
final class ShareViewController: UIViewController {
    private var started = false

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .clear
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        // Open from here: only once the view is on screen does the responder chain reach the
        // application.
        guard !started else { return }
        started = true
        let providers = (extensionContext?.inputItems as? [NSExtensionItem] ?? []).flatMap { $0.attachments ?? [] }
        findPage(providers) { page in
            DispatchQueue.main.async { self.send(page) }
        }
    }

    private func send(_ page: URL?) {
        guard let page, let link = sendLink(page) else {
            tell("No web page to send", "Share a page or a link to send it to another of your devices.")
            return
        }
        open(link) { opened in
            if opened {
                self.extensionContext?.completeRequest(returningItems: nil)
            } else {
                // Nothing else can open Zipp from here. Zipp's code scanner takes the same
                // link pasted, so copy it and say where to paste it.
                UIPasteboard.general.string = link.absoluteString
                self.tell("Couldn't open Zipp", "The page is copied. In Zipp, tap the scan button on the Send page, then Paste a code.")
            }
        }
    }

    private func tell(_ title: String, _ message: String) {
        let alert = UIAlertController(title: title, message: message, preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: "OK", style: .default) { _ in
            self.extensionContext?.completeRequest(returningItems: nil)
        })
        present(alert, animated: true)
    }

    /// Asks the application object to open `url`. Extensions can't name UIApplication.shared,
    /// but the app's instance sits at the end of the responder chain.
    private func open(_ url: URL, done: @escaping (Bool) -> Void) {
        let selector = NSSelectorFromString("openURL:options:completionHandler:")
        var responder: UIResponder? = self
        while let r = responder {
            if r.isKind(of: NSClassFromString("UIApplication")!), r.responds(to: selector) {
                // The application keeps the block until the open finishes, so it must be
                // @escaping: Swift traps when a block it took for non-escaping outlives the call.
                typealias Open = @convention(c) (AnyObject, Selector, NSURL, NSDictionary, @escaping @convention(block) (Bool) -> Void) -> Void
                let call = unsafeBitCast(r.method(for: selector), to: Open.self)
                call(r, selector, url as NSURL, NSDictionary(), { ok in DispatchQueue.main.async { done(ok) } })
                return
            }
            responder = r.next
        }
        done(false)
    }
}

/// zipp://send?u=<page>, with everything but ASCII letters, digits and -._~ percent-encoded
/// ('+' too: Zipp reads it as a space).
func sendLink(_ page: URL) -> URL? {
    var keep = CharacterSet()
    keep.insert(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~")
    guard let u = page.absoluteString.addingPercentEncoding(withAllowedCharacters: keep) else { return nil }
    return URL(string: "zipp://send?u=" + u)
}

private func isWeb(_ url: URL) -> Bool {
    let scheme = url.scheme?.lowercased()
    return scheme == "http" || scheme == "https"
}

/// The first http(s) address in `text`.
func firstWebLink(_ text: String) -> URL? {
    guard let detector = try? NSDataDetector(types: NSTextCheckingResult.CheckingType.link.rawValue) else { return nil }
    let range = NSRange(text.startIndex..., in: text)
    return detector.matches(in: text, range: range).lazy.compactMap { $0.url }.first(where: isWeb)
}

/// A shared URL first; failing that, the first link in shared text.
private func findPage(_ providers: [NSItemProvider], done: @escaping (URL?) -> Void) {
    let url = UTType.url.identifier
    let text = UTType.plainText.identifier
    if let p = providers.first(where: { $0.hasItemConformingToTypeIdentifier(url) }) {
        p.loadItem(forTypeIdentifier: url) { item, _ in
            if let u = (item as? URL) ?? (item as? String).flatMap(URL.init(string:)), isWeb(u) {
                done(u)
            } else {
                findText(providers, text, done)
            }
        }
    } else {
        findText(providers, text, done)
    }
}

private func findText(_ providers: [NSItemProvider], _ type: String, _ done: @escaping (URL?) -> Void) {
    guard let p = providers.first(where: { $0.hasItemConformingToTypeIdentifier(type) }) else { return done(nil) }
    p.loadItem(forTypeIdentifier: type) { item, _ in
        let s = (item as? String) ?? (item as? Data).flatMap { String(data: $0, encoding: .utf8) } ?? ""
        done(firstWebLink(s))
    }
}
