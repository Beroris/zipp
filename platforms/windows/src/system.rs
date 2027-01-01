//! Where Windows' own DLLs come from: always Windows' own folder, never the folder Zipp is in. A
//! portable copy is often run from Downloads, where a website, or someone sending files, can have
//! left a DLL with the right name. `build.rs` sees to the DLLs the program names, `only_system_dlls`
//! to those loaded later, and `load_library` to those loaded by hand.

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LOAD_LIBRARY_SEARCH_USER_DIRS, LoadLibraryExW, SetDefaultDllDirectories};
use windows::core::PCWSTR;

/// Loads a DLL that comes with Windows.
pub fn load_library(name: PCWSTR) -> windows::core::Result<HMODULE> {
    unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// From here on, a DLL asked for by name alone comes from Windows' folder. Other programs' add-ons,
/// such as those in the file dialog, are asked for by their full path, and still find the DLLs
/// they're linked to beside them.
pub fn only_system_dlls() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS);
    }
}

// The Visual C++ runtime is built in, because a PC may not have it. Release builds check it too:
// a RUSTFLAGS of the shell's own would quietly replace what .cargo/config.toml says.
#[cfg(target_env = "msvc")]
const _: () = assert!(cfg!(target_feature = "crt-static"), ".cargo/config.toml wasn't used");

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::LoadLibraryW;
    use windows::core::w;

    /// The linker writes what `build.rs` asked for into the program, at this place in its load
    /// configuration.
    #[test]
    #[cfg(all(target_env = "msvc", target_pointer_width = "64"))]
    fn dlls_the_program_names_come_from_the_system_folder() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        unsafe {
            let base = GetModuleHandleW(None).unwrap().0 as *const u8;
            let long = |at: usize| (base.add(at) as *const u32).read_unaligned() as usize;
            // The optional header starts 24 bytes past the signature. Its tenth directory is this one.
            let config = long(long(0x3C) + 24 + 112 + 10 * 8);
            assert!(config != 0 && long(config) >= 80, "no load configuration");
            assert_eq!((base.add(config + 78) as *const u16).read_unaligned() as u32, LOAD_LIBRARY_SEARCH_SYSTEM32.0);
        }
    }

    /// advapi32 is loaded at first use, not with the program (see `build.rs`): its name is among
    /// the late ones, and not in the program's own list.
    #[test]
    #[cfg(all(target_env = "msvc", target_pointer_width = "64"))]
    fn advapi32_is_loaded_late() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        let names = |directory: usize, size: usize, name: usize| unsafe {
            let base = GetModuleHandleW(None).unwrap().0 as *const u8;
            let long = |at: usize| (base.add(at) as *const u32).read_unaligned() as usize;
            let mut at = long(long(0x3C) + 24 + 112 + directory * 8);
            let mut found = Vec::new();
            while at != 0 && long(at + name) != 0 {
                found.push(std::ffi::CStr::from_ptr(base.add(long(at + name)) as _).to_string_lossy().to_lowercase());
                at += size;
            }
            found
        };
        assert!(!names(1, 20, 12).contains(&"advapi32.dll".to_owned()));
        assert!(names(13, 32, 4).contains(&"advapi32.dll".to_owned()));
    }

    #[test]
    fn a_dll_beside_the_program_is_not_found_by_name() {
        let beside = std::env::current_exe().unwrap().with_file_name("zipp-test-beside.dll");
        std::fs::copy(r"C:\Windows\System32\version.dll", &beside).unwrap();
        assert!(load_library(w!("uxtheme.dll")).is_ok() && load_library(w!("zipp-test-beside.dll")).is_err());
        only_system_dlls();
        let by_name = unsafe { LoadLibraryW(w!("zipp-test-beside.dll")) }.is_ok();
        let by_path = unsafe { LoadLibraryW(PCWSTR(crate::util::wide(&beside.to_string_lossy()).as_ptr())) };
        let found_by_path = by_path.is_ok();
        if let Ok(library) = by_path {
            let _ = unsafe { FreeLibrary(library) };
        }
        let _ = std::fs::remove_file(&beside);
        assert!(!by_name && found_by_path);
    }
}
