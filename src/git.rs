//! Git blob and tree objects, as used by Nix's `git` file ingestion method.
//!
//! Nix treats Git object hashing as a sibling of NAR: both serialize the same
//! file system object model, and `nix hash path --mode git` (behind the
//! `git-hashing` experimental feature) is what a fixed-output derivation with
//! `outputHashMode = "git"` or a fetcher's `treeHash` is verified against.
//! This module follows Nix's `libutil/git.cc` and is tested against it and
//! against `git hash-object` and `git mktree`.
//!
//! Only blobs and trees exist here, never commits or tags. A regular file or
//! a symlink target is a blob; a directory is a tree whose entries carry a
//! mode, a name and the child's object hash. Git orders tree entries by name
//! as though directory names ended in `/`, which is not NAR order, so a NAR
//! directory must be re-sorted before it becomes a tree.
//!
//! Hashing is generic over [`digest::Digest`]. Nix accepts SHA-1 and SHA-256
//! for Git objects, so tree entries must carry 20 or 32 byte hashes and every
//! entry of one tree must use the same length.

use std::cmp::Ordering;
use std::io::{self, Write};
use std::path::PathBuf;

use digest::{Digest, Output};
use thiserror::Error;

use crate::encoder::Node;
use crate::wire::describe_bytes;

/// Length of a SHA-1 Git object hash.
pub const SHA1_LENGTH: usize = 20;

/// Length of a SHA-256 Git object hash.
pub const SHA256_LENGTH: usize = 32;

/// Maximum directory nesting accepted by [`hash_node`] and [`hash_path`],
/// matching the NAR encoder.
const MAX_DEPTH: usize = crate::wire::MAX_DEPTH;

/// A malformed Git object, an invalid tree, or a filesystem failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("invalid tree entry name {0:?}")]
    InvalidName(String),
    #[error("tree entries not in Git order: {0:?} after {1:?}")]
    UnsortedEntries(String, String),
    #[error("tree entry {0:?} appears twice")]
    DuplicateName(String),
    #[error("tree entry hash is {actual} bytes; expected {expected}")]
    HashLength { expected: usize, actual: usize },
    #[error("blob declared {expected} bytes but received {actual}")]
    BlobSizeMismatch { expected: u64, actual: u64 },
    #[error("directory nesting exceeds maximum depth of {0}")]
    MaxDepth(usize),
    #[error("not a Git blob or tree object")]
    BadHeader,
    #[error("invalid Git object size {0:?}")]
    InvalidSize(String),
    #[error("Git object body is {actual} bytes; header declared {declared}")]
    BodyLength { declared: u64, actual: usize },
    #[error("unknown Git tree entry mode {0:?}")]
    InvalidMode(String),
    #[error("truncated Git tree entry")]
    TruncatedEntry,
    #[error("file changed size while hashing: {0}")]
    FileChanged(PathBuf),
    #[error("unsupported file type: {0}")]
    UnsupportedFileType(PathBuf),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The kind of a Git object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectType {
    Blob,
    Tree,
}

impl ObjectType {
    const fn header_prefix(self) -> &'static [u8] {
        match self {
            Self::Blob => b"blob ",
            Self::Tree => b"tree ",
        }
    }
}

/// The mode of a Git tree entry, which is also the kind of the child.
///
/// Nix maps regular files to [`Regular`](Self::Regular) or
/// [`Executable`](Self::Executable) by the owner-execute bit, symlinks to
/// [`Symlink`](Self::Symlink) with the target as blob contents, and
/// directories to [`Directory`](Self::Directory).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Regular,
    Executable,
    Symlink,
    Directory,
}

impl Mode {
    /// The raw mode bits Git stores, such as `0o100644`.
    pub const fn raw(self) -> u32 {
        match self {
            Self::Regular => 0o100644,
            Self::Executable => 0o100755,
            Self::Symlink => 0o120000,
            Self::Directory => 0o40000,
        }
    }

    /// The exact mode text written into a tree entry. Git writes a directory
    /// as `40000`, not the zero-padded `040000` that `git ls-tree` displays.
    pub const fn octal(self) -> &'static str {
        match self {
            Self::Regular => "100644",
            Self::Executable => "100755",
            Self::Symlink => "120000",
            Self::Directory => "40000",
        }
    }

    /// The mode for raw bits, or `None` for modes Nix does not produce, such
    /// as submodules.
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0o100644 => Some(Self::Regular),
            0o100755 => Some(Self::Executable),
            0o120000 => Some(Self::Symlink),
            0o40000 => Some(Self::Directory),
            _ => None,
        }
    }

    pub const fn is_directory(self) -> bool {
        matches!(self, Self::Directory)
    }

    fn from_octal(text: &[u8]) -> Option<Self> {
        if text.is_empty() || text.len() > 6 {
            return None;
        }
        let mut raw: u32 = 0;
        for &byte in text {
            if !(b'0'..=b'7').contains(&byte) {
                return None;
            }
            raw = (raw << 3) | u32::from(byte - b'0');
        }
        Self::from_raw(raw)
    }
}

/// One entry of a Git tree object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeEntry<'a> {
    /// Raw name bytes, without a trailing slash for directories.
    pub name: &'a [u8],
    pub mode: Mode,
    /// The child's Git object hash, 20 or 32 bytes.
    pub hash: &'a [u8],
}

impl TreeEntry<'_> {
    fn encoded_len(&self) -> u64 {
        (self.mode.octal().len() + 1 + self.name.len() + 1 + self.hash.len()) as u64
    }
}

/// Git's ordering of tree entries.
///
/// Names compare bytewise, except that a directory compares as though its
/// name ended in `/`. This differs from NAR order whenever one name is a
/// prefix of another: NAR puts `sub` before `sub-dir`, Git puts `sub-dir`
/// first because `-` sorts before `/`.
pub fn compare_names(a: &[u8], a_mode: Mode, b: &[u8], b_mode: Mode) -> Ordering {
    let common = a.len().min(b.len());
    match a[..common].cmp(&b[..common]) {
        Ordering::Equal => {}
        unequal => return unequal,
    }
    // One name is a prefix of the other. The longer name's next byte is
    // compared against the shorter name's virtual `/` or end.
    let a_next = tail_byte(a, common, a_mode);
    let b_next = tail_byte(b, common, b_mode);
    a_next.cmp(&b_next)
}

/// The byte a name presents at `index` once its real bytes end: `/` for a
/// directory, nothing for anything else.
fn tail_byte(name: &[u8], index: usize, mode: Mode) -> Option<u8> {
    name.get(index)
        .copied()
        .or_else(|| mode.is_directory().then_some(b'/'))
}

/// Compare two entries in Git order.
pub fn compare_entries(a: &TreeEntry<'_>, b: &TreeEntry<'_>) -> Ordering {
    compare_names(a.name, a.mode, b.name, b.mode)
}

/// Sort entries into Git order in place.
pub fn sort_entries(entries: &mut [TreeEntry<'_>]) {
    entries.sort_unstable_by(compare_entries);
}

fn validate_name(name: &[u8]) -> Result<(), Error> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(Error::InvalidName(describe_bytes(name)));
    }
    Ok(())
}

/// Check names, order and hash lengths, and return the body length.
fn validate_tree(entries: &[TreeEntry<'_>]) -> Result<u64, Error> {
    let mut body = 0u64;
    let hash_len = entries.first().map(|entry| entry.hash.len());
    for (index, entry) in entries.iter().enumerate() {
        validate_name(entry.name)?;
        let expected = hash_len.unwrap_or(entry.hash.len());
        if entry.hash.len() != expected {
            return Err(Error::HashLength {
                expected,
                actual: entry.hash.len(),
            });
        }
        if entry.hash.len() != SHA1_LENGTH && entry.hash.len() != SHA256_LENGTH {
            return Err(Error::HashLength {
                expected: SHA1_LENGTH,
                actual: entry.hash.len(),
            });
        }
        if index > 0 {
            let previous = &entries[index - 1];
            if previous.name == entry.name {
                return Err(Error::DuplicateName(describe_bytes(entry.name)));
            }
            if compare_entries(previous, entry) != Ordering::Less {
                return Err(Error::UnsortedEntries(
                    describe_bytes(entry.name),
                    describe_bytes(previous.name),
                ));
            }
        }
        body += entry.encoded_len();
    }
    Ok(body)
}

fn write_header(w: &mut (impl Write + ?Sized), kind: ObjectType, size: u64) -> io::Result<()> {
    // `u64::MAX` has 20 decimal digits.
    let mut digits = [0u8; 20];
    let mut end = digits.len();
    let mut rest = size;
    loop {
        end -= 1;
        digits[end] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    w.write_all(kind.header_prefix())?;
    w.write_all(&digits[end..])?;
    w.write_all(b"\0")
}

/// Write the `blob <size>\0` header that precedes blob contents.
///
/// Use this with a streamed payload; [`encode_blob`] and [`BlobWriter`] write
/// it for you.
pub fn blob_header(w: &mut (impl Write + ?Sized), size: u64) -> io::Result<()> {
    write_header(w, ObjectType::Blob, size)
}

/// Serialize in-memory contents as a complete blob object.
pub fn encode_blob(w: &mut (impl Write + ?Sized), contents: &[u8]) -> io::Result<()> {
    blob_header(w, contents.len() as u64)?;
    w.write_all(contents)
}

/// Git object hash of in-memory blob contents, as `git hash-object` reports.
pub fn hash_blob<D: Digest>(contents: &[u8]) -> Output<D> {
    let mut hasher = D::new();
    write_header(
        &mut DigestWriter(&mut hasher),
        ObjectType::Blob,
        contents.len() as u64,
    )
    .expect("hashing does not fail");
    hasher.update(contents);
    hasher.finalize()
}

/// A blob object being written with externally supplied contents.
///
/// The header commits to the declared size, so [`finish`](Self::finish)
/// fails when the number of bytes written differs.
#[derive(Debug)]
pub struct BlobWriter<W> {
    inner: W,
    expected: u64,
    written: u64,
}

impl<W: Write> BlobWriter<W> {
    /// Write the blob header for `size` bytes of contents to `inner`.
    pub fn new(mut inner: W, size: u64) -> io::Result<Self> {
        blob_header(&mut inner, size)?;
        Ok(Self {
            inner,
            expected: size,
            written: 0,
        })
    }

    /// Check that exactly the declared contents were written and recover the
    /// writer.
    pub fn finish(self) -> Result<W, Error> {
        if self.written != self.expected {
            return Err(Error::BlobSizeMismatch {
                expected: self.expected,
                actual: self.written,
            });
        }
        Ok(self.inner)
    }

    /// Borrow the wrapped writer.
    pub fn get_ref(&self) -> &W {
        &self.inner
    }
}

impl<W: Write> Write for BlobWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.written = self
            .written
            .checked_add(written as u64)
            .ok_or_else(|| io::Error::other("blob size overflow"))?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Serialize a tree object from entries already in Git order.
///
/// Names, order and hash lengths are checked before anything is written. The
/// body length is computed up front, so nothing is buffered and nothing is
/// allocated when `w` does not allocate.
pub fn encode_tree(w: &mut (impl Write + ?Sized), entries: &[TreeEntry<'_>]) -> Result<(), Error> {
    let body = validate_tree(entries)?;
    write_header(w, ObjectType::Tree, body)?;
    for entry in entries {
        w.write_all(entry.mode.octal().as_bytes())?;
        w.write_all(b" ")?;
        w.write_all(entry.name)?;
        w.write_all(b"\0")?;
        w.write_all(entry.hash)?;
    }
    Ok(())
}

/// Git object hash of a tree from entries already in Git order, as
/// `git mktree` reports.
pub fn hash_tree<D: Digest>(entries: &[TreeEntry<'_>]) -> Result<Output<D>, Error> {
    let mut hasher = D::new();
    encode_tree(&mut DigestWriter(&mut hasher), entries)?;
    Ok(hasher.finalize())
}

/// The mode and object hash of one hashed file system object.
///
/// This is what a parent tree entry carries for it, and what Nix's
/// `dumpHash` returns.
pub struct Hashed<D: Digest> {
    pub mode: Mode,
    pub hash: Output<D>,
}

impl<D: Digest> Clone for Hashed<D> {
    fn clone(&self) -> Self {
        Self {
            mode: self.mode,
            hash: self.hash.clone(),
        }
    }
}

impl<D: Digest> std::fmt::Debug for Hashed<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hashed")
            .field("mode", &self.mode)
            .field("hash", &self.hash)
            .finish()
    }
}

impl<D: Digest> PartialEq for Hashed<D> {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode && self.hash == other.hash
    }
}

impl<D: Digest> Eq for Hashed<D> {}

impl<D: Digest> Hashed<D> {
    /// View this as an entry named `name` in a parent tree.
    pub fn entry<'a>(&'a self, name: &'a [u8]) -> TreeEntry<'a> {
        TreeEntry {
            name,
            mode: self.mode,
            hash: &self.hash,
        }
    }
}

/// Hash a borrowed NAR tree as Git objects.
///
/// This is `nix hash path --mode git` for an in-memory tree. Directory
/// children arrive in NAR order and are re-sorted into Git order per
/// directory, which allocates in proportion to the widest directory. File
/// contents are hashed without copying.
pub fn hash_node<D: Digest>(node: &Node<'_>) -> Result<Hashed<D>, Error> {
    hash_node_at_depth(node, 0)
}

fn hash_node_at_depth<D: Digest>(node: &Node<'_>, depth: usize) -> Result<Hashed<D>, Error> {
    match *node {
        Node::Regular {
            executable,
            contents,
        } => Ok(Hashed {
            mode: if executable {
                Mode::Executable
            } else {
                Mode::Regular
            },
            hash: hash_blob::<D>(contents),
        }),
        Node::Symlink { target } => Ok(Hashed {
            mode: Mode::Symlink,
            hash: hash_blob::<D>(target),
        }),
        Node::Directory(children) => {
            if depth >= MAX_DEPTH {
                return Err(Error::MaxDepth(MAX_DEPTH));
            }
            let mut hashed = Vec::with_capacity(children.len());
            for child in children {
                hashed.push(hash_node_at_depth::<D>(&child.node, depth + 1)?);
            }
            let mut entries: Vec<TreeEntry<'_>> = children
                .iter()
                .zip(&hashed)
                .map(|(child, hashed)| hashed.entry(child.name))
                .collect();
            sort_entries(&mut entries);
            Ok(Hashed {
                mode: Mode::Directory,
                hash: hash_tree::<D>(&entries)?,
            })
        }
    }
}

/// Split a serialized object into its type, declared size and body.
///
/// The body must be exactly the declared size.
pub fn parse_object(bytes: &[u8]) -> Result<(ObjectType, &[u8]), Error> {
    let kind = if bytes.starts_with(b"blob ") {
        ObjectType::Blob
    } else if bytes.starts_with(b"tree ") {
        ObjectType::Tree
    } else {
        return Err(Error::BadHeader);
    };
    let rest = &bytes[5..];
    let end = rest.iter().position(|&b| b == 0).ok_or(Error::BadHeader)?;
    let digits = &rest[..end];
    let body = &rest[end + 1..];
    let declared = parse_size(digits)?;
    if declared != body.len() as u64 {
        return Err(Error::BodyLength {
            declared,
            actual: body.len(),
        });
    }
    Ok((kind, body))
}

fn parse_size(digits: &[u8]) -> Result<u64, Error> {
    let invalid = || Error::InvalidSize(describe_bytes(digits));
    if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') {
        return Err(invalid());
    }
    let mut size: u64 = 0;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return Err(invalid());
        }
        size = size
            .checked_mul(10)
            .and_then(|size| size.checked_add(u64::from(byte - b'0')))
            .ok_or_else(invalid)?;
    }
    Ok(size)
}

/// Iterate over the entries of a tree object body.
///
/// A tree body does not record its hash length, so the caller states it, as
/// Nix does through the hash algorithm: [`SHA1_LENGTH`] or [`SHA256_LENGTH`].
/// Entries are yielded in stored order; use [`decode_tree`] to also check
/// that the order is Git's.
pub fn tree_entries(body: &[u8], hash_len: usize) -> TreeEntries<'_> {
    TreeEntries {
        rest: body,
        hash_len,
        failed: false,
    }
}

/// Entries of a tree body, from [`tree_entries`].
#[derive(Clone, Debug)]
pub struct TreeEntries<'a> {
    rest: &'a [u8],
    hash_len: usize,
    failed: bool,
}

impl<'a> TreeEntries<'a> {
    fn next_entry(&mut self) -> Result<TreeEntry<'a>, Error> {
        let rest = self.rest;
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or(Error::TruncatedEntry)?;
        let mode = Mode::from_octal(&rest[..space])
            .ok_or_else(|| Error::InvalidMode(describe_bytes(&rest[..space])))?;
        let rest = &rest[space + 1..];
        let nul = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::TruncatedEntry)?;
        let name = &rest[..nul];
        validate_name(name)?;
        let rest = &rest[nul + 1..];
        if rest.len() < self.hash_len {
            return Err(Error::TruncatedEntry);
        }
        let (hash, rest) = rest.split_at(self.hash_len);
        self.rest = rest;
        Ok(TreeEntry { name, mode, hash })
    }
}

impl<'a> Iterator for TreeEntries<'a> {
    type Item = Result<TreeEntry<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.rest.is_empty() {
            return None;
        }
        let entry = self.next_entry();
        if entry.is_err() {
            self.failed = true;
        }
        Some(entry)
    }
}

/// Decode a tree object body into validated entries in Git order.
pub fn decode_tree(body: &[u8], hash_len: usize) -> Result<Vec<TreeEntry<'_>>, Error> {
    if hash_len != SHA1_LENGTH && hash_len != SHA256_LENGTH {
        return Err(Error::HashLength {
            expected: SHA1_LENGTH,
            actual: hash_len,
        });
    }
    let entries = tree_entries(body, hash_len).collect::<Result<Vec<_>, _>>()?;
    validate_tree(&entries)?;
    Ok(entries)
}

/// Feed a `Write` into a digest without copying.
struct DigestWriter<'a, D>(&'a mut D);

impl<D: Digest> Write for DigestWriter<'_, D> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
pub use self::fs::hash_path;

#[cfg(unix)]
mod fs {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use digest::Digest;
    use rustix::fs::{AtFlags, Dir, FileType, Mode as OpenMode, OFlags};

    use super::{
        hash_blob, hash_tree, sort_entries, BlobWriter, DigestWriter, Error, Hashed, Mode,
        TreeEntry, MAX_DEPTH,
    };

    /// Hash the file system tree at `path` as Git objects.
    ///
    /// This is `nix hash path --mode git` for a path: owner-execute decides
    /// executability, symlinks become blobs of their target, and directory
    /// entries are sorted into Git order. Traversal is descriptor-relative,
    /// so a symlink swapped into the tree during hashing is not followed.
    /// File contents are streamed rather than buffered.
    pub fn hash_path<D: Digest>(path: &Path) -> Result<Hashed<D>, Error> {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(path)?;
            return Ok(Hashed {
                mode: Mode::Symlink,
                hash: hash_blob::<D>(target.as_os_str().as_bytes()),
            });
        }
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(Error::UnsupportedFileType(path.to_owned()));
        }
        let file = open(None, path.as_os_str(), metadata.is_dir())?;
        let mut diagnostic = path.to_owned();
        hash_opened::<D>(file, &mut diagnostic, 0)
    }

    fn hash_child<D: Digest>(
        parent: &File,
        name: &OsStr,
        path: &mut PathBuf,
        depth: usize,
    ) -> Result<Hashed<D>, Error> {
        let stat =
            rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Symlink => {
                let target =
                    rustix::fs::readlinkat(parent, name, Vec::new()).map_err(io::Error::from)?;
                Ok(Hashed {
                    mode: Mode::Symlink,
                    hash: hash_blob::<D>(target.as_bytes()),
                })
            }
            FileType::RegularFile => {
                hash_opened::<D>(open(Some(parent), name, false)?, path, depth)
            }
            FileType::Directory => hash_opened::<D>(open(Some(parent), name, true)?, path, depth),
            _ => Err(Error::UnsupportedFileType(path.clone())),
        }
    }

    fn hash_opened<D: Digest>(
        mut file: File,
        path: &mut PathBuf,
        depth: usize,
    ) -> Result<Hashed<D>, Error> {
        let metadata = file.metadata()?;
        if metadata.is_file() {
            let len = metadata.len();
            let executable = metadata.permissions().mode() & 0o100 != 0;
            let mut hasher = D::new();
            let mut blob = BlobWriter::new(DigestWriter(&mut hasher), len)?;
            let copied = io::copy(&mut (&mut file).take(len), &mut blob)?;
            if copied != len || file.take(1).read(&mut [0u8; 1])? != 0 {
                return Err(Error::FileChanged(path.clone()));
            }
            blob.finish()?;
            Ok(Hashed {
                mode: if executable {
                    Mode::Executable
                } else {
                    Mode::Regular
                },
                hash: hasher.finalize(),
            })
        } else if metadata.is_dir() {
            if depth >= MAX_DEPTH {
                return Err(Error::MaxDepth(MAX_DEPTH));
            }
            let names = read_names(&file)?;
            let mut hashed = Vec::with_capacity(names.len());
            for name in &names {
                path.push(name);
                let result = hash_child::<D>(&file, name, path, depth + 1);
                path.pop();
                hashed.push(result?);
            }
            let mut entries: Vec<TreeEntry<'_>> = names
                .iter()
                .zip(&hashed)
                .map(|(name, hashed)| hashed.entry(name.as_bytes()))
                .collect();
            sort_entries(&mut entries);
            Ok(Hashed {
                mode: Mode::Directory,
                hash: hash_tree::<D>(&entries)?,
            })
        } else {
            Err(Error::UnsupportedFileType(path.clone()))
        }
    }

    fn open(parent: Option<&File>, name: &OsStr, directory: bool) -> io::Result<File> {
        let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        if directory {
            flags |= OFlags::DIRECTORY;
        }
        match parent {
            Some(parent) => rustix::fs::openat(parent, name, flags, OpenMode::empty()),
            None => rustix::fs::open(name, flags, OpenMode::empty()),
        }
        .map(File::from)
        .map_err(io::Error::from)
    }

    fn read_names(directory: &File) -> io::Result<Vec<std::ffi::OsString>> {
        let entries = Dir::read_from(directory).map_err(io::Error::from)?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io::Error::from)?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(OsStr::from_bytes(bytes).to_owned());
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::Sha1;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn mode_text_matches_git() {
        assert_eq!(Mode::Directory.octal(), "40000");
        assert_eq!(Mode::from_octal(b"40000"), Some(Mode::Directory));
        assert_eq!(Mode::from_octal(b"040000"), Some(Mode::Directory));
        assert_eq!(Mode::from_octal(b"100644"), Some(Mode::Regular));
        assert_eq!(Mode::from_octal(b"160000"), None);
        assert_eq!(Mode::from_octal(b""), None);
        assert_eq!(Mode::from_octal(b"8"), None);
        for mode in [
            Mode::Regular,
            Mode::Executable,
            Mode::Symlink,
            Mode::Directory,
        ] {
            assert_eq!(Mode::from_raw(mode.raw()), Some(mode));
            assert_eq!(Mode::from_octal(mode.octal().as_bytes()), Some(mode));
        }
    }

    #[test]
    fn header_formats_sizes_in_decimal() {
        let mut out = Vec::new();
        blob_header(&mut out, 0).unwrap();
        assert_eq!(out, b"blob 0\0");
        out.clear();
        write_header(&mut out, ObjectType::Tree, u64::MAX).unwrap();
        assert_eq!(out, b"tree 18446744073709551615\0");
    }

    #[test]
    fn git_order_treats_directories_as_slash_suffixed() {
        use Ordering::*;
        assert_eq!(
            compare_names(b"a", Mode::Regular, b"b", Mode::Regular),
            Less
        );
        assert_eq!(
            compare_names(b"sub", Mode::Regular, b"sub-dir", Mode::Directory),
            Less
        );
        assert_eq!(
            compare_names(b"sub", Mode::Directory, b"sub-dir", Mode::Directory),
            Greater
        );
        assert_eq!(
            compare_names(b"sub", Mode::Directory, b"sub.txt", Mode::Regular),
            Greater
        );
        assert_eq!(
            compare_names(b"sub", Mode::Directory, b"sub0", Mode::Regular),
            Less
        );
        assert_eq!(
            compare_names(b"sub", Mode::Directory, b"sub/", Mode::Regular),
            Equal
        );
        assert_eq!(
            compare_names(b"a", Mode::Directory, b"a", Mode::Regular),
            Greater
        );
        assert_eq!(
            compare_names(b"", Mode::Directory, b"", Mode::Directory),
            Equal
        );
    }

    #[test]
    fn tree_rejects_bad_entries() {
        let hash = [0u8; SHA1_LENGTH];
        let entry = |name: &'static [u8], mode| TreeEntry {
            name,
            mode,
            hash: &hash,
        };
        let mut sink = Vec::new();
        assert!(matches!(
            encode_tree(&mut sink, &[entry(b"a/b", Mode::Regular)]),
            Err(Error::InvalidName(_))
        ));
        assert!(matches!(
            encode_tree(&mut sink, &[entry(b"..", Mode::Regular)]),
            Err(Error::InvalidName(_))
        ));
        assert!(matches!(
            encode_tree(
                &mut sink,
                &[entry(b"b", Mode::Regular), entry(b"a", Mode::Regular)]
            ),
            Err(Error::UnsortedEntries(_, _))
        ));
        assert!(matches!(
            encode_tree(
                &mut sink,
                &[entry(b"a", Mode::Regular), entry(b"a", Mode::Directory)]
            ),
            Err(Error::DuplicateName(_))
        ));
        let short = [0u8; 19];
        assert!(matches!(
            encode_tree(
                &mut sink,
                &[TreeEntry {
                    name: b"a",
                    mode: Mode::Regular,
                    hash: &short
                }]
            ),
            Err(Error::HashLength { .. })
        ));
        let long = [0u8; SHA256_LENGTH];
        assert!(matches!(
            encode_tree(
                &mut sink,
                &[
                    entry(b"a", Mode::Regular),
                    TreeEntry {
                        name: b"b",
                        mode: Mode::Regular,
                        hash: &long
                    }
                ]
            ),
            Err(Error::HashLength {
                expected: SHA1_LENGTH,
                actual: SHA256_LENGTH
            })
        ));
        assert!(
            sink.is_empty(),
            "nothing is written before validation passes"
        );
    }

    #[test]
    fn well_known_git_hashes() {
        // `git hash-object -t blob /dev/null`
        assert_eq!(
            hex(&hash_blob::<Sha1>(b"")),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(
            hex(&hash_blob::<Sha1>(b"hello\n")),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        // The empty tree.
        assert_eq!(
            hex(&hash_tree::<Sha1>(&[]).unwrap()),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(
            hex(&hash_tree::<sha2::Sha256>(&[]).unwrap()),
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        );
    }

    #[test]
    fn blob_writer_checks_declared_size() {
        let mut blob = BlobWriter::new(Vec::new(), 3).unwrap();
        blob.write_all(b"abc").unwrap();
        assert_eq!(blob.finish().unwrap(), b"blob 3\0abc");
        let mut blob = BlobWriter::new(Vec::new(), 3).unwrap();
        blob.write_all(b"ab").unwrap();
        assert!(matches!(
            blob.finish(),
            Err(Error::BlobSizeMismatch {
                expected: 3,
                actual: 2
            })
        ));
    }

    #[test]
    fn tree_round_trips_through_parse() {
        let a = [1u8; SHA1_LENGTH];
        let b = [2u8; SHA1_LENGTH];
        let entries = [
            TreeEntry {
                name: b"file",
                mode: Mode::Executable,
                hash: &a,
            },
            TreeEntry {
                name: b"link",
                mode: Mode::Symlink,
                hash: &b,
            },
            TreeEntry {
                name: b"sub",
                mode: Mode::Directory,
                hash: &a,
            },
        ];
        let mut bytes = Vec::new();
        encode_tree(&mut bytes, &entries).unwrap();
        let (kind, body) = parse_object(&bytes).unwrap();
        assert_eq!(kind, ObjectType::Tree);
        assert_eq!(decode_tree(body, SHA1_LENGTH).unwrap(), entries);

        let mut blob = Vec::new();
        encode_blob(&mut blob, b"contents").unwrap();
        assert_eq!(
            parse_object(&blob).unwrap(),
            (ObjectType::Blob, &b"contents"[..])
        );
    }

    #[test]
    fn parse_rejects_malformed_objects() {
        assert!(matches!(parse_object(b"commit 0\0"), Err(Error::BadHeader)));
        assert!(matches!(parse_object(b"blob 3"), Err(Error::BadHeader)));
        assert!(matches!(
            parse_object(b"blob 03\0abc"),
            Err(Error::InvalidSize(_))
        ));
        assert!(matches!(
            parse_object(b"blob x\0"),
            Err(Error::InvalidSize(_))
        ));
        assert!(matches!(
            parse_object(b"blob 99999999999999999999\0"),
            Err(Error::InvalidSize(_))
        ));
        assert!(matches!(
            parse_object(b"blob 4\0abc"),
            Err(Error::BodyLength {
                declared: 4,
                actual: 3
            })
        ));

        let hash = [0u8; SHA1_LENGTH];
        let mut entries = tree_entries(b"100644 a", SHA1_LENGTH);
        assert!(matches!(entries.next(), Some(Err(Error::TruncatedEntry))));
        assert!(entries.next().is_none(), "a failed iterator stays finished");
        let mut body = b"100644 a\0".to_vec();
        body.extend_from_slice(&hash[..10]);
        assert!(matches!(
            tree_entries(&body, SHA1_LENGTH).next(),
            Some(Err(Error::TruncatedEntry))
        ));
        let mut body = b"160000 a\0".to_vec();
        body.extend_from_slice(&hash);
        assert!(matches!(
            tree_entries(&body, SHA1_LENGTH).next(),
            Some(Err(Error::InvalidMode(_)))
        ));
        let mut body = b"100644 b\0".to_vec();
        body.extend_from_slice(&hash);
        body.extend_from_slice(b"100644 a\0");
        body.extend_from_slice(&hash);
        assert_eq!(tree_entries(&body, SHA1_LENGTH).count(), 2);
        assert!(matches!(
            decode_tree(&body, SHA1_LENGTH),
            Err(Error::UnsortedEntries(_, _))
        ));
        assert!(matches!(
            decode_tree(&body, 16),
            Err(Error::HashLength { .. })
        ));
    }

    #[test]
    fn hash_node_resorts_nar_order_into_git_order() {
        use crate::encoder::NamedNode;
        let file = Node::Regular {
            executable: false,
            contents: b"x",
        };
        // NAR order: "sub" < "sub-dir". Git order: "sub-dir" < "sub/".
        let children = [
            NamedNode {
                name: b"sub",
                node: Node::Directory(&[NamedNode {
                    name: b"f",
                    node: file,
                }]),
            },
            NamedNode {
                name: b"sub-dir",
                node: Node::Directory(&[NamedNode {
                    name: b"g",
                    node: Node::Regular {
                        executable: false,
                        contents: b"y",
                    },
                }]),
            },
        ];
        let hashed = hash_node::<Sha1>(&Node::Directory(&children)).unwrap();
        assert_eq!(hashed.mode, Mode::Directory);

        let sub = hash_node::<Sha1>(&children[0].node).unwrap();
        let sub_dir = hash_node::<Sha1>(&children[1].node).unwrap();
        let expected = hash_tree::<Sha1>(&[sub_dir.entry(b"sub-dir"), sub.entry(b"sub")]).unwrap();
        assert_eq!(hashed.hash, expected);
        assert!(hash_tree::<Sha1>(&[sub.entry(b"sub"), sub_dir.entry(b"sub-dir")]).is_err());
    }

    #[test]
    fn hash_node_bounds_depth() {
        use crate::encoder::NamedNode;
        // A chain of MAX_DEPTH + 1 directories puts the innermost one past
        // the limit. Borrowed nodes need stable storage, so each level is
        // leaked; the test process reclaims it.
        let mut current: Node<'static> = Node::Directory(&[]);
        for _ in 0..MAX_DEPTH {
            let level: &'static [NamedNode<'static>] = Box::leak(Box::new([NamedNode {
                name: b"d",
                node: current,
            }]));
            current = Node::Directory(level);
        }
        assert!(matches!(
            hash_node::<sha2::Sha256>(&current),
            Err(Error::MaxDepth(_))
        ));
    }
}
