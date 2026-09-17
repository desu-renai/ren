//! Git blob and tree objects, as used by Nix's `git` file ingestion method.
//!
//! Nix treats Git object hashing as a sibling of NAR: both serialize the same
//! file system object model, and `nix hash path --mode git` (behind the
//! `git-hashing` experimental feature) is what a fixed-output derivation with
//! `outputHashMode = "git"` or a fetcher's `treeHash` is verified against.
//! This module follows Nix's `libutil/git.cc` and is tested against it,
//! against `git write-tree`, and against well-known Git object hashes.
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
//!
//! Trees and filesystem paths are traversed by the same walker as the NAR
//! encoder; [`hash_node`] and [`hash_path`] only supply the visitor that
//! turns each node into a Git object.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use digest::{Digest, Output};
use thiserror::Error;

use crate::encoder::{CaseHack, Node};
use crate::walk::{walk_node, walk_path, NamedVisitor, Visitor, WalkError};
use crate::wire::{describe_bytes, is_valid_name, HashSink};

/// Length of a SHA-1 Git object hash.
pub const SHA1_LENGTH: usize = 20;

/// Length of a SHA-256 Git object hash.
pub const SHA256_LENGTH: usize = 32;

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
    #[error("Git object hash is {0} bytes; expected 20 (SHA-1) or 32 (SHA-256)")]
    UnsupportedHashLength(usize),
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

impl From<WalkError> for Error {
    fn from(error: WalkError) -> Self {
        match error {
            WalkError::UnsupportedFileType(path) => Self::UnsupportedFileType(path),
            WalkError::FileChanged(path) => Self::FileChanged(path),
            WalkError::DuplicateArchiveName(_, second) => Self::DuplicateName(
                second
                    .file_name()
                    .map(|name| describe_bytes(name.as_encoded_bytes()))
                    .unwrap_or_default(),
            ),
            WalkError::MaxDepth(depth) => Self::MaxDepth(depth),
            WalkError::Io(error) => Self::Io(error),
        }
    }
}

/// The kind of a Git object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectType {
    Blob,
    Tree,
}

impl ObjectType {
    /// The type name that opens an object header.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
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

    /// The mode of a regular file with the given executable bit.
    const fn for_file(executable: bool) -> Self {
        if executable {
            Self::Executable
        } else {
            Self::Regular
        }
    }

    /// The mode for its exact tree entry text. Only the canonical spellings
    /// are accepted, as in Nix: a zero-padded `040000` would re-encode to a
    /// different object, so parsing and encoding stay inverses.
    fn from_octal(text: &[u8]) -> Option<Self> {
        [
            Self::Regular,
            Self::Executable,
            Self::Symlink,
            Self::Directory,
        ]
        .into_iter()
        .find(|mode| mode.octal().as_bytes() == text)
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
    if is_valid_name(name) {
        Ok(())
    } else {
        Err(Error::InvalidName(describe_bytes(name)))
    }
}

fn validate_hash_len(len: usize) -> Result<(), Error> {
    if len == SHA1_LENGTH || len == SHA256_LENGTH {
        Ok(())
    } else {
        Err(Error::UnsupportedHashLength(len))
    }
}

/// Check names, order and hash lengths, and return the body length.
fn validate_tree(entries: &[TreeEntry<'_>]) -> Result<u64, Error> {
    let Some(first) = entries.first() else {
        return Ok(0);
    };
    let hash_len = first.hash.len();
    validate_hash_len(hash_len)?;
    let mut body = 0u64;
    for entry in entries {
        validate_name(entry.name)?;
        if entry.hash.len() != hash_len {
            return Err(Error::HashLength {
                expected: hash_len,
                actual: entry.hash.len(),
            });
        }
        body += entry.encoded_len();
    }
    for pair in entries.windows(2) {
        let (previous, entry) = (&pair[0], &pair[1]);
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
    // Git order sorts a directory `a` as `a/`, so a file `a` and a directory
    // `a` need not be adjacent: `a-b` sorts between them. Everything between
    // the two extends `a`, so scanning back from the directory over entries
    // that start with its name reaches the file, or stops. Git's fsck rejects
    // such a pair as duplicate entries, and so does this.
    for (index, entry) in entries.iter().enumerate() {
        if !entry.mode.is_directory() {
            continue;
        }
        let earlier = entries[..index]
            .iter()
            .rev()
            .take_while(|earlier| earlier.name.starts_with(entry.name));
        for earlier in earlier {
            if earlier.name == entry.name {
                return Err(Error::DuplicateName(describe_bytes(entry.name)));
            }
        }
    }
    Ok(body)
}

fn write_header(w: &mut (impl Write + ?Sized), kind: ObjectType, size: u64) -> io::Result<()> {
    write!(w, "{} {size}\0", kind.name())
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
    let mut sink = HashSink::<D>::new();
    encode_blob(&mut sink, contents).expect("hashing does not fail");
    sink.finalize()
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
    let mut sink = HashSink::<D>::new();
    encode_tree(&mut sink, entries)?;
    Ok(sink.finalize())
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
/// directory, which allocates in proportion to the widest directory; names
/// stay borrowed and file contents are hashed without copying.
pub fn hash_node<'tree, D: Digest>(node: &Node<'tree>) -> Result<Hashed<D>, Error> {
    let mut hasher = Hasher::<D, &'tree [u8]>::new();
    walk_node(&mut hasher, None, node)?;
    Ok(hasher.finish())
}

/// Hash the file system tree at `path` as Git objects.
///
/// This is `nix hash path --mode git` for a path, sharing the NAR encoder's
/// traversal: on Unix owner-execute decides executability and children are
/// opened relative to their parent descriptor, so a symlink swapped into the
/// tree during hashing is not followed; on Windows names and symlink targets
/// must be UTF-8 and regular files are never executable. Symlinks become
/// blobs of their target, directory entries are sorted into Git order, and
/// file contents are streamed rather than buffered.
pub fn hash_path<D: Digest>(path: &Path) -> Result<Hashed<D>, Error> {
    let mut hasher = Hasher::<D, Vec<u8>>::new();
    walk_path(&mut hasher, path, CaseHack::Disabled)?;
    Ok(hasher.finish())
}

/// The walk visitor that folds nodes into Git objects.
///
/// Children are collected per open directory and become a tree when the
/// directory ends. The stack starts with one unnamed frame standing in for
/// the root's parent, so every finished node has somewhere to go and the
/// root's object is that frame's only child once the walk is over.
///
/// `N` stores child names: a borrowed tree lends `&[u8]` for its lifetime,
/// while a filesystem walk lends each name only for the call and so needs
/// `Vec<u8>`.
struct Hasher<D: Digest, N> {
    /// Open directories, innermost last, below the sentinel frame.
    open: Vec<OpenDirectory<D, N>>,
}

struct OpenDirectory<D: Digest, N> {
    name: Option<N>,
    children: Vec<(Option<N>, Hashed<D>)>,
}

impl<D: Digest, N: Borrow<[u8]>> Hasher<D, N> {
    fn new() -> Self {
        Self {
            open: vec![OpenDirectory {
                name: None,
                children: Vec::new(),
            }],
        }
    }

    /// Record a finished node under the innermost open directory.
    fn add(&mut self, name: Option<N>, hashed: Hashed<D>) {
        self.open
            .last_mut()
            .expect("the sentinel frame is never closed")
            .children
            .push((name, hashed));
    }

    fn finish(mut self) -> Hashed<D> {
        let sentinel = self.open.pop().expect("the sentinel frame is never closed");
        let (_, root) = sentinel
            .children
            .into_iter()
            .next()
            .expect("a completed walk hashed its root");
        root
    }
}

impl<D: Digest, N: Borrow<[u8]>> Visitor for Hasher<D, N> {
    type Error = Error;

    fn end_directory(&mut self) -> Result<(), Error> {
        let directory = self
            .open
            .pop()
            .expect("a walk closes only open directories");
        // A child inside a directory always has a name; an unnamed one is
        // a walker bug that the empty name makes visible as InvalidName.
        let mut entries: Vec<TreeEntry<'_>> = directory
            .children
            .iter()
            .map(|(name, hashed)| hashed.entry(name.as_ref().map_or(&[], Borrow::borrow)))
            .collect();
        sort_entries(&mut entries);
        let hash = hash_tree::<D>(&entries)?;
        self.add(
            directory.name,
            Hashed {
                mode: Mode::Directory,
                hash,
            },
        );
        Ok(())
    }
}

impl<'name, D: Digest, N: Borrow<[u8]> + From<&'name [u8]>> NamedVisitor<'name> for Hasher<D, N> {
    fn start_directory(&mut self, name: Option<&'name [u8]>) -> Result<(), Error> {
        self.open.push(OpenDirectory {
            name: name.map(N::from),
            children: Vec::new(),
        });
        Ok(())
    }

    fn symlink(&mut self, name: Option<&'name [u8]>, target: &[u8]) -> Result<(), Error> {
        self.add(
            name.map(N::from),
            Hashed {
                mode: Mode::Symlink,
                hash: hash_blob::<D>(target),
            },
        );
        Ok(())
    }

    fn regular(
        &mut self,
        name: Option<&'name [u8]>,
        executable: bool,
        len: u64,
        contents: &mut dyn Read,
    ) -> Result<(), Error> {
        let mut blob = BlobWriter::new(HashSink::<D>::new(), len)?;
        io::copy(contents, &mut blob)?;
        self.add(
            name.map(N::from),
            Hashed {
                mode: Mode::for_file(executable),
                hash: blob.finish()?.finalize(),
            },
        );
        Ok(())
    }

    fn regular_bytes(
        &mut self,
        name: Option<&'name [u8]>,
        executable: bool,
        contents: &[u8],
    ) -> Result<(), Error> {
        self.add(
            name.map(N::from),
            Hashed {
                mode: Mode::for_file(executable),
                hash: hash_blob::<D>(contents),
            },
        );
        Ok(())
    }
}

/// Split a serialized object into its type, declared size and body.
///
/// The body must be exactly the declared size.
pub fn parse_object(bytes: &[u8]) -> Result<(ObjectType, &[u8]), Error> {
    let (kind, rest) = [ObjectType::Blob, ObjectType::Tree]
        .into_iter()
        .find_map(|kind| {
            let rest = bytes.strip_prefix(kind.name().as_bytes())?;
            rest.strip_prefix(b" ").map(|rest| (kind, rest))
        })
        .ok_or(Error::BadHeader)?;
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
    validate_hash_len(hash_len)?;
    let entries = tree_entries(body, hash_len).collect::<Result<Vec<_>, _>>()?;
    validate_tree(&entries)?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::Sha1;

    use crate::wire::MAX_DEPTH;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn mode_text_matches_git() {
        assert_eq!(Mode::Directory.octal(), "40000");
        assert_eq!(Mode::from_octal(b"40000"), Some(Mode::Directory));
        assert_eq!(
            Mode::from_octal(b"040000"),
            None,
            "zero padding is not canonical"
        );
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
        // In Git order `a-b` sorts between file `a` and directory `a/`, so
        // the duplicate pair is not adjacent. `git fsck` rejects this tree.
        assert!(matches!(
            encode_tree(
                &mut sink,
                &[
                    entry(b"a", Mode::Regular),
                    entry(b"a-b", Mode::Regular),
                    entry(b"a", Mode::Directory)
                ]
            ),
            Err(Error::DuplicateName(_))
        ));
        // The same shape with a distinct directory name is a valid tree.
        encode_tree(
            &mut sink,
            &[
                entry(b"a", Mode::Regular),
                entry(b"a-b", Mode::Regular),
                entry(b"ab", Mode::Directory),
            ],
        )
        .unwrap();
        sink.clear();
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
            Err(Error::UnsupportedHashLength(19))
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
            Err(Error::UnsupportedHashLength(16))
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
    fn streamed_and_in_memory_blobs_agree() {
        let contents = b"streamed through the walker".repeat(1000);
        let mut hasher = Hasher::<Sha1, Vec<u8>>::new();
        hasher
            .regular(None, true, contents.len() as u64, &mut &contents[..])
            .unwrap();
        assert_eq!(
            hasher.finish(),
            Hashed {
                mode: Mode::Executable,
                hash: hash_blob::<Sha1>(&contents),
            }
        );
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
