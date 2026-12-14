//! Traversal shared by NAR encoding and Git object hashing.
//!
//! Both serializations visit the same file system object model in the same
//! root-first order: a regular file with its executable bit and streamed
//! contents, a symlink with its target, or a directory bracketed by
//! [`start_directory`](NamedVisitor::start_directory) and
//! [`end_directory`](Visitor::end_directory) around its children in ascending
//! byte order. The walk therefore lives here once, over a borrowed
//! [`Node`] tree or a filesystem path, and each format supplies a visitor:
//! the NAR encoder writes tokens as it goes, the Git hasher folds children
//! into tree objects on the way back up.
//!
//! Filesystem traversal matches Nix's `dump()`: on Unix owner-execute decides
//! executability and every child is opened relative to its parent
//! descriptor, so a symlink swapped into the tree mid-walk is never followed.
//! On Windows names and symlink targets must be UTF-8 and regular files are
//! never executable, matching Nix's Windows stat behavior. File contents are
//! streamed, and a file that changes size while it is read is reported rather
//! than serialized inconsistently.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::encoder::{CaseHack, Node, CASE_HACK_SUFFIX};
use crate::wire::MAX_DEPTH;

/// A traversal failure that belongs to no particular format.
#[derive(Debug)]
pub(crate) enum WalkError {
    UnsupportedFileType(PathBuf),
    FileChanged(PathBuf),
    /// Two on-disk names serialize under the same name, which only happens
    /// once the case hack strips a suffix.
    DuplicateArchiveName(PathBuf, PathBuf),
    /// A node sits at [`MAX_DEPTH`] enclosing directories or deeper.
    MaxDepth(usize),
    Io(io::Error),
}

/// Nix rejects a node at depth [`MAX_DEPTH`], counting enclosing directories,
/// for NAR and Git alike.
fn check_depth(depth: usize) -> Result<(), WalkError> {
    if depth >= MAX_DEPTH {
        Err(WalkError::MaxDepth(MAX_DEPTH))
    } else {
        Ok(())
    }
}

/// The format-independent part of a visitor: its error type and the one
/// event that carries no name.
pub(crate) trait Visitor {
    type Error: From<WalkError>;

    fn end_directory(&mut self) -> Result<(), Self::Error>;
}

/// Events that carry a node name.
///
/// `'name` is how long the visitor may keep a name: a borrowed tree lends its
/// names for the tree's lifetime, while a filesystem walk lends each name only
/// for the call, so it requires `for<'name> NamedVisitor<'name>`. The root is
/// unnamed; every node inside a directory has a name.
pub(crate) trait NamedVisitor<'name>: Visitor {
    fn start_directory(&mut self, name: Option<&'name [u8]>) -> Result<(), Self::Error>;

    fn symlink(&mut self, name: Option<&'name [u8]>, target: &[u8]) -> Result<(), Self::Error>;

    /// A regular file whose `len` bytes are read from `contents`. The visitor
    /// consumes them all; the walker reports a file that shrank or grew.
    fn regular(
        &mut self,
        name: Option<&'name [u8]>,
        executable: bool,
        len: u64,
        contents: &mut dyn Read,
    ) -> Result<(), Self::Error>;

    /// A regular file already in memory. Visitors that can use the bytes
    /// directly override this instead of streaming them through
    /// [`regular`](Self::regular).
    fn regular_bytes(
        &mut self,
        name: Option<&'name [u8]>,
        executable: bool,
        contents: &[u8],
    ) -> Result<(), Self::Error> {
        let mut reader = contents;
        self.regular(name, executable, contents.len() as u64, &mut reader)
    }
}

/// Visit a borrowed tree. Children are visited in the order they are stored;
/// the visitor decides whether that order is acceptable.
pub(crate) fn walk_node<'tree, V: NamedVisitor<'tree>>(
    visitor: &mut V,
    name: Option<&'tree [u8]>,
    node: &Node<'tree>,
) -> Result<(), V::Error> {
    walk_node_at(visitor, name, node, 0)
}

fn walk_node_at<'tree, V: NamedVisitor<'tree>>(
    visitor: &mut V,
    name: Option<&'tree [u8]>,
    node: &Node<'tree>,
    depth: usize,
) -> Result<(), V::Error> {
    check_depth(depth)?;
    match node {
        Node::Regular {
            executable,
            contents,
        } => visitor.regular_bytes(name, *executable, contents),
        Node::Symlink { target } => visitor.symlink(name, target),
        Node::Directory(children) => {
            visitor.start_directory(name)?;
            for child in *children {
                walk_node_at(visitor, Some(child.name), &child.node, depth + 1)?;
            }
            visitor.end_directory()
        }
    }
}

/// Visit the filesystem tree at `path` with directory children in ascending
/// archive-name order.
pub(crate) fn walk_path<V>(
    visitor: &mut V,
    path: &Path,
    case_hack: CaseHack,
) -> Result<(), V::Error>
where
    V: for<'name> NamedVisitor<'name>,
{
    let mut diagnostic = path.to_owned();
    platform::walk_root(visitor, path, &mut diagnostic, case_hack)
}

/// A directory child's on-disk name and the name it is serialized under,
/// which differ only when the case hack strips a suffix.
struct DirectoryName {
    disk: std::ffi::OsString,
    #[cfg(unix)]
    archive_len: usize,
    #[cfg(windows)]
    archive: Vec<u8>,
}

impl DirectoryName {
    fn archive_bytes(&self) -> &[u8] {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            &self.disk.as_bytes()[..self.archive_len]
        }
        #[cfg(windows)]
        {
            &self.archive
        }
    }
}

/// The archive name for an on-disk name: everything before the case-hack
/// suffix when the hack is enabled.
fn archive_len(disk: &[u8], case_hack: CaseHack) -> usize {
    if case_hack.is_enabled() {
        find_subslice(disk, CASE_HACK_SUFFIX).unwrap_or(disk.len())
    } else {
        disk.len()
    }
}

/// Sort children into archive order and reject two that serialize under the
/// same name.
fn order_children(names: &mut [DirectoryName], path: &Path) -> Result<(), WalkError> {
    names.sort_unstable_by(|a, b| a.archive_bytes().cmp(b.archive_bytes()));
    for pair in names.windows(2) {
        if pair[0].archive_bytes() == pair[1].archive_bytes() {
            return Err(WalkError::DuplicateArchiveName(
                path.join(&pair[0].disk),
                path.join(&pair[1].disk),
            ));
        }
    }
    Ok(())
}

/// Stream an opened regular file to the visitor and detect a size change.
///
/// The length comes from metadata, so the visitor is handed exactly that many
/// bytes. A file that shrank yields early end of file, which is recorded so
/// the walker can report the cause rather than the visitor's own size
/// complaint; a file that grew still has bytes after the declared length.
fn visit_regular<V>(
    visitor: &mut V,
    name: Option<&[u8]>,
    mut file: fs::File,
    metadata: &fs::Metadata,
    path: &Path,
) -> Result<(), V::Error>
where
    V: for<'name> NamedVisitor<'name>,
{
    let len = metadata.len();
    let mut contents = Contents {
        inner: (&mut file).take(len),
        short: false,
    };
    let result = visitor.regular(name, platform::executable(metadata), len, &mut contents);
    if contents.short {
        return Err(WalkError::FileChanged(path.to_owned()).into());
    }
    result?;
    if file.take(1).read(&mut [0u8; 1]).map_err(WalkError::Io)? != 0 {
        return Err(WalkError::FileChanged(path.to_owned()).into());
    }
    Ok(())
}

/// A file's declared contents, remembering whether they ran out early.
struct Contents<'a> {
    inner: io::Take<&'a mut fs::File>,
    short: bool,
}

impl Read for Contents<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        if read == 0 && !buf.is_empty() && self.inner.limit() != 0 {
            self.short = true;
        }
        Ok(read)
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(unix)]
mod platform {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};

    use super::{
        archive_len, check_depth, order_children, visit_regular, DirectoryName, NamedVisitor,
        WalkError,
    };
    use crate::encoder::CaseHack;

    /// Owner-execute alone decides executability, matching Nix's dump().
    pub(super) fn executable(metadata: &fs::Metadata) -> bool {
        metadata.permissions().mode() & 0o100 != 0
    }

    pub(super) fn walk_root<V>(
        visitor: &mut V,
        path: &Path,
        diagnostic: &mut PathBuf,
        case_hack: CaseHack,
    ) -> Result<(), V::Error>
    where
        V: for<'name> NamedVisitor<'name>,
    {
        let metadata = fs::symlink_metadata(path).map_err(WalkError::Io)?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(path).map_err(WalkError::Io)?;
            return visitor.symlink(None, target.as_os_str().as_bytes());
        }
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(WalkError::UnsupportedFileType(path.to_owned()).into());
        }
        let file = open(None, path.as_os_str(), metadata.is_dir())?;
        walk_opened(visitor, None, file, diagnostic, case_hack, 0)
    }

    fn walk_child<V>(
        visitor: &mut V,
        parent: &fs::File,
        name: &DirectoryName,
        path: &mut PathBuf,
        case_hack: CaseHack,
        depth: usize,
    ) -> Result<(), V::Error>
    where
        V: for<'name> NamedVisitor<'name>,
    {
        check_depth(depth)?;
        let archive_name = Some(name.archive_bytes());
        let stat =
            rustix::fs::statat(parent, &name.disk, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Symlink => {
                let target =
                    rustix::fs::readlinkat(parent, &name.disk, Vec::new()).map_err(errno)?;
                visitor.symlink(archive_name, target.as_bytes())
            }
            FileType::RegularFile => {
                let file = open(Some(parent), &name.disk, false)?;
                walk_opened(visitor, archive_name, file, path, case_hack, depth)
            }
            FileType::Directory => {
                let file = open(Some(parent), &name.disk, true)?;
                walk_opened(visitor, archive_name, file, path, case_hack, depth)
            }
            _ => Err(WalkError::UnsupportedFileType(path.clone()).into()),
        }
    }

    /// Visit an already opened node at `depth` enclosing directories.
    pub(super) fn walk_opened<V>(
        visitor: &mut V,
        name: Option<&[u8]>,
        file: fs::File,
        path: &mut PathBuf,
        case_hack: CaseHack,
        depth: usize,
    ) -> Result<(), V::Error>
    where
        V: for<'name> NamedVisitor<'name>,
    {
        let metadata = file.metadata().map_err(WalkError::Io)?;
        if metadata.is_file() {
            visit_regular(visitor, name, file, &metadata, path)
        } else if metadata.is_dir() {
            visitor.start_directory(name)?;
            let mut names = read_directory_names(&file, case_hack)?;
            order_children(&mut names, path)?;
            for child in &names {
                path.push(&child.disk);
                let result = walk_child(visitor, &file, child, path, case_hack, depth + 1);
                path.pop();
                result?;
            }
            visitor.end_directory()
        } else {
            Err(WalkError::UnsupportedFileType(path.clone()).into())
        }
    }

    /// Open without following a final symlink, and without blocking on a
    /// FIFO that replaced a file between stat and open.
    pub(super) fn open(
        parent: Option<&fs::File>,
        name: &OsStr,
        directory: bool,
    ) -> Result<fs::File, WalkError> {
        let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        if directory {
            flags |= OFlags::DIRECTORY;
        }
        match parent {
            Some(parent) => rustix::fs::openat(parent, name, flags, Mode::empty()),
            None => rustix::fs::open(name, flags, Mode::empty()),
        }
        .map(fs::File::from)
        .map_err(errno)
    }

    fn read_directory_names(
        directory: &fs::File,
        case_hack: CaseHack,
    ) -> Result<Vec<DirectoryName>, WalkError> {
        let entries = Dir::read_from(directory).map_err(errno)?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(errno)?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(DirectoryName {
                disk: std::ffi::OsString::from_vec(bytes.to_vec()),
                archive_len: archive_len(bytes, case_hack),
            });
        }
        Ok(names)
    }

    fn errno(error: rustix::io::Errno) -> WalkError {
        WalkError::Io(error.into())
    }
}

#[cfg(windows)]
mod platform {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use super::{
        archive_len, check_depth, order_children, visit_regular, DirectoryName, NamedVisitor,
        WalkError,
    };
    use crate::encoder::CaseHack;

    /// Nix's Windows stat never reports an executable file.
    pub(super) fn executable(_metadata: &fs::Metadata) -> bool {
        false
    }

    pub(super) fn walk_root<V>(
        visitor: &mut V,
        _path: &Path,
        diagnostic: &mut PathBuf,
        case_hack: CaseHack,
    ) -> Result<(), V::Error>
    where
        V: for<'name> NamedVisitor<'name>,
    {
        walk_node(visitor, None, diagnostic, case_hack, 0)
    }

    fn walk_node<V>(
        visitor: &mut V,
        name: Option<&[u8]>,
        path: &mut PathBuf,
        case_hack: CaseHack,
        depth: usize,
    ) -> Result<(), V::Error>
    where
        V: for<'name> NamedVisitor<'name>,
    {
        check_depth(depth)?;
        let metadata = fs::symlink_metadata(&*path).map_err(WalkError::Io)?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&*path).map_err(WalkError::Io)?;
            let target = utf8_bytes(&target, "Windows symlink targets must be valid UTF-8")?;
            return visitor.symlink(name, target);
        }
        if metadata.is_file() {
            let file = fs::File::open(&*path).map_err(WalkError::Io)?;
            return visit_regular(visitor, name, file, &metadata, path);
        }
        if !metadata.is_dir() {
            return Err(WalkError::UnsupportedFileType(path.clone()).into());
        }
        visitor.start_directory(name)?;
        let mut names = read_directory_names(path, case_hack)?;
        order_children(&mut names, path)?;
        for child in &names {
            path.push(&child.disk);
            let result = walk_node(
                visitor,
                Some(child.archive_bytes()),
                path,
                case_hack,
                depth + 1,
            );
            path.pop();
            result?;
        }
        visitor.end_directory()
    }

    fn read_directory_names(
        directory: &Path,
        case_hack: CaseHack,
    ) -> Result<Vec<DirectoryName>, WalkError> {
        let mut names = Vec::new();
        for entry in fs::read_dir(directory).map_err(WalkError::Io)? {
            let disk = entry.map_err(WalkError::Io)?.file_name();
            let bytes = utf8_bytes(disk.as_ref(), "Windows paths must be valid UTF-8")?;
            let archive = bytes[..archive_len(bytes, case_hack)].to_vec();
            names.push(DirectoryName { disk, archive });
        }
        Ok(names)
    }

    fn utf8_bytes<'a>(path: &'a Path, message: &'static str) -> Result<&'a [u8], WalkError> {
        path.to_str()
            .map(str::as_bytes)
            .ok_or_else(|| WalkError::Io(io::Error::new(io::ErrorKind::InvalidData, message)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A visitor that records events as owned data, so a test can assert on
    /// exactly what a walk produced.
    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Regular {
            name: Option<Vec<u8>>,
            executable: bool,
            contents: Vec<u8>,
        },
        Symlink {
            name: Option<Vec<u8>>,
            target: Vec<u8>,
        },
        Start(Option<Vec<u8>>),
        End,
    }

    #[derive(Default)]
    struct Recorder(Vec<Event>);

    impl Visitor for Recorder {
        type Error = WalkError;

        fn end_directory(&mut self) -> Result<(), WalkError> {
            self.0.push(Event::End);
            Ok(())
        }
    }

    impl<'name> NamedVisitor<'name> for Recorder {
        fn start_directory(&mut self, name: Option<&'name [u8]>) -> Result<(), WalkError> {
            self.0.push(Event::Start(name.map(<[u8]>::to_vec)));
            Ok(())
        }

        fn symlink(&mut self, name: Option<&'name [u8]>, target: &[u8]) -> Result<(), WalkError> {
            self.0.push(Event::Symlink {
                name: name.map(<[u8]>::to_vec),
                target: target.to_vec(),
            });
            Ok(())
        }

        fn regular(
            &mut self,
            name: Option<&'name [u8]>,
            executable: bool,
            len: u64,
            contents: &mut dyn Read,
        ) -> Result<(), WalkError> {
            let mut buffer = Vec::new();
            contents.read_to_end(&mut buffer).map_err(WalkError::Io)?;
            assert!(
                buffer.len() as u64 <= len,
                "the walker hands out at most the declared bytes"
            );
            self.0.push(Event::Regular {
                name: name.map(<[u8]>::to_vec),
                executable,
                contents: buffer,
            });
            Ok(())
        }
    }

    fn regular(name: &[u8], contents: &[u8]) -> Event {
        Event::Regular {
            name: Some(name.to_vec()),
            executable: false,
            contents: contents.to_vec(),
        }
    }

    #[test]
    fn borrowed_tree_events_follow_stored_order() {
        use crate::encoder::NamedNode;
        let tree = Node::Directory(&[
            NamedNode {
                name: b"b",
                node: Node::Symlink { target: b"a" },
            },
            NamedNode {
                name: b"a",
                node: Node::Regular {
                    executable: true,
                    contents: b"x",
                },
            },
        ]);
        let mut recorder = Recorder::default();
        walk_node(&mut recorder, None, &tree).unwrap();
        assert_eq!(
            recorder.0,
            [
                Event::Start(None),
                Event::Symlink {
                    name: Some(b"b".to_vec()),
                    target: b"a".to_vec(),
                },
                Event::Regular {
                    name: Some(b"a".to_vec()),
                    executable: true,
                    contents: b"x".to_vec(),
                },
                Event::End,
            ]
        );
    }

    #[test]
    fn filesystem_children_arrive_in_byte_order() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("sub")).unwrap();
        fs::write(tmp.path().join("sub/inner"), b"i").unwrap();
        fs::write(tmp.path().join("b"), b"bb").unwrap();
        fs::write(tmp.path().join("a"), b"aa").unwrap();
        let mut recorder = Recorder::default();
        walk_path(&mut recorder, tmp.path(), CaseHack::Disabled).unwrap();
        assert_eq!(
            recorder.0,
            [
                Event::Start(None),
                regular(b"a", b"aa"),
                regular(b"b", b"bb"),
                Event::Start(Some(b"sub".to_vec())),
                regular(b"inner", b"i"),
                Event::End,
                Event::End,
            ]
        );
    }

    /// A node at MAX_DEPTH enclosing directories is rejected whatever its
    /// kind, on both walks, before the visitor sees it.
    #[test]
    fn depth_is_bounded_for_every_node_kind() {
        use crate::encoder::NamedNode;
        let mut current: Node<'static> = Node::Regular {
            executable: false,
            contents: b"",
        };
        for _ in 0..MAX_DEPTH {
            let level: &'static [NamedNode<'static>] = Box::leak(Box::new([NamedNode {
                name: b"d",
                node: current,
            }]));
            current = Node::Directory(level);
        }
        let mut recorder = Recorder::default();
        assert!(matches!(
            walk_node(&mut recorder, None, &current),
            Err(WalkError::MaxDepth(MAX_DEPTH))
        ));
        assert_eq!(recorder.0.len(), MAX_DEPTH, "every directory opened first");

        // The root is depth 0, so MAX_DEPTH - 1 nested directories put a file
        // in the deepest one at MAX_DEPTH, like the borrowed tree above.
        let tmp = tempfile::tempdir().unwrap();
        let mut deep = tmp.path().to_owned();
        for _ in 1..MAX_DEPTH {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("f"), b"").unwrap();
        let mut recorder = Recorder::default();
        assert!(matches!(
            walk_path(&mut recorder, tmp.path(), CaseHack::Disabled),
            Err(WalkError::MaxDepth(MAX_DEPTH))
        ));
        fs::remove_file(deep.join("f")).unwrap();
        let mut recorder = Recorder::default();
        walk_path(&mut recorder, tmp.path(), CaseHack::Disabled).unwrap();
    }

    #[test]
    fn case_hack_collisions_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a"), b"").unwrap();
        fs::write(
            tmp.path().join(format!(
                "a{}1",
                std::str::from_utf8(CASE_HACK_SUFFIX).unwrap()
            )),
            b"",
        )
        .unwrap();
        let mut recorder = Recorder::default();
        assert!(walk_path(&mut recorder, tmp.path(), CaseHack::Disabled).is_ok());
        let mut recorder = Recorder::default();
        assert!(matches!(
            walk_path(&mut recorder, tmp.path(), CaseHack::Enabled),
            Err(WalkError::DuplicateArchiveName(..))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn opened_nodes_cannot_be_redirected_by_path_swaps() {
        let tmp = tempfile::tempdir().unwrap();

        let mut regular_path = tmp.path().join("regular");
        let moved_regular = tmp.path().join("moved-regular");
        let secret = tmp.path().join("secret");
        fs::write(&regular_path, b"expected").unwrap();
        fs::write(&secret, b"must not leak").unwrap();
        let opened_regular = platform::open(None, regular_path.as_os_str(), false).unwrap();
        fs::rename(&regular_path, &moved_regular).unwrap();
        std::os::unix::fs::symlink(&secret, &regular_path).unwrap();

        let mut recorder = Recorder::default();
        platform::walk_opened(
            &mut recorder,
            None,
            opened_regular,
            &mut regular_path,
            CaseHack::Disabled,
            0,
        )
        .unwrap();
        assert_eq!(
            recorder.0,
            [Event::Regular {
                name: None,
                executable: false,
                contents: b"expected".to_vec(),
            }]
        );

        let mut directory = tmp.path().join("directory");
        let moved_directory = tmp.path().join("moved-directory");
        let outside = tmp.path().join("outside");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("inside"), b"expected child").unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("outside"), b"must not leak").unwrap();
        let opened_directory = platform::open(None, directory.as_os_str(), true).unwrap();
        fs::rename(&directory, &moved_directory).unwrap();
        std::os::unix::fs::symlink(&outside, &directory).unwrap();

        let mut recorder = Recorder::default();
        platform::walk_opened(
            &mut recorder,
            None,
            opened_directory,
            &mut directory,
            CaseHack::Disabled,
            0,
        )
        .unwrap();
        assert_eq!(
            recorder.0,
            [
                Event::Start(None),
                regular(b"inside", b"expected child"),
                Event::End,
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn shrinking_file_is_reported_as_changed() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shrinks");
        fs::write(&path, b"0123456789").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let file = platform::open(None, path.as_os_str(), false).unwrap();
        let metadata = file.metadata().unwrap();
        // Truncate after the length was captured, as a concurrent writer would.
        fs::write(&path, b"01").unwrap();
        let mut recorder = Recorder::default();
        assert!(matches!(
            visit_regular(&mut recorder, None, file, &metadata, &path),
            Err(WalkError::FileChanged(_))
        ));
        assert!(platform::executable(&metadata));
    }
}
