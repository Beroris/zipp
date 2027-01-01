# Architecture

```
platforms/windows   zipp.exe: tray, notifications, single instance, pickers, DPAPI
        │ implements Shell for
crates/zipp-ui      the window (Slint) and the controller behind it, platform-neutral
        │ drives
crates/zipp-core    identity, TLS, wire protocol, discovery, transfers, settings, history

platforms/cli       zipp: the command line, for servers and SSH; drives the core directly
platforms/ios       Zipp for iPhone and iPad: SwiftUI screens; drives the core through a bridge

vendor/i-slint-renderer-software   Slint's software renderer, patched for crisp text and icons
```

The core has no OS shell calls (a couple of file system calls std lacks are behind `fsx.rs`),
so macOS, Linux, Android and iOS get their own `platforms/*` crate and reuse it unchanged.

The computers share one look (`ui/theme.slint`), the same as the iPhone app's: pure greys with
no blue in them, hairline rims, small radii (7px controls, 12px panels), and the icon's orange kept
for the one main action on a page and for progress. A computer's window has its pages in a sidebar,
with this device and who may send to it at the foot, and the page on a panel a step up from the
window. The app's name and icon are in the title bar only. The software renderer draws large round
edges in visible steps, so nothing is a pill but the switches.

Under 2x, the patched renderer (`vendor/i-slint-renderer-software`, see its `ZIPP.md`) hints
text with skrifa's automatic hinter, strengthens light text's edges, and moves line icons onto the
pixel grid. The published renderer drew small text and icons soft and grey on a 100% screen.

## The iPhone app

A phone's screens are native SwiftUI (`platforms/ios/swift`), not Slint: sheets, pickers, the tab
bar (Liquid Glass on iOS 26 and later) and text sizes are the system's own. It doesn't use
`zipp-ui` at all. The Rust half is the core and a bridge (`platforms/ios/src/bridge.rs`) that
speaks JSON: a command goes in (`send`, `respond`, `show_code`, `set`...) and gets an answer,
and the engine's events come out, each with what a screen needs already worked out (a transfer's
progress and its line of status, the device list, the history). The bridge touches nothing of
iOS, so it's built and tested on any computer. Events are queued and turned into JSON on a
thread of the bridge's own, because the engine reports from the middle of its own work and the
bridge asks it things (the device list) to answer.

The pieces are joined at build time. `platforms/ios/build.rs` compiles the Swift files into a
static library; the Rust `main` passes the bridge's two ends to Swift's `zipp_app_main`, which
runs the SwiftUI app and doesn't return. `Store` (`swift/Core.swift`) holds what the screens
show and is the only thing that talks to the bridge.

The look follows the phone's light or dark setting (`swift/Theme.swift`): pure greys with no
tint, hairline edges, Geist, and the icon's orange only for progress and a screen's one main
button. Icons are Zipp's own line glyphs (`swift/Glyphs.swift`), drawn as shapes on a 24-point
grid. Home lists your own devices first, then anything else nearby, then what moved lately;
tapping a device asks what to send it.

Sending offers photos and videos, the camera, files or a folder, each through the system's own
picker (`swift/Send.swift`). The photo picker needs no permission and turns HEIC into JPEG.
Photos and camera shots are copied into the app's temporary "Outbox" folder first, because the
system takes its copies away once the picker returns. A web page shared to Zipp from another app
(`platforms/ios/share`) waits at the top of the device list for one of your own devices to be
picked.

iOS pauses Zipp in the background, so a phone receives only while Zipp is on screen. While it's
paused, iOS can take back its listening sockets, which then never accept another connection. So
when Zipp comes back on screen, `Engine::wake` listens
afresh on the same port and restarts discovery. Connections already open carry on. A sender that
finds nothing listening says Zipp isn't open there, rather than giving the bare socket error.
Receiving while closed would take a push from a server (how account-based apps do it), which Zipp
doesn't have. What it does instead: while anything is moving, Zipp holds a background task, so a
transfer under way keeps going for a while after Zipp leaves the screen. If iOS stops it anyway,
the Live Activity says it's paused, and resuming picks it up when Zipp is opened again.

## The zipp command

`platforms/cli` is Zipp without a window, for a server, a Raspberry Pi or anything reached over
SSH. It links only the core, so it builds as one static program (musl) that runs on any Linux;
`scripts/package-linux.sh` builds it for x86_64 and arm64 under the names
`scripts/install.sh` downloads from the latest release, so a release needs both files. `zipp service install` keeps
`zipp receive` running under systemd (a user service with lingering on, or a system one as root).

It is the same device as the desktop app on that computer: on Linux and macOS both use the same
settings folder, key and devices. Whichever starts first holds `zipp.lock` there, and the other
refuses to start. The command that holds it also listens on a loopback port, named with a random
secret in `control.json` (readable only by this user). A later `zipp send`, from another SSH
session while the service receives, finds the lock taken and runs inside that process over the
port instead of starting a second copy of the device: it sends its arguments, receives what the
command prints as JSON lines, and hangs up to stop it, as Ctrl-C would.

Nobody may be there to answer a request. Requests from your own devices need no answer. The
newest `zipp receive` running in a terminal (`Hub::answer_here`) asks about the others; with none,
they're turned down at once rather than left waiting two minutes. A server's devices are added with
`zipp pair`, which draws the pairing QR code in the terminal in fixed black on white, since a code
in a dark terminal's own colours comes out inverted and many scanners can't read that.

## What's arriving

The receiver shows a transfer as it lands, not only once it's done. The engine reports each file
as it's verified (`Event::Landed`, with its path while it's still named `name.zipp-part`) and
where everything ended up once it's placed (`Event::Placed`, the moves from partial to final
names). The controller (`crates/zipp-ui/src/arrive.rs`) keeps an `Arrival` per incoming transfer
and makes previews on a thread of their own: photos straight away (read by their contents, so the
partial name doesn't matter), videos once they're placed. The shell can make them itself
(`Shell::thumbnailer`). The iPhone app keeps its own list from the same two events and makes
its previews with ImageIO and AVFoundation, which read HEIC and video too.

Where it shows depends on the platform:

- **A phone:** the transfer's card on the Activity tab, with the newest previews, a bar, the
  time left and Cancel; once done, a sheet with the previews to swipe through, Save to Photos,
  Open and Share.
- **Windows:** cards in windows of their own, stacked up from the corner of the screen above the
  taskbar, so they show with Zipp's window closed (`Shell::card_corner`). They never take the
  focus or a taskbar button (`WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, set in `Shell::style_card`).
  The Win32 loop hands over to Slint's when the first card appears, as it does for the window.
- **macOS and Linux:** the same cards in the corner of Zipp's window, which is open while Zipp
  runs there.

On iOS a transfer either way is also a Live Activity on the Lock Screen and in the Dynamic Island,
and something that arrived while Zipp was off screen is a notification with a preview and Save to
Photos and Show in Zipp (`platforms/ios/swift/ZippKit.swift`). The Live Activity is drawn by a widget extension (`platforms/ios/widget`), which the Xcode project
builds and embeds. Its whole state must fit in 4 KB, so the photo in it is a JPEG of about 2 KB.

## Transport: TLS 1.3 over TCP

Chosen over QUIC for the first release:

- On a LAN, kernel TCP with segmentation offload is the cheapest way to move bytes; QUIC runs
  congestion control and per-packet crypto in user space, which costs more CPU per GB,
  especially on Windows.
- TCP gets through firewalls and odd network gear more reliably than UDP.
- rustls is mature and audited, and its TLS 1.3 is all this needs.

The protocol above TLS is just a byte stream of frames, so QUIC (via quinn, which uses the same
rustls) can be added as a second transport when transfers outside the local network arrive; NAT
hole punching is easier over UDP.

## Identity and trust

- Each device makes one ECDSA P-256 key and a self-signed certificate on first run. The
  device ID is SHA-256 of that certificate (as in Syncthing). Validity dates aren't checked;
  trust comes only from IDs.
- Both sides present certificates (mutual TLS). rustls makes each prove it holds its key.
- A sender that knows which device it wants (discovered, or one of your own) pins that ID in
  the handshake. An impostor at the right address fails before anything is sent.
- Your own devices: the two ends of a connection make an 8-digit code (`pairing.rs`) from the TLS
  session (the RFC 8446 exporter), both device IDs and a random number from each. A machine in the
  middle ends up with two sessions and two different codes. The receiver sends a hash of its number
  first (`Seal`), then the sender tells its own (`Nonce`), and the receiver tells the hashed one
  (`Reveal`) only once the request is the one being asked about (the app says so, with
  `Engine::asking`), so neither number can be chosen to make the codes match, and each
  try takes another request in front of the person, another send, or one of the five times a send
  reconnects by itself. A place among the waiting requests stays
  taken for a few seconds after such a sender goes. A sender shows the code while it waits for an answer, and the receiver's
  request asks whose device this is. Picking "Mine" after checking the codes match stores the
  sender as trusted: its transfers are accepted without asking from then on. Trust goes one
  way, from the receiver to the sender. (Older versions paired as a separate step; a
  `PairRequest` from one is now declined.)
- Versions up to 1.1 made the code from the session alone, which a machine in the middle could
  retry until both matched. They speak `zipp/1` (the TLS ALPN name; the code above needs
  `zipp/2`, and a device offers both). With one of those, sending and receiving work as before, but
  this version shows no code for it, won't mark it as yours from a request, and says to update it.
  An old receiver still shows its own code and offers to mark the sender, which can't be stopped
  from here: the sender says to ignore it. Each device only sees the version of what it's connected
  to, which may be the machine in the middle, so the new code has eight digits and the old one six,
  and the request says to check all eight. A Zipp code adds an old device safely. Devices already
  marked stay marked.
- In a stranger's name with more than five digits, all but the last three are shown as "#": otherwise the machine in
  the middle could call itself "Bob's PC · Code 4829 1307" and be believed. For the same reason the
  sender says "No code yet" until there is one, and a stranger's own words aren't shown when a
  transfer fails, only what kind of failure it was. Versions up to 1.1
  still show such a name.
- Receive modes: *everyone* (each transfer asks, except from your own devices), *your own
  devices only*, or *off*.
- Session resumption is disabled so every connection proves both keys again.

## Zipp codes

A Zipp code (`code.rs`) is a `zipp://` link, shown as a QR code (dark on white, with error
correction level Q so Zipp's mark can sit in the middle):

```
zipp://add?d=<device ID>&s=<secret>&a=192.168.1.20:41820&n=Main%20PC
zipp://once?…
```

The device ID is the full SHA-256 one, so the scanner pins it in the TLS handshake and reaches
exactly the device whose screen it read. The secret is 80 random bits that live for five minutes
(ten for "once") and only on that screen, so the device showing it knows that whoever presents it
saw it. That checks both ways with nothing to compare, unlike the 8-digit code. After the Hellos
the scanner sends `Claim { purpose, secret }`:

- *add*: the shower checks the secret (in constant time; it's spent at once), takes the scanner
  as one of its own and answers `PairAccept`; the scanner then does the same. Twenty wrong
  secrets throw away every code on show.
- *once*: an `Offer` follows. A good secret lets that one offer in without asking, whatever the
  receive mode, and binds the code to that sender so a reconnect part-way still counts. It's
  spent when the transfer finishes. A bad or used one only loses the pass: the offer is asked
  about like any other.

Only the code on screen works: switching tabs or closing the dialog takes it off show. A phone
reads codes with AVFoundation (`platforms/ios/swift/Pair.swift`), and the system Camera opens
`zipp://` links in Zipp. A computer pastes a copied code into Add by address.

## Sharing as a link

`share.rs` serves picked files to any browser on the network, for people without Zipp. It's
plain HTTP/1.1 on Zipp's own port: a connection whose first byte isn't a TLS handshake's (0x16)
is handed to it, so nothing new needs to get through a firewall. The path is a random 96-bit
token; anything else gets "not found", and so does everything once sharing stops (with Stop
sharing, when something else is shared, or when Zipp quits). The app says beside the link that it
isn't encrypted. The page lists each file to download and offers all of them as a zip.
It loads nothing from elsewhere: its font, Geist, comes from `/<token>/geist.ttf`.

The zip is stored, not compressed, with Zip64 only where sizes need it. Every CRC is worked out in
the background as soon as sharing starts, so the zip's length is known before its first byte and
the browser shows real progress. One request per connection, at most 16 at once, and nothing is
ever written.

Photos and videos get previews on the page. The core can't read images, so the UI makes them:
when sharing starts, a thread runs each through the platform's thumbnailer (the same one that
previews what arrives) and hands over a JPEG of at most 640
pixels through `share::Previews`, which holds the share weakly and stops once sharing does. The
page asks for each at `/<token>/p/<n>`; one not made yet answers 503, and the page asks again a
moment later. A tap on a photo opens it in the browser (`/<token>/v/<n>`, `inline`), only for
image types browsers show by themselves and never SVG or anything else that can run script.

## Wire protocol

Frames are `type u8, length u32 LE, payload`. The reader checks the length against a per-type
limit before allocating: 64 KB for control messages, 1 MB for data, 16 MB for an offer (which
arrives before anyone has approved anything).

```
sender (client)                         receiver (server)
  Hello                  ───────────▶
                         ◀───────────   Hello, Seal
  Nonce                  ───────────▶
  Offer                  ───────────▶   (person approves, or one of their own devices)
                         ◀───────────   Reveal (only when the person is being asked)
                         ◀───────────   Accept | Decline
  FileStart, Data…, FileEnd(sha256)   per file, in entry order
                         ◀───────────   Progress (bytes safely written)
  Done                   ───────────▶   (verify, move into place)
                         ◀───────────   Complete
```

Either side can send `Cancel` or `Abort` at any time. The receiver enforces the order strictly:
files arrive in entry order, never more bytes than announced, a file ends only when it's
complete, `Done` only after the last file.

An offer is a tree: each entry is one name and the index of an earlier folder entry (or the
root). There are no paths on the wire, so there's nothing to traverse.

## Receiving safely

`names.rs` cleans every name: `.`/`..`/empty are refused (only an attacker sends them);
characters Windows can't store become `_`; bidi overrides and zero-width characters are
removed; trailing dots and spaces go; `CON`, `NUL`, `COM1`… get a `_` prefix; long names are
cut, keeping the extension, to 255 UTF-16 units, or 255 bytes on Linux, which counts bytes.
A partial name is cut further so that its `.zipp-part` fits too. Names that collide (case-insensitively) inside
one folder are numbered.

`manifest.rs` places the offer: each top-level item gets a name free in the download folder
and arrives as `name.zipp-part`. Folders are made with `create_dir` and files with
`create_new`, so a transfer writes only into folders it made itself, never through an existing
file or link. When every file has passed its SHA-256 check, each top-level item is renamed into
place with `MoveFileExW` *without* replace, so nothing on disk is ever overwritten. When a
transfer is cancelled, declined or fails its check, the partial items are deleted.

## Resuming

If the connection drops after some data arrived, or either app quits (it says `Abort { Closing }`
rather than `Cancel`), the receiver keeps the partial items. Each receive is recorded in
`partials.json` (`resume.rs`) as it starts and checkpointed every 3 s, so even a receiver that
crashes or loses power leaves a usable record: the sending device, a fingerprint of the offer
(each entry's place, name, size and modified time), where each item went and how many bytes of
each file are on disk. A checkpoint counts only data it has flushed (`FlushFileBuffers`, from a
handle of its own, so the writing thread never waits), since after a power cut whatever was
still in Windows' cache is gone. When the same device offers the same files again, the request
says how much is already here, and on accept the receiver answers `Accept { resume: [(index,
bytes)] }`. The sender checks each point and starts those files from there.

Both sides hash the part already transferred from their own copy, so the final SHA-256 still
covers the whole file; a damaged partial fails the check rather than producing a damaged file.
The record is used only if everything is still where it was left and at least that long (files
that hadn't started yet were never created, and start from nothing). The check for free space
counts the room those files already take, which can be their whole size.
A send whose connection drops after the receiver accepted doesn't give up at once: it shows
"reconnecting" and tries again after 2, 5, 10, 20 and 30 s. The receiver accepts an attempt
that carries on from a record written to in the last 10 minutes without asking again: the
person already said yes to exactly these files from exactly this device, whose identity the
TLS handshake has just proved. So a Wi-Fi drop or a router restart heals by itself. Offering
the files and withdrawing them doesn't make a record any newer. A connection that dies without
a word is found by TCP keepalive (15 s idle, then probes 5 s apart), so a receiver waiting for
data that will never come lets go of the record in about a minute.

Usually it lets go sooner. When the same device, proved by the TLS handshake, comes back with the
same transfer while the old connection has been quiet for a second, the new one takes over and
the old one ends as a dropped connection, keeping its partial data. Keepalive doesn't run while
data is waiting to be sent, so on Linux a sender also watches `TCP_INFO` and gives up after about
30 s of resending with no answer, rather than the 15 minutes or so the kernel would wait.

While a request waits for an answer, its record is marked in use rather than taken out, so a
crash meanwhile doesn't lose it. Files are only created when their data starts, so the partial
names of transfers being received are also reserved in memory: two files of the same name
arriving at once get "x.bin" and "x (2).bin" rather than one partial file between them.

Records are dropped (and their data deleted) after 7 days, beyond the 16 most recent, or when
the same names arrive with different contents. At start, partial items in the download folder
that no record mentions and that haven't changed for a day are deleted.

A device often has several addresses, and some may lead nowhere (a VPN, a cable since unplugged).
The sender starts on the next address if one hasn't answered in 250 ms and keeps the first that
completes the handshake. Every attempt pins the same device ID, when it's known: a typed
address takes whoever answers there first, and keeps to that device once it has accepted.

## Bounded memory

Each transfer has one disk thread (reading or writing) joined to the network task by a channel
of at most 4 chunks of 256 KB, and buffers are recycled through a small pool. A 10 GB file goes
through the same couple of MB as a 10 KB one. Hashing happens on the disk thread.

Small files don't cross the channel one at a time. The sender's disk thread frames whole files of
up to 32 KB together into buffers of about 128 KB, and the receiver gathers its writes the same
way, waiting at most 20 ms. What's on the wire is unchanged. On Linux a file's room is reserved
with `fallocate`, so a full disk is found when a file starts and not part-way through it.

Big files are limited by the network and by SHA-256: over loopback the receiver spends about
1.4 s of CPU per GB, nearly all of it decrypting and hashing. Folders of many small files are
limited by antivirus: Defender scans each new file as it's closed, and sending 5,000 photo-sized
files between two copies ran at about 600 files a second with Defender using 2.4 cores and Zipp
0.4. Closing files on helper threads didn't change that, so it isn't done. The
`many_small_files` test (ignored by default) measures it.

## Idle cost

The engine is one thread running a single-threaded tokio runtime, blocked on the listening
sockets. Discovery (mdns-sd) is one thread blocked on its multicast socket, which re-checks
the network adapters every 20 s. Progress timers exist only while a transfer runs. There's no
polling.

The window is the expensive part, so it isn't there unless it's open. Until it's first opened
the app runs a plain Win32 message loop: one hidden window owns the tray icon, takes commands
from a second launch (`WM_COPYDATA`) and is woken for engine events, and Slint isn't started at
all. Opening the window starts Slint, whose event loop then also dispatches the hidden window's
messages. Closing it drops the window with its pixel buffer and models, and the process trims
its working set.

Measured on Windows 11 (release build started with `--background`, then opened, then closed):

| | Working set | Private |
|---|---|---|
| In the tray | 1.3 MB | 2.9 MB |
| Window open | 19.8 MB | 6.4 MB |
| Closed again | 4.0 MB | 4.6 MB |

CPU while idle, in the tray or with the window open: under one 16 ms scheduler tick a minute.
The release exe is about 15 MB; most of what is not code is Unicode data for text layout.

## Identity storage

The certificate and key live in `identity.bin`, encrypted with DPAPI for the current Windows
account. Copied to another PC or account it can't be decrypted, so the copy becomes a new device
rather than a clone of this one.

## Discovery

DNS-SD service `_zipp._tcp`. TXT: `v` (protocol), `id` (full device ID), `n` (name), `t`
(device kind). DNS-SD is what Bonjour (macOS, iOS) and NSD (Android) speak, so mobile apps
won't need raw multicast, which iOS allows only with a special entitlement. An advertisement
only *claims* an ID; the TLS pin is what checks it.
