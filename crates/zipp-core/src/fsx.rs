//! The few file system calls std doesn't offer.

use std::io;
use std::path::Path;

/// Renames without ever replacing what's at `to`. std's rename replaces existing files on
/// Windows, which would let a finished download overwrite a file that appeared meanwhile.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let a = wide(from);
        let b = wide(to);
        // No MOVEFILE_REPLACE_EXISTING and no MOVEFILE_COPY_ALLOWED: fail if `to` exists, and
        // never turn a rename into a copy.
        if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        let (a, b) = (cpath(from)?, cpath(to)?);
        // The kernel refuses if `to` exists, in the same step as the rename.
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let r = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let r = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) as libc::c_int };
        #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux", target_os = "android")))]
        let r = {
            if to.symlink_metadata().is_ok() {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            return std::fs::rename(from, to);
        };
        if r != 0 {
            let e = io::Error::last_os_error();
            // Some Linux file systems (older FUSE ones) don't support the flag: check, then rename.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
                if to.symlink_metadata().is_ok() {
                    return Err(io::Error::from(io::ErrorKind::AlreadyExists));
                }
                return std::fs::rename(from, to);
            }
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn cpath(p: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

/// Free bytes available to this user on the volume holding `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let p = wide(path);
        let mut free = 0u64;
        if unsafe { GetDiskFreeSpaceExW(p.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
            return None;
        }
        Some(free)
    }
    #[cfg(unix)]
    {
        let p = cpath(path).ok()?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(p.as_ptr(), &mut s) } != 0 {
            return None;
        }
        Some((s.f_bavail as u64).saturating_mul(s.f_frsize as u64))
    }
}

/// Makes `file` `size` bytes long with the room for it taken, so a full disk is found now and not
/// most of the way through. Setting the length does that on Windows; on Linux it takes no room at all, so
/// there the room is asked for.
pub fn reserve(file: &std::fs::File, size: u64) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Ok(len) = libc::off64_t::try_from(size) {
        use std::os::fd::AsRawFd;
        loop {
            if unsafe { libc::fallocate64(file.as_raw_fd(), 0, 0, len) } == 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                // A file system that can't (some network and FUSE ones): just the length, as before.
                Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL | libc::ENODEV) => break,
                _ => return Err(e),
            }
        }
    }
    file.set_len(size)
}

/// The room a file already takes on its disk, which can be all of it before its contents arrive
/// (see [`reserve`]). 0 when it isn't there or can't be told.
pub fn room_taken(path: &Path) -> u64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
        use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
        let p = wide(path);
        let mut high = 0u32;
        // Its failure value is also a size's possible low half: the error tells them apart.
        let low = unsafe {
            SetLastError(0);
            GetCompressedFileSizeW(p.as_ptr(), &mut high)
        };
        if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != 0 {
            return 0;
        }
        u64::from(high) << 32 | u64::from(low)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.symlink_metadata().map_or(0, |m| m.blocks().saturating_mul(512))
    }
}

/// Marks a received file as from another computer, as a browser marks a download (Windows'
/// "Mark of the Web"): Office opens it in Protected View, and SmartScreen checks a program
/// before it runs. Best effort: a drive that keeps no such marks (FAT, exFAT) just goes without.
/// Nothing to do elsewhere.
pub fn mark_from_elsewhere(path: &Path) {
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(Path::new(&stream), b"[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// An absolute path as a NUL-terminated wide string, with the `\\?\` prefix so paths longer
/// than 260 characters work.
#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let s = path.as_os_str();
    let mut out: Vec<u16> = Vec::with_capacity(s.len() + 8);
    let text: Vec<u16> = s.encode_wide().collect();
    let already = text.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]);
    if path.is_absolute() && !already {
        if text.starts_with(&[b'\\' as u16, b'\\' as u16]) {
            // \\server\share → \\?\UNC\server\share
            out.extend("\\\\?\\UNC".encode_utf16());
            out.extend_from_slice(&text[1..]);
        } else {
            out.extend("\\\\?\\".encode_utf16());
            out.extend_from_slice(&text);
        }
    } else {
        out.extend_from_slice(&text);
    }
    // Verbatim paths take no forward slashes.
    for c in out.iter_mut() {
        if *c == b'/' as u16 {
            *c = b'\\' as u16;
        }
    }
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_never_replaces() {
        let dir = std::env::temp_dir().join(format!("zipp-fsx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, b"new").unwrap();
        std::fs::write(&b, b"old").unwrap();
        assert!(rename_no_replace(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"old");
        std::fs::remove_file(&b).unwrap();
        rename_no_replace(&a, &b).unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), b"new");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn marks_what_came_from_elsewhere() {
        let dir = std::env::temp_dir().join(format!("zipp-motw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("report.docx.zipp-part");
        std::fs::write(&f, b"x").unwrap();
        mark_from_elsewhere(&f);
        // Moved into place, the mark goes with it.
        let placed = dir.join("report.docx");
        rename_no_replace(&f, &placed).unwrap();
        let mut stream = placed.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        assert_eq!(std::fs::read_to_string(Path::new(&stream)).unwrap(), "[ZoneTransfer]\r\nZoneId=3\r\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reserving_takes_the_room() {
        use std::os::unix::fs::MetadataExt;
        let path = std::env::temp_dir().join(format!("zipp-reserve-{}", std::process::id()));
        let f = std::fs::File::create(&path).unwrap();
        reserve(&f, 4 << 20).unwrap();
        let m = f.metadata().unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(m.len(), 4 << 20);
        assert!(m.blocks() * 512 >= 4 << 20, "only {} blocks taken", m.blocks());
    }

    /// So one that dropped part-way isn't asked to find its room a second time.
    #[test]
    fn reserved_room_counts_as_taken() {
        let path = std::env::temp_dir().join(format!("zipp-taken-{}", std::process::id()));
        assert_eq!(room_taken(&path), 0);
        let f = std::fs::File::create(&path).unwrap();
        reserve(&f, 4 << 20).unwrap();
        let taken = room_taken(&path);
        drop(f);
        std::fs::remove_file(&path).unwrap();
        // Setting the length takes no room on a Mac.
        assert!(taken >= 4 << 20 || cfg!(any(target_os = "macos", target_os = "ios")), "only {taken} taken");
    }

    #[test]
    fn free_space_reads() {
        assert!(free_space(&std::env::temp_dir()).unwrap() > 0);
    }
}
