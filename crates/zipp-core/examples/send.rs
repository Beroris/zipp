//! Sends files to a device from the command line, for trying out a build on another device
//! without clicking through a window:
//!
//!   cargo run --release -p zipp-core --example send -- 192.168.1.20:53317 photo.jpg Videos
//!
//! It runs as a device of its own ("Zipp command line"), with a key kept in the system's temp
//! folder, so the receiver asks before accepting, as it would for any new device.

use std::path::PathBuf;
use std::sync::{Mutex, mpsc};

use zipp_core::engine::{Config, Engine, Event, Target, TransferState, human_bytes};
use zipp_core::identity::Identity;
use zipp_core::proto::DeviceKind;
use zipp_core::store::Settings;

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(addr), paths) = (args.next(), args.map(PathBuf::from).collect::<Vec<_>>()) else {
        eprintln!("usage: send <address:port> <file or folder>...");
        std::process::exit(2);
    };
    if paths.is_empty() || paths.iter().any(|p| !p.exists()) {
        eprintln!("give at least one file or folder that exists");
        std::process::exit(2);
    }
    let dir = std::env::temp_dir().join("zipp-send-example");
    let _ = std::fs::create_dir_all(&dir);
    let key = dir.join("identity.bin");
    let identity = std::fs::read(&key).ok().and_then(|b| Identity::from_blob(&b)).unwrap_or_else(|| {
        let id = Identity::generate().expect("a new key");
        let _ = std::fs::write(&key, id.to_blob());
        id
    });
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let cfg = Config {
        identity,
        settings: Settings { device_name: Some("Zipp command line".into()), visible: false, ..Settings::default() },
        default_name: "Zipp command line".into(),
        kind: DeviceKind::Desktop,
        default_download_dir: dir.join("received"),
        data_dir: dir,
        discovery: false,
    };
    let engine = Engine::start(cfg, move |e: Event| {
        let _ = tx.lock().unwrap().send(e);
    })
    .expect("the engine starts");
    let id = engine.send(Target::Address(addr), paths);
    let mut last = String::new();
    for e in rx {
        let Event::Transfer(t) = e else { continue };
        if t.id != id {
            continue;
        }
        let line = match &t.state {
            TransferState::Transferring => format!("{} of {}", human_bytes(t.done), human_bytes(t.total)),
            s => format!("{s:?}"),
        };
        if line != last {
            println!("{line}");
            last = line;
        }
        if t.state.is_final() {
            std::process::exit(if t.state == TransferState::Done { 0 } else { 1 });
        }
    }
}
