//! Restore NAR bytes to a filesystem tree, including Nix's macOS case hack.
//!
//! The decoding, case-hack numbering and directory stack are shared; how a
//! directory is held and a child created in it is per platform (`sys`). On
//! Unix children are created relative to directory descriptors. On Windows
//! every directory on the stack is held open without `FILE_SHARE_DELETE`, so
//! none of them can be renamed or replaced until the restore leaves it, and
//! children are created by path beneath them.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::nar::{
    decode_events, decode_events_reader, CaseHack, Error, Event, FileContents, CASE_HACK_SUFFIX,
};
use crate::wire::describe_bytes;

use sys::{
    create_directory_at, create_regular_at, create_symlink_at, fold_name, name_from_bytes,
    name_from_vec, open_parent, set_executable, Dir,
};

/// Restore a NAR at `destination`.
///
/// **Choose this when the archive is already in memory.**
///
/// Pros: a file's payload is one borrowed slice, so it reaches disk in a
/// single `write`; no decoding allocation beyond the case-collision state.
///
/// Cons: `nar` must be fully in memory. Use [`restore_reader`] when it is not.
///
/// `case_hack` is required rather than defaulted because it decides which
/// names land on disk, and so the hash of any archive dumped from the result.
/// Pass [`CaseHack::native`] to reproduce Nix's own default.
///
/// The destination itself must not exist and its final lexical component must
/// not be empty, `.` or `..`. An error can leave a partially restored tree
/// behind. Child creation is descriptor-relative, so replacing a directory
/// path with a symlink cannot redirect later writes.
pub fn restore(nar: &[u8], destination: &Path, case_hack: CaseHack) -> Result<(), Error> {
    let mut visitor = RestoreVisitor::new(destination, case_hack)?;
    decode_events(nar, |event| visitor.visit(event))?;
    visitor.finish();
    Ok(())
}

/// Restore a NAR read from `reader`.
///
/// **Choose this when the archive is arriving, or is too large to hold.**
///
/// Pros: memory use is bounded by directory depth and metadata rather than
/// payload size, so an archive of any size can be restored; contents go
/// straight from `reader` to disk without ever being held, and because `R` is
/// carried rather than erased, a file-backed archive copies payloads in the
/// kernel rather than a chunk at a time through userspace.
///
/// Cons: metadata tokens are bounded, so a few archives [`restore`] accepts
/// are rejected; `reader`'s framing is consumed in small pieces, so wrap an
/// unbuffered source in a [`BufReader`](std::io::BufReader), and the archive
/// must be the whole of what remains on it.
///
/// `case_hack` carries the same requirement as in [`restore`]. The destination
/// and partial-restoration guarantees are otherwise the same.
pub fn restore_reader<R: Read + ?Sized>(
    reader: &mut R,
    destination: &Path,
    case_hack: CaseHack,
) -> Result<(), Error> {
    let mut visitor = RestoreVisitor::new(destination, case_hack)?;
    decode_events_reader(reader, |event| visitor.visit(event))?;
    visitor.finish();
    Ok(())
}

/// Renamed to [`restore`], which now takes the setting directly.
#[deprecated(
    since = "0.3.0",
    note = "use `restore`, which takes a destination path and `case_hack` directly"
)]
pub fn restore_path(nar: &[u8], destination: &Path) -> Result<(), Error> {
    restore(nar, destination, CaseHack::native())
}

/// Renamed to [`restore`], which now takes the setting directly.
#[deprecated(
    since = "0.3.0",
    note = "use `restore`, which now takes `case_hack` directly"
)]
pub fn restore_path_with_case_hack(
    nar: &[u8],
    destination: &Path,
    case_hack: CaseHack,
) -> Result<(), Error> {
    restore(nar, destination, case_hack)
}

/// Renamed to [`restore_reader`], which now takes the setting directly.
#[deprecated(
    since = "0.3.0",
    note = "use `restore_reader`, which now takes `case_hack` directly"
)]
pub fn restore_reader_with_case_hack<R: Read + ?Sized>(
    reader: &mut R,
    destination: &Path,
    case_hack: CaseHack,
) -> Result<(), Error> {
    restore_reader(reader, destination, case_hack)
}

/// How a decoder presents a regular file's contents to the file created for
/// it.
///
/// This is the only thing that differs between the two restore paths, so it is
/// the only thing they state separately: [`decode_events`] hands over a whole
/// payload as one borrowed slice, [`decode_events_reader`] streams it. A third
/// contents flavor is a new impl here rather than an edit at every call site.
trait Contents {
    fn write_to(self, file: &mut fs::File) -> io::Result<()>;
}

impl Contents for &[u8] {
    fn write_to(self, file: &mut fs::File) -> io::Result<()> {
        file.write_all(self)
    }
}

impl<R: Read + ?Sized> Contents for FileContents<'_, R> {
    fn write_to(mut self, file: &mut fs::File) -> io::Result<()> {
        // `copy_to` rather than `io::copy` on the `Read` impl: it keeps the
        // archive's reader type concrete, so a file-backed archive restores
        // through the kernel instead of one userspace round trip per chunk.
        self.copy_to(file).map(drop)
    }
}

/// Turns decoder events into a filesystem tree.
///
/// Both restore APIs are this visitor over one of the two decoders, and differ
/// only in which [`Contents`] impl the decoder's payload type selects.
/// Everything that could otherwise drift between the two, the case-hack
/// numbering, the directory stack, the descriptor-relative creation, lives
/// here once.
struct RestoreVisitor {
    root: RestoreRoot,
    directories: Vec<DirectoryState>,
    case_hack: CaseHack,
}

impl RestoreVisitor {
    fn new(destination: &Path, case_hack: CaseHack) -> Result<Self, Error> {
        Ok(Self {
            root: RestoreRoot::new(destination)?,
            directories: Vec::new(),
            case_hack,
        })
    }

    /// Resolve where a child belongs, then act on it there.
    ///
    /// The parent descriptor and the on-disk name are handed to `act` rather
    /// than returned, which keeps the borrow of `self` inside the call and the
    /// case-hack name borrowed rather than copied.
    fn with_place<T>(
        &mut self,
        name: Option<&[u8]>,
        act: impl FnOnce(&Dir, &OsStr) -> io::Result<T>,
    ) -> Result<T, Error> {
        let placed = match name {
            Some(name) => {
                let case_hack = self.case_hack;
                let parent = self.directories.last_mut().unwrap_or_else(|| {
                    unreachable!("the decoder emits children only inside directories")
                });
                let disk_name = parent.disk_name(name, case_hack)?;
                act(&parent.directory, &disk_name)
            }
            None => act(&self.root.parent, &self.root.name),
        };
        Ok(placed?)
    }

    fn visit<C: Contents>(&mut self, event: Event<'_, C>) -> Result<(), Error> {
        match event {
            Event::DirectoryStart { name } => {
                let directory = self.with_place(name, create_directory_at)?;
                self.directories.push(DirectoryState::new(directory));
            }
            Event::DirectoryEnd { .. } => {
                self.directories
                    .pop()
                    .unwrap_or_else(|| unreachable!("the decoder emits balanced directory events"));
            }
            Event::Regular {
                name,
                executable,
                contents,
            } => {
                let mut file = self.with_place(name, create_regular_at)?;
                contents.write_to(&mut file)?;
                set_executable(&file, executable)?;
            }
            Event::Symlink { name, target } => {
                self.with_place(name, |parent, disk_name| {
                    create_symlink_at(parent, disk_name, target)
                })?;
            }
        }
        Ok(())
    }

    fn finish(self) {
        debug_assert!(self.directories.is_empty());
    }
}

struct RestoreRoot {
    parent: Dir,
    name: OsString,
}

impl RestoreRoot {
    fn new(destination: &Path) -> io::Result<Self> {
        let (parent, name) = open_parent(destination)?;
        Ok(Self { parent, name })
    }
}

/// `destination`'s parent and final component, or an error when that
/// component is missing, `.` or `..`.
fn split_destination(destination: &Path) -> io::Result<(&Path, &OsStr)> {
    use std::path::Component;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "restore destination must end in a file name other than `.` or `..`",
        )
    };
    // `file_name` would see through a trailing `..` or `.`; the last
    // lexical component must itself be a name.
    match destination.components().next_back() {
        Some(Component::Normal(_)) => {}
        _ => return Err(invalid()),
    }
    let ends_in_dot = {
        let raw = destination.as_os_str().as_encoded_bytes();
        let trimmed = raw
            .iter()
            .rposition(|&b| !std::path::is_separator(b as char))
            .map_or(&raw[..0], |end| &raw[..=end]);
        let last = trimmed
            .rsplit(|&b| std::path::is_separator(b as char))
            .next()
            .unwrap_or_default();
        last == b"." || last == b".."
    };
    if ends_in_dot {
        return Err(invalid());
    }
    let name = destination.file_name().ok_or_else(invalid)?;
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok((parent, name))
}

struct DirectoryState {
    directory: Dir,
    /// Original archive names keyed as Nix's `strcasecmp` map sees them.
    names: BTreeMap<Vec<u8>, OriginalName>,
}

impl DirectoryState {
    fn new(directory: Dir) -> Self {
        Self {
            directory,
            names: BTreeMap::new(),
        }
    }

    fn disk_name<'a>(
        &mut self,
        name: &'a [u8],
        case_hack: CaseHack,
    ) -> Result<Cow<'a, OsStr>, Error> {
        if !case_hack.is_enabled() {
            return name_from_bytes(name);
        }

        let folded = fold_name(name);
        let collision_number = if let Some(original) = self.names.get_mut(&folded) {
            original.collisions = original
                .collisions
                .checked_add(1)
                .ok_or(Error::CaseHackCounterOverflow)?;
            original.collisions
        } else {
            self.names.insert(
                folded,
                OriginalName {
                    bytes: name.to_vec(),
                    collisions: 0,
                },
            );
            return name_from_bytes(name);
        };

        let mut candidate = Vec::with_capacity(name.len() + CASE_HACK_SUFFIX.len() + 20);
        candidate.extend_from_slice(name);
        candidate.extend_from_slice(CASE_HACK_SUFFIX);
        candidate.extend_from_slice(collision_number.to_string().as_bytes());

        if let Some(existing) = self.names.get(&fold_name(&candidate)) {
            return Err(Error::CaseHackRestoreCollision {
                archive_name: describe_bytes(name),
                generated_name: describe_bytes(&candidate),
                existing_name: describe_bytes(&existing.bytes),
            });
        }

        name_from_vec(candidate).map(Cow::Owned)
    }
}

struct OriginalName {
    bytes: Vec<u8>,
    collisions: u64,
}

#[cfg(unix)]
mod sys {
    use std::borrow::Cow;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use rustix::fs::{Mode, OFlags};

    use crate::nar::Error;

    pub(super) type Dir = fs::File;

    pub(super) fn open_parent(destination: &Path) -> io::Result<(Dir, OsString)> {
        let (parent_path, name) = super::split_destination(destination)?;
        let parent = rustix::fs::open(
            parent_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(fs::File::from)
        .map_err(io::Error::from)?;
        Ok((parent, name.to_owned()))
    }

    pub(super) fn name_from_bytes(name: &[u8]) -> Result<Cow<'_, OsStr>, Error> {
        Ok(Cow::Borrowed(OsStr::from_bytes(name)))
    }

    pub(super) fn name_from_vec(name: Vec<u8>) -> Result<OsString, Error> {
        Ok(OsString::from_vec(name))
    }

    pub(super) fn create_directory_at(parent: &Dir, name: &OsStr) -> io::Result<Dir> {
        rustix::fs::mkdirat(parent, name, Mode::from_raw_mode(0o777)).map_err(io::Error::from)?;
        rustix::fs::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map(fs::File::from)
        .map_err(io::Error::from)
    }

    pub(super) fn create_regular_at(parent: &Dir, name: &OsStr) -> io::Result<fs::File> {
        rustix::fs::openat(
            parent,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_raw_mode(0o666),
        )
        .map(fs::File::from)
        .map_err(io::Error::from)
    }

    pub(super) fn set_executable(file: &fs::File, executable: bool) -> io::Result<()> {
        let mode = if executable { 0o755 } else { 0o644 };
        file.set_permissions(fs::Permissions::from_mode(mode))
    }

    pub(super) fn create_symlink_at(parent: &Dir, name: &OsStr, target: &[u8]) -> io::Result<()> {
        rustix::fs::symlinkat(OsStr::from_bytes(target), parent, name).map_err(io::Error::from)
    }

    pub(super) fn fold_name(name: &[u8]) -> Vec<u8> {
        name.iter()
            .map(|&byte| {
                // SAFETY: `tolower` accepts EOF or any value representable as an
                // unsigned char; converting a u8 to c_int satisfies that contract.
                unsafe { libc::tolower(i32::from(byte)) as u8 }
            })
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Write;

        #[test]
        fn directory_descriptor_prevents_symlink_redirection() {
            let tmp = tempfile::tempdir().unwrap();
            let parent = fs::File::open(tmp.path()).unwrap();
            let directory = create_directory_at(&parent, OsStr::new("destination")).unwrap();

            let destination = tmp.path().join("destination");
            let moved = tmp.path().join("moved-destination");
            let outside = tmp.path().join("outside");
            fs::rename(&destination, &moved).unwrap();
            fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, &destination).unwrap();

            let mut child = create_regular_at(&directory, OsStr::new("child")).unwrap();
            child.write_all(b"anchored").unwrap();

            assert_eq!(fs::read(moved.join("child")).unwrap(), b"anchored");
            assert!(!outside.join("child").exists());
        }
    }
}

/// Windows has no descriptor-relative creation in its documented API, so a
/// directory is a path plus a handle held on it. The handle is opened
/// without `FILE_SHARE_DELETE` and with `FILE_FLAG_OPEN_REPARSE_POINT`: the
/// directory cannot be renamed, deleted or swapped for a junction while it is
/// held, and NTFS refuses to rename any ancestor of an open handle, so a path
/// built under a held directory always lands in it. Paths are canonical
/// (verbatim `\\?\`), which also lifts the `MAX_PATH` limit.
///
/// Names must be valid Windows file names: UTF-8 (the NAR's names are
/// bytes), none of `<>:"/\|?*` or control characters (a `:` would quietly
/// write an alternate data stream), no trailing dot or space, no reserved
/// device name. There is no executable bit to set.
#[cfg(windows)]
mod sys {
    use std::borrow::Cow;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    use crate::nar::Error;
    use crate::wire::describe_bytes;

    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    pub(super) struct Dir {
        path: PathBuf,
        _held: fs::File,
    }

    /// Opens `path` as a held directory; fails on anything else, a junction
    /// or symlink included.
    fn hold(path: PathBuf) -> io::Result<Dir> {
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        let attributes = held.metadata()?.file_attributes();
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a plain directory", path.display()),
            ));
        }
        Ok(Dir { path, _held: held })
    }

    pub(super) fn open_parent(destination: &Path) -> io::Result<(Dir, OsString)> {
        let (parent_path, name) = super::split_destination(destination)?;
        if let Some(name) = name.to_str() {
            if !is_valid_name(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{name:?} is not a valid Windows file name"),
                ));
            }
        }
        // The caller's parent may itself be reached through a junction;
        // resolve it once, then hold the real directory.
        let parent = hold(fs::canonicalize(parent_path)?)?;
        Ok((parent, name.to_owned()))
    }

    pub(super) fn name_from_bytes(name: &[u8]) -> Result<Cow<'_, OsStr>, Error> {
        match std::str::from_utf8(name) {
            Ok(text) if is_valid_name(text) => Ok(Cow::Borrowed(OsStr::new(text))),
            _ => Err(Error::InvalidName(describe_bytes(name))),
        }
    }

    pub(super) fn name_from_vec(name: Vec<u8>) -> Result<OsString, Error> {
        name_from_bytes(&name).map(Cow::into_owned)
    }

    pub(super) fn is_valid_name(name: &str) -> bool {
        const RESERVED: &[&str] = &[
            "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM0", "COM1", "COM2", "COM3",
            "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³", "LPT0", "LPT1",
            "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
        ];
        // Windows ignores an extension and trailing spaces when it looks for
        // a device name: `nul.txt` and `CON .x` are devices too.
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ');
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.chars().any(|c| {
                c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            })
            && !name.ends_with(['.', ' '])
            && !RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem))
    }

    pub(super) fn create_directory_at(parent: &Dir, name: &OsStr) -> io::Result<Dir> {
        let path = parent.path.join(name);
        fs::create_dir(&path)?;
        hold(path)
    }

    pub(super) fn create_regular_at(parent: &Dir, name: &OsStr) -> io::Result<fs::File> {
        // CREATE_NEW: fails on anything already there, a link included, and
        // with OPEN_REPARSE_POINT never follows one.
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(parent.path.join(name))
    }

    pub(super) fn set_executable(_file: &fs::File, _executable: bool) -> io::Result<()> {
        Ok(())
    }

    /// Windows symlinks are typed. The type follows what the target is when
    /// the link is made: a directory link if it resolves to an existing
    /// directory, a file link otherwise (including a target restored later).
    /// Making one needs Developer Mode or `SeCreateSymbolicLinkPrivilege`.
    pub(super) fn create_symlink_at(parent: &Dir, name: &OsStr, target: &[u8]) -> io::Result<()> {
        let target = std::str::from_utf8(target)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "symlink target is not UTF-8"))?
            .replace('/', "\\");
        let link = parent.path.join(name);
        if parent.path.join(&target).is_dir() {
            std::os::windows::fs::symlink_dir(&target, &link)
        } else {
            std::os::windows::fs::symlink_file(&target, &link)
        }
    }

    pub(super) fn fold_name(name: &[u8]) -> Vec<u8> {
        name.to_ascii_lowercase()
    }
}
