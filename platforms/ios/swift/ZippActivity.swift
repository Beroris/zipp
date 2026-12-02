// What a Live Activity shows of a transfer. Both the app (which starts and updates it) and the
// widget extension (which draws it) compile this file: ActivityKit pairs them up by the type's
// name, so it must stay the same in both.

import ActivityKit
import Foundation

@available(iOS 16.1, *)
struct ZippTransferAttributes: ActivityAttributes {
    struct ContentState: Codable, Hashable {
        /// 0 starting, 1 moving, 2 done, 3 didn't finish, 4 paused (iOS stopped Zipp in the
        /// background; it carries on once Zipp is open again).
        var phase: Int
        var progress: Double
        /// "12 photos and videos", "Holiday", "report.pdf"
        var title: String
        /// "920 MB of 1.4 GB", or why it stopped.
        var moved: String
        /// "6 s left", or "".
        var left: String
        /// A tiny JPEG of the newest photo. A Live Activity's whole state has to fit in 4 KB.
        var thumb: Data?
    }

    var incoming: Bool
    /// "Main PC"
    var peer: String
}
