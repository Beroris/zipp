//! Receives files from the command line, accepting everything, for trying out a build on another
//! device without a window to click in:
//!
//!   cargo run --release -p zipp-core --example receive -- [folder]
//!
//! It prints the address to send to ("Add by address" on the other device) and saves into
//! `folder`, or a "zipp-received" folder in the system's temp folder. Stop it with Ctrl+C.

use std::path::PathBuf;
use std::sync::{Mutex, mpsc};

use zipp_core::engine::{Config, Engine, Event, TransferState, human_bytes};
use zipp_core::identity::Identity;
use zipp_core::proto::DeviceKind;
use zipp_core::store::Settings;

fn main() {
    let dir = std::env::temp_dir().join("zipp-receive-example");
    let save_to = std::env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("zipp-received"));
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
        settings: Settings { device_name: Some("Zipp command line".into()), download_dir: Some(save_to.clone()), ..Settings::default() },
        default_name: "Zipp command line".into(),
        kind: DeviceKind::Desktop,
        default_download_dir: save_to.clone(),
        data_dir: dir,
        discovery: true,
    };
    let engine = Engine::start(cfg, move |e: Event| {
        let _ = tx.lock().unwrap().send(e);
    })
    .expect("the engine starts");
    println!("receiving on port {} into {}", engine.port(), save_to.display());
    let mut last = String::new();
    for e in rx {
        match e {
            Event::Incoming(r) => {
                println!("{} sends {} ({}), accepting", r.peer.name, r.title, human_bytes(r.bytes));
                engine.respond(r.id, true);
            }
            Event::Transfer(t) => {
                let line = match &t.state {
                    TransferState::Transferring => format!("{}: {} of {}", t.title, human_bytes(t.done), human_bytes(t.total)),
                    s => format!("{}: {s:?}", t.title),
                };
                if line != last {
                    println!("{line}");
                    last = line;
                }
            }
            _ => {}
        }
    }
}
