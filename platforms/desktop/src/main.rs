//! Zipp for macOS and Linux.
//!
//! Command line:
//! - `--profile <name>`: a separate copy with its own settings and identity, for testing.
//! - Any other arguments are files or folders to send: the window opens with them ready.
//!
//! There's no tray icon here yet, so the app runs while its window is open (and until any
//! transfer in flight finishes after it's closed).

#[cfg(unix)]
mod os;
#[cfg(unix)]
mod shell;

#[cfg(not(unix))]
fn main() {
    eprintln!("This is Zipp for macOS and Linux. On Windows, build zipp-windows.");
}

#[cfg(unix)]
fn main() {
    app::main()
}

#[cfg(unix)]
mod app {
    use std::cell::RefCell;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use zipp_core::engine::{Config, Engine, Event};
    use zipp_core::store::{self, Settings};
    use zipp_ui::{Controller, NoticeKind};

    use crate::os;

    /// Something for the UI thread to do.
    pub enum Action {
        // Boxed: an event is far bigger than the other actions.
        Engine(Box<Event>),
        Show,
        Stage(Vec<PathBuf>),
        #[allow(dead_code)]
        Notice(NoticeKind),
    }

    thread_local! {
        static CTRL: RefCell<Option<Rc<Controller>>> = const { RefCell::new(None) };
    }

    /// Hands `a` to the UI thread. Callable from any thread.
    pub fn post(a: Action) {
        let _ = slint::invoke_from_event_loop(move || run(a));
    }

    fn run(a: Action) {
        let c = CTRL.with(|c| c.borrow().clone());
        let Some(c) = c else { return };
        match a {
            Action::Engine(e) => c.handle(*e),
            Action::Show => c.open(),
            Action::Stage(paths) => c.stage(paths),
            Action::Notice(k) => c.notice_clicked(k),
        }
    }

    struct Args {
        profile: Option<String>,
        paths: Vec<PathBuf>,
    }

    fn parse_args() -> Args {
        let mut a = Args { profile: None, paths: Vec::new() };
        let mut it = std::env::args_os().skip(1);
        while let Some(arg) = it.next() {
            match arg.to_str() {
                Some("--profile") => a.profile = it.next().map(|p| p.to_string_lossy().into_owned()),
                // macOS adds this when an app is started from Finder on older systems.
                Some(s) if s.starts_with("-psn_") => {}
                Some("--background" | "--show") => {}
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

    /// Hands the files (or a "show") to a copy that's already running. False if there's none.
    fn hand_over(sock: &Path, paths: &[PathBuf]) -> bool {
        let Ok(mut s) = UnixStream::connect(sock) else { return false };
        let mut msg = String::new();
        if paths.is_empty() {
            msg.push_str("show\n");
        } else {
            for p in paths {
                msg.push_str("send ");
                msg.push_str(&p.to_string_lossy());
                msg.push('\n');
            }
        }
        s.write_all(msg.as_bytes()).is_ok()
    }

    /// Listens for later launches handing over files or asking for the window.
    fn listen(sock: &Path) {
        let _ = std::fs::remove_file(sock);
        let Ok(l) = UnixListener::bind(sock) else { return };
        let _ = std::thread::Builder::new().name("zipp-instance".into()).spawn(move || {
            for s in l.incoming().flatten() {
                let mut paths = Vec::new();
                for line in BufReader::new(s).lines().map_while(Result::ok).take(10_000) {
                    if let Some(p) = line.strip_prefix("send ") {
                        paths.push(PathBuf::from(p));
                    }
                }
                post(if paths.is_empty() { Action::Show } else { Action::Stage(paths) });
            }
        });
    }

    fn log_panics(dir: PathBuf) {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("unnamed").to_owned();
            let what = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_default();
            let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            let line = format!("{} v{} [{name}] {what} at {place}\n", store::now_secs(), env!("CARGO_PKG_VERSION"));
            let path = dir.join("crash.log");
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > 64 * 1024) {
                let _ = std::fs::remove_file(&path);
            }
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(line.as_bytes());
            }
            default(info);
        }));
    }

    pub fn main() {
        let args = parse_args();
        os::set_profile(args.profile.as_deref());
        let data_dir = os::data_dir();
        let sock = data_dir.join("zipp.sock");
        if hand_over(&sock, &args.paths) {
            return;
        }
        // The zipp command (often a background service) uses the same settings folder, as the
        // same device: only one of the two can run at once.
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(data_dir.join("zipp.lock"));
        if let Ok(l) = &lock
            && matches!(l.try_lock(), Err(std::fs::TryLockError::WouldBlock))
        {
            let msg = "Zipp is already running from the command line, perhaps as a background service (zipp service remove stops that). Only one of the two can run at a time.";
            eprintln!("{msg}");
            os::show_error(msg);
            std::process::exit(1);
        }
        if let Err(e) = start(args, data_dir, &sock) {
            eprintln!("Zipp couldn't start: {e}");
            os::show_error(&format!("Zipp couldn't start.\n\n{e}"));
            std::process::exit(1);
        }
        let _ = std::fs::remove_file(&sock);
    }

    fn start(args: Args, data_dir: PathBuf, sock: &Path) -> Result<(), String> {
        log_panics(data_dir.clone());
        // The event loop belongs to this (the main) thread; engine threads only post to it.
        zipp_ui::backend().select().map_err(|e| e.to_string())?;
        // Linux desktops match a window to its app-menu entry by this id: the Wayland app_id
        // and the X11 WM_CLASS. Without it a Wayland window has no id at all, so the dock
        // shows a generic icon. It must equal the name of zipp.desktop and its StartupWMClass.
        #[cfg(target_os = "linux")]
        slint::set_xdg_app_id("zipp").map_err(|e| e.to_string())?;
        let (identity, _) = os::load_or_create_identity(&data_dir)?;
        // A settings file that's there but can't be read starts Zipp with receiving off, and says so.
        let (mut settings, damaged) = store::load_settings(&data_dir.join("settings.json"));
        settings.clamp();
        let cfg = Config { identity, settings, default_name: os::computer_name(), kind: os::device_kind(), default_download_dir: os::downloads_dir(), data_dir, discovery: true };
        let engine = Engine::start(cfg, |e| post(Action::Engine(Box::new(e)))).map_err(|e| e.to_string())?;
        let ctrl = Controller::new(engine, Box::new(crate::shell::DesktopShell));
        CTRL.with(|c| *c.borrow_mut() = Some(ctrl.clone()));
        if let Some(text) = damaged {
            ctrl.warn(&text);
        }
        listen(sock);
        if args.paths.is_empty() {
            ctrl.open();
        } else {
            ctrl.stage(args.paths);
        }
        let r = slint::run_event_loop_until_quit();
        // Stop the engine: transfers end and the device leaves the network.
        let c = CTRL.with(|c| c.borrow_mut().take());
        if let Some(c) = c {
            c.close_window();
            drop(c);
        }
        drop(ctrl);
        r.map_err(|e| e.to_string())
    }
}
