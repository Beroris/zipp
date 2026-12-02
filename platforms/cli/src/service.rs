//! `zipp service`: keeps `zipp receive` running in the background with systemd, from start-up,
//! whether or not anyone is signed in.
//!
//! As a normal user it's a user service (`~/.config/systemd/user/zipp.service`), with lingering
//! on so it starts at boot rather than at sign-in. As root it's a system service.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::sys;

const USAGE: &str = "Usage: zipp service install|remove|status|logs";

fn unit_name() -> String {
    match sys::profile_arg() {
        Some(p) => format!("zipp-{}.service", p.to_lowercase()),
        None => "zipp.service".into(),
    }
}

#[cfg(unix)]
fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

fn unit_path() -> PathBuf {
    if is_root() {
        PathBuf::from("/etc/systemd/system").join(unit_name())
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| sys::home().join(".config"));
        base.join("systemd/user").join(unit_name())
    }
}

/// `systemctl`, as the user or for the system.
fn systemctl(args: &[&str]) -> bool {
    let mut c = Command::new("systemctl");
    if !is_root() {
        c.arg("--user");
    }
    c.args(args).status().is_ok_and(|s| s.success())
}

fn has_systemd() -> bool {
    std::path::Path::new("/run/systemd/system").exists()
}

pub fn run(args: &[String]) -> i32 {
    if !cfg!(target_os = "linux") {
        eprintln!("zipp service works on Linux with systemd. Elsewhere, keep zipp receive running another way.");
        return 1;
    }
    match args.first().map(String::as_str) {
        Some("install") => install(),
        Some("remove") => remove(),
        Some("status") => i32::from(!systemctl(&["status", "--no-pager", &unit_name()])),
        Some("logs") => {
            let mut c = Command::new("journalctl");
            if !is_root() {
                c.arg("--user");
            }
            let ok = c.args(["-u", &unit_name(), "-n", "50", "-f"]).status().is_ok_and(|s| s.success());
            i32::from(!ok)
        }
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}

fn install() -> i32 {
    if !has_systemd() {
        eprintln!("This system doesn't run systemd, so zipp can't set itself up as a service.");
        eprintln!("Start it some other way, for example: nohup zipp receive >~/zipp.log 2>&1 &");
        return 1;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Couldn't tell where zipp is: {e}");
            return 1;
        }
    };
    let mut exec = format!("\"{}\"", exe.display());
    if let Some(p) = sys::profile_arg() {
        exec.push_str(&format!(" --profile {p}"));
    }
    exec.push_str(" receive");
    // System services get no HOME; zipp keeps its settings under it.
    let env = if is_root() {
        format!(
            "Environment=HOME={}
",
            sys::home().display()
        )
    } else {
        String::new()
    };
    let unit = format!(
        "[Unit]
Description=Zipp: receive files from your devices on this network
Wants=network-online.target
After=network-online.target

[Service]
ExecStart={exec}
Restart=on-failure
RestartSec=5
{env}
[Install]
WantedBy={}
",
        if is_root() { "multi-user.target" } else { "default.target" }
    );
    let path = unit_path();
    if let Some(dir) = path.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        eprintln!("Couldn't create {}: {e}", dir.display());
        return 1;
    }
    if let Err(e) = std::fs::write(&path, unit) {
        eprintln!("Couldn't write {}: {e}", path.display());
        return 1;
    }
    // The service takes over from any zipp receive started by hand; it can't run beside one.
    if !systemctl(&["daemon-reload"]) || !systemctl(&["enable", "--now", &unit_name()]) {
        eprintln!("Wrote {}, but systemd couldn't start it. See: zipp service status", path.display());
        return 1;
    }
    println!("Zipp is receiving in the background, and starts again by itself.");
    if !is_root() {
        // Without lingering a user service starts only when the user signs in.
        let user = std::env::var("USER").unwrap_or_default();
        let lingers = Command::new("loginctl").args(["enable-linger", &user]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if lingers {
            println!("It starts when the computer does, before anyone signs in.");
        } else {
            println!("To have it start when the computer does, before anyone signs in, run: sudo loginctl enable-linger {user}");
        }
    }
    println!();
    println!("Next, add your devices so they can send without asking: zipp pair");
    println!("See what it's doing with: zipp service logs");
    0
}

fn remove() -> i32 {
    let path = unit_path();
    if !path.exists() {
        println!("Zipp isn't set up as a service.");
        return 0;
    }
    systemctl(&["disable", "--now", &unit_name()]);
    if let Err(e) = std::fs::remove_file(&path) {
        eprintln!("Couldn't remove {}: {e}", path.display());
        return 1;
    }
    systemctl(&["daemon-reload"]);
    println!("Zipp no longer runs in the background. Your settings and devices are kept.");
    0
}
