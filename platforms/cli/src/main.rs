//! Zipp on the command line, for computers without a screen: a server, a Raspberry Pi, anything
//! you reach over SSH. It's the same device on the network as the apps, so phones and computers
//! send to it and it sends to them.

mod cmd;
mod host;
mod qr;
mod service;
mod sys;

const HELP: &str = "\
Zipp: send files between your devices on the same network.

Usage:
  zipp send <files or folders>... [--to <device>]
                                 send to a device nearby
  zipp open <web address> [--to <device>]
                                 open a web page on one of your own devices
  zipp receive                   stay on and receive, until Ctrl-C
  zipp devices [--wait <secs>]   list the devices nearby
  zipp pair [<code>]             show a QR code to add your phone or another computer,
                                 or use a code another device shows
  zipp share <files>...          share as a link any browser on the network can open
  zipp mine                      list your own devices (they send without asking)
  zipp forget <device>           stop treating a device as one of yours
  zipp config [<key> [<value>]]  show or change a setting: name, downloads, receive
                                 (everyone, mine or off), visible, history, port
  zipp service install           keep receiving in the background, from start-up (Linux)
  zipp service remove|status|logs

--to takes a device's name or ID, an address (192.168.1.20, nas.local:41820)
or a receive-once code (zipp://once?...).

Options:
  --profile <name>   a separate copy with its own settings and identity
  -h, --help         show this
  -V, --version      show the version
";

fn main() {
    let mut profile = None;
    let mut args = Vec::new();
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        let a = a.to_string_lossy().into_owned();
        match a.as_str() {
            "--profile" => profile = it.next().map(|p| p.to_string_lossy().into_owned()),
            "-h" | "--help" if args.is_empty() => args.push("help".into()),
            "-V" | "--version" if args.is_empty() => args.push("version".into()),
            _ => args.push(a),
        }
    }
    sys::set_profile(profile.as_deref());
    let code = match args.first().map(String::as_str) {
        None | Some("help") => {
            print!("{HELP}");
            0
        }
        Some("version") => {
            println!("zipp {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("service") => service::run(&args[1..]),
        Some(_) => host::run(args),
    };
    std::process::exit(code);
}
