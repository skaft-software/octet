//! Unix (Linux and macOS) half of the `imp` backend declared in
//! `super`.
//!
//! This owns every operation whose safety story depends on a POSIX
//! primitive: `O_NOFOLLOW` component-at-a-time traversal, `openat`-relative
//! mutation bound to the already-authorized parent directory, `flock` on the
//! target file to serialize octet's own conditional mutations, and
//! `renameat2(RENAME_EXCHANGE)` on Linux to publish a replacement while
//! rolling back if the displaced object is not the one observed.
//!
//! It is a separate file because it is the only place in the crate that
//! names a `rustix` or `std::os::unix` item, and because the sibling
//! `imp_windows.rs` and `imp_other.rs` backends implement the same private
//! interface with an entirely different syscall vocabulary. Keeping the
//! platform vocabularies in sibling files means neither has to be
//! cfg-pruned out of the other.

use super::*;
use rustix::fd::OwnedFd;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::fs::RenameFlags;
#[cfg(target_os = "linux")]
use rustix::fs::ResolveFlags;
use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

/// Longest wait for another conditional mutation of the same file.
const TARGET_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Takes an exclusive advisory lock on the object `name` currently names,
/// serializing octet's conditional mutations of one file across threads
/// and processes. Holding it across the `unchanged` check and publication
/// means only a writer whose snapshot is current can publish, so a stale
/// writer never swaps its bytes in and then has to roll them back.
///
/// Best effort: a missing or unreadable target, an unsupported lock, or a
/// holder that outlasts `TARGET_LOCK_WAIT` (an external tool) returns
/// `None`, and the caller continues with the unlocked checks alone.
fn lock_current_target(parent: &OwnedFd, name: &OsStr) -> Option<OwnedFd> {
    let target = rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let deadline = std::time::Instant::now() + TARGET_LOCK_WAIT;
    loop {
        match rustix::fs::flock(&target, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Some(target),
            Err(Errno::WOULDBLOCK | Errno::INTR) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(_) => return None,
        }
    }
}

fn io_error(error: Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(error.raw_os_error())
}

fn effective_user_id() -> u32 {
    // SAFETY: `geteuid` has no preconditions and does not dereference
    // caller-provided memory.
    unsafe { libc::geteuid() }
}

fn insecure_private(reason: &str) -> SecureFileError {
    SecureFileError::InsecurePrivateObject(reason.to_owned())
}

fn validate_private_file_identity(
    file: &std::fs::File,
) -> Result<std::fs::Metadata, SecureFileError> {
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(SecureFileError::NotRegular);
    }
    if metadata.uid() != effective_user_id() {
        return Err(insecure_private("file is not owned by the current user"));
    }
    if metadata.nlink() == 0 {
        // The opened file was unlinked after open: a concurrent writer
        // replaced it. That is a change, not an insecure extra link.
        return Err(SecureFileError::Changed);
    }
    if metadata.nlink() != 1 {
        return Err(insecure_private("file has additional hard links"));
    }
    Ok(metadata)
}

fn validate_private_file(file: &std::fs::File) -> Result<(), SecureFileError> {
    let metadata = validate_private_file_identity(file)?;
    if metadata.mode() & 0o7777 != 0o600 {
        return Err(insecure_private("file mode is not 0600"));
    }
    Ok(())
}

fn make_private_file(file: &std::fs::File) -> Result<(), SecureFileError> {
    let metadata = validate_private_file_identity(file)?;
    if metadata.mode() & 0o7777 != 0o600 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    validate_private_file(file)
}

fn validate_private_directory(directory: &OwnedFd) -> Result<(), SecureFileError> {
    let metadata =
        rustix::fs::fstat(directory).map_err(|error| SecureFileError::Io(io_error(error)))?;
    if rustix::fs::FileType::from_raw_mode(metadata.st_mode) != rustix::fs::FileType::Directory {
        return Err(SecureFileError::NotRegular);
    }
    if metadata.st_uid != effective_user_id() {
        return Err(insecure_private(
            "directory is not owned by the current user",
        ));
    }
    if metadata.st_mode & 0o7777 != 0o700 {
        return Err(insecure_private("directory mode is not 0700"));
    }
    Ok(())
}

fn make_private_directory(directory: &OwnedFd) -> Result<(), SecureFileError> {
    let metadata =
        rustix::fs::fstat(directory).map_err(|error| SecureFileError::Io(io_error(error)))?;
    if rustix::fs::FileType::from_raw_mode(metadata.st_mode) != rustix::fs::FileType::Directory {
        return Err(SecureFileError::NotRegular);
    }
    if metadata.st_uid != effective_user_id() {
        return Err(insecure_private(
            "directory is not owned by the current user",
        ));
    }
    if metadata.st_mode & 0o7777 != 0o700 {
        rustix::fs::fchmod(directory, Mode::from_raw_mode(0o700))
            .map_err(|error| SecureFileError::Io(io_error(error)))?;
    }
    validate_private_directory(directory)
}

#[derive(Clone, Copy)]
pub(super) struct PrivateDirectoryIdentity {
    device: u64,
    inode: u64,
}

fn directory_identity(
    directory: &impl rustix::fd::AsFd,
) -> Result<PrivateDirectoryIdentity, SecureFileError> {
    let metadata =
        rustix::fs::fstat(directory).map_err(|error| SecureFileError::Io(io_error(error)))?;
    if rustix::fs::FileType::from_raw_mode(metadata.st_mode) != rustix::fs::FileType::Directory {
        return Err(SecureFileError::NotRegular);
    }
    Ok(PrivateDirectoryIdentity {
        device: metadata.st_dev as u64,
        inode: metadata.st_ino as u64,
    })
}

fn validate_bound_directory(
    directory: &OwnedFd,
    expected: &PrivateDirectoryIdentity,
) -> Result<(), SecureFileError> {
    validate_private_directory(directory)?;
    let actual = directory_identity(directory)?;
    if (actual.device, actual.inode) != (expected.device, expected.inode) {
        return Err(SecureFileError::Changed);
    }
    Ok(())
}

fn components(path: &Path) -> Result<Vec<OsString>, SecureFileError> {
    validate_absolute_file_path(path)?;
    Ok(path
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_os_string()),
            _ => None,
        })
        .collect())
}

fn open_root() -> Result<OwnedFd, SecureFileError> {
    rustix::fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| SecureFileError::Io(io_error(error)))
}

fn open_directory(parent: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

#[cfg(test)]
thread_local! {
    /// Forces kernel no-symlink lookups to report this error, so tests can
    /// exercise classification on hosts that do not produce it.
    static NO_SYMLINK_LOOKUP_ERROR: std::cell::Cell<Option<i32>> =
        const { std::cell::Cell::new(None) };
}

/// Opens `path` below `parent` with one kernel lookup that refuses a symbolic
/// link in every component: macOS `O_NOFOLLOW_ANY`, Linux `openat2` with
/// `RESOLVE_NO_SYMLINKS`. Hosts with neither report an unavailable error, so
/// callers keep their original refusal instead of using a racy check.
///
/// macOS rejects `O_NOFOLLOW_ANY` combined with `O_NOFOLLOW`, so callers
/// pass flags without `O_NOFOLLOW` and each platform adds its own.
fn open_no_symlinks(
    parent: &OwnedFd,
    path: &OsStr,
    flags: OFlags,
    mode: Mode,
) -> Result<OwnedFd, Errno> {
    #[cfg(test)]
    if let Some(raw) = NO_SYMLINK_LOOKUP_ERROR.with(|error| error.get()) {
        return Err(Errno::from_raw_os_error(raw));
    }
    open_no_symlinks_platform(parent, path, flags, mode)
}

#[cfg(target_os = "macos")]
fn open_no_symlinks_platform(
    parent: &OwnedFd,
    path: &OsStr,
    flags: OFlags,
    mode: Mode,
) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(parent, path, flags | OFlags::NOFOLLOW_ANY, mode)
}

#[cfg(target_os = "linux")]
fn open_no_symlinks_platform(
    parent: &OwnedFd,
    path: &OsStr,
    flags: OFlags,
    mode: Mode,
) -> Result<OwnedFd, Errno> {
    rustix::fs::openat2(
        parent,
        path,
        flags | OFlags::NOFOLLOW,
        mode,
        ResolveFlags::NO_SYMLINKS,
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn open_no_symlinks_platform(
    _parent: &OwnedFd,
    _path: &OsStr,
    _flags: OFlags,
    _mode: Mode,
) -> Result<OwnedFd, Errno> {
    Err(Errno::NOSYS)
}

/// Whether the host cannot perform one lookup that refuses symbolic links.
fn no_symlinks_lookup_unavailable(error: Errno) -> bool {
    error == Errno::NOSYS
        || error == Errno::NOTSUP
        || error == Errno::OPNOTSUPP
        || error == Errno::INVAL
        // A seccomp filter blocking `openat2` answers `EPERM`; Landlock
        // refuses with `EACCES`, while macOS Seatbelt `EPERM` is a genuine
        // directory refusal that stays retryable.
        || (cfg!(target_os = "linux") && error == Errno::PERM)
}

fn open_directory_no_symlinks(parent: &OwnedFd, path: &OsStr) -> Result<OwnedFd, Errno> {
    open_no_symlinks(
        parent,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Directories created while walking a path. On an unsuccessful walk these
/// are removed deepest-first, but only while their original parent entry
/// still names the exact directory we created.
struct CreatedDirectories {
    entries: Vec<CreatedDirectory>,
}

struct CreatedDirectory {
    parent: OwnedFd,
    name: OsString,
    device: rustix::fs::Dev,
    inode: u64,
}

impl CreatedDirectories {
    fn record(
        &mut self,
        parent: &OwnedFd,
        name: &OsStr,
        directory: &OwnedFd,
    ) -> Result<(), SecureFileError> {
        let metadata =
            rustix::fs::fstat(directory).map_err(|error| SecureFileError::Io(io_error(error)))?;
        if rustix::fs::FileType::from_raw_mode(metadata.st_mode) != rustix::fs::FileType::Directory
        {
            return Err(SecureFileError::NotRegular);
        }
        let parent =
            rustix::io::dup(parent).map_err(|error| SecureFileError::Io(io_error(error)))?;
        self.entries.push(CreatedDirectory {
            parent,
            name: name.to_os_string(),
            device: metadata.st_dev,
            inode: metadata.st_ino,
        });
        Ok(())
    }

    fn disarm(mut self) {
        self.entries.clear();
    }
}

impl Drop for CreatedDirectories {
    fn drop(&mut self) {
        for created in self.entries.iter().rev() {
            let Ok(actual) =
                rustix::fs::statat(&created.parent, &created.name, AtFlags::SYMLINK_NOFOLLOW)
            else {
                continue;
            };
            if rustix::fs::FileType::from_raw_mode(actual.st_mode)
                != rustix::fs::FileType::Directory
                || (actual.st_dev, actual.st_ino) != (created.device, created.inode)
            {
                continue;
            }
            // The parent descriptor and the checked directory identity keep
            // cleanup confined to the path walk. A non-empty or concurrently
            // replaced directory is deliberately retained.
            let _ = rustix::fs::unlinkat(&created.parent, &created.name, AtFlags::REMOVEDIR);
        }
    }
}

fn create_directory_at(
    parent: &OwnedFd,
    name: &OsStr,
    mode: Mode,
    created: &mut CreatedDirectories,
) -> Result<Option<OwnedFd>, SecureFileError> {
    match rustix::fs::mkdirat(parent, name, mode) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Ok(None),
        Err(error) => return Err(SecureFileError::Io(io_error(error))),
    }
    let directory =
        open_directory(parent, name).map_err(|error| SecureFileError::Io(io_error(error)))?;
    // Record only after acquiring a descriptor for the object we made. If
    // a hostile rename wins before this open, leaving the entry behind is
    // safer than guessing which object to remove.
    created.record(parent, name, &directory)?;
    Ok(Some(directory))
}

#[cfg(not(target_os = "macos"))]
fn open_root_component(parent: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Errno> {
    open_directory(parent, name)
}

#[cfg(target_os = "macos")]
fn open_root_component(parent: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Errno> {
    // Root components are no different from caller-controlled descendants,
    // except for macOS's system-owned `/var -> private/var` and
    // `/tmp -> private/tmp` aliases. Never follow arbitrary root links.
    match open_directory(parent, name) {
        Ok(directory) => Ok(directory),
        Err(error) if name == OsStr::new("var") || name == OsStr::new("tmp") => {
            open_macos_system_alias(parent, name).or(Err(error))
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "macos")]
fn open_macos_system_alias(root: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Errno> {
    let before = rustix::fs::statat(root, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if rustix::fs::FileType::from_raw_mode(before.st_mode) != rustix::fs::FileType::Symlink
        || before.st_uid != 0
    {
        return Err(Errno::LOOP);
    }
    let target = rustix::fs::readlinkat(root, name, Vec::new())?;
    match (name.to_str(), target.as_bytes()) {
        (Some("var"), b"private/var" | b"/private/var")
        | (Some("tmp"), b"private/tmp" | b"/private/tmp") => {}
        _ => return Err(Errno::LOOP),
    }

    let followed = rustix::fs::openat(
        root,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let private = open_directory(root, OsStr::new("private"))?;
    let expected = open_directory(&private, name)?;
    let followed_stat = rustix::fs::fstat(&followed)?;
    let expected_stat = rustix::fs::fstat(&expected)?;
    let after = rustix::fs::statat(root, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if rustix::fs::FileType::from_raw_mode(followed_stat.st_mode) != rustix::fs::FileType::Directory
        || followed_stat.st_uid != 0
        || (followed_stat.st_dev, followed_stat.st_ino)
            != (expected_stat.st_dev, expected_stat.st_ino)
        || (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino)
    {
        return Err(Errno::LOOP);
    }
    Ok(followed)
}

/// Directories a walk could not open, retried together with the components
/// below them (see [`DirectoryWalk::open`]).
struct Refused {
    /// Components, oldest first; the first is the one refused.
    components: Vec<OsString>,
    /// `EPERM` or `EACCES`, as the host last reported it.
    error: Errno,
    /// The host cannot perform a lookup that refuses symbolic links.
    no_symlink_lookup_unavailable: bool,
}

/// A walk from `/` through the directories of one absolute path, each opened
/// below the descriptor of the previous one.
struct DirectoryWalk {
    current: OwnedFd,
    refused: Option<Refused>,
}

/// Where a walk ends: the directory itself, or what is left of the path when
/// the host refused to open it.
enum Anchor {
    /// The directory's descriptor.
    Directory(OwnedFd),
    /// Every directory down to the last one was refused. `path` is what
    /// remains below `base`; a read resolves it with one kernel lookup that
    /// refuses symbolic links in every component, or keeps `error` when the
    /// host cannot make that lookup. `error` is the last refusal, for callers
    /// that need the descriptor.
    Remainder {
        base: OwnedFd,
        path: OsString,
        error: Errno,
    },
}

/// Whether the host refused the directory itself. A filesystem sandbox
/// (macOS Seatbelt, Linux Landlock) answers `EPERM` or `EACCES` for a
/// directory that is not granted, and mode bits answer `EACCES` for one
/// without read permission, while lookups through it still succeed.
fn refused_directory(error: Errno) -> bool {
    matches!(error, Errno::PERM | Errno::ACCESS)
}

fn joined(components: &[OsString]) -> OsString {
    let mut joined = OsString::new();
    for (index, component) in components.iter().enumerate() {
        if index > 0 {
            joined.push("/");
        }
        joined.push(component);
    }
    joined
}

impl DirectoryWalk {
    fn start() -> Result<Self, SecureFileError> {
        Ok(Self {
            current: open_root()?,
            refused: None,
        })
    }

    /// Opens `component` below the current directory and continues from it.
    /// Returns `false` when the component is missing.
    ///
    /// When the host refuses to open the directory, the walk keeps the
    /// component and retries it with each following one, in one kernel lookup
    /// below the last descriptor that did open that refuses a symbolic link in
    /// every component (macOS `O_NOFOLLOW_ANY`, Linux `openat2` with
    /// `RESOLVE_NO_SYMLINKS`). The walk binds a descriptor again as soon as
    /// the host lets one open, and nothing is created below a refused
    /// directory. When the host cannot make that lookup, the walk keeps the
    /// original refusal.
    fn open(&mut self, index: usize, component: &OsStr) -> Result<bool, SecureFileError> {
        let Some(mut refused) = self.refused.take() else {
            return self.open_below(index, component);
        };
        refused.components.push(component.to_os_string());
        if refused.no_symlink_lookup_unavailable {
            self.refused = Some(refused);
            return Ok(true);
        }
        let below = joined(&refused.components);
        match open_directory_no_symlinks(&self.current, &below) {
            Ok(next) => self.current = next,
            // An unavailable lookup is checked before a refusal: Linux
            // seccomp answers `EPERM` for `openat2`, which must keep the
            // refusal already seen. macOS Seatbelt `EPERM` is not
            // unavailable, so it stays a retryable refusal.
            Err(error) if no_symlinks_lookup_unavailable(error) => {
                refused.no_symlink_lookup_unavailable = true;
                self.refused = Some(refused);
            }
            Err(error) if refused_directory(error) => {
                refused.error = error;
                self.refused = Some(refused);
            }
            Err(error) => {
                self.refused = Some(refused);
                return Err(SecureFileError::Io(io_error(error)));
            }
        }
        Ok(true)
    }

    fn open_below(&mut self, index: usize, component: &OsStr) -> Result<bool, SecureFileError> {
        let opened = if index == 0 {
            open_root_component(&self.current, component)
        } else {
            open_directory(&self.current, component)
        };
        match opened {
            Ok(next) => self.current = next,
            Err(Errno::NOENT) => return Ok(false),
            Err(error) if refused_directory(error) => {
                self.refused = Some(Refused {
                    components: vec![component.to_os_string()],
                    error,
                    no_symlink_lookup_unavailable: false,
                })
            }
            Err(error) => return Err(SecureFileError::Io(io_error(error))),
        }
        Ok(true)
    }

    /// Continues from `component`, which [`Self::open`](DirectoryWalk::open)
    /// reported missing, after creating it. Returns whether this call did.
    fn create(
        &mut self,
        component: &OsStr,
        mode: Mode,
        created: &mut CreatedDirectories,
    ) -> Result<bool, SecureFileError> {
        if let Some(next) = create_directory_at(&self.current, component, mode, created)? {
            self.current = next;
            return Ok(true);
        }
        let next = open_directory(&self.current, component)
            .map_err(|error| SecureFileError::Io(io_error(error)))?;
        self.current = next;
        Ok(false)
    }

    /// Opens `component` like [`Self::open`](DirectoryWalk::open) and fails
    /// when it is missing.
    fn descend(&mut self, index: usize, component: &OsStr) -> Result<(), SecureFileError> {
        if !self.open(index, component)? {
            return Err(SecureFileError::Io(io_error(Errno::NOENT)));
        }
        Ok(())
    }

    /// Ends the walk at the final component `name` of the path.
    fn anchor(mut self, name: &OsStr) -> Anchor {
        let Some(mut refused) = self.refused.take() else {
            return Anchor::Directory(self.current);
        };
        refused.components.push(name.to_os_string());
        Anchor::Remainder {
            base: self.current,
            path: joined(&refused.components),
            error: refused.error,
        }
    }

    /// Ends the walk at a directory that must itself be open.
    fn finish(self) -> Result<OwnedFd, SecureFileError> {
        match self.refused {
            None => Ok(self.current),
            Some(refused) => Err(SecureFileError::Io(io_error(refused.error))),
        }
    }
}

/// Walks to the parent directory of `path`, creating missing directories
/// when `create_parents` is set.
fn walk_parent(path: &Path, create_parents: bool) -> Result<(Anchor, OsString), SecureFileError> {
    let mut components = components(path)?;
    let name = components
        .pop()
        .ok_or_else(|| SecureFileError::InvalidPath(path.display().to_string()))?;
    let mut walk = DirectoryWalk::start()?;
    let mut created = CreatedDirectories {
        entries: Vec::new(),
    };
    for (index, component) in components.iter().enumerate() {
        if create_parents {
            if !walk.open(index, component)? {
                walk.create(component, Mode::from_raw_mode(0o755), &mut created)?;
            }
        } else {
            walk.descend(index, component)?;
        }
    }
    created.disarm();
    Ok((walk.anchor(&name), name))
}

/// The parent directory's descriptor and the final component of `path`.
/// Mutations stay bound to that descriptor, so a parent the host will not
/// open is refused here as it was before.
fn open_parent(path: &Path, create_parents: bool) -> Result<(OwnedFd, OsString), SecureFileError> {
    let (anchor, name) = walk_parent(path, create_parents)?;
    match anchor {
        Anchor::Directory(directory) => Ok((directory, name)),
        Anchor::Remainder { error, .. } => Err(SecureFileError::Io(io_error(error))),
    }
}

fn open_regular_at(parent: &OwnedFd, name: &OsStr) -> Result<std::fs::File, SecureFileError> {
    let descriptor = rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| SecureFileError::Io(io_error(error)))?;
    let file = std::fs::File::from(descriptor);
    if !file.metadata()?.file_type().is_file() {
        return Err(SecureFileError::NotRegular);
    }
    Ok(file)
}

pub(super) fn create_private_directory_all(path: &Path) -> Result<(), SecureFileError> {
    let path_components = components(path)?;
    let mut walk = DirectoryWalk::start()?;
    let mut created = CreatedDirectories {
        entries: Vec::new(),
    };
    for (index, component) in path_components.iter().enumerate() {
        let was_created = if walk.open(index, component)? {
            false
        } else {
            walk.create(component, Mode::from_raw_mode(0o700), &mut created)?
        };
        // A refused component leaves `walk.current` at the last directory
        // that did open, which is not the named path: it must not be made
        // private here.
        if (was_created || index + 1 == path_components.len()) && walk.refused.is_none() {
            make_private_directory(&walk.current)?;
        }
    }
    created.disarm();
    walk.finish()?;
    Ok(())
}

pub(super) fn create_unique_private_directory(
    parent: &Path,
    prefix: &str,
) -> Result<(OsString, PrivateDirectoryIdentity, std::fs::File), SecureFileError> {
    let parent: OwnedFd = open_private_directory_for_lock(parent)?.into();
    for _ in 0..TEMP_NAME_ATTEMPTS {
        let name = OsString::from(format!("{prefix}{}", random_temp_suffix()?));
        let mut created = CreatedDirectories {
            entries: Vec::new(),
        };
        let Some(directory) =
            create_directory_at(&parent, &name, Mode::from_raw_mode(0o700), &mut created)?
        else {
            continue;
        };
        make_private_directory(&directory)?;

        let expected =
            rustix::fs::fstat(&directory).map_err(|error| SecureFileError::Io(io_error(error)))?;
        let actual = rustix::fs::statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| SecureFileError::Io(io_error(error)))?;
        if rustix::fs::FileType::from_raw_mode(actual.st_mode) != rustix::fs::FileType::Directory
            || (actual.st_dev, actual.st_ino) != (expected.st_dev, expected.st_ino)
        {
            return Err(SecureFileError::Changed);
        }

        let identity = directory_identity(&directory)?;
        created.disarm();
        return Ok((name, identity, std::fs::File::from(directory)));
    }
    Err(SecureFileError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique private directory",
    )))
}

fn open_existing_private_directory(path: &Path) -> Result<OwnedFd, SecureFileError> {
    let mut walk = DirectoryWalk::start()?;
    for (index, component) in components(path)?.iter().enumerate() {
        walk.descend(index, component)?;
    }
    let current = walk.finish()?;
    validate_private_directory(&current)?;
    Ok(current)
}

fn open_bound_parent(
    path: &Path,
    expected: &PrivateDirectoryIdentity,
) -> Result<(OwnedFd, OsString), SecureFileError> {
    let parent_path = path
        .parent()
        .ok_or_else(|| SecureFileError::InvalidPath(path.display().to_string()))?;
    let name = path
        .file_name()
        .ok_or_else(|| SecureFileError::InvalidPath(path.display().to_string()))?
        .to_os_string();
    let parent = open_existing_private_directory(parent_path)?;
    validate_bound_directory(&parent, expected)?;
    Ok((parent, name))
}

pub(super) fn open_private_directory_for_lock(
    path: &Path,
) -> Result<std::fs::File, SecureFileError> {
    let mut walk = DirectoryWalk::start()?;
    for (index, component) in components(path)?.iter().enumerate() {
        walk.descend(index, component)?;
    }
    let current = walk.finish()?;
    make_private_directory(&current)?;
    Ok(std::fs::File::from(current))
}

pub(super) fn open_private_lock_file(path: &Path) -> Result<std::fs::File, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    let mut transient_missing = 0;
    let descriptor = loop {
        match rustix::fs::openat(
            &parent,
            &name,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(descriptor) => break descriptor,
            // APFS can report a transient ENOENT when two creators race on
            // the same absent name. The already-open parent still binds
            // every retry to the authorized directory.
            Err(Errno::NOENT) if transient_missing < 4 => {
                transient_missing += 1;
                std::thread::yield_now();
            }
            Err(error) => return Err(SecureFileError::Io(io_error(error))),
        }
    };
    let file = std::fs::File::from(descriptor);
    validate_private_file_identity(&file)?;
    Ok(file)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn remove_regular_file_if_exists(path: &Path) -> Result<bool, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    remove_regular_file_if_exists_at(&parent, &name)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_regular_file_if_exists_at(
    parent: &OwnedFd,
    name: &OsStr,
) -> Result<bool, SecureFileError> {
    let file = match open_regular_at(parent, name) {
        Ok(file) => file,
        Err(SecureFileError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let expected = file_identity(&file.metadata()?);

    for _ in 0..TEMP_NAME_ATTEMPTS {
        let temporary = OsString::from(format!(".octet-delete-{}", random_temp_suffix()?));
        match rustix::fs::renameat_with(parent, name, parent, &temporary, RenameFlags::NOREPLACE) {
            Ok(()) => {}
            Err(Errno::EXIST) => continue,
            Err(Errno::NOENT) => return Err(SecureFileError::Changed),
            Err(Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL) => {
                return Err(SecureFileError::PublicationUnavailable);
            }
            Err(error) => return Err(SecureFileError::Io(io_error(error))),
        }

        let moved_is_expected = matches!(
            named_file_identity(parent, &temporary, false),
            Ok(actual) if same_object(actual, expected)
        );
        if !moved_is_expected {
            // Restore only into an empty original name. If another writer
            // has already published there, preserve both objects and let
            // later recovery handle the randomized orphan.
            let _ =
                rustix::fs::renameat_with(parent, &temporary, parent, name, RenameFlags::NOREPLACE);
            return Err(SecureFileError::Changed);
        }

        match rustix::fs::unlinkat(parent, &temporary, AtFlags::empty()) {
            Ok(()) => {
                rustix::fs::fsync(parent).map_err(|error| SecureFileError::Io(io_error(error)))?;
                return Ok(true);
            }
            Err(error) => {
                let _ = rustix::fs::renameat_with(
                    parent,
                    &temporary,
                    parent,
                    name,
                    RenameFlags::NOREPLACE,
                );
                return Err(SecureFileError::Io(io_error(error)));
            }
        }
    }
    Err(SecureFileError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique secure deletion name",
    )))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn remove_regular_file_if_exists(_path: &Path) -> Result<bool, SecureFileError> {
    Err(SecureFileError::PublicationUnavailable)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn remove_regular_file_if_exists_in(
    path: &Path,
    expected: &PrivateDirectoryIdentity,
) -> Result<bool, SecureFileError> {
    let (parent, name) = open_bound_parent(path, expected)?;
    remove_regular_file_if_exists_at(&parent, &name)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn remove_regular_file_if_exists_in(
    _path: &Path,
    _expected: &PrivateDirectoryIdentity,
) -> Result<bool, SecureFileError> {
    Err(SecureFileError::PublicationUnavailable)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[cfg(test)]
pub(super) fn remove_empty_private_directory_if_exists(
    path: &Path,
) -> Result<bool, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    remove_empty_private_directory_if_exists_at(&parent, &name, None)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_empty_private_directory_if_exists_at(
    parent: &OwnedFd,
    name: &OsStr,
    bound: Option<&PrivateDirectoryIdentity>,
) -> Result<bool, SecureFileError> {
    let directory = match open_directory(parent, name) {
        Ok(directory) => directory,
        Err(Errno::NOENT) => return Ok(false),
        Err(error) => return Err(SecureFileError::Io(io_error(error))),
    };
    validate_private_directory(&directory)?;
    if let Some(bound) = bound {
        validate_bound_directory(&directory, bound)?;
    }
    let expected =
        rustix::fs::fstat(&directory).map_err(|error| SecureFileError::Io(io_error(error)))?;

    for _ in 0..TEMP_NAME_ATTEMPTS {
        let temporary =
            OsString::from(format!(".octet-directory-delete-{}", random_temp_suffix()?));
        match rustix::fs::renameat_with(parent, name, parent, &temporary, RenameFlags::NOREPLACE) {
            Ok(()) => {}
            Err(Errno::EXIST) => continue,
            Err(Errno::NOENT) => return Err(SecureFileError::Changed),
            Err(Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL) => {
                return Err(SecureFileError::PublicationUnavailable);
            }
            Err(error) => return Err(SecureFileError::Io(io_error(error))),
        }

        let moved_is_expected = open_directory(parent, &temporary)
            .and_then(|moved| rustix::fs::fstat(&moved))
            .is_ok_and(|actual| {
                (actual.st_dev, actual.st_ino) == (expected.st_dev, expected.st_ino)
            });
        if !moved_is_expected {
            // Never delete a replacement that won the race. Restore it only
            // into an empty original name; otherwise preserve both paths.
            let _ =
                rustix::fs::renameat_with(parent, &temporary, parent, name, RenameFlags::NOREPLACE);
            return Err(SecureFileError::Changed);
        }

        match rustix::fs::unlinkat(parent, &temporary, AtFlags::REMOVEDIR) {
            Ok(()) => {
                rustix::fs::fsync(parent).map_err(|error| SecureFileError::Io(io_error(error)))?;
                return Ok(true);
            }
            Err(error) => {
                let _ = rustix::fs::renameat_with(
                    parent,
                    &temporary,
                    parent,
                    name,
                    RenameFlags::NOREPLACE,
                );
                return Err(SecureFileError::Io(io_error(error)));
            }
        }
    }
    Err(SecureFileError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique secure directory deletion name",
    )))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[cfg(test)]
pub(super) fn remove_empty_private_directory_if_exists(
    _path: &Path,
) -> Result<bool, SecureFileError> {
    Err(SecureFileError::PublicationUnavailable)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn remove_empty_private_directory_if_exists_bound(
    path: &Path,
    expected: &PrivateDirectoryIdentity,
) -> Result<bool, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    remove_empty_private_directory_if_exists_at(&parent, &name, Some(expected))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn remove_empty_private_directory_if_exists_bound(
    _path: &Path,
    _expected: &PrivateDirectoryIdentity,
) -> Result<bool, SecureFileError> {
    Err(SecureFileError::PublicationUnavailable)
}

pub(super) fn read_regular_file_bounded(
    path: &Path,
    limit: usize,
) -> Result<Vec<u8>, SecureFileError> {
    read_open_regular(open_regular_through_walk(path)?, limit)
}

pub(super) fn read_private_file_bounded(
    path: &Path,
    limit: usize,
) -> Result<Vec<u8>, SecureFileError> {
    read_open_regular(open_private_file_for_read(path)?, limit)
}

pub(super) fn open_private_file_for_read(path: &Path) -> Result<std::fs::File, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    let file = open_regular_at(&parent, &name)?;
    validate_private_file(&file)?;
    Ok(file)
}

pub(super) fn read_regular_file_bounded_by(
    path: &Path,
    upper_limit: usize,
    byte_limit: &dyn Fn(&[u8]) -> usize,
) -> Result<Vec<u8>, SecureFileError> {
    read_open_regular_bounded_by(open_regular_through_walk(path)?, upper_limit, byte_limit)
}

/// Opens one regular file for reading: below its parent's descriptor or, when
/// the host refused to open that as well, through the remainder of the path
/// with one kernel lookup that refuses symbolic links in every component. The
/// opened descriptor is checked to be a regular file. When the host cannot
/// make that lookup, the walk's original refusal is returned.
fn open_regular_through_walk(path: &Path) -> Result<std::fs::File, SecureFileError> {
    let (anchor, name) = walk_parent(path, false)?;
    match anchor {
        Anchor::Directory(directory) => open_regular_at(&directory, &name),
        Anchor::Remainder {
            base,
            path,
            error: refused,
        } => open_regular_no_symlinks_at(&base, &path, refused),
    }
}

/// Opens one regular file through a refused path remainder with one kernel
/// lookup that refuses any symbolic link. When the host cannot make that
/// lookup, the walk's original refusal (`refused`) is returned instead of a
/// lookup that could follow a symbolic link.
fn open_regular_no_symlinks_at(
    parent: &OwnedFd,
    path: &OsStr,
    refused: Errno,
) -> Result<std::fs::File, SecureFileError> {
    let descriptor = match open_no_symlinks(
        parent,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(error) if no_symlinks_lookup_unavailable(error) => {
            return Err(SecureFileError::Io(io_error(refused)));
        }
        Err(error) => return Err(SecureFileError::Io(io_error(error))),
    };
    let file = std::fs::File::from(descriptor);
    if !file.metadata()?.file_type().is_file() {
        return Err(SecureFileError::NotRegular);
    }
    Ok(file)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn open_regular_remainder_for_test(
    parent: &Path,
    path: &OsStr,
) -> Result<std::fs::File, SecureFileError> {
    let parent = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| SecureFileError::Io(io_error(error)))?;
    open_regular_no_symlinks_at(&parent, path, Errno::ACCESS)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn open_directory_no_symlinks_for_test(
    parent: &Path,
    path: &OsStr,
) -> Result<OwnedFd, Errno> {
    let parent = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    open_directory_no_symlinks(&parent, path)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn no_symlinks_lookup_unavailable_for_test(raw: i32) -> bool {
    no_symlinks_lookup_unavailable(Errno::from_raw_os_error(raw))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn with_no_symlink_lookup_error_for_test<R>(raw: i32, run: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            NO_SYMLINK_LOOKUP_ERROR.with(|error| error.set(None));
        }
    }
    NO_SYMLINK_LOOKUP_ERROR.with(|error| error.set(Some(raw)));
    let _reset = Reset;
    run()
}

pub(super) fn open_regular_file_for_read(path: &Path) -> Result<std::fs::File, SecureFileError> {
    open_regular_through_walk(path)
}

pub(super) fn open_regular_file_for_read_in(
    path: &Path,
    expected: &PrivateDirectoryIdentity,
) -> Result<std::fs::File, SecureFileError> {
    let (parent, name) = open_bound_parent(path, expected)?;
    let file = open_regular_at(&parent, &name)?;
    validate_private_file(&file)?;
    Ok(file)
}

pub(super) fn open_regular_file_for_append(path: &Path) -> Result<std::fs::File, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    let descriptor = rustix::fs::openat(
        &parent,
        &name,
        OFlags::RDWR | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| SecureFileError::Io(io_error(error)))?;
    let file = std::fs::File::from(descriptor);
    make_private_file(&file)?;
    Ok(file)
}

pub(super) fn open_regular_file_for_append_in(
    path: &Path,
    expected: &PrivateDirectoryIdentity,
) -> Result<std::fs::File, SecureFileError> {
    let (parent, name) = open_bound_parent(path, expected)?;
    let descriptor = rustix::fs::openat(
        &parent,
        &name,
        OFlags::RDWR | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| SecureFileError::Io(io_error(error)))?;
    let file = std::fs::File::from(descriptor);
    make_private_file(&file)?;
    Ok(file)
}

pub(super) fn create_regular_file_for_append(
    path: &Path,
) -> Result<std::fs::File, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    let descriptor = rustix::fs::openat(
        &parent,
        &name,
        OFlags::RDWR
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::EXCL
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|error| SecureFileError::Io(io_error(error)))?;
    let file = std::fs::File::from(descriptor);
    validate_private_file(&file)?;
    Ok(file)
}

pub(super) fn create_regular_file_for_append_in(
    path: &Path,
    expected: &PrivateDirectoryIdentity,
) -> Result<std::fs::File, SecureFileError> {
    let (parent, name) = open_bound_parent(path, expected)?;
    let descriptor = rustix::fs::openat(
        &parent,
        &name,
        OFlags::RDWR
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::EXCL
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|error| SecureFileError::Io(io_error(error)))?;
    let file = std::fs::File::from(descriptor);
    validate_private_file(&file)?;
    Ok(file)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    mode: u32,
    links: u64,
    owner: u32,
    group: u32,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

fn file_identity(metadata: &std::fs::Metadata) -> FileIdentity {
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: metadata.mode(),
        links: metadata.nlink(),
        owner: metadata.uid(),
        group: metadata.gid(),
        size: metadata.size(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

pub(super) struct PrivateLockIdentity(FileIdentity);

fn current_private_file_identity(path: &Path) -> Result<FileIdentity, SecureFileError> {
    let (parent, name) = open_parent(path, false)?;
    let file = open_regular_at(&parent, &name)?;
    validate_private_file(&file)?;
    Ok(file_identity(&file.metadata()?))
}

pub(super) fn validate_private_lock_after_acquire(
    path: &Path,
    file: &std::fs::File,
) -> Result<PrivateLockIdentity, SecureFileError> {
    make_private_file(file)?;
    let identity = file_identity(&file.metadata()?);
    if current_private_file_identity(path)? != identity {
        return Err(SecureFileError::Changed);
    }
    Ok(PrivateLockIdentity(identity))
}

pub(super) fn revalidate_private_lock_before_release(
    path: &Path,
    file: &std::fs::File,
    expected: &PrivateLockIdentity,
) -> Result<(), SecureFileError> {
    validate_private_file(file)?;
    if file_identity(&file.metadata()?) != expected.0
        || current_private_file_identity(path)? != expected.0
    {
        return Err(SecureFileError::Changed);
    }
    Ok(())
}

fn read_for_mutation(
    file: std::fs::File,
    limit: usize,
) -> Result<(Vec<u8>, std::fs::Permissions, FileIdentity), SecureFileError> {
    let before = file.metadata()?;
    let permissions = before.permissions();
    let identity = file_identity(&before);
    let bytes = read_open_regular(file.try_clone()?, limit)?;
    if file_identity(&file.metadata()?) != identity {
        return Err(SecureFileError::Changed);
    }
    Ok((bytes, permissions, identity))
}

fn read_optional(
    parent: &OwnedFd,
    name: &OsStr,
    limit: usize,
) -> Result<Option<(Vec<u8>, std::fs::Permissions, FileIdentity)>, SecureFileError> {
    match open_regular_at(parent, name) {
        Ok(file) => Ok(Some(read_for_mutation(file, limit)?)),
        Err(SecureFileError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_optional_private(
    parent: &OwnedFd,
    name: &OsStr,
    limit: usize,
) -> Result<Option<(Vec<u8>, std::fs::Permissions, FileIdentity)>, SecureFileError> {
    match open_regular_at(parent, name) {
        Ok(file) => {
            make_private_file(&file)?;
            Ok(Some(read_for_mutation(file, limit)?))
        }
        Err(SecureFileError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_optional_private_strict(
    parent: &OwnedFd,
    name: &OsStr,
    limit: usize,
) -> Result<Option<(Vec<u8>, std::fs::Permissions, FileIdentity)>, SecureFileError> {
    match open_regular_at(parent, name) {
        Ok(file) => {
            validate_private_file(&file)?;
            Ok(Some(read_for_mutation(file, limit)?))
        }
        Err(SecureFileError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn named_file_identity(
    parent: &OwnedFd,
    name: &OsStr,
    private: bool,
) -> Result<FileIdentity, SecureFileError> {
    let file = open_regular_at(parent, name)?;
    if private {
        validate_private_file(&file)?;
    }
    Ok(file_identity(&file.metadata()?))
}

fn read_named_state(
    parent: &OwnedFd,
    name: &OsStr,
    limit: usize,
    private: bool,
) -> Result<(Vec<u8>, FileIdentity), SecureFileError> {
    let file = open_regular_at(parent, name)?;
    if private {
        validate_private_file(&file)?;
    }
    let (bytes, _, identity) = read_for_mutation(file, limit)?;
    Ok((bytes, identity))
}

fn same_object(left: FileIdentity, right: FileIdentity) -> bool {
    (left.device, left.inode) == (right.device, right.inode)
}

fn same_stable_state(left: FileIdentity, right: FileIdentity) -> bool {
    left.device == right.device
        && left.inode == right.inode
        && left.mode == right.mode
        && left.links == right.links
        && left.owner == right.owner
        && left.group == right.group
        && left.size == right.size
        && left.modified_seconds == right.modified_seconds
        && left.modified_nanoseconds == right.modified_nanoseconds
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange_names(
    parent: &OwnedFd,
    source: &OsStr,
    destination: &OsStr,
) -> Result<(), SecureFileError> {
    match rustix::fs::renameat_with(parent, source, parent, destination, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(()),
        Err(Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL) => {
            Err(SecureFileError::PublicationUnavailable)
        }
        Err(error) => Err(SecureFileError::Io(io_error(error))),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange_names(
    _parent: &OwnedFd,
    _source: &OsStr,
    _destination: &OsStr,
) -> Result<(), SecureFileError> {
    Err(SecureFileError::PublicationUnavailable)
}

fn unlink_if_still_named(parent: &OwnedFd, name: &OsStr, expected: FileIdentity) {
    let Ok(actual) = named_file_identity(parent, name, false) else {
        return;
    };
    if same_object(actual, expected) {
        let _ = rustix::fs::unlinkat(parent, name, AtFlags::empty());
    }
}

pub(super) struct PreparedMutation {
    parent: OwnedFd,
    name: OsString,
    original: Option<Vec<u8>>,
    original_identity: Option<FileIdentity>,
    permissions: Option<std::fs::Permissions>,
    limit: usize,
    private: bool,
}

impl PreparedMutation {
    pub(super) fn prepare(
        path: &Path,
        create_parents: bool,
        limit: usize,
    ) -> Result<Self, SecureFileError> {
        Self::prepare_impl(path, create_parents, limit, false)
    }

    pub(super) fn prepare_private(path: &Path, limit: usize) -> Result<Self, SecureFileError> {
        Self::prepare_impl(path, false, limit, true)
    }

    fn prepare_impl(
        path: &Path,
        create_parents: bool,
        limit: usize,
        private: bool,
    ) -> Result<Self, SecureFileError> {
        let (parent, name) = open_parent(path, create_parents)?;
        let current = if private {
            read_optional_private(&parent, &name, limit)
        } else {
            read_optional(&parent, &name, limit)
        }?;
        let (original, permissions, original_identity) = match current {
            Some((bytes, permissions, identity)) => {
                (Some(bytes), Some(permissions), Some(identity))
            }
            None => (None, None, None),
        };
        Ok(Self {
            parent,
            name,
            original,
            original_identity,
            permissions,
            limit,
            private,
        })
    }

    pub(super) fn original(&self) -> Option<&[u8]> {
        self.original.as_deref()
    }

    fn unchanged(&self) -> Result<bool, SecureFileError> {
        let current = if self.private {
            read_optional_private_strict(&self.parent, &self.name, self.limit)?
        } else {
            read_optional(&self.parent, &self.name, self.limit)?
        };
        Ok(match (&self.original, self.original_identity, current) {
            (None, None, None) => true,
            (Some(expected), Some(expected_identity), Some((actual, _, actual_identity))) => {
                expected == &actual && expected_identity == actual_identity
            }
            _ => false,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn remove(self) -> Result<(), SecureFileError> {
        let expected = self.original_identity.ok_or(SecureFileError::Changed)?;
        let _target_lock = lock_current_target(&self.parent, &self.name);
        if !self.unchanged()? {
            return Err(SecureFileError::Changed);
        }
        for _ in 0..TEMP_NAME_ATTEMPTS {
            let temporary = OsString::from(format!(".octet-delete-{}", random_temp_suffix()?));
            match rustix::fs::renameat_with(
                &self.parent,
                &self.name,
                &self.parent,
                &temporary,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {}
                Err(Errno::EXIST) => continue,
                Err(Errno::NOENT) => return Err(SecureFileError::Changed),
                Err(Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL) => {
                    return Err(SecureFileError::PublicationUnavailable)
                }
                Err(error) => return Err(SecureFileError::Io(io_error(error))),
            }
            let moved_is_expected = matches!(
                named_file_identity(&self.parent, &temporary, self.private),
                Ok(actual) if same_stable_state(actual, expected)
            );
            if !moved_is_expected {
                let _ = rustix::fs::renameat_with(
                    &self.parent,
                    &temporary,
                    &self.parent,
                    &self.name,
                    RenameFlags::NOREPLACE,
                );
                return Err(SecureFileError::Changed);
            }
            match rustix::fs::unlinkat(&self.parent, &temporary, AtFlags::empty()) {
                Ok(()) => {
                    rustix::fs::fsync(&self.parent)
                        .map_err(|error| SecureFileError::Io(io_error(error)))?;
                    return Ok(());
                }
                Err(error) => {
                    let _ = rustix::fs::renameat_with(
                        &self.parent,
                        &temporary,
                        &self.parent,
                        &self.name,
                        RenameFlags::NOREPLACE,
                    );
                    return Err(SecureFileError::Io(io_error(error)));
                }
            }
        }
        Err(SecureFileError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique secure deletion name",
        )))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn remove(self) -> Result<(), SecureFileError> {
        let _ = self;
        Err(SecureFileError::PublicationUnavailable)
    }

    /// Atomically swap the staged file with an existing destination, then
    /// verify that the displaced object is still the one observed during
    /// preparation. Displacing exactly that object is the commit point,
    /// even if another writer has since replaced our file. If it is not,
    /// restore the displaced object only while the destination still names
    /// our staged file.
    fn publish_existing(
        &self,
        temp_name: &OsStr,
        temporary_identity: FileIdentity,
    ) -> Result<(), SecureFileError> {
        let expected_bytes = self
            .original
            .as_deref()
            .expect("existing target has original bytes");
        let expected_identity = self
            .original_identity
            .expect("existing target has original identity");

        exchange_names(&self.parent, temp_name, &self.name)?;

        let displaced = read_named_state(&self.parent, temp_name, self.limit, self.private).ok();
        let destination_is_temporary = matches!(
            named_file_identity(&self.parent, &self.name, self.private),
            Ok(identity) if same_object(identity, temporary_identity)
        );
        let displaced_is_expected = matches!(
            displaced.as_ref(),
            Some((bytes, identity))
                if bytes == expected_bytes && same_stable_state(*identity, expected_identity)
        );

        if displaced_is_expected {
            let (_, displaced_identity) = displaced.expect("displaced state was checked");
            unlink_if_still_named(&self.parent, temp_name, displaced_identity);
            return Ok(());
        }

        // A concurrent writer won the race. Do not replace anything it
        // published after the swap; roll back only while the destination
        // still names our staged object.
        if destination_is_temporary {
            exchange_names(&self.parent, temp_name, &self.name)?;
            unlink_if_still_named(&self.parent, temp_name, temporary_identity);
        }
        Err(SecureFileError::Changed)
    }

    pub(super) fn commit(
        self,
        data: &[u8],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), SecureFileError> {
        self.commit_with_permissions(data, cancelled, None)
    }

    pub(super) fn commit_private(
        self,
        data: &[u8],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), SecureFileError> {
        self.commit_with_permissions(
            data,
            cancelled,
            Some(std::fs::Permissions::from_mode(0o600)),
        )
    }

    fn commit_with_permissions(
        self,
        data: &[u8],
        cancelled: &dyn Fn() -> bool,
        forced_permissions: Option<std::fs::Permissions>,
    ) -> Result<(), SecureFileError> {
        let (temp_name, mut temp_file) = {
            let mut created = None;
            for _ in 0..TEMP_NAME_ATTEMPTS {
                let candidate = OsString::from(format!(".octet-tmp-{}", random_temp_suffix()?));
                match rustix::fs::openat(
                    &self.parent,
                    &candidate,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::from_raw_mode(0o600),
                ) {
                    Ok(descriptor) => {
                        created = Some((candidate, std::fs::File::from(descriptor)));
                        break;
                    }
                    Err(Errno::EXIST) => continue,
                    Err(error) => return Err(SecureFileError::Io(io_error(error))),
                }
            }
            created.ok_or_else(|| {
                SecureFileError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "could not allocate a unique secure temporary file",
                ))
            })?
        };

        let result = (|| -> Result<(), SecureFileError> {
            for chunk in data.chunks(64 * 1024) {
                if cancelled() {
                    return Err(SecureFileError::Cancelled);
                }
                temp_file.write_all(chunk)?;
            }
            if cancelled() {
                return Err(SecureFileError::Cancelled);
            }
            temp_file.sync_all()?;
            if let Some(permissions) = forced_permissions.or_else(|| self.permissions.clone()) {
                temp_file.set_permissions(permissions)?;
                temp_file.sync_all()?;
            }
            let temporary_identity = file_identity(&temp_file.metadata()?);
            // Held through publication; see `lock_current_target`.
            let _target_lock = self
                .original
                .is_some()
                .then(|| lock_current_target(&self.parent, &self.name))
                .flatten();
            if !self.unchanged()? {
                return Err(SecureFileError::Changed);
            }
            if cancelled() {
                return Err(SecureFileError::Cancelled);
            }
            if self.original.is_none() {
                publish_new_no_replace(&self.parent, &temp_name, &self.name, temporary_identity)?;
            } else {
                self.publish_existing(&temp_name, temporary_identity)?;
            }
            rustix::fs::fsync(&self.parent)
                .map_err(|error| SecureFileError::Io(io_error(error)))?;
            Ok(())
        })();

        if result.is_err() {
            if let Ok(metadata) = temp_file.metadata() {
                unlink_if_still_named(&self.parent, &temp_name, file_identity(&metadata));
            }
        }
        result
    }
}

/// Publish a newly created file without replacing a target that appeared after
/// inspection. A plain rename would overwrite such a target. A no-replace
/// rename publishes with a single link, so concurrent writers never observe
/// the transient second link a hard-link publication leaves until its
/// temporary name is removed; filesystems without it fall back to `linkat`.
fn publish_new_no_replace(
    parent: &OwnedFd,
    temporary: &OsStr,
    name: &OsStr,
    temporary_identity: FileIdentity,
) -> Result<(), SecureFileError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match rustix::fs::renameat_with(parent, temporary, parent, name, RenameFlags::NOREPLACE) {
        Ok(()) => return Ok(()),
        Err(Errno::EXIST) => return Err(SecureFileError::Changed),
        Err(Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL) => {}
        Err(error) => return Err(SecureFileError::Io(io_error(error))),
    }
    match rustix::fs::linkat(parent, temporary, parent, name, AtFlags::empty()) {
        Ok(()) => {
            unlink_if_still_named(parent, temporary, temporary_identity);
            Ok(())
        }
        Err(Errno::EXIST) => Err(SecureFileError::Changed),
        Err(error) => Err(SecureFileError::Io(io_error(error))),
    }
}
