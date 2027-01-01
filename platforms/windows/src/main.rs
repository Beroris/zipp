#![cfg_attr(not(test), windows_subsystem = "windows")]

//! Zipp for Windows.
//!
//! Command line:
//! - `--background`: start in the tray without opening the window (used when signing in).
//! - `--quit`: ask a running copy to close, and wait for it (used by the installer).
//! - `--profile <name>`: a separate copy with its own settings and identity, for testing.
//! - Any other arguments are files or folders to send: the window opens with them ready.

mod drop;
mod host;
mod repaint;
mod secret;
mod shell;
mod system;
mod util;

use std::path::PathBuf;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
use windows::Win32::System::Threading::{CreateMutexW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::core::PCWSTR;
use zipp_core::engine::{Config, Engine};
use zipp_core::store;

struct Args {
    background: bool,
    quit: bool,
    profile: Option<String>,
    paths: Vec<PathBuf>,
}

fn parse_args() -> Args {
    let mut a = Args { background: false, quit: false, profile: None, paths: Vec::new() };
    let mut it = std::env::args_os().skip(1);
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--background") => a.background = true,
            Some("--quit") => a.quit = true,
            Some("--show") => {}
            Some("--profile") => a.profile = it.next().map(|p| p.to_string_lossy().into_owned()),
            _ => {
                let p = PathBuf::from(arg);
                if p.exists() {
                    a.paths.push(std::path::absolute(&p).unwrap_or(p));
                }
            }
        }
    }
    a
}

/// Takes the single-instance mutex. `None` when another copy already holds it.
fn claim() -> Option<HANDLE> {
    let name = util::wide(&util::mutex_name());
    let h = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) }.ok()?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(h);
        }
        return None;
    }
    Some(h)
}

fn wait_for_exit(pid: u32, ms: u32) {
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, ms);
            let _ = CloseHandle(h);
        }
    }
}

fn main() {
    system::only_system_dlls();
    let args = parse_args();
    util::set_profile(args.profile.as_deref());

    if args.quit {
        if let Some(pid) = host::send("quit", 0) {
            wait_for_exit(pid, 10_000);
        }
        return;
    }
    let Some(_instance) = claim() else {
        // Already running: hand over the files, or bring its window forward. A sign-in launch
        // has nothing to add.
        if !args.paths.is_empty() {
            let mut cmd = String::from("send");
            for p in &args.paths {
                cmd.push('\n');
                cmd.push_str(&p.to_string_lossy());
            }
            host::send(&cmd, 3000);
        } else if !args.background {
            host::send("show", 3000);
        }
        return;
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    }
    if let Err(e) = start(args) {
        show_error(&format!("Zipp couldn't start.\n\n{e}"));
        end_now(1);
    }
    end_now(0);
}

/// Writes panics to `crash.log` in the settings folder. A panic on a transfer's own thread only
/// fails that transfer; one on the UI thread ends the app, so that one gets a message too.
fn log_panics(dir: PathBuf) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_owned();
        let what = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_default();
        let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let line = format!("{} v{} [{name}] {what} at {place}\n", store::now_secs(), env!("CARGO_PKG_VERSION"));
        let path = dir.join("crash.log");
        // Kept small: the newest entries are what matter.
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 64 * 1024) {
            let _ = std::fs::remove_file(&path);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            use std::io::Write;
            let _ = f.write_all(line.as_bytes());
        }
        if name == "main" {
            host::remove_tray();
            show_error(&format!("Zipp ran into a problem and has to close.\n\n{what}\n\nDetails were saved to {}", path.display()));
            end_now(3);
        }
        default(info);
    }));
}

fn start(args: Args) -> Result<(), String> {
    let data_dir = util::data_dir();
    log_panics(data_dir.clone());
    let (identity, _) = secret::load_or_create(&data_dir)?;
    // A settings file that's there but can't be read starts Zipp with receiving off, and says so.
    let (mut settings, damaged) = store::load_settings(&data_dir.join("settings.json"));
    settings.clamp();
    // The installer can switch this on too, so the Run key is the truth.
    settings.launch_at_login = util::RegKey::open(windows::Win32::System::Registry::HKEY_CURRENT_USER, util::RUN_KEY, windows::Win32::System::Registry::KEY_READ)
        .and_then(|k| k.string(util::RUN_VALUE))
        .is_some();

    host::create().map_err(|e| format!("The tray icon couldn't be created: {e}"))?;
    let cfg = Config { identity, settings, default_name: util::computer_name(), kind: util::device_kind(), default_download_dir: util::downloads_dir(), data_dir, discovery: true };
    let engine = Engine::start(cfg, |e| host::post(host::Action::Engine(Box::new(e)))).map_err(|e| e.to_string())?;
    let ctrl = zipp_ui::Controller::new(engine, Box::new(shell::WinShell));
    if let Some(text) = damaged {
        ctrl.warn(&text);
    }
    let first = if !args.paths.is_empty() {
        Some(host::Action::Stage(args.paths))
    } else if args.background {
        None
    } else {
        Some(host::Action::Show)
    };
    host::run_app(ctrl, first);
    Ok(())
}

/// Ends the process here, with everything already saved and the engine stopped. Skips tearing
/// down Slint's thread-locals, which have nothing left worth freeing.
pub fn end_now(code: u32) -> ! {
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    unsafe {
        let _ = TerminateProcess(GetCurrentProcess(), code);
    }
    std::process::exit(code as i32)
}

fn show_error(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let t = util::wide(text);
    let c = util::wide(util::APP_NAME);
    unsafe {
        MessageBoxW(None, PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), MB_OK | MB_ICONERROR);
    }
}
