//! Turning numbers into words for the views.

use zipp_core::engine::{TransferInfo, TransferState, human_bytes};
use zipp_core::store::Direction;

pub fn rate(bytes_per_sec: f64) -> String {
    format!("{}/s", human_bytes(bytes_per_sec.max(0.0) as u64))
}

pub fn eta(secs: u64) -> String {
    match secs {
        0..=4 => "a few seconds left".into(),
        5..=59 => format!("about {} s left", secs.div_ceil(5) * 5),
        60..=3599 => {
            let m = secs.div_ceil(60);
            if m == 1 { "about a minute left".into() } else { format!("about {m} min left") }
        }
        _ => {
            let h = secs / 3600;
            let m = (secs % 3600).div_ceil(60);
            if m == 0 { format!("about {h} h left") } else { format!("about {h} h {m} min left") }
        }
    }
}

pub fn count(n: u64, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

pub fn summary(files: u64, bytes: u64) -> String {
    format!("{} · {}", count(files, "file", "files"), human_bytes(bytes))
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

pub fn status(t: &TransferInfo) -> String {
    let peer = t.peer.as_ref().map(|p| p.name.as_str()).unwrap_or("the other device");
    let skipped = if t.skipped > 0 { format!(" · {} skipped (links or unreadable)", t.skipped) } else { String::new() };
    let s = match &t.state {
        TransferState::Preparing => "Getting ready…".to_owned(),
        TransferState::Connecting => "Connecting…".to_owned(),
        TransferState::Reconnecting => format!("{} of {} · Connection lost, reconnecting…", human_bytes(t.done), human_bytes(t.total)),
        TransferState::Waiting => match t.direction {
            // The code first, where a narrow card won't cut it off: the receiver checks it matches
            // before marking this device as its owner's.
            Direction::Sent => match &t.code {
                Some(code) => format!("Code {code} · waiting for {peer}"),
                None => format!("Waiting for {peer} to accept"),
            },
            Direction::Received => "Waiting for you to accept".to_owned(),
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
        TransferState::Failed(why) => why.clone(),
        TransferState::Cancelled { by_peer: true } => format!("Cancelled by {peer}"),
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
        assert_eq!(eta(31), "about 35 s left");
        assert_eq!(eta(61), "about 2 min left");
        assert_eq!(eta(60), "about a minute left");
        assert_eq!(eta(3600), "about 1 h left");
        assert_eq!(eta(5400), "about 1 h 30 min left");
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
    fn counts() {
        assert_eq!(summary(1, 1), "1 file · 1 byte");
        assert_eq!(summary(3, 2_100_000_000), "3 files · 2.10 GB");
    }
}
