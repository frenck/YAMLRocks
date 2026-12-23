//! Reading a file only when the file that was opened is inside the base.
//!
//! The resolver checks every path before it opens it, but a directory on that
//! path can be swapped for a symlink out of the base in between, and the open
//! follows it. So the file that was opened is checked as well, and its content
//! is read from that same open file: a later swap does not change what it is.
//!
//! The open never waits, and only a regular file is read. A named pipe has no
//! content until some process writes to it, and a device may never end, so
//! either could keep a load from returning.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::string::FromUtf8Error;

use super::real_path::real_path_of;

/// How often a file is opened before its last refusal stands. A file replaced
/// between the open and the check is refused although the path is fine, and
/// opening it again finds the new one. Programs replace a file by renaming a
/// new one over it, so this happens to ordinary configuration.
const OPEN_ATTEMPTS: usize = 16;

/// Why a file was not read.
#[derive(Debug)]
pub(super) enum ReadError {
    /// The file that was opened is outside the base.
    Outside,
    /// It could not be opened, located or read.
    Io(io::Error),
    /// It was read, and what it holds is not UTF-8.
    NotUtf8(FromUtf8Error),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The text of the file at `path`, read only when the file opened there is
/// inside `base`, a canonical directory.
pub(super) fn read_inside(path: &Path, base: &Path) -> Result<String, ReadError> {
    let mut file = open_inside(path, base)?;

    // Read as bytes first: reading straight into a `String` reports content
    // that is not UTF-8 as a file that could not be read.
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    String::from_utf8(content).map_err(ReadError::NotUtf8)
}

/// Open the file at `path` when that turns out to be a file inside `base`, and
/// one that can be read to its end.
///
/// Where the system cannot tell the path of an open file, the check of the
/// path before the open is all there is, and the file is taken as it is.
fn open_inside(path: &Path, base: &Path) -> Result<File, ReadError> {
    let mut refusal = ReadError::Outside;

    for _ in 0..OPEN_ATTEMPTS {
        let file = open_without_waiting(path)?;

        // What kind of file it is comes after where it is: a special file
        // outside the base is refused for being outside.
        refusal = match real_path_of(&file) {
            Ok(real) if real.starts_with(base) => return refuse_special(file),
            Ok(_) => ReadError::Outside,
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                return refuse_special(file)
            }
            Err(error) => ReadError::Io(error),
        };
    }
    Err(refusal)
}

/// Open the file at `path` for reading, without waiting for a writer when it is
/// a named pipe. Reading a regular file is not affected.
///
/// Opening one is, while another process holds a lease on it, as some file
/// servers do: an open that may not wait fails there, and tells the holder to
/// give the lease up. So the open is tried again for a while. It never turns
/// into an open that waits: the file could be a named pipe by then.
#[cfg(unix)]
fn open_without_waiting(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let started = std::time::Instant::now();
    loop {
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);

        match opened {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && started.elapsed() < LEASE_PATIENCE =>
            {
                std::thread::sleep(LEASE_RETRY_PAUSE);
            }
            opened => return opened,
        }
    }
}

/// How long an open waits for the holder of a lease to give it up, and how
/// long it rests between two tries. A file server answers within
/// milliseconds; the load holds the interpreter lock meanwhile, so this is
/// kept short.
#[cfg(unix)]
const LEASE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(unix)]
const LEASE_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// See the Unix version. Elsewhere no file in a directory waits when opened.
#[cfg(not(unix))]
fn open_without_waiting(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// `file` itself, unless it is a special file such as a named pipe or a device.
///
/// Asked of the open file, so it holds for the content read from it. A
/// directory passes: reading it fails with an error that says what it is.
fn refuse_special(file: File) -> Result<File, ReadError> {
    let kind = file.metadata()?.file_type();
    if kind.is_file() || kind.is_dir() {
        return Ok(file);
    }

    Err(ReadError::Io(io::Error::new(
        io::ErrorKind::InvalidInput,
        "not a regular file",
    )))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::super::tests::{finish_in_time, make_fifo};
    use super::{read_inside, ReadError};
    use std::fs;
    use std::io;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    /// A canonical directory for the test `name`, with `base/sub/one.yaml` and
    /// `outside/one.yaml` in it.
    fn tree(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("yamlrocks-read-{name}-{}", std::process::id()));
        fs::create_dir_all(dir.join("base/sub")).unwrap();
        fs::create_dir_all(dir.join("outside")).unwrap();
        fs::write(dir.join("base/sub/one.yaml"), "v: inside\n").unwrap();
        fs::write(dir.join("outside/one.yaml"), "v: outside\n").unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    /// A file inside the base is read.
    #[test]
    fn a_file_inside_the_base_is_read() {
        let dir = tree("inside");
        let base = dir.join("base");
        let content = read_inside(&base.join("sub/one.yaml"), &base).unwrap();
        assert_eq!(content, "v: inside\n");
        fs::remove_dir_all(&dir).ok();
    }

    /// A file opened through a symlink out of the base is refused, whether the
    /// link is a directory on the path, as in a swap, or the file itself.
    #[test]
    fn a_file_opened_through_a_symlink_out_of_the_base_is_refused() {
        let dir = tree("outside");
        let base = dir.join("base");
        symlink(dir.join("outside"), base.join("swapped")).unwrap();
        symlink(dir.join("outside/one.yaml"), base.join("link.yaml")).unwrap();

        for path in ["swapped/one.yaml", "link.yaml"] {
            let refused = read_inside(&base.join(path), &base);
            assert!(
                matches!(refused, Err(ReadError::Outside)),
                "{path} was not refused: {refused:?}"
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// A symlink that stays inside the base is followed.
    #[test]
    fn a_file_opened_through_a_symlink_inside_the_base_is_read() {
        let dir = tree("linked");
        let base = dir.join("base");
        symlink(base.join("sub"), base.join("link")).unwrap();

        let content = read_inside(&base.join("link/one.yaml"), &base).unwrap();
        assert_eq!(content, "v: inside\n");
        fs::remove_dir_all(&dir).ok();
    }

    /// A directory whose name only starts with that of the base is outside it.
    #[test]
    fn a_sibling_that_shares_the_name_of_the_base_is_outside() {
        let dir = tree("sibling");
        fs::create_dir_all(dir.join("base-two")).unwrap();
        fs::write(dir.join("base-two/one.yaml"), "v: outside\n").unwrap();

        let refused = read_inside(&dir.join("base-two/one.yaml"), &dir.join("base"));
        assert!(matches!(refused, Err(ReadError::Outside)));
        fs::remove_dir_all(&dir).ok();
    }

    /// A missing file keeps the error the open gave.
    #[test]
    fn a_missing_file_is_not_found() {
        let dir = tree("missing");
        let base = dir.join("base");
        let Err(ReadError::Io(error)) = read_inside(&base.join("no.yaml"), &base) else {
            panic!("a missing file was read or refused as outside");
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        fs::remove_dir_all(&dir).ok();
    }

    /// A named pipe is refused at once, without a writer and with one.
    #[test]
    fn a_named_pipe_is_refused() {
        let dir = tree("fifo");
        let base = dir.join("base");
        let pipe = base.join("pipe.yaml");
        make_fifo(&pipe);

        let read = {
            let (pipe, base) = (pipe.clone(), base.clone());
            move || read_inside(&pipe, &base)
        };
        assert_not_regular(finish_in_time(read.clone()));

        // Open for both, so that this open does not wait for a reader.
        let writer = fs::OpenOptions::new().read(true).write(true).open(&pipe);
        assert_not_regular(finish_in_time(read));
        drop(writer.unwrap());
        fs::remove_dir_all(&dir).ok();
    }

    /// A device is refused, also one that would read as an empty file.
    #[test]
    fn a_device_is_refused() {
        assert_not_regular(read_inside(Path::new("/dev/null"), Path::new("/dev")));
    }

    /// A named pipe outside the base is refused for being outside.
    #[test]
    fn a_named_pipe_outside_the_base_is_outside() {
        let dir = tree("fifo-outside");
        let pipe = dir.join("outside/pipe.yaml");
        make_fifo(&pipe);

        let base = dir.join("base");
        let refused = finish_in_time(move || read_inside(&pipe, &base));
        assert!(matches!(refused, Err(ReadError::Outside)));
        fs::remove_dir_all(&dir).ok();
    }

    /// A directory keeps the error that reading it gives.
    #[test]
    fn a_directory_says_that_it_is_one() {
        let dir = tree("directory");
        let base = dir.join("base");
        let Err(ReadError::Io(error)) = read_inside(&base.join("sub"), &base) else {
            panic!("a directory was read or refused as outside");
        };
        assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
        fs::remove_dir_all(&dir).ok();
    }

    /// Assert that a read was refused because the file is a special one.
    fn assert_not_regular(refused: Result<String, ReadError>) {
        let Err(ReadError::Io(error)) = refused else {
            panic!("a special file was read or refused as outside: {refused:?}");
        };
        assert_eq!(error.to_string(), "not a regular file");
    }
}
