//! Reading a file only when the file that was opened is inside the base.
//!
//! The resolver checks every path before it opens it, but a directory on that
//! path can be swapped for a symlink out of the base in between, and the open
//! follows it. So the file that was opened is checked as well, and its content
//! is read from that same open file: a later swap does not change what it is.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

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

    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

/// Open the file at `path` when that turns out to be a file inside `base`.
///
/// Where the system cannot tell the path of an open file, the check of the
/// path before the open is all there is, and the file is taken as it is.
fn open_inside(path: &Path, base: &Path) -> Result<File, ReadError> {
    let mut refusal = ReadError::Outside;

    for _ in 0..OPEN_ATTEMPTS {
        let file = File::open(path)?;

        refusal = match real_path_of(&file) {
            Ok(real) if real.starts_with(base) => return Ok(file),
            Ok(_) => ReadError::Outside,
            Err(error) if error.kind() == io::ErrorKind::Unsupported => return Ok(file),
            Err(error) => ReadError::Io(error),
        };
    }
    Err(refusal)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::{read_inside, ReadError};
    use std::fs;
    use std::io;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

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
}
