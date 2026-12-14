//! Validated NAR encoding from incremental events, borrowed trees, or a filesystem tree.
//!
//! [`encode_tree`] performs no heap allocation when its writer does not.
//! [`encode_path`] streams file contents, but filesystem traversal necessarily
//! allocates directory names so they can be sorted canonically.

use std::io::{self, Read, Write};
use std::path::Path;

use sha2::Sha256;

use crate::nar::Error;
use crate::walk::{walk_node, walk_path, NamedVisitor, Visitor, WalkError};
use crate::wire::{validate_child_name, write_token, HashSink, MAGIC, MAX_DEPTH};

/// Suffix used by Nix to preserve case-colliding NAR names on macOS.
pub const CASE_HACK_SUFFIX: &[u8] = b"~nix~case~hack~";

/// Whether filesystem encoding/restoration applies Nix's case-collision hack.
///
/// Nix exposes this as the runtime `use-case-hack` setting, so an
/// installation can have it either way on any platform. macOS users who
/// created a case-sensitive APFS volume routinely set it to false, because on
/// such a volume the hack is not merely unnecessary: it rewrites any
/// legitimate name that happens to contain the suffix.
///
/// The setting is a no-op for a tree that carries no case-hack suffix, which
/// is nearly all of them, and only changes the NAR for one that does.
/// [`native`](Self::native) reproduces Nix's default; pass an explicit value
/// to follow a specific installation, or to process an archive whose
/// provenance differs from the current host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseHack {
    Disabled,
    Enabled,
}

impl CaseHack {
    /// Nix's compiled-in default for `use-case-hack`: enabled on macOS,
    /// disabled elsewhere.
    ///
    /// This mirrors what Nix ships rather than probing whether the filesystem
    /// is genuinely case-insensitive. The distinction matters because NAR
    /// bytes feed store-path identity: guessing differently from Nix would
    /// produce different store paths for the same tree. macOS is Nix's proxy
    /// for a case-insensitive filesystem, and matching the proxy is what keeps
    /// hashes identical. Run `nix config show use-case-hack` when an
    /// installation may have overridden it.
    pub const fn native() -> Self {
        if cfg!(target_os = "macos") {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }

    pub(crate) const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// One borrowed node for allocation-free NAR encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node<'a> {
    Regular {
        executable: bool,
        contents: &'a [u8],
    },
    Symlink {
        target: &'a [u8],
    },
    /// Children must be in strictly ascending byte order by name.
    Directory(&'a [NamedNode<'a>]),
}

/// A named child in a borrowed [`Node::Directory`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamedNode<'a> {
    pub name: &'a [u8],
    pub node: Node<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootState {
    Empty,
    Open,
    Complete,
}

struct DirectoryState {
    named: bool,
}

trait NameStorage<'name> {
    fn previous(&self, directory: usize) -> Option<&[u8]>;
    fn remember(&mut self, directory: usize, name: &'name [u8]);
    fn clear(&mut self, directory: usize);
}

struct OwnedNames {
    previous: [Vec<u8>; MAX_DEPTH],
}

impl OwnedNames {
    fn new() -> Self {
        Self {
            previous: std::array::from_fn(|_| Vec::new()),
        }
    }
}

impl<'name> NameStorage<'name> for OwnedNames {
    fn previous(&self, directory: usize) -> Option<&[u8]> {
        let previous = &self.previous[directory];
        (!previous.is_empty()).then_some(previous)
    }

    fn remember(&mut self, directory: usize, name: &'name [u8]) {
        let previous = &mut self.previous[directory];
        previous.clear();
        previous.extend_from_slice(name);
    }

    fn clear(&mut self, directory: usize) {
        self.previous[directory].clear();
    }
}

struct BorrowedNames<'tree> {
    previous: [Option<&'tree [u8]>; MAX_DEPTH],
}

impl BorrowedNames<'_> {
    fn new() -> Self {
        Self {
            previous: [None; MAX_DEPTH],
        }
    }
}

impl<'tree> NameStorage<'tree> for BorrowedNames<'tree> {
    fn previous(&self, directory: usize) -> Option<&[u8]> {
        self.previous[directory]
    }

    fn remember(&mut self, directory: usize, name: &'tree [u8]) {
        self.previous[directory] = Some(name);
    }

    fn clear(&mut self, directory: usize) {
        self.previous[directory] = None;
    }
}

struct EncoderCore<W, N> {
    writer: W,
    names: N,
    directories: [DirectoryState; MAX_DEPTH],
    depth: usize,
    root: RootState,
    poisoned: bool,
}

impl<W: Write, N> EncoderCore<W, N> {
    fn new(mut writer: W, names: N) -> Result<Self, Error> {
        write_token(&mut writer, MAGIC)?;
        Ok(Self {
            writer,
            names,
            directories: std::array::from_fn(|_| DirectoryState { named: false }),
            depth: 0,
            root: RootState::Empty,
            poisoned: false,
        })
    }

    fn start_regular<'name>(
        &mut self,
        name: Option<&'name [u8]>,
        executable: bool,
        size: u64,
    ) -> Result<bool, Error>
    where
        N: NameStorage<'name>,
    {
        let named = self.start_node(name)?;
        self.token(b"regular")?;
        if executable {
            self.token(b"executable")?;
            self.token(b"")?;
        }
        self.token(b"contents")?;
        self.write_all(&size.to_le_bytes())?;
        Ok(named)
    }

    fn finish(self) -> Result<W, Error> {
        if self.poisoned {
            return Err(Error::EncoderPoisoned);
        }
        if self.root != RootState::Complete || self.depth != 0 {
            return Err(Error::UnfinishedArchive);
        }
        Ok(self.writer)
    }

    fn ensure_usable(&self) -> Result<(), Error> {
        if self.poisoned {
            Err(Error::EncoderPoisoned)
        } else if self.root == RootState::Complete {
            Err(Error::InvalidEncoderEvent("archive is already complete"))
        } else {
            Ok(())
        }
    }

    fn start_node<'name>(&mut self, name: Option<&'name [u8]>) -> Result<bool, Error>
    where
        N: NameStorage<'name>,
    {
        self.ensure_usable()?;

        let named = if self.depth != 0 {
            let name = name.ok_or(Error::InvalidEncoderEvent(
                "a node inside a directory must have a name",
            ))?;
            validate_child_name(name, self.names.previous(self.depth - 1))?;
            true
        } else {
            if name.is_some() {
                return Err(Error::InvalidEncoderEvent("the root must be unnamed"));
            }
            if self.root != RootState::Empty {
                return Err(Error::InvalidEncoderEvent("archive already has a root"));
            }
            false
        };

        if self.depth >= MAX_DEPTH {
            return Err(Error::MaxDepth(MAX_DEPTH));
        }

        if named {
            self.token(b"entry")?;
            self.token(b"(")?;
            self.token(b"name")?;
            self.token(name.expect("a named node has a name"))?;
            self.token(b"node")?;
        }
        self.token(b"(")?;
        self.token(b"type")?;

        if named {
            self.names
                .remember(self.depth - 1, name.expect("a named node has a name"));
        } else {
            self.root = RootState::Open;
        }
        Ok(named)
    }

    fn finish_node(&mut self, named: bool) -> Result<(), Error> {
        self.token(b")")?;
        if named {
            self.token(b")")?;
        } else {
            self.root = RootState::Complete;
        }
        Ok(())
    }

    fn finish_regular(&mut self, named: bool, size: u64) -> Result<(), Error> {
        const ZEROS: [u8; 7] = [0; 7];
        let padding = ((8 - size % 8) % 8) as usize;
        self.write_all(&ZEROS[..padding])?;
        self.finish_node(named)
    }

    fn token(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.ensure_not_poisoned()?;
        if let Err(error) = write_token(&mut self.writer, bytes) {
            self.poisoned = true;
            return Err(Error::Io(error));
        }
        Ok(())
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.ensure_not_poisoned()?;
        if let Err(error) = self.writer.write_all(bytes) {
            self.poisoned = true;
            return Err(Error::Io(error));
        }
        Ok(())
    }

    fn ensure_not_poisoned(&self) -> Result<(), Error> {
        if self.poisoned {
            Err(Error::EncoderPoisoned)
        } else {
            Ok(())
        }
    }
}

impl From<WalkError> for Error {
    fn from(error: WalkError) -> Self {
        match error {
            WalkError::UnsupportedFileType(path) => Self::UnsupportedFileType(path),
            WalkError::FileChanged(path) => Self::FileChanged(path),
            WalkError::DuplicateArchiveName(first, second) => {
                Self::CaseHackEncodeCollision(first, second)
            }
            WalkError::MaxDepth(depth) => Self::MaxDepth(depth),
            WalkError::Io(error) => Self::Io(error),
        }
    }
}

/// The encoder core is what a walk drives, and what the incremental
/// [`Encoder`] forwards to: each event becomes tokens.
impl<W: Write, N> Visitor for EncoderCore<W, N> {
    type Error = Error;

    fn end_directory(&mut self) -> Result<(), Error> {
        self.ensure_usable()?;
        if self.depth == 0 {
            return Err(Error::InvalidEncoderEvent("no directory is open"));
        }
        let named = self.directories[self.depth - 1].named;

        self.token(b")")?;
        if named {
            self.token(b")")?;
        } else {
            self.root = RootState::Complete;
        }
        self.depth -= 1;
        Ok(())
    }
}

impl<'name, W: Write, N: NameStorage<'name>> NamedVisitor<'name> for EncoderCore<W, N> {
    fn start_directory(&mut self, name: Option<&'name [u8]>) -> Result<(), Error> {
        let named = self.start_node(name)?;
        self.token(b"directory")?;
        self.names.clear(self.depth);
        self.directories[self.depth].named = named;
        self.depth += 1;
        Ok(())
    }

    fn symlink(&mut self, name: Option<&'name [u8]>, target: &[u8]) -> Result<(), Error> {
        let named = self.start_node(name)?;
        self.token(b"symlink")?;
        self.token(b"target")?;
        self.token(target)?;
        self.finish_node(named)
    }

    /// Stream the contents through the same bounded payload writer the
    /// incremental encoder exposes, so a short or failing reader poisons the
    /// encoder exactly as an abandoned [`RegularWriter`] does.
    fn regular(
        &mut self,
        name: Option<&'name [u8]>,
        executable: bool,
        len: u64,
        contents: &mut dyn Read,
    ) -> Result<(), Error> {
        let mut payload = PayloadWriter::start(self, name, executable, len)?;
        io::copy(contents, &mut payload)?;
        payload.finish()
    }

    fn regular_bytes(
        &mut self,
        name: Option<&'name [u8]>,
        executable: bool,
        contents: &[u8],
    ) -> Result<(), Error> {
        let named = self.start_regular(name, executable, contents.len() as u64)?;
        self.write_all(contents)?;
        self.finish_regular(named, contents.len() as u64)
    }
}

/// A validated, incremental NAR encoder.
///
/// Nodes are supplied in root-first order. A root has no name, while every
/// node inside a directory must have a name. Directory children must be
/// supplied in strictly increasing raw-byte order.
pub struct Encoder<W> {
    core: EncoderCore<W, OwnedNames>,
}

impl<W: Write> Encoder<W> {
    /// Start an incremental archive and write its magic token.
    pub fn new(writer: W) -> Result<Self, Error> {
        Ok(Self {
            core: EncoderCore::new(writer, OwnedNames::new())?,
        })
    }

    /// Start a directory node.
    pub fn start_directory(&mut self, name: Option<&[u8]>) -> Result<(), Error> {
        self.core.start_directory(name)
    }

    /// Finish the innermost open directory.
    pub fn end_directory(&mut self) -> Result<(), Error> {
        self.core.end_directory()
    }

    /// Write a complete regular-file node from memory.
    pub fn regular(
        &mut self,
        name: Option<&[u8]>,
        executable: bool,
        contents: &[u8],
    ) -> Result<(), Error> {
        self.core.regular_bytes(name, executable, contents)
    }

    /// Start a regular-file node whose contents will be streamed.
    ///
    /// The returned writer accepts exactly `size` bytes. Call
    /// [`RegularWriter::finish`] after writing them to emit padding and close
    /// the node.
    pub fn start_regular(
        &mut self,
        name: Option<&[u8]>,
        executable: bool,
        size: u64,
    ) -> Result<RegularWriter<'_, W>, Error> {
        Ok(RegularWriter {
            payload: PayloadWriter::start(&mut self.core, name, executable, size)?,
        })
    }

    /// Write a complete symbolic-link node.
    pub fn symlink(&mut self, name: Option<&[u8]>, target: &[u8]) -> Result<(), Error> {
        self.core.symlink(name, target)
    }

    /// Validate that the archive is complete and return the underlying writer.
    pub fn finish(self) -> Result<W, Error> {
        self.core.finish()
    }
}

/// A bounded writer for one regular-file payload in an [`Encoder`].
///
/// Dropping this value without a successful [`finish`](Self::finish), writing
/// too many bytes, or encountering a non-retryable underlying writer error
/// poisons the encoder.
pub struct RegularWriter<'a, W> {
    payload: PayloadWriter<'a, W, OwnedNames>,
}

impl<W: Write> RegularWriter<'_, W> {
    /// Finish this file after verifying its declared byte count.
    pub fn finish(self) -> Result<(), Error> {
        self.payload.finish()
    }
}

impl<W: Write> Write for RegularWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.payload.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.payload.flush()
    }
}

/// The bounded payload writer behind [`RegularWriter`], over any name
/// storage so a walk can stream into a borrowed-name core too.
struct PayloadWriter<'a, W, N> {
    core: &'a mut EncoderCore<W, N>,
    expected: u64,
    written: u64,
    named: bool,
    finished: bool,
}

impl<'a, W: Write, N> PayloadWriter<'a, W, N> {
    fn start<'name>(
        core: &'a mut EncoderCore<W, N>,
        name: Option<&'name [u8]>,
        executable: bool,
        size: u64,
    ) -> Result<Self, Error>
    where
        N: NameStorage<'name>,
    {
        let named = core.start_regular(name, executable, size)?;
        Ok(Self {
            core,
            expected: size,
            written: 0,
            named,
            finished: false,
        })
    }

    fn finish(mut self) -> Result<(), Error> {
        self.core.ensure_not_poisoned()?;
        if self.written != self.expected {
            self.core.poisoned = true;
            return Err(Error::RegularSizeMismatch {
                expected: self.expected,
                actual: self.written,
            });
        }
        self.core.finish_regular(self.named, self.expected)?;
        self.finished = true;
        Ok(())
    }
}

impl<W: Write, N> Write for PayloadWriter<'_, W, N> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.core.poisoned {
            return Err(io::Error::other("NAR encoder is poisoned"));
        }

        let remaining = self.expected - self.written;
        if buf.len() as u64 > remaining {
            self.core.poisoned = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "regular-file payload exceeds its declared size",
            ));
        }

        match self.core.writer.write(buf) {
            Ok(written) if written <= buf.len() => {
                self.written += written as u64;
                Ok(written)
            }
            Ok(_) => {
                self.core.poisoned = true;
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "underlying writer reported writing more bytes than supplied",
                ))
            }
            Err(error) => {
                if error.kind() != io::ErrorKind::Interrupted {
                    self.core.poisoned = true;
                }
                Err(error)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.core.poisoned {
            return Err(io::Error::other("NAR encoder is poisoned"));
        }
        match self.core.writer.flush() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.core.poisoned = true;
                Err(error)
            }
        }
    }
}

impl<W, N> Drop for PayloadWriter<'_, W, N> {
    fn drop(&mut self) {
        if !self.finished {
            self.core.poisoned = true;
        }
    }
}

/// The byte length and SHA-256 digest of an encoded NAR.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NarHash {
    /// Encoded NAR size in bytes.
    pub size: u64,
    /// SHA-256 of the complete encoded NAR.
    pub sha256: [u8; 32],
}

impl NarHash {
    /// Split the result into `(size, sha256)`.
    pub const fn into_parts(self) -> (u64, [u8; 32]) {
        (self.size, self.sha256)
    }

    pub(crate) fn from_sink(sink: NarHashSink) -> Self {
        Self {
            size: sink.len(),
            sha256: sink.finalize().into(),
        }
    }
}

/// Serialize an already-sorted borrowed tree without allocating.
///
/// Allocation freedom assumes that `w` itself does not allocate. Names are
/// validated and directory order is checked while the tree is written.
pub fn encode_tree<'tree>(w: &mut (impl Write + ?Sized), tree: &Node<'tree>) -> Result<(), Error> {
    let mut encoder = EncoderCore::new(w, BorrowedNames::new())?;
    walk_node(&mut encoder, None, tree)?;
    encoder.finish().map(|_| ())
}

/// NAR size and SHA-256 for [`encode_tree`], without allocation.
pub fn hash_tree(tree: &Node<'_>) -> Result<NarHash, Error> {
    let mut sink = NarHashSink::new();
    encode_tree(&mut sink, tree)?;
    Ok(NarHash::from_sink(sink))
}

/// Serialize the filesystem tree at `path` as a NAR into `w`.
///
/// Matches Nix's native behavior: directory entries are in ascending byte
/// order and file payloads are streamed rather than buffered. On Unix,
/// owner-execute determines executability and descriptor-relative traversal
/// prevents symlinks swapped into the tree from being followed. On Windows,
/// filesystem names and symlink targets must be UTF-8 and regular files are
/// encoded as non-executable.
///
/// `case_hack` is required rather than defaulted because it changes the bytes
/// written, and therefore the hash. Pass [`CaseHack::native`] to reproduce
/// Nix's own default.
pub fn encode_path(
    w: &mut (impl Write + ?Sized),
    path: &Path,
    case_hack: CaseHack,
) -> Result<(), Error> {
    let mut encoder = EncoderCore::new(w, OwnedNames::new())?;
    walk_path(&mut encoder, path, case_hack)?;
    encoder.finish().map(|_| ())
}

/// NAR size and SHA-256 of the tree at `path`, without keeping the bytes.
///
/// These values are what a `PathInfo` carries as `nar_size` / `nar_sha256`, and
/// what a fixed output derivation with `outputHashMode = "recursive"` is
/// verified against.
///
/// `case_hack` is required rather than defaulted because it changes the hash.
/// Pass [`CaseHack::native`] to reproduce Nix's own default.
pub fn hash_path(path: &Path, case_hack: CaseHack) -> Result<NarHash, Error> {
    let mut sink = NarHashSink::new();
    encode_path(&mut sink, path, case_hack)?;
    Ok(NarHash::from_sink(sink))
}

/// Renamed to [`encode_path`], which now takes the setting directly.
#[deprecated(
    since = "0.3.0",
    note = "use `encode_path`, which now takes `case_hack` directly"
)]
pub fn encode_path_with_case_hack(
    w: &mut (impl Write + ?Sized),
    path: &Path,
    case_hack: CaseHack,
) -> Result<(), Error> {
    encode_path(w, path, case_hack)
}

/// Renamed to [`hash_path`], which now takes the setting directly.
#[deprecated(
    since = "0.3.0",
    note = "use `hash_path`, which now takes `case_hack` directly"
)]
pub fn hash_path_with_case_hack(path: &Path, case_hack: CaseHack) -> Result<NarHash, Error> {
    hash_path(path, case_hack)
}

/// Serialize a single regular file from in-memory bytes as a complete NAR.
pub fn encode_regular(
    w: &mut (impl Write + ?Sized),
    contents: &[u8],
    executable: bool,
) -> Result<(), Error> {
    encode_tree(
        w,
        &Node::Regular {
            executable,
            contents,
        },
    )
}

/// NAR size and SHA-256 for [`encode_regular`].
pub fn hash_regular(contents: &[u8], executable: bool) -> NarHash {
    hash_tree(&Node::Regular {
        executable,
        contents,
    })
    .expect("a regular borrowed node is always valid")
}

/// A [`HashSink`] producing the NAR's SHA-256; [`NarHash::from_sink`] reads it.
pub(crate) type NarHashSink = HashSink<Sha256>;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// encode_regular must agree byte for byte with encode_path over the same
    /// contents written to disk (which dump_parity holds against nix-store).
    #[test]
    fn encode_regular_matches_encode_path() {
        #[cfg(not(unix))]
        let cases = [(&b"hello\n"[..], false), (&b""[..], false)];
        #[cfg(unix)]
        let cases = [
            (&b"hello\n"[..], false),
            (&b"#!/bin/sh\n"[..], true),
            (&b""[..], false),
        ];
        for (contents, executable) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let file = tmp.path().join("f");
            std::fs::write(&file, contents).unwrap();
            #[cfg(unix)]
            if executable {
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let mut from_fs = Vec::new();
            encode_path(&mut from_fs, &file, CaseHack::native()).unwrap();
            let mut from_bytes = Vec::new();
            encode_regular(&mut from_bytes, contents, executable).unwrap();
            assert_eq!(from_bytes, from_fs);
            assert_eq!(
                hash_regular(contents, executable).size,
                from_fs.len() as u64
            );
        }
    }
}
