//! The real path of a file that is already open.
//!
//! A path can lead somewhere else from one moment to the next, an open file
//! cannot. Asking the operating system where an open file lives therefore
//! gives an answer that holds for the content read from it. The question has
//! no portable form, so this module holds one implementation per platform.

use std::fs::File;
use std::io;
use std::path::PathBuf;

/// The absolute path the open `file` has now, free of symlinks and spelled as
/// `dunce::canonicalize` spells it.
///
/// An error of kind [`io::ErrorKind::Unsupported`] means this system has no
/// way to tell, for any file like this one. Every other error is about this
/// file: [`io::ErrorKind::NotFound`] when it no longer has a path, because it
/// was deleted or replaced after it was opened.
#[cfg(target_os = "linux")]
pub(super) fn real_path_of(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let link = format!("/proc/self/fd/{}", file.as_raw_fd());
    let path = std::fs::read_link(link).map_err(|error| match error.kind() {
        // The file is open, so its entry exists wherever `/proc` does.
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
            io::Error::new(io::ErrorKind::Unsupported, error)
        }
        _ => error,
    })?;

    // The kernel appends this to the last path of a file that is gone from
    // there. It is also a legal end of a file name, which then is this file.
    if path.as_os_str().as_bytes().ends_with(b" (deleted)") && !names(&path, file)? {
        return Err(no_longer_there());
    }
    Ok(path)
}

/// Whether `path` itself, not what a symlink at it leads to, is the open
/// `file`.
#[cfg(target_os = "linux")]
fn names(path: &std::path::Path, file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let opened = file.metadata()?;
    Ok(std::fs::symlink_metadata(path)
        .is_ok_and(|named| (named.dev(), named.ino()) == (opened.dev(), opened.ino())))
}

/// See the Linux version.
#[cfg(target_os = "macos")]
pub(super) fn real_path_of(file: &File) -> io::Result<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    // The documentation does not say what a deleted file reports, so its last
    // path is not asked for.
    if file.metadata()?.nlink() == 0 {
        return Err(no_longer_there());
    }

    // `F_GETPATH` takes no length: it requires a buffer of `MAXPATHLEN`, which
    // is `PATH_MAX`.
    let mut buffer = [0u8; libc::PATH_MAX as usize];
    // SAFETY: the descriptor is open for as long as `file` is borrowed, and
    // `F_GETPATH` writes at most `MAXPATHLEN` bytes, the size of `buffer`,
    // which nothing else refers to during the call.
    let status = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) };
    if status == -1 {
        return Err(io::Error::last_os_error());
    }

    let path = CStr::from_bytes_until_nul(&buffer).map_err(io::Error::other)?;
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

/// See the Linux version.
#[cfg(windows)]
pub(super) fn real_path_of(file: &File) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS,
    };

    let mut buffer = vec![0u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(io::Error::other)?;
        // SAFETY: the handle is open for as long as `file` is borrowed, and
        // the call writes at most `capacity` units, the size of `buffer`,
        // which nothing else refers to during the call.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;

        if length == 0 {
            let error = io::Error::last_os_error();
            // A drive made without the Mount Manager, such as some RAM disks,
            // cannot name its files this way at all.
            if error.raw_os_error() == Some(ERROR_INVALID_FUNCTION as i32) {
                return Err(io::Error::new(io::ErrorKind::Unsupported, error));
            }
            return Err(error);
        }

        // The length leaves out the terminating null on success. When the
        // buffer is too small it is the size needed, null included, and the
        // file may get a longer path before the next call.
        if length < buffer.len() {
            let path = PathBuf::from(OsString::from_wide(&buffer[..length]));
            return Ok(dunce::simplified(&path).to_path_buf());
        }
        buffer.resize(length + 1, 0);
    }
}

/// See the Linux version. On any other platform there is no answer.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn real_path_of(_file: &File) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The error for a file that was deleted or replaced after it was opened.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn no_longer_there() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "the file was deleted or replaced while it was being read",
    )
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::real_path_of;
    use std::fs::{self, File};
    use std::path::PathBuf;

    /// An empty directory for the test `name`, as its canonical path.
    fn directory(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("yamlrocks-real-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    /// An open file reports the path canonicalizing its name gives, so the
    /// two compare equal.
    #[test]
    fn an_open_file_reports_its_canonical_path() {
        let dir = directory("plain");
        let path = dir.join("Größe one.yaml");
        fs::write(&path, "x: 1\n").unwrap();

        let file = File::open(&path).unwrap();
        assert_eq!(
            real_path_of(&file).unwrap(),
            dunce::canonicalize(&path).unwrap()
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// A file opened through a symlink reports where it really is.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_file_opened_through_a_symlink_reports_its_target() {
        let dir = directory("symlink");
        fs::create_dir_all(dir.join("real")).unwrap();
        fs::write(dir.join("real/one.yaml"), "x: 1\n").unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();

        let file = File::open(dir.join("link/one.yaml")).unwrap();
        assert_eq!(real_path_of(&file).unwrap(), dir.join("real/one.yaml"));
        fs::remove_dir_all(&dir).ok();
    }

    /// A deleted file has no path, rather than its last one.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_deleted_file_has_no_path() {
        let dir = directory("deleted");
        let path = dir.join("one.yaml");
        fs::write(&path, "x: 1\n").unwrap();
        let file = File::open(&path).unwrap();

        fs::remove_file(&path).unwrap();
        let error = real_path_of(&file).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        fs::remove_dir_all(&dir).ok();
    }

    /// A file another name still holds is gone from the path it was opened
    /// at all the same.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_deleted_name_of_a_hard_linked_file_has_no_path() {
        let dir = directory("hard-link");
        let path = dir.join("one.yaml");
        fs::write(&path, "x: 1\n").unwrap();
        fs::hard_link(&path, dir.join("backup.yaml")).unwrap();
        let file = File::open(&path).unwrap();

        fs::remove_file(&path).unwrap();
        let error = real_path_of(&file).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        fs::remove_dir_all(&dir).ok();
    }

    /// A file whose name ends the way the kernel marks a deleted one is not
    /// taken for deleted.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_name_that_looks_deleted_is_a_name() {
        let dir = directory("literal");
        let path = dir.join("one.yaml (deleted)");
        fs::write(&path, "x: 1\n").unwrap();

        let file = File::open(&path).unwrap();
        assert_eq!(real_path_of(&file).unwrap(), path);
        fs::remove_dir_all(&dir).ok();
    }

    /// A file renamed after it was opened reports its new path.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_renamed_file_reports_its_new_path() {
        let dir = directory("renamed");
        fs::write(dir.join("one.yaml"), "x: 1\n").unwrap();
        let file = File::open(dir.join("one.yaml")).unwrap();

        fs::rename(dir.join("one.yaml"), dir.join("two.yaml")).unwrap();
        assert_eq!(real_path_of(&file).unwrap(), dir.join("two.yaml"));
        fs::remove_dir_all(&dir).ok();
    }
}
