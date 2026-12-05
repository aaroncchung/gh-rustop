//! File operations on repo-relative paths that never follow a link (R-152).
//!
//! [`crate::url::join_lexical_inside`] checks the parent folders and returns
//! a path that is opened again later, so a folder swapped for a link in
//! between redirects the operation outside the root. These helpers walk the
//! path one component at a time instead and act on what they opened:
//!
//! - Unix: each folder is opened with `openat(O_DIRECTORY | O_NOFOLLOW)`
//!   relative to the previous one, and the leaf is handled with the `*at`
//!   calls (`AT_SYMLINK_NOFOLLOW`, `O_NOFOLLOW`), so a link anywhere fails
//!   with `ELOOP`/`ENOTDIR`.
//! - Windows: each folder is opened without `FILE_SHARE_DELETE` and with
//!   `FILE_FLAG_OPEN_REPARSE_POINT`, checked not to be a link or junction,
//!   and kept open; while the handles are held nobody can rename, delete or
//!   replace those folders, so the full path still names the same ones.
//!
//! `root` itself is trusted (it may sit below a link); everything below it
//! is not. `rel` is validated like the other repo-relative paths: no `..`,
//! no `.git` parts, no absolute or drive forms.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// What is at a path, without following a link there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    /// A symbolic link (or, on Windows, a junction or other name-surrogate
    /// reparse point). `dir` is true for directory links on Windows.
    Symlink {
        dir: bool,
    },
    /// A FIFO, socket or device.
    Other,
}

fn invalid(rel: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, format!("'{rel}' is not a valid repository path"))
}

fn split(rel: &str) -> io::Result<Vec<String>> {
    let norm = crate::url::validate_local_relpath(rel).ok_or_else(|| invalid(rel))?;
    Ok(norm.split('/').map(str::to_string).collect())
}

/// What is at `root/rel`, or None when it (or a parent folder) is missing.
/// Fails when a parent folder is a link or not a folder.
pub fn entry_kind_lexical_inside(root: &Path, rel: &str) -> io::Result<Option<EntryKind>> {
    let comps = split(rel)?;
    imp::entry_kind(root, &comps)
}

/// Opens an existing regular file for reading. Fails for links, folders
/// and special files.
pub fn open_file_lexical_inside(root: &Path, rel: &str) -> io::Result<File> {
    let comps = split(rel)?;
    imp::open_file(root, &comps)
}

/// The stored target of the link at `root/rel`.
pub fn read_link_lexical_inside(root: &Path, rel: &str) -> io::Result<PathBuf> {
    let comps = split(rel)?;
    imp::read_link(root, &comps)
}

/// Removes the file, link (not its target) or whole folder at `root/rel`.
/// A missing entry is not an error.
pub fn remove_entry_lexical_inside(root: &Path, rel: &str) -> io::Result<()> {
    let comps = split(rel)?;
    imp::remove_entry(root, &comps)
}

/// Removes the file or link (never its target) at `root/rel`, then each
/// parent folder up to `root` that is left empty, all relative to the
/// folders already opened (R-152). Never removes a folder's contents: a
/// folder at `rel` fails with `IsADirectory`, and a FIFO, socket or device
/// with `InvalidInput`. A missing entry (or parent) is not an error.
pub fn remove_file_or_link_and_prune_lexical_inside(root: &Path, rel: &str) -> io::Result<()> {
    let comps = split(rel)?;
    imp::remove_file_and_prune(root, &comps)
}

/// Creates `root/rel` for writing, creating missing parent folders and
/// replacing a file or link already there (never a folder). `executable`
/// sets the Unix execute bits.
pub fn create_file_lexical_inside(root: &Path, rel: &str, executable: bool) -> io::Result<File> {
    let comps = split(rel)?;
    imp::create_file(root, &comps, executable)
}

/// Writes `data` to `root/rel` as [`create_file_lexical_inside`] does.
pub fn write_file_lexical_inside(root: &Path, rel: &str, data: &[u8], executable: bool) -> io::Result<()> {
    use std::io::Write;
    let mut f = create_file_lexical_inside(root, rel, executable)?;
    f.write_all(data)?;
    f.sync_all()
}

/// Creates a link at `root/rel` pointing at `target` (stored as is),
/// creating missing parent folders and replacing a file or link already
/// there. On Windows `target_is_dir` picks a directory link, and when links
/// can't be created the target is written as a plain file, as Git does.
pub fn create_symlink_lexical_inside(root: &Path, rel: &str, target: &Path, target_is_dir: bool) -> io::Result<()> {
    let comps = split(rel)?;
    imp::create_symlink(root, &comps, target, target_is_dir)
}

/// Copies the file or link at `src_root/src_rel` to `dst_root/dst_rel`
/// (backing up into a backup folder, or restoring from one), replacing a
/// file or link already there, keeping the Unix permission bits (whatever
/// the umask), without following a link on either side.
pub fn copy_entry_lexical_inside(src_root: &Path, src_rel: &str, dst_root: &Path, dst_rel: &str) -> io::Result<()> {
    copy_entry(src_root, src_rel, dst_root, dst_rel, true)
}

/// Like [`copy_entry_lexical_inside`], but never replaces anything: fails
/// with `AlreadyExists` when `dst_root/dst_rel` exists (`O_EXCL`), so a
/// safety copy can't overwrite a file created meanwhile.
pub fn copy_entry_lexical_inside_new(src_root: &Path, src_rel: &str, dst_root: &Path, dst_rel: &str) -> io::Result<()> {
    copy_entry(src_root, src_rel, dst_root, dst_rel, false)
}

fn copy_entry(src_root: &Path, src_rel: &str, dst_root: &Path, dst_rel: &str, replace: bool) -> io::Result<()> {
    match entry_kind_lexical_inside(src_root, src_rel)? {
        Some(EntryKind::File) => {
            let mut src = open_file_lexical_inside(src_root, src_rel)?;
            let dst_comps = split(dst_rel)?;
            // Private while copying; the source's bits are set at the end.
            let mut dst = imp::create_file_mode(dst_root, &dst_comps, replace, 0o600)?;
            io::copy(&mut src, &mut dst)?;
            imp::copy_permissions(&src, &dst)?;
            dst.sync_all()
        }
        Some(EntryKind::Symlink { dir }) => {
            let target = read_link_lexical_inside(src_root, src_rel)?;
            let dst_comps = split(dst_rel)?;
            imp::create_symlink_opt(dst_root, &dst_comps, &target, dir, replace)
        }
        Some(EntryKind::Dir) => Err(io::Error::new(ErrorKind::IsADirectory, format!("'{src_rel}' is a folder"))),
        Some(EntryKind::Other) => Err(io::Error::new(ErrorKind::InvalidInput, format!("'{src_rel}' is not a file or link"))),
        None => Err(io::Error::new(ErrorKind::NotFound, format!("'{src_rel}' doesn't exist"))),
    }
}

#[cfg(unix)]
mod imp {
    use super::EntryKind;
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io::{self, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    fn cstr(s: &str) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))
    }

    fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
        if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc) }
    }

    const DIR_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    fn open_root(root: &Path) -> io::Result<OwnedFd> {
        let c = CString::new(root.as_os_str().as_bytes()).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))?;
        // The root itself may be reached through a link.
        let fd = check(unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn open_dir_at(dir: &OwnedFd, name: &CStr) -> io::Result<OwnedFd> {
        let fd = check(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), DIR_FLAGS) })?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Opens the leaf's parent folder. None when a folder is missing and
    /// `create` is false.
    fn parent(root: &Path, comps: &[String], create: bool) -> io::Result<Option<(OwnedFd, CString)>> {
        let (leaf, dirs) = comps.split_last().ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "empty path"))?;
        let mut cur = open_root(root)?;
        for d in dirs {
            let name = cstr(d)?;
            cur = match open_dir_at(&cur, &name) {
                Ok(fd) => fd,
                Err(e) if e.kind() == ErrorKind::NotFound && create => {
                    let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), name.as_ptr(), 0o777) };
                    if rc < 0 {
                        let e = io::Error::last_os_error();
                        if e.kind() != ErrorKind::AlreadyExists {
                            return Err(e);
                        }
                    }
                    open_dir_at(&cur, &name)?
                }
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(link_error(e, d)),
            };
        }
        Ok(Some((cur, cstr(leaf)?)))
    }

    /// `ELOOP`/`ENOTDIR` from `O_NOFOLLOW | O_DIRECTORY` means a link or file.
    fn link_error(e: io::Error, name: &str) -> io::Error {
        match e.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => io::Error::new(ErrorKind::InvalidInput, format!("'{name}' is a link or not a folder")),
            _ => e,
        }
    }

    fn lstat_at(dir: &OwnedFd, name: &CStr) -> io::Result<Option<libc::stat>> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == ErrorKind::NotFound { Ok(None) } else { Err(e) };
        }
        Ok(Some(st))
    }

    fn kind_of(st: &libc::stat) -> EntryKind {
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => EntryKind::File,
            libc::S_IFDIR => EntryKind::Dir,
            libc::S_IFLNK => EntryKind::Symlink { dir: false },
            _ => EntryKind::Other,
        }
    }

    pub fn entry_kind(root: &Path, comps: &[String]) -> io::Result<Option<EntryKind>> {
        let Some((dir, leaf)) = parent(root, comps, false)? else { return Ok(None) };
        Ok(lstat_at(&dir, &leaf)?.as_ref().map(kind_of))
    }

    pub fn open_file(root: &Path, comps: &[String]) -> io::Result<File> {
        let (dir, leaf) = parent(root, comps, false)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        // O_NONBLOCK so a FIFO can't block the open; it's refused below.
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let fd = check(unsafe { libc::openat(dir.as_raw_fd(), leaf.as_ptr(), flags) }).map_err(|e| link_error(e, &leaf.to_string_lossy()))?;
        let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(ErrorKind::InvalidInput, format!("'{}' is not a regular file", leaf.to_string_lossy())));
        }
        // Back to blocking reads.
        let fl = check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) })?;
        check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK) })?;
        Ok(file)
    }

    pub fn read_link(root: &Path, comps: &[String]) -> io::Result<PathBuf> {
        let (dir, leaf) = parent(root, comps, false)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        let mut buf = vec![0u8; 256];
        loop {
            let n = unsafe { libc::readlinkat(dir.as_raw_fd(), leaf.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n < buf.len() {
                buf.truncate(n);
                return Ok(PathBuf::from(OsStr::from_bytes(&buf)));
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    fn unlink_at(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
        check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) }).map(|_| ())
    }

    /// Deletes everything inside the folder `dir`, never following links.
    fn clear_dir(dir: &OwnedFd) -> io::Result<()> {
        let names = {
            let dup = check(unsafe { libc::dup(dir.as_raw_fd()) })?;
            let stream = unsafe { libc::fdopendir(dup) };
            if stream.is_null() {
                let e = io::Error::last_os_error();
                unsafe { libc::close(dup) };
                return Err(e);
            }
            let mut names = Vec::new();
            loop {
                let ent = unsafe { libc::readdir(stream) };
                if ent.is_null() {
                    break;
                }
                let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
                if name.to_bytes() != b"." && name.to_bytes() != b".." {
                    names.push(name.to_owned());
                }
            }
            unsafe { libc::closedir(stream) };
            names
        };
        for name in names {
            remove_at(dir, &name)?;
        }
        Ok(())
    }

    fn remove_at(dir: &OwnedFd, name: &CStr) -> io::Result<()> {
        match lstat_at(dir, name)? {
            None => Ok(()),
            Some(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {
                let sub = open_dir_at(dir, name)?;
                clear_dir(&sub)?;
                drop(sub);
                unlink_at(dir, name, libc::AT_REMOVEDIR)
            }
            Some(_) => unlink_at(dir, name, 0),
        }
    }

    pub fn remove_entry(root: &Path, comps: &[String]) -> io::Result<()> {
        let Some((dir, leaf)) = parent(root, comps, false)? else { return Ok(()) };
        remove_at(&dir, &leaf)
    }

    /// Removes a file or link at the leaf so a new one can be created with
    /// `O_EXCL`; refuses a folder.
    fn clear_leaf(dir: &OwnedFd, leaf: &CStr) -> io::Result<()> {
        match lstat_at(dir, leaf)? {
            None => Ok(()),
            Some(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {
                Err(io::Error::new(ErrorKind::IsADirectory, format!("'{}' is a folder", leaf.to_string_lossy())))
            }
            Some(_) => unlink_at(dir, leaf, 0),
        }
    }

    pub fn create_file(root: &Path, comps: &[String], executable: bool) -> io::Result<File> {
        create_file_mode(root, comps, true, if executable { 0o777 } else { 0o666 })
    }

    /// `O_EXCL` create of the leaf; `replace` first removes a file or link
    /// already there (never a folder).
    pub fn create_file_mode(root: &Path, comps: &[String], replace: bool, mode: libc::c_uint) -> io::Result<File> {
        let (dir, leaf) = parent(root, comps, true)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        if replace {
            clear_leaf(&dir, &leaf)?;
        }
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = check(unsafe { libc::openat(dir.as_raw_fd(), leaf.as_ptr(), flags, mode) })?;
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn create_symlink(root: &Path, comps: &[String], target: &Path, target_is_dir: bool) -> io::Result<()> {
        create_symlink_opt(root, comps, target, target_is_dir, true)
    }

    pub fn create_symlink_opt(root: &Path, comps: &[String], target: &Path, _target_is_dir: bool, replace: bool) -> io::Result<()> {
        let (dir, leaf) = parent(root, comps, true)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        if replace {
            clear_leaf(&dir, &leaf)?;
        }
        let t = CString::new(target.as_os_str().as_bytes()).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "link target contains NUL"))?;
        check(unsafe { libc::symlinkat(t.as_ptr(), dir.as_raw_fd(), leaf.as_ptr()) }).map(|_| ())
    }

    /// Gives `dst` all of `src`'s permission bits (`fchmod`, so the umask
    /// doesn't apply).
    pub fn copy_permissions(src: &File, dst: &File) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mode = src.metadata()?.permissions().mode() & 0o7777;
        check(unsafe { libc::fchmod(dst.as_raw_fd(), mode as libc::mode_t) }).map(|_| ())
    }

    pub fn remove_file_and_prune(root: &Path, comps: &[String]) -> io::Result<()> {
        let (leaf, dirs) = comps.split_last().ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "empty path"))?;
        let names = dirs.iter().map(|d| cstr(d)).collect::<io::Result<Vec<_>>>()?;
        // fds[i] is the folder holding names[i] (fds[0] is the root).
        let mut fds = vec![open_root(root)?];
        for (name, d) in names.iter().zip(dirs) {
            match open_dir_at(fds.last().expect("root"), name) {
                Ok(fd) => fds.push(fd),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(link_error(e, d)),
            }
        }
        let dir = fds.last().expect("root");
        let leaf_c = cstr(leaf)?;
        match lstat_at(dir, &leaf_c)?.as_ref().map(kind_of) {
            None => {}
            Some(EntryKind::Dir) => return Err(io::Error::new(ErrorKind::IsADirectory, format!("'{leaf}' is a folder"))),
            Some(EntryKind::Other) => return Err(io::Error::new(ErrorKind::InvalidInput, format!("'{leaf}' is not a file or link"))),
            // Flag 0 never removes a folder, so a swap since the check fails.
            Some(_) => match unlink_at(dir, &leaf_c, 0) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            },
        }
        // `AT_REMOVEDIR` only removes empty folders, and never follows links.
        for i in (0..names.len()).rev() {
            if unlink_at(&fds[i], &names[i], libc::AT_REMOVEDIR).is_err() {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use super::EntryKind;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, ErrorKind};
    use std::os::windows::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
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

    /// The leaf's full path, with every parent folder pinned for as long as
    /// the returned handles live. None when a folder is missing and `create`
    /// is false.
    fn parent(root: &Path, comps: &[String], create: bool) -> io::Result<Option<(Vec<File>, PathBuf)>> {
        Ok(parent_paths(root, comps, create)?.map(|(pins, full)| (pins.into_iter().map(|(_, f)| f).collect(), full)))
    }

    /// [`parent`], keeping each pinned folder's path with its handle.
    fn parent_paths(root: &Path, comps: &[String], create: bool) -> io::Result<Option<(Vec<(PathBuf, File)>, PathBuf)>> {
        let (leaf, dirs) = comps.split_last().ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "empty path"))?;
        let mut pins = Vec::with_capacity(dirs.len());
        let mut cur = root.to_path_buf();
        for d in dirs {
            cur.push(d);
            match pin_dir(&cur) {
                Ok(f) => pins.push((cur.clone(), f)),
                Err(e) if e.kind() == ErrorKind::NotFound && create => {
                    match fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                    pins.push((cur.clone(), pin_dir(&cur)?));
                }
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        cur.push(leaf);
        Ok(Some((pins, cur)))
    }

    fn kind_of(meta: &fs::Metadata) -> EntryKind {
        let ft = meta.file_type();
        if ft.is_symlink() {
            EntryKind::Symlink { dir: ft.is_symlink_dir() || meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 }
        } else if ft.is_dir() {
            EntryKind::Dir
        } else if ft.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        }
    }

    fn lstat(path: &Path) -> io::Result<Option<fs::Metadata>> {
        match fs::symlink_metadata(path) {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn entry_kind(root: &Path, comps: &[String]) -> io::Result<Option<EntryKind>> {
        let Some((_pins, full)) = parent(root, comps, false)? else { return Ok(None) };
        Ok(lstat(&full)?.as_ref().map(kind_of))
    }

    pub fn open_file(root: &Path, comps: &[String]) -> io::Result<File> {
        let (_pins, full) = parent(root, comps, false)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        let f = OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&full)?;
        let meta = f.metadata()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(ErrorKind::InvalidInput, format!("'{}' is not a regular file", full.display())));
        }
        Ok(f)
    }

    pub fn read_link(root: &Path, comps: &[String]) -> io::Result<PathBuf> {
        let (_pins, full) = parent(root, comps, false)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        fs::read_link(&full)
    }

    fn remove_leaf(full: &Path, meta: &fs::Metadata) -> io::Result<()> {
        match kind_of(meta) {
            EntryKind::Symlink { dir: true } => fs::remove_dir(full),
            // Removes the tree without following links or junctions.
            EntryKind::Dir => fs::remove_dir_all(full),
            _ => fs::remove_file(full),
        }
    }

    pub fn remove_entry(root: &Path, comps: &[String]) -> io::Result<()> {
        let Some((_pins, full)) = parent(root, comps, false)? else { return Ok(()) };
        match lstat(&full)? {
            None => Ok(()),
            Some(meta) => remove_leaf(&full, &meta),
        }
    }

    fn clear_leaf(full: &Path) -> io::Result<()> {
        match lstat(full)? {
            None => Ok(()),
            Some(meta) if kind_of(&meta) == EntryKind::Dir => Err(io::Error::new(ErrorKind::IsADirectory, format!("'{}' is a folder", full.display()))),
            Some(meta) => remove_leaf(full, &meta),
        }
    }

    pub fn create_file(root: &Path, comps: &[String], _executable: bool) -> io::Result<File> {
        create_file_mode(root, comps, true, 0)
    }

    /// Create-new of the leaf; `replace` first removes a file or link
    /// already there (never a folder). `_mode` is Unix-only.
    pub fn create_file_mode(root: &Path, comps: &[String], replace: bool, _mode: u32) -> io::Result<File> {
        let (_pins, full) = parent(root, comps, true)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        if replace {
            clear_leaf(&full)?;
        }
        OpenOptions::new().write(true).create_new(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&full)
    }

    pub fn create_symlink(root: &Path, comps: &[String], target: &Path, target_is_dir: bool) -> io::Result<()> {
        create_symlink_opt(root, comps, target, target_is_dir, true)
    }

    pub fn create_symlink_opt(root: &Path, comps: &[String], target: &Path, target_is_dir: bool, replace: bool) -> io::Result<()> {
        use std::io::Write;
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let (_pins, full) = parent(root, comps, true)?.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        if replace {
            clear_leaf(&full)?;
        }
        let link = if target_is_dir { symlink_dir(target, &full) } else { symlink_file(target, &full) };
        match link {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(e),
            Err(_) => File::create_new(&full)?.write_all(target.as_os_str().as_encoded_bytes()),
            Ok(()) => Ok(()),
        }
    }

    /// Windows has no Unix permission bits; the read-only flag is kept.
    pub fn copy_permissions(src: &File, dst: &File) -> io::Result<()> {
        let ro = src.metadata()?.permissions().readonly();
        if ro {
            let mut p = dst.metadata()?.permissions();
            p.set_readonly(true);
            dst.set_permissions(p)?;
        }
        Ok(())
    }

    pub fn remove_file_and_prune(root: &Path, comps: &[String]) -> io::Result<()> {
        let Some((mut pins, full)) = parent_paths(root, comps, false)? else { return Ok(()) };
        let leaf = comps.last().map(String::as_str).unwrap_or_default();
        match lstat(&full)? {
            None => {}
            Some(meta) => match kind_of(&meta) {
                EntryKind::Dir => return Err(io::Error::new(ErrorKind::IsADirectory, format!("'{leaf}' is a folder"))),
                EntryKind::Other => return Err(io::Error::new(ErrorKind::InvalidInput, format!("'{leaf}' is not a file or link"))),
                // A directory link is removed as a link (`RemoveDirectory`
                // on a reparse point never touches the target's contents).
                EntryKind::Symlink { dir: true } => fs::remove_dir(&full)?,
                _ => fs::remove_file(&full)?,
            },
        }
        // Prune from the deepest folder; its parents stay pinned meanwhile.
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
    fn writes_reads_and_removes_inside() {
        let root = tempfile::tempdir().unwrap();
        write_file_lexical_inside(root.path(), "a/b/c.txt", b"hi", false).unwrap();
        assert_eq!(std::fs::read(root.path().join("a/b/c.txt")).unwrap(), b"hi");
        assert_eq!(entry_kind_lexical_inside(root.path(), "a/b/c.txt").unwrap(), Some(EntryKind::File));
        assert_eq!(entry_kind_lexical_inside(root.path(), "a/b").unwrap(), Some(EntryKind::Dir));
        assert_eq!(entry_kind_lexical_inside(root.path(), "a/missing/x").unwrap(), None);
        let mut s = String::new();
        io::Read::read_to_string(&mut open_file_lexical_inside(root.path(), "a/b/c.txt").unwrap(), &mut s).unwrap();
        assert_eq!(s, "hi");
        // Replacing an existing file.
        write_file_lexical_inside(root.path(), "a/b/c.txt", b"new", false).unwrap();
        assert_eq!(std::fs::read(root.path().join("a/b/c.txt")).unwrap(), b"new");
        remove_entry_lexical_inside(root.path(), "a").unwrap();
        assert!(!root.path().join("a").exists());
        remove_entry_lexical_inside(root.path(), "a/b").unwrap();
        assert!(remove_entry_lexical_inside(root.path(), "../x").is_err());
        assert!(remove_entry_lexical_inside(root.path(), ".git/config").is_err());
        assert!(write_file_lexical_inside(root.path(), "/abs", b"", false).is_err());
    }

    #[test]
    fn copies_files_between_roots() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("d")).unwrap();
        std::fs::write(src.path().join("d/f"), b"data").unwrap();
        copy_entry_lexical_inside(src.path(), "d/f", dst.path(), "x/y/f").unwrap();
        assert_eq!(std::fs::read(dst.path().join("x/y/f")).unwrap(), b"data");
        assert_eq!(copy_entry_lexical_inside(src.path(), "d", dst.path(), "d").unwrap_err().kind(), ErrorKind::IsADirectory);
    }

    #[test]
    fn removes_files_and_links_and_prunes_but_never_folders() {
        let root = tempfile::tempdir().unwrap();
        write_file_lexical_inside(root.path(), "a/b/f", b"x", false).unwrap();
        write_file_lexical_inside(root.path(), "a/keep", b"x", false).unwrap();
        remove_file_or_link_and_prune_lexical_inside(root.path(), "a/b/f").unwrap();
        assert!(!root.path().join("a/b").exists());
        assert!(root.path().join("a/keep").exists());
        remove_file_or_link_and_prune_lexical_inside(root.path(), "a/missing/f").unwrap();
        remove_file_or_link_and_prune_lexical_inside(root.path(), "a/gone").unwrap();
        // A folder (even a replacement for the file) is never removed.
        write_file_lexical_inside(root.path(), "d/inner", b"mine", false).unwrap();
        assert_eq!(remove_file_or_link_and_prune_lexical_inside(root.path(), "d").unwrap_err().kind(), ErrorKind::IsADirectory);
        assert_eq!(std::fs::read(root.path().join("d/inner")).unwrap(), b"mine");
        remove_file_or_link_and_prune_lexical_inside(root.path(), "a/keep").unwrap();
        assert!(!root.path().join("a").exists());
        assert!(root.path().exists(), "the root itself is never pruned");
        assert!(remove_file_or_link_and_prune_lexical_inside(root.path(), "../x").is_err());
    }

    #[test]
    fn copy_new_never_overwrites() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("f"), b"new").unwrap();
        std::fs::write(root.path().join("f.before-restore"), b"other").unwrap();
        assert_eq!(copy_entry_lexical_inside_new(root.path(), "f", root.path(), "f.before-restore").unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(root.path().join("f.before-restore")).unwrap(), b"other");
        copy_entry_lexical_inside_new(root.path(), "f", root.path(), "f.before-restore-2").unwrap();
        assert_eq!(std::fs::read(root.path().join("f.before-restore-2")).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn copies_keep_permission_bits() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        for mode in [0o600, 0o640, 0o755, 0o700] {
            std::fs::write(root.path().join("src"), b"s").unwrap();
            std::fs::set_permissions(root.path().join("src"), std::fs::Permissions::from_mode(mode)).unwrap();
            copy_entry_lexical_inside(root.path(), "src", root.path(), "copy").unwrap();
            assert_eq!(std::fs::metadata(root.path().join("copy")).unwrap().permissions().mode() & 0o7777, mode);
            let new = format!("new-{mode:o}");
            copy_entry_lexical_inside_new(root.path(), "src", root.path(), &new).unwrap();
            assert_eq!(std::fs::metadata(root.path().join(&new)).unwrap().permissions().mode() & 0o7777, mode);
        }
        // A link is removed as a link; a linked parent is refused.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"s").unwrap();
        symlink(outside.path(), root.path().join("l")).unwrap();
        assert!(remove_file_or_link_and_prune_lexical_inside(root.path(), "l/secret").is_err());
        remove_file_or_link_and_prune_lexical_inside(root.path(), "l").unwrap();
        assert!(outside.path().join("secret").exists());
        assert!(std::fs::symlink_metadata(root.path().join("l")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn never_follows_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"s").unwrap();
        symlink(outside.path(), root.path().join("link")).unwrap();
        // A linked parent folder is refused for every operation.
        assert!(open_file_lexical_inside(root.path(), "link/secret").is_err());
        assert!(entry_kind_lexical_inside(root.path(), "link/secret").is_err());
        assert!(remove_entry_lexical_inside(root.path(), "link/secret").is_err());
        assert!(write_file_lexical_inside(root.path(), "link/new", b"x", false).is_err());
        assert!(create_symlink_lexical_inside(root.path(), "link/l", Path::new("t"), false).is_err());
        assert!(outside.path().join("secret").exists());
        assert!(!outside.path().join("new").exists());
        // The leaf link itself is handled, never its target.
        assert_eq!(entry_kind_lexical_inside(root.path(), "link").unwrap(), Some(EntryKind::Symlink { dir: false }));
        assert_eq!(read_link_lexical_inside(root.path(), "link").unwrap(), outside.path());
        assert!(open_file_lexical_inside(root.path(), "link").is_err());
        symlink(outside.path().join("secret"), root.path().join("flink")).unwrap();
        assert!(open_file_lexical_inside(root.path(), "flink").is_err());
        // Writing over a leaf link replaces the link, not the target.
        write_file_lexical_inside(root.path(), "flink", b"mine", true).unwrap();
        assert_eq!(std::fs::read(outside.path().join("secret")).unwrap(), b"s");
        assert_eq!(std::fs::read(root.path().join("flink")).unwrap(), b"mine");
        assert_ne!(std::fs::metadata(root.path().join("flink")).unwrap().permissions().mode() & 0o100, 0);
        remove_entry_lexical_inside(root.path(), "link").unwrap();
        assert!(outside.path().join("secret").exists());
        // A folder holding a link to outside: removing it removes the link only.
        std::fs::create_dir(root.path().join("dir")).unwrap();
        symlink(outside.path(), root.path().join("dir/out")).unwrap();
        std::fs::write(root.path().join("dir/f"), b"f").unwrap();
        remove_entry_lexical_inside(root.path(), "dir").unwrap();
        assert!(!root.path().join("dir").exists());
        assert!(outside.path().join("secret").exists());
        // Links are copied as links.
        symlink("target/name", root.path().join("l2")).unwrap();
        copy_entry_lexical_inside(root.path(), "l2", root.path(), "sub/l2").unwrap();
        assert_eq!(std::fs::read_link(root.path().join("sub/l2")).unwrap(), Path::new("target/name"));
    }
}
