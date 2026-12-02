//! Zipp for iPhone and iPad.
//!
//! The screens are SwiftUI (swift/, built by build.rs and linked in). This half is the engine:
//! `bridge` runs it and speaks JSON, and the code below hands the two ends to Swift, which then
//! runs the app.
//!
//! Received files go to the app's Documents folder, which the Files app shows under "On My
//! iPhone › Zipp". iOS pauses apps in the background, so Zipp receives while it's open; a
//! transfer under way gets a little time to finish when Zipp leaves the screen, and shows as a
//! Live Activity.

#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
mod bridge;

#[cfg(not(target_os = "ios"))]
fn main() {
    eprintln!("This is Zipp for iOS. Build it with scripts/package-ios.sh on a Mac.");
}

#[cfg(target_os = "ios")]
fn main() {
    app::run();
}

#[cfg(target_os = "ios")]
mod app {
    use std::ffi::{CStr, CString, c_char};
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};

    use crate::bridge::Host;

    unsafe extern "C" {
        /// Runs the SwiftUI app; on iOS this doesn't come back. `call` runs one command and
        /// returns its answer, which goes back through `free`.
        fn zipp_app_main(call: extern "C" fn(*const c_char) -> *mut c_char, free: extern "C" fn(*mut c_char));
        /// An event from the engine, on a thread of the bridge's own.
        fn zipp_app_event(json: *const c_char);
    }

    static HOST: OnceLock<Host> = OnceLock::new();

    fn host() -> &'static Host {
        HOST.get_or_init(|| {
            // The app's own container: `HOME` points into it on iOS.
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
            Host::new(
                home,
                Arc::new(|json: String| {
                    if let Ok(s) = CString::new(json) {
                        unsafe { zipp_app_event(s.as_ptr()) };
                    }
                }),
            )
        })
    }

    extern "C" fn call(text: *const c_char) -> *mut c_char {
        let text = if text.is_null() { String::new() } else { unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned() };
        // A panic mustn't cross into Swift.
        let answer = std::panic::catch_unwind(|| host().call(&text)).unwrap_or_else(|_| r#"{"error":"Something went wrong inside Zipp"}"#.to_owned());
        CString::new(answer).unwrap_or_default().into_raw()
    }

    extern "C" fn free(text: *mut c_char) {
        if !text.is_null() {
            drop(unsafe { CString::from_raw(text) });
        }
    }

    pub fn run() {
        unsafe { zipp_app_main(call, free) };
    }
}
