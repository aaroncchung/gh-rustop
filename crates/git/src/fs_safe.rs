//! Deleting a working-tree file without following links (R-152).
//!
//! The git crate can't use `gh-rustop-platform`'s helpers, so this is the
//! one operation Discard needs: remove a file or link, then the folders it
//! leaves empty. Parent folders are opened one at a time without following
//! links (Unix: `openat(O_NOFOLLOW)`; Windows: handles that forbid renaming
//! or deleting them while held), so a folder swapped for a link between the
//! check and the delete can't redirect it outside the working tree.

use std::io::{self, ErrorKind};
use std::path::Path;

/// Removes the file or link at `root/rel` (`/`-separated, already
/// validated), then each parent folder up to `root` that is left empty. A
/// folder at `rel` is refused; a missing entry is not an error.
pub(crate) fn remove_file_and_prune(root: &Path, rel: &str) -> io::Result<()> {
    let comps: Vec<&str> = rel.split('/').collect();
    if comps.iter().any(|c| c.is_empty() || *c == "." || *c == "..") {
        return Err(io::Error::new(ErrorKind::InvalidInput, format!("'{rel}' is not a valid repository path")));
    }
    imp::remove_file_and_prune(root, &comps)
}

#[cfg(unix)]
mod imp {
    use std::ffi::CString;
    use std::io::{self, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn cstr(s: &[u8]) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))
    }

    fn open_dir(dir: Option<&OwnedFd>, name: &CString) -> io::Result<OwnedFd> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let fd = unsafe {
            match dir {
                Some(d) => libc::openat(d.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW),
                // The root itself may be reached through a link.
                None => libc::open(name.as_ptr(), flags),
            }
        };
        if fd < 0 {
            let e = io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
                    io::Error::new(ErrorKind::InvalidInput, format!("'{}' is a link or not a folder", name.to_string_lossy()))
                }
                _ => e,
            });
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub fn remove_file_and_prune(root: &Path, comps: &[&str]) -> io::Result<()> {
        let (leaf, dirs) = comps.split_last().expect("non-empty");
        let names = dirs.iter().map(|d| cstr(d.as_bytes())).collect::<io::Result<Vec<_>>>()?;
        // fds[i] is the folder holding names[i] (fds[0] is the root).
        let mut fds = vec![open_dir(None, &cstr(root.as_os_str().as_bytes())?)?];
        for name in &names {
            match open_dir(fds.last(), name) {
                Ok(fd) => fds.push(fd),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        let dir = fds.last().expect("root");
        let leaf_c = cstr(leaf.as_bytes())?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dir.as_raw_fd(), leaf_c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0 {
            if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                return Err(io::Error::new(ErrorKind::IsADirectory, format!("'{leaf}' is a folder")));
            }
            // Never removes a folder (flag 0), so a swap since the check fails.
            if unsafe { libc::unlinkat(dir.as_raw_fd(), leaf_c.as_ptr(), 0) } != 0 {
                let e = io::Error::last_os_error();
                if e.kind() != ErrorKind::NotFound {
                    return Err(e);
                }
            }
        } else {
            let e = io::Error::last_os_error();
            if e.kind() != ErrorKind::NotFound {
                return Err(e);
            }
        }
        // Prune: `AT_REMOVEDIR` only removes empty folders and never links.
        for i in (0..names.len()).rev() {
            if unsafe { libc::unlinkat(fds[i].as_raw_fd(), names[i].as_ptr(), libc::AT_REMOVEDIR) } != 0 {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, ErrorKind};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const FILE_LIST_DIRECTORY: u32 = 0x1;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

    /// Opens a folder so it can't be renamed, deleted or replaced while the
    /// handle is held (no `FILE_SHARE_DELETE`), and checks it's a real folder.
    /// A handle with only `FILE_READ_ATTRIBUTES` doesn't take part in share
    /// checks, so it asks for `FILE_LIST_DIRECTORY` too (R-152).
    fn pin_dir(path: &Path) -> io::Result<File> {
        let f = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = f.metadata()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(ErrorKind::InvalidInput, format!("'{}' is a link or not a folder", path.display())));
        }
        Ok(f)
    }

    pub fn remove_file_and_prune(root: &Path, comps: &[&str]) -> io::Result<()> {
        let (leaf, dirs) = comps.split_last().expect("non-empty");
        let mut pins: Vec<(PathBuf, File)> = Vec::with_capacity(dirs.len());
        let mut cur = root.to_path_buf();
        for d in dirs {
            cur.push(d);
            match pin_dir(&cur) {
                Ok(f) => pins.push((cur.clone(), f)),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        cur.push(leaf);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                    fs::remove_dir(&cur)?
                } else {
                    fs::remove_file(&cur)?
                }
            }
            Ok(meta) if meta.is_dir() => return Err(io::Error::new(ErrorKind::IsADirectory, format!("'{leaf}' is a folder"))),
            Ok(_) => fs::remove_file(&cur)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Prune from the deepest folder, releasing each pin first.
        while let Some((path, pin)) = pins.pop() {
            drop(pin);
            if fs::remove_dir(&path).is_err() {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_and_prunes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("a/b/f"), b"x").unwrap();
        std::fs::write(root.path().join("a/keep"), b"x").unwrap();
        remove_file_and_prune(root.path(), "a/b/f").unwrap();
        assert!(!root.path().join("a/b").exists());
        assert!(root.path().join("a/keep").exists());
        remove_file_and_prune(root.path(), "a/missing/f").unwrap();
        assert_eq!(remove_file_and_prune(root.path(), "a").unwrap_err().kind(), ErrorKind::IsADirectory);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_parents() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("f"), b"x").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("l")).unwrap();
        assert!(remove_file_and_prune(root.path(), "l/f").is_err());
        assert!(outside.path().join("f").exists());
        // A leaf link is removed itself.
        remove_file_and_prune(root.path(), "l").unwrap();
        assert!(outside.path().join("f").exists());
        assert!(std::fs::symlink_metadata(root.path().join("l")).is_err());
    }
}
