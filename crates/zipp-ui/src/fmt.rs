//! Turning numbers into words for the views.

use zipp_core::engine::{TransferInfo, TransferState, human_bytes};
use zipp_core::store::Direction;

pub fn rate(bytes_per_sec: f64) -> String {
    format!("{}/s", human_bytes(bytes_per_sec.max(0.0) as u64))
}

/// The time left, in whole words as Windows' own copy dialog has it, rounded up: seconds to the
/// next 5, the rest to the next minute (which can make it the next hour).
pub fn eta(secs: u64) -> String {
    if secs < 5 {
        return "a few seconds left".into();
    }
    if secs < 60 {
        let s = secs.div_ceil(5) * 5;
        if s < 60 {
            return format!("about {s} seconds left");
        }
    }
    let m = secs.div_ceil(60);
    let (h, m) = (m / 60, m % 60);
    let hours = match h {
        0 => String::new(),
        1 if m == 0 => return "about an hour left".into(),
        1 => "1 hour".into(),
        _ => format!("{h} hours"),
    };
    let minutes = match m {
        0 => String::new(),
        1 if h == 0 => return "about a minute left".into(),
        1 => "1 minute".into(),
        _ => format!("{m} minutes"),
    };
    let both = [hours, minutes].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    format!("about {both} left")
}

/// Why a transfer failed, without the file's name where it repeats the title it's under:
/// "Couldn't save it: another app is using it".
pub fn reason(why: &str, title: &str) -> String {
    if title.is_empty() {
        return why.to_owned();
    }
    why.replacen(&format!(" {title}: "), " it: ", 1)
}

pub fn count(n: u64, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

pub fn summary(files: u64, bytes: u64) -> String {
    format!("{} · {}", count(files, "file", "files"), human_bytes(bytes))
}

/// " · 2 left out": links and unreadable files inside folders that weren't sent, or nothing.
pub fn left_out(n: u64) -> String {
    if n == 0 { String::new() } else { format!(" · {n} left out") }
}

/// Sent whole, but never confirmed: it may well be there. Said more softly than a failure. That
/// includes asking whether it got there, stopped by hand: still not known either way.
pub fn unsure(t: &TransferInfo) -> bool {
    t.unconfirmed && matches!(t.state, TransferState::Failed(_) | TransferState::Cancelled { by_peer: false })
}

/// What a device's line says of a send that may have arrived.
pub const UNSURE_LINE: &str = "May have arrived · not confirmed";

/// Asked whether it got there, and nothing more was sent: the other device has no record of it,
/// or only part of it and the files have changed since, or (asked from History) the files have.
/// Sending it now is Send again.
pub fn changed(t: &TransferInfo) -> bool {
    use zipp_core::engine::{CANT_CHECK, CHANGED_SINCE, FORGOTTEN, NOT_THERE, PART_THERE};
    matches!(&t.state, TransferState::Failed(why) if why == CHANGED_SINCE || why == NOT_THERE || why == CANT_CHECK || why == PART_THERE || why == FORGOTTEN)
}

/// What follows a "·": "Didn't send · the other device stopped answering".
pub fn after_dot(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_lowercase().chain(c).collect()).unwrap_or_default()
}

/// Asked from History whether it got there, with its files moved or deleted since: nothing to
/// ask about, or to send again.
pub fn moved(t: &TransferInfo) -> bool {
    matches!(&t.state, TransferState::Failed(why) if why == zipp_core::engine::MOVED_SINCE)
}

/// Asked whether it got there, and only part had: Try again (the same send) sends the rest.
pub fn part_there(t: &TransferInfo) -> bool {
    matches!(&t.state, TransferState::Failed(why) if why == zipp_core::engine::PART_THERE)
}

/// What a device's line says of that.
pub fn changed_line(t: &TransferInfo) -> &'static str {
    match &t.state {
        TransferState::Failed(why) if why == zipp_core::engine::NOT_THERE => "No record of it arriving",
        TransferState::Failed(why) if why == zipp_core::engine::CANT_CHECK => "Changed since it was sent · not checked",
        TransferState::Failed(why) if why == zipp_core::engine::PART_THERE => "Only part arrived",
        TransferState::Failed(why) if why == zipp_core::engine::FORGOTTEN => "May have arrived · can't be checked",
        _ => "Only part arrived · changed since",
    }
}

/// What trying a send again does: 0 tries again, 1 checks whether it arrived (it may have), 2
/// sends it afresh (it isn't there, or has changed).
pub fn again(t: &TransferInfo) -> i32 {
    if part_there(t) {
        0
    } else if changed(t) {
        2
    } else if unsure(t) {
        1
    } else {
        0
    }
}

/// Why one didn't get there, for History, which has no Try again: without what to do about it.
pub fn without_advice(why: &str) -> &str {
    [". Retrying picks up", ". Send again sends", ". Try again", ". Check to find out"].iter().filter_map(|a| why.find(a)).min().map_or(why, |k| &why[..k])
}

/// 0 waiting, 1 moving, 2 done, 3 failed, 4 cancelled or declined.
pub fn state_code(s: &TransferState) -> i32 {
    match s {
        TransferState::Preparing | TransferState::Connecting | TransferState::Waiting => 0,
        TransferState::Transferring | TransferState::Reconnecting => 1,
        TransferState::Done => 2,
        TransferState::Failed(_) => 3,
        TransferState::Cancelled { .. } | TransferState::Declined(_) => 4,
    }
}

pub fn peer_line(t: &TransferInfo) -> String {
    match (&t.peer, t.direction) {
        (Some(p), Direction::Sent) => format!("To {}", p.name),
        (Some(p), Direction::Received) => format!("From {}", p.name),
        (None, _) => String::new(),
    }
}

/// What a moving transfer is doing, over its bar: "Sending", "Receiving", and at the end
/// "Saving on Desk PC…", "Saving…" or "Waiting for Desk PC to confirm…". All sent but not yet
/// confirmed, while it's reached again: "Reconnecting to confirm…", "Checking with Desk PC…".
pub fn doing(t: &TransferInfo) -> String {
    let peer = t.peer.as_ref().map(|p| p.name.as_str()).unwrap_or("the other device");
    match (t.direction, &t.state) {
        (Direction::Sent, TransferState::Reconnecting) if t.stalled => "Reconnecting to confirm…".to_owned(),
        (Direction::Sent, TransferState::Preparing | TransferState::Connecting | TransferState::Waiting) if t.stalled => format!("Checking with {peer}…"),
        (Direction::Sent, _) if t.finishing => format!("Saving on {peer}…"),
        (Direction::Received, _) if t.finishing => "Saving…".to_owned(),
        (_, _) if t.stalled => format!("Waiting for {peer} to confirm…"),
        (Direction::Sent, _) => "Sending".to_owned(),
        (Direction::Received, _) => "Receiving".to_owned(),
    }
}

/// Under the bar once it has all gone across: where it stands.
pub fn note(t: &TransferInfo) -> String {
    match (&t.state, t.direction) {
        (_, Direction::Received) => "All here · too late to cancel".to_owned(),
        _ if !t.stalled => "All sent · too late to cancel".to_owned(),
        (TransferState::Reconnecting, _) => "All sent · the connection dropped".to_owned(),
        (TransferState::Preparing | TransferState::Connecting | TransferState::Waiting, _) => "All sent · no confirmation came back".to_owned(),
        _ if t.finishing => "All sent · taking longer than usual".to_owned(),
        _ => "All sent · no word back yet".to_owned(),
    }
}

pub fn status(t: &TransferInfo) -> String {
    let peer = t.peer.as_ref().map(|p| p.name.as_str()).unwrap_or("the other device");
    let skipped = left_out(t.skipped as u64);
    let s = match &t.state {
        TransferState::Preparing if t.stalled => format!("All sent · checking with {peer}…"),
        TransferState::Preparing => "Getting ready…".to_owned(),
        // It had all gone across: only the word that it's there is missing.
        TransferState::Reconnecting if t.stalled => "All sent · reconnecting to confirm…".to_owned(),
        TransferState::Connecting | TransferState::Waiting if t.stalled => format!("All sent · checking with {peer}…"),
        TransferState::Connecting => "Connecting…".to_owned(),
        TransferState::Reconnecting => format!("{} of {} · connection lost, reconnecting…", human_bytes(t.done), human_bytes(t.total)),
        TransferState::Waiting => match t.direction {
            // The code first, where a narrow card won't cut it off: the receiver checks it matches
            // before marking this device as its owner's.
            Direction::Sent => match &t.code {
                Some(code) => format!("Code {code} · waiting for {peer}"),
                // It may show a code of its own, which proves nothing.
                None if t.no_code => format!("Ignore any code it shows · update Zipp on {peer}"),
                // Said first, so nothing in the other device's name passes for one.
                None if t.link.is_none() => format!("No code yet · waiting for {peer}"),
                None => format!("Waiting for {peer} to accept"),
            },
            Direction::Received => "Waiting for you to accept".to_owned(),
        },
        // All of it is there: the receiver checks the last of it and puts it in place.
        TransferState::Transferring if t.stalled => format!("{} · waiting for {peer} to confirm", human_bytes(t.total)),
        TransferState::Transferring if t.finishing => match t.direction {
            Direction::Sent => format!("{} · saving on {peer}…", human_bytes(t.total)),
            Direction::Received => format!("{} · saving…", human_bytes(t.total)),
        },
        TransferState::Transferring => {
            let mut s = format!("{} of {}", human_bytes(t.done), human_bytes(t.total));
            if t.rate > 1.0 {
                s += &format!(" · {}", rate(t.rate));
            }
            if let Some(e) = t.eta_secs {
                s += &format!(" · {}", eta(e));
            }
            s
        }
        TransferState::Done if t.link.is_some() => match t.direction {
            Direction::Sent => format!("Opened on {peer}"),
            Direction::Received => "Opened in your browser".to_owned(),
        },
        TransferState::Done => match t.direction {
            Direction::Sent => format!("Sent · {}", summary(t.files, t.total)),
            Direction::Received => {
                let dir = t.saved_to.first().and_then(|p| p.parent()).and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if dir.is_empty() { format!("Received · {}", summary(t.files, t.total)) } else { format!("Saved to {dir} · {}", summary(t.files, t.total)) }
            }
        },
        TransferState::Failed(why) => reason(why, &t.title),
        TransferState::Cancelled { by_peer: true } => format!("Cancelled by {peer}"),
        TransferState::Cancelled { by_peer: false } if t.unconfirmed => "May have arrived · stopped checking".to_owned(),
        TransferState::Cancelled { by_peer: false } => "Cancelled".to_owned(),
        TransferState::Declined(r) => {
            if *r == zipp_core::proto::DeclineReason::Declined && t.direction == Direction::Sent {
                format!("{peer} declined")
            } else {
                zipp_core::engine::decline_text(*r).to_owned()
            }
        }
    };
    s + &skipped
}

/// A path cut to about `max` characters by dropping folders from the middle, keeping the drive
/// and the last folders: "C:\Users\…\Pictures\Received".
pub fn short_path(p: &std::path::Path, max: usize) -> String {
    let full = p.display().to_string();
    if full.chars().count() <= max {
        return full;
    }
    let sep = if full.contains('\\') { '\\' } else { '/' };
    let parts: Vec<&str> = full.split(sep).collect();
    if parts.len() < 3 {
        return full;
    }
    let head = parts[0];
    let mut tail: Vec<&str> = Vec::new();
    let mut len = head.chars().count() + 2;
    for part in parts[1..].iter().rev() {
        let add = part.chars().count() + 1;
        if !tail.is_empty() && len + add > max {
            break;
        }
        len += add;
        tail.push(part);
    }
    if tail.len() + 1 >= parts.len() {
        return full;
    }
    tail.reverse();
    format!("{head}{sep}…{sep}{}", tail.join(&sep.to_string()))
}

pub fn progress(t: &TransferInfo) -> f32 {
    if t.state == TransferState::Done {
        return 1.0;
    }
    if t.total == 0 {
        return 0.0;
    }
    (t.done as f64 / t.total as f64).clamp(0.0, 1.0) as f32
}

/// A Unix time in local time, the way the lists show it: "14:32" today, "Yesterday 09:10",
/// "3 Nov" this year, "3 Nov 2025" before. For macOS, Linux and iOS; Windows asks its locale.
#[cfg(unix)]
pub fn local_time(unix: i64) -> String {
    fn local(unix: i64) -> Option<libc::tm> {
        let t = unix as libc::time_t;
        let mut out: libc::tm = unsafe { std::mem::zeroed() };
        (!unsafe { libc::localtime_r(&t, &mut out) }.is_null()).then_some(out)
    }
    let (Some(t), Some(now)) = (local(unix), local(zipp_core::store::now_secs())) else { return String::new() };
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let time = format!("{:02}:{:02}", t.tm_hour, t.tm_min);
    let month = MONTHS[t.tm_mon.clamp(0, 11) as usize];
    let yesterday = (t.tm_year == now.tm_year && t.tm_yday + 1 == now.tm_yday) || (t.tm_year + 1 == now.tm_year && now.tm_yday == 0 && t.tm_mon == 11 && t.tm_mday == 31);
    if t.tm_year == now.tm_year && t.tm_yday == now.tm_yday {
        time
    } else if yesterday {
        format!("Yesterday {time}")
    } else if t.tm_year == now.tm_year {
        format!("{} {month}", t.tm_mday)
    } else {
        format!("{} {month} {}", t.tm_mday, t.tm_year + 1900)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_reads_naturally() {
        assert_eq!(eta(2), "a few seconds left");
        assert_eq!(eta(31), "about 35 seconds left");
        assert_eq!(eta(57), "about a minute left");
        assert_eq!(eta(61), "about 2 minutes left");
        assert_eq!(eta(60), "about a minute left");
        // Rounded up into the next hour, never "60 minutes".
        assert_eq!(eta(3599), "about an hour left");
        assert_eq!(eta(3600), "about an hour left");
        assert_eq!(eta(3601), "about 1 hour 1 minute left");
        assert_eq!(eta(5400), "about 1 hour 30 minutes left");
        assert_eq!(eta(7141), "about 2 hours left");
    }

    #[test]
    fn long_paths_lose_their_middle() {
        let p = std::path::Path::new(r"C:\Users\Someone\AppData\Local\Temp\a\very\deep\Received");
        let s = short_path(p, 30);
        assert!(s.starts_with(r"C:\…\") && s.ends_with(r"\deep\Received"), "{s}");
        assert!(s.chars().count() <= 30, "{s}");
        assert_eq!(short_path(std::path::Path::new(r"C:\Downloads"), 30), r"C:\Downloads");
        // One very long folder name is kept rather than dropped.
        let long = format!(r"C:\{}", "x".repeat(80));
        assert!(short_path(std::path::Path::new(&long), 30).ends_with("xxx"));
    }

    #[test]
    fn reasons_dont_repeat_the_name() {
        assert_eq!(reason("Couldn't save Screen recording.mp4: another app is using it", "Screen recording.mp4"), "Couldn't save it: another app is using it");
        assert_eq!(reason("The other device stopped answering", "notes.txt"), "The other device stopped answering");
    }

    #[test]
    fn counts() {
        assert_eq!(summary(1, 1), "1 file · 1 byte");
        assert_eq!(summary(3, 2_100_000_000), "3 files · 2.10 GB");
    }
}
