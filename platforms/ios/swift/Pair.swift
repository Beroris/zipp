// Adding a device: this phone shows a code for the other device to scan, or scans the other's.
// "Make it mine" pairs the two for good; "Receive once" lets someone send one transfer.

import AVFoundation
import CoreImage
import SwiftUI
import UIKit

struct AddDeviceSheet: View {
    @EnvironmentObject private var store: Store
    @State private var purpose = "pair"
    @State private var code: String?
    @State private var until = Date()
    @State private var scanning = false

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                RoundButton(glyph: .close, label: "Close") { store.sheet = nil }
                Spacer()
                Text("Add a device").font(.geist(16, 600, relativeTo: .headline)).foregroundStyle(Color.zText)
                Spacer()
                RoundButton(glyph: .scan, label: "Scan a code") { scanning = true }
            }
            .padding(.top, 18)

            Segments(choice: $purpose, options: [("pair", "Make it mine"), ("once", "Receive once")])
                .padding(.top, 22)

            RoundedRectangle(cornerRadius: 28, style: .continuous)
                .fill(.white)
                .frame(width: 224, height: 224)
                .overlay {
                    if let code {
                        QRCode(text: code).padding(22)
                    }
                }
                .padding(.top, 30)

            VStack(spacing: 6) {
                Text(purpose == "pair" ? "Scan with your other device" : "Let someone send you one thing")
                    .font(.geist(18, 600, relativeTo: .title3))
                    .foregroundStyle(Color.zText)
                Text(
                    purpose == "pair"
                        ? "Open Zipp there and scan this. Each becomes the other's own device, so they send without asking."
                        : "Whoever scans this can send you one transfer without you having to accept it."
                )
                .font(.geist(13.5, relativeTo: .subheadline))
                .foregroundStyle(Color.zSecondary)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
                TimelineView(.periodic(from: .now, by: 1)) { context in
                    let left = max(0, Int(until.timeIntervalSince(context.date)))
                    Text("Works once · \(left / 60):\(String(format: "%02d", left % 60)) left")
                        .font(.geist(13, relativeTo: .footnote))
                        .monospacedDigit()
                        .foregroundStyle(Color.zSecondary)
                        .padding(.top, 8)
                        .onChange(of: left == 0) { _, expired in
                            if expired { show() }
                        }
                }
            }
            .padding(.horizontal, 16)
            .padding(.top, 24)

            Spacer(minLength: 16)
            Button("Scan a code instead") { scanning = true }
                .buttonStyle(BigButton(kind: .second))
                .padding(.bottom, 12)
        }
        .padding(.horizontal, 20)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .presentationBackground(Color.zBackground)
        .presentationCornerRadius(30)
        .presentationDetents([.large])
        .onAppear { show() }
        .onChange(of: purpose) { old, _ in
            Core.call("hide_code", ["purpose": old])
            show()
        }
        .onDisappear {
            // Off the screen, nobody can use it.
            Core.call("hide_code", ["purpose": purpose])
        }
        .fullScreenCover(isPresented: $scanning) {
            ScanView { text in
                scanning = false
                guard let text else { return }
                // Once the camera is out of the way.
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) { store.open(text: text) }
            }
        }
    }

    private func show() {
        let answer = Core.call("show_code", ["purpose": purpose])
        code = answer["text"] as? String
        until = Date().addingTimeInterval(TimeInterval((answer["secs"] as? NSNumber)?.intValue ?? 300))
    }
}

/// Two or three choices side by side, one picked.
private struct Segments: View {
    @Binding var choice: String
    let options: [(String, String)]

    var body: some View {
        HStack(spacing: 0) {
            ForEach(options, id: \.0) { value, title in
                Button {
                    withAnimation(.easeOut(duration: 0.18)) { choice = value }
                } label: {
                    Text(title)
                        .font(.geist(14, 500, relativeTo: .subheadline))
                        .foregroundStyle(choice == value ? Color.zText : Color.zSecondary)
                        .frame(maxWidth: .infinity, minHeight: 34)
                        .background {
                            if choice == value {
                                RoundedRectangle(cornerRadius: 9, style: .continuous)
                                    .fill(Color.zCard)
                                    .overlay(RoundedRectangle(cornerRadius: 9, style: .continuous).strokeBorder(Color.zLine, lineWidth: 1))
                            }
                        }
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(choice == value ? .isSelected : [])
            }
        }
        .padding(3)
        .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(Color.zRaised))
    }
}

// MARK: - A code that was read

struct FoundSheet: View {
    @EnvironmentObject private var store: Store
    let found: Found

    private var pairs: Bool { found.kind == "pair" }

    var body: some View {
        SheetBody {
            HStack(alignment: .top, spacing: 12) {
                GlyphTile(glyph: .device(found.device), size: 44)
                VStack(alignment: .leading, spacing: 1) {
                    Text(pairs ? "Add \(found.name)?" : "Send to \(found.name)?")
                        .font(.geist(19, 600, relativeTo: .title3))
                        .tracking(-0.3)
                        .foregroundStyle(Color.zText)
                        .fixedSize(horizontal: false, vertical: true)
                    Text("ID \(found.detail)")
                        .font(.geist(13, relativeTo: .footnote))
                        .foregroundStyle(Color.zSecondary)
                }
                Spacer(minLength: 0)
            }
            Text(
                pairs
                    ? "It becomes one of your devices, and this one becomes one of its. They send to each other without asking."
                    : "Its code lets you send it one transfer, which it takes without asking."
            )
            .font(.geist(14, relativeTo: .subheadline))
            .foregroundStyle(Color.zSecondary)
            .fixedSize(horizontal: false, vertical: true)
            .padding(.top, 16)

            if case .failed(let why) = store.pairing {
                Text(why)
                    .font(.geist(14, 500, relativeTo: .subheadline))
                    .foregroundStyle(Color.zText)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.top, 12)
            }

            Spacer(minLength: 16)
            VStack(spacing: 10) {
                if pairs {
                    Button(store.pairing == .busy ? "Adding" : "Add to my devices") { store.pair(found) }
                        .buttonStyle(BigButton(kind: .main))
                        .disabled(store.pairing == .busy)
                } else {
                    Button("Choose what to send") { store.sheet = .send(.once(found)) }
                        .buttonStyle(BigButton(kind: .main))
                }
                Button("Cancel") { store.sheet = nil }.buttonStyle(BigButton(kind: .plain))
            }
            .padding(.bottom, 8)
        }
        .presentationDetents([.height(360)])
    }
}

// MARK: - The QR code

/// A QR code drawn from its squares, with rounded corner marks. Always black on white, so any
/// camera reads it.
struct QRCode: View {
    let text: String
    @State private var squares: [[Bool]] = []

    var body: some View {
        Canvas { context, size in
            let n = squares.count
            guard n > 20 else { return }
            let cell = min(size.width, size.height) / CGFloat(n)
            func corner(_ x: Int, _ y: Int) -> Bool {
                (x < 7 && y < 7) || (x >= n - 7 && y < 7) || (x < 7 && y >= n - 7)
            }
            var dots = Path()
            for y in 0..<n {
                for x in 0..<n where squares[y][x] && !corner(x, y) {
                    // A hair over, so neighbours leave no seam.
                    dots.addRect(CGRect(x: CGFloat(x) * cell, y: CGFloat(y) * cell, width: cell + 0.25, height: cell + 0.25))
                }
            }
            context.fill(dots, with: .color(.black))
            for (x, y) in [(0, 0), (n - 7, 0), (0, n - 7)] {
                let ring = CGRect(x: CGFloat(x) * cell + cell / 2, y: CGFloat(y) * cell + cell / 2, width: 6 * cell, height: 6 * cell)
                context.stroke(Path(roundedRect: ring, cornerRadius: cell * 1.4), with: .color(.black), lineWidth: cell)
                let middle = CGRect(x: CGFloat(x + 2) * cell, y: CGFloat(y + 2) * cell, width: 3 * cell, height: 3 * cell)
                context.fill(Path(roundedRect: middle, cornerRadius: cell * 0.7), with: .color(.black))
            }
        }
        .aspectRatio(1, contentMode: .fit)
        .task(id: text) { squares = Self.squares(of: text) }
        .accessibilityLabel("A QR code for the other device to scan")
    }

    /// The code's squares, top row first, without the white margin.
    static func squares(of text: String) -> [[Bool]] {
        guard let filter = CIFilter(name: "CIQRCodeGenerator") else { return [] }
        filter.setValue(Data(text.utf8), forKey: "inputMessage")
        filter.setValue("M", forKey: "inputCorrectionLevel")
        guard let output = filter.outputImage, let image = CIContext().createCGImage(output, from: output.extent) else { return [] }
        let (w, h) = (image.width, image.height)
        var pixels = [UInt8](repeating: 255, count: w * h)
        let drawn = pixels.withUnsafeMutableBytes { buffer -> Bool in
            guard let context = CGContext(data: buffer.baseAddress, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w, space: CGColorSpaceCreateDeviceGray(), bitmapInfo: CGImageAlphaInfo.none.rawValue) else { return false }
            context.interpolationQuality = .none
            context.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
            return true
        }
        guard drawn else { return [] }
        var rows = (0..<h).map { y in (0..<w).map { x in pixels[y * w + x] < 128 } }
        while let first = rows.first, !first.contains(true) { rows.removeFirst() }
        while let last = rows.last, !last.contains(true) { rows.removeLast() }
        let left = rows.compactMap { $0.firstIndex(of: true) }.min() ?? 0
        let right = rows.compactMap { $0.lastIndex(of: true) }.max() ?? -1
        guard right >= left else { return [] }
        return rows.map { Array($0[left...right]) }
    }
}

// MARK: - Scanning

/// The camera, looking for a Zipp code. `done` gets what it read, or nil if it was closed.
struct ScanView: View {
    let done: (String?) -> Void
    @State private var allowed: Bool?

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            if allowed == true {
                CameraScanner(found: { done($0) }).ignoresSafeArea()
                RoundedRectangle(cornerRadius: 28, style: .continuous)
                    .strokeBorder(.white.opacity(0.9), lineWidth: 2)
                    .frame(width: 240, height: 240)
            } else if allowed == false {
                VStack(spacing: 12) {
                    Text("Zipp can't use the camera")
                        .font(.geist(18, 600, relativeTo: .title3))
                    Text("Allow the camera for Zipp in Settings to scan a code, or paste one you copied.")
                        .font(.geist(14, relativeTo: .subheadline))
                        .multilineTextAlignment(.center)
                        .opacity(0.7)
                    Button("Open Settings") {
                        if let url = URL(string: UIApplication.openSettingsURLString) { UIApplication.shared.open(url) }
                    }
                    .font(.geist(15, 600))
                    .padding(.top, 6)
                }
                .foregroundStyle(.white)
                .padding(.horizontal, 36)
            }
            VStack {
                HStack {
                    RoundButton(glyph: .close, label: "Close", fill: Color(white: 0.16)) { done(nil) }
                        .environment(\.colorScheme, .dark)
                    Spacer()
                }
                Spacer()
                if allowed == true {
                    Text("Point the camera at the code on the other device")
                        .font(.geist(14, 500, relativeTo: .subheadline))
                        .foregroundStyle(.white)
                        .multilineTextAlignment(.center)
                        .padding(.bottom, 14)
                }
                Button("Paste a code") {
                    done(UIPasteboard.general.string ?? "")
                }
                .buttonStyle(BigButton(kind: .second))
                .environment(\.colorScheme, .dark)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 14)
        }
        .task {
            allowed = await AVCaptureDevice.requestAccess(for: .video)
        }
    }
}

private struct CameraScanner: UIViewControllerRepresentable {
    let found: (String) -> Void

    func makeUIViewController(context: Context) -> ScannerController {
        let controller = ScannerController()
        controller.found = found
        return controller
    }

    func updateUIViewController(_ controller: ScannerController, context: Context) {}
}

private final class ScannerController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    var found: ((String) -> Void)?
    private let session = AVCaptureSession()
    private let queue = DispatchQueue(label: "zipp.scanner")
    private var layer: AVCaptureVideoPreviewLayer?
    private var read = false

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        guard let camera = AVCaptureDevice.default(for: .video),
              let input = try? AVCaptureDeviceInput(device: camera),
              session.canAddInput(input)
        else { return }
        session.addInput(input)
        let output = AVCaptureMetadataOutput()
        guard session.canAddOutput(output) else { return }
        session.addOutput(output)
        output.setMetadataObjectsDelegate(self, queue: .main)
        output.metadataObjectTypes = [.qr]
        let preview = AVCaptureVideoPreviewLayer(session: session)
        preview.videoGravity = .resizeAspectFill
        preview.frame = view.bounds
        view.layer.addSublayer(preview)
        layer = preview
        let session = session
        queue.async { session.startRunning() }
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        layer?.frame = view.bounds
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        let session = session
        queue.async { session.stopRunning() }
    }

    func metadataOutput(_ output: AVCaptureMetadataOutput, didOutput objects: [AVMetadataObject], from connection: AVCaptureConnection) {
        guard !read, let text = objects.compactMap({ ($0 as? AVMetadataMachineReadableCodeObject)?.stringValue }).first else { return }
        read = true
        UINotificationFeedbackGenerator().notificationOccurred(.success)
        found?(text)
    }
}
