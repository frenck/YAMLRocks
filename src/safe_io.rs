//! Atomic file writes for include write-back that never follow a symlink at the
//! target path.
//!
//! Writable includes (`dump_includes`, `YAMLRocksDocument.save`) re-write source
//! files that were recorded when the document was loaded. A plain
//! `std::fs::write` follows a symlink at the target path, so an attacker who can
//! swap a tracked source file for a symlink between load and write-back could
//! redirect the write to a file outside the configuration tree (a narrow but real
//! clobber-outside-the-tree vector when a privileged process writes back a tree
//! an attacker can stage).
//!
//! [`atomic_write`] closes this for the target itself: it writes the new content
//! to a fresh temporary file in the same directory, created with `O_CREAT | O_EXCL` (which never
//! follows a symlink), then renames it over the target. `rename` replaces the
//! path itself rather than following it, so a symlink swapped in at the target is
//! overwritten, not traversed. The rename is also atomic, so a concurrent reader
//! sees either the old file or the new one, never a half-written one.
//!
//! The directories above the target are followed as usual. Callers that write
//! included files check where those lead first, with
//! [`confine_write_back`](crate::include::confine_write_back). That is a check
//! before the write, so a directory swapped between the two is still followed.
//!
//! The rename swaps in a new file, which would also swap in new permissions. A
//! `secrets.yaml` kept at `0600` would come back readable by everyone the umask
//! allows. So on Unix the new file takes over the permission bits of the regular
//! file it replaces, and it is created private until it has them.
//!
//! A symlink at the target is replaced by a regular file, and the content of
//! that file was read through the link. So it takes over the permission bits of
//! the file the link leads to: a link to a `0600` file must not come back as a
//! copy everyone can read. Looking at those bits follows the link, writing never
//! does.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Per-process counter making each temporary file name unique without randomness.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path` atomically and without following a symlink at `path`.
///
/// Writes to a temporary sibling file and renames it over `path`. See the module
/// docs for why this is the safe write for include write-back. On Unix the
/// permission bits of an existing regular file at `path` are kept, and a symlink
/// at `path` hands over those of the file it leads to.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        // A bare file name (no parent) is written relative to the current
        // directory, so the temporary file belongs there too.
        _ => Path::new("."),
    };
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot write a path that ends in `..` or is empty",
        )
    })?;

    // Create a uniquely named temporary file in the target's directory. `O_EXCL`
    // (via `create_new`) both guarantees the name is unused and refuses to follow
    // a symlink, so the staged content is never written through one. The temp
    // must share the directory (and thus the filesystem) so the later rename is a
    // cheap atomic metadata operation, not a cross-device copy.
    let kept_mode = existing_mode(path)?;
    let pid = std::process::id();
    let (tmp_path, mut file) = loop {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut name = file_name.to_os_string();
        name.push(format!(".yamlrocks-tmp.{pid}.{counter}"));
        let candidate: PathBuf = dir.join(name);
        match create_staging_file(&candidate, kept_mode.is_some()) {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };

    // Write the content, then move it into place. On any failure remove the
    // temporary file so a partial write never lingers next to the real one.
    let staged = file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| apply_mode(&file, kept_mode));
    drop(file);
    if let Err(e) = staged.and_then(|()| std::fs::rename(&tmp_path, path)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

/// The permission bits the file written to `path` takes over: those of the
/// regular file it replaces, or of the file a symlink it replaces leads to.
/// `None` when there is nothing to keep: no file yet, something that is neither
/// a file nor a symlink, or a platform without Unix permissions.
///
/// Only a missing file counts as "no file yet". Any other failure to look at
/// the target is returned: guessing default permissions there could replace a
/// private file with a readable one.
#[cfg(unix)]
fn existing_mode(path: &Path) -> io::Result<Option<u32>> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };

    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Ok(Some(linked_mode(path)));
    }
    if !file_type.is_file() {
        return Ok(None);
    }

    // Read, write and execute bits only: setuid, setgid and sticky are not
    // carried over to a file with new content.
    Ok(Some(metadata.permissions().mode() & 0o777))
}

/// The permission bits of the regular file the symlink at `path` leads to.
///
/// When they cannot be told (a link to nothing, a loop, a directory, no
/// permission to look), the answer is owner-only: the content was most likely
/// read through this link, and too private is the mistake that exposes nothing.
#[cfg(unix)]
fn linked_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    /// Readable and writable by the owner, by nobody else.
    const PRIVATE: u32 = 0o600;

    match std::fs::metadata(path) {
        Ok(target) if target.is_file() => target.permissions().mode() & 0o777,
        _ => PRIVATE,
    }
}

#[cfg(not(unix))]
fn existing_mode(_path: &Path) -> io::Result<Option<u32>> {
    Ok(None)
}

/// Create the temporary file at `candidate`, failing if the name is taken.
/// `private` creates it readable and writable by the owner only: it will take
/// over an existing file's permissions, and until then its content must not be
/// more exposed than that file may be.
fn create_staging_file(candidate: &Path, private: bool) -> io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);

    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;

    options.open(candidate)
}

/// Give the staged `file` the permission bits `mode`, when there are any to keep.
#[cfg(unix)]
fn apply_mode(file: &std::fs::File, mode: Option<u32>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    match mode {
        Some(mode) => file.set_permissions(std::fs::Permissions::from_mode(mode)),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn apply_mode(_file: &std::fs::File, _mode: Option<u32>) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::atomic_write;
    use std::fs;

    /// A fresh write lands the exact bytes at the path.
    #[test]
    fn writes_new_file() {
        let dir = std::env::temp_dir().join(format!("yamlrocks-safeio-new-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("out.yaml");
        atomic_write(&target, b"key: value\n").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"key: value\n");
        fs::remove_dir_all(&dir).ok();
    }

    /// Overwriting a symlinked target replaces the link with a real file instead
    /// of writing through it, so the link's target is left untouched.
    #[test]
    #[cfg(unix)]
    fn replaces_symlink_instead_of_following_it() {
        let dir =
            std::env::temp_dir().join(format!("yamlrocks-safeio-link-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside.txt");
        fs::write(&outside, b"original\n").unwrap();
        let target = dir.join("link.yaml");
        std::os::unix::fs::symlink(&outside, &target).unwrap();

        atomic_write(&target, b"new: data\n").unwrap();

        // The link target was not clobbered, and the path is now a real file.
        assert_eq!(fs::read(&outside).unwrap(), b"original\n");
        assert!(!fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"new: data\n");
        fs::remove_dir_all(&dir).ok();
    }

    /// The file that replaces a symlink takes over the permission bits of the
    /// file the link led to, and that file keeps its own bits and content.
    #[test]
    #[cfg(unix)]
    fn replacing_a_symlink_keeps_the_mode_of_its_target() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("yamlrocks-safeio-linkmode-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let linked = dir.join("linked.yaml");
        let target = dir.join("link.yaml");

        for mode in [0o600, 0o640, 0o644] {
            fs::write(&linked, b"old\n").unwrap();
            fs::set_permissions(&linked, fs::Permissions::from_mode(mode)).unwrap();
            fs::remove_file(&target).ok();
            std::os::unix::fs::symlink(&linked, &target).unwrap();

            atomic_write(&target, b"new\n").unwrap();

            let written = fs::symlink_metadata(&target).unwrap();
            assert!(written.file_type().is_file());
            assert_eq!(written.permissions().mode() & 0o777, mode, "{mode:o}");
            assert_eq!(fs::read(&linked).unwrap(), b"old\n");
            let untouched = fs::metadata(&linked).unwrap().permissions().mode() & 0o777;
            assert_eq!(untouched, mode);
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// A symlink that leads to no regular file gives an owner-only file: there
    /// are no bits to take over, and the content may have been private.
    #[test]
    #[cfg(unix)]
    fn replacing_a_symlink_to_no_file_writes_a_private_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("yamlrocks-safeio-nolink-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("link.yaml");

        let itself = dir.join("link.yaml");
        for leads_to in [dir.join("missing.yaml"), dir.clone(), itself] {
            fs::remove_file(&target).ok();
            std::os::unix::fs::symlink(&leads_to, &target).unwrap();

            atomic_write(&target, b"new\n").unwrap();

            let written = fs::symlink_metadata(&target).unwrap();
            assert!(written.file_type().is_file());
            assert_eq!(written.permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// Overwriting a file keeps its permission bits, so a private file stays
    /// private and an executable one stays executable.
    #[test]
    #[cfg(unix)]
    fn keeps_the_mode_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("yamlrocks-safeio-mode-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("secrets.yaml");

        for mode in [0o600, 0o640, 0o755] {
            fs::write(&target, b"old\n").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();

            atomic_write(&target, b"new\n").unwrap();

            assert_eq!(fs::read(&target).unwrap(), b"new\n");
            let kept = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(kept, mode, "mode {mode:o} came back as {kept:o}");
        }
        fs::remove_dir_all(&dir).ok();
    }
}
