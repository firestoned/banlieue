// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A strict reader for a layer that must hold exactly one file (ADR-0197
//! Decision 2): one regular file at a fixed path, plus at most the directory
//! entries of its parents, and nothing else.
//!
//! The layer is unpacked onto an OS image's root filesystem by the build, so
//! anything a general-purpose tar reader would accept is a way to change that
//! image. This reader refuses, by name:
//!
//! - any other regular file, a whiteout (`.wh.*`), a symlink, a hard link, a
//!   device, a FIFO, a GNU long name or sparse entry, a global PAX header;
//! - an absolute path, a `..` or `.` component, an empty component;
//! - a directory that is not a parent of the file, or the same entry twice;
//! - setuid, setgid or sticky bits anywhere; a directory that is not owned
//!   by root with mode `0755` exactly (its owner and mode are applied to
//!   `/usr` and its children in the image); a file that is not owned by
//!   root, is writable by group or others, is executable, or is not readable
//!   by its owner;
//! - a PAX record other than `path`, `size`, the three times, the owner ids
//!   and names (so no extended attribute, no link target);
//! - a header whose checksum does not match, a size in base-256, a file over
//!   the caller's bound, an archive without its end-of-archive marker (an
//!   unpacker would read on into whatever follows, such as a second gzip
//!   member), and anything but zero bytes after that marker.
//!
//! The wanted file's bytes are handed to the caller as a reader while the
//! walk goes on, so the file is never buffered; the caller's result is
//! returned only once the whole archive has been walked and accepted.
//!
//! Pure and synchronous: it reads from any [`Read`], so every rule is unit
//! tested on bytes built in the test.

use std::collections::BTreeSet;
use std::io::{self, Read};

use crate::error::{Error, Result};

/// Bytes in a tar block: every header and every data run is padded to it.
pub const TAR_BLOCK: usize = 512;

/// Largest PAX extended header accepted. A record is a few dozen bytes; a
/// larger header is not one a container build writes.
pub const PAX_HEADER_MAX_BYTES: u64 = 64 * 1024;

/// The prefix of an OCI whiteout file name.
pub const WHITEOUT_PREFIX: &str = ".wh.";

const NAME: (usize, usize) = (0, 100);
const MODE: (usize, usize) = (100, 8);
const UID: (usize, usize) = (108, 8);
const GID: (usize, usize) = (116, 8);
const SIZE: (usize, usize) = (124, 12);
const CHECKSUM: (usize, usize) = (148, 8);
const TYPEFLAG: usize = 156;
const MAGIC: (usize, usize) = (257, 8);
const PREFIX: (usize, usize) = (345, 155);

/// POSIX ustar magic and version, as one 8-byte field.
const USTAR_MAGIC: &[u8; 8] = b"ustar\x0000";
/// GNU tar's magic and version, as one 8-byte field.
const GNU_MAGIC: &[u8; 8] = b"ustar  \x00";

/// The checksum field is summed as if it held spaces.
const CHECKSUM_FILL: u8 = b' ';
/// The high bit of a numeric field marks GNU base-256 encoding.
const BASE256_MARKER: u8 = 0x80;
/// Octal radix of tar's numeric fields.
const OCTAL: u32 = 8;

/// Regular file (POSIX).
const TYPE_REGULAR: u8 = b'0';
/// Regular file (pre-POSIX).
const TYPE_REGULAR_OLD: u8 = b'\0';
/// Directory.
const TYPE_DIRECTORY: u8 = b'5';
/// PAX extended header for the next entry.
const TYPE_PAX: u8 = b'x';

/// Setuid, setgid and sticky bits.
const SPECIAL_MODE_BITS: u64 = 0o7000;
/// The permission bits of a mode.
const PERMISSION_BITS: u64 = 0o777;
/// The only mode a parent directory entry may carry: what `/usr` and its
/// children already have in the image.
const DIRECTORY_MODE: u64 = 0o755;
/// Bits the file may not carry: write for group and others, and execute for
/// anyone (an EIF is read, never run).
const FILE_FORBIDDEN_BITS: u64 = 0o133;
/// Read for the owner, which the file must carry.
const OWNER_READ: u64 = 0o400;
/// The only owner an entry may name.
const ROOT_ID: u64 = 0;

/// PAX keys a container build writes and that cannot change what is
/// unpacked beyond what the header already says.
const PAX_ALLOWED_KEYS: [&str; 9] = [
    "path", "size", "mtime", "atime", "ctime", "uid", "gid", "uname", "gname",
];

/// What the walk found: the wanted file's length and the caller's result.
#[derive(Debug)]
pub struct WalkedFile<T> {
    /// The file's length in bytes.
    pub len: u64,
    /// What the caller's `consume` returned for it.
    pub value: T,
}

/// Fields a PAX header overrides for the next entry.
#[derive(Default)]
struct PaxOverrides {
    path: Option<String>,
    size: Option<u64>,
    uid: Option<u64>,
    gid: Option<u64>,
}

fn refused(why: impl Into<String>) -> Error {
    Error::Layer(why.into())
}

/// Walk the uncompressed tar `layer`, which must hold exactly one regular
/// file, `wanted` (a relative path such as `usr/share/x/file`), of at most
/// `max_file_bytes`, plus at most the directory entries of its parents.
///
/// `consume` is called once with a reader over the file's bytes; whatever it
/// leaves unread is skipped. Its result is returned only if the rest of the
/// archive is accepted too.
///
/// # Errors
/// [`Error::Layer`] for anything the module documentation lists;
/// [`Error::Io`] when `layer` cannot be read.
pub fn single_file<R, T, F>(
    mut layer: R,
    wanted: &str,
    max_file_bytes: u64,
    consume: F,
) -> Result<WalkedFile<T>>
where
    R: Read,
    F: FnOnce(&mut dyn Read) -> T,
{
    let mut consume = Some(consume);
    let mut found: Option<WalkedFile<T>> = None;
    let mut dirs_seen = BTreeSet::new();
    let mut pax: Option<PaxOverrides> = None;
    let mut block = [0u8; TAR_BLOCK];
    loop {
        if !read_block(&mut layer, &mut block)? {
            // Go's reader, kairos-operator's, reads on past where this one
            // would stop, into a further gzip member for one: an archive
            // must end with its marker.
            return Err(refused("the archive ends with no end-of-archive marker"));
        }
        if block.iter().all(|b| *b == 0) {
            if pax.is_some() {
                return Err(refused(
                    "a PAX header is followed by the end of the archive",
                ));
            }
            require_only_zeros(&mut layer)?;
            break;
        }
        verify_checksum(&block)?;
        let gnu = match &block[MAGIC.0..MAGIC.0 + MAGIC.1] {
            m if m == USTAR_MAGIC => false,
            m if m == GNU_MAGIC => true,
            _ => return Err(refused("an entry is not a ustar or GNU tar header")),
        };
        let typeflag = block[TYPEFLAG];
        let header_size = numeric(&block, SIZE, "size")?;
        if typeflag == TYPE_PAX {
            if pax.is_some() {
                return Err(refused("two PAX headers in a row"));
            }
            if header_size > PAX_HEADER_MAX_BYTES {
                return Err(refused(format!(
                    "a PAX header of {header_size} bytes is over {PAX_HEADER_MAX_BYTES}"
                )));
            }
            let mut records = Vec::new();
            (&mut layer).take(header_size).read_to_end(&mut records)?;
            if records.len() as u64 != header_size {
                return Err(refused("the archive ends inside a PAX header"));
            }
            skip_padding(&mut layer, header_size)?;
            pax = Some(parse_pax(&records)?);
            continue;
        }
        let overrides = pax.take().unwrap_or_default();
        let raw_path = match overrides.path {
            Some(p) => p,
            None => header_path(&block, gnu)?,
        };
        let size = overrides.size.unwrap_or(header_size);
        let mode = numeric(&block, MODE, "mode")?;
        let uid = match overrides.uid {
            Some(u) => u,
            None => numeric(&block, UID, "uid")?,
        };
        let gid = match overrides.gid {
            Some(g) => g,
            None => numeric(&block, GID, "gid")?,
        };
        let (path, slash) = normalize(&raw_path)?;
        if mode & SPECIAL_MODE_BITS != 0 {
            return Err(refused(format!(
                "{raw_path:?} has a setuid, setgid or sticky bit (mode {mode:o})"
            )));
        }
        match typeflag {
            TYPE_DIRECTORY => {
                if !is_parent(&path, wanted) {
                    return Err(refused(format!(
                        "directory {raw_path:?} is not a parent of {wanted}"
                    )));
                }
                if size != 0 {
                    return Err(refused(format!("directory {raw_path:?} has data")));
                }
                if uid != ROOT_ID || gid != ROOT_ID {
                    return Err(refused(format!(
                        "directory {raw_path:?} is not owned by root ({uid}:{gid})"
                    )));
                }
                if mode & PERMISSION_BITS != DIRECTORY_MODE {
                    return Err(refused(format!(
                        "directory {raw_path:?} has mode {:o}, not {DIRECTORY_MODE:o}",
                        mode & PERMISSION_BITS
                    )));
                }
                if !dirs_seen.insert(path) {
                    return Err(refused(format!("directory {raw_path:?} appears twice")));
                }
            }
            TYPE_REGULAR | TYPE_REGULAR_OLD => {
                if path != wanted || slash {
                    return Err(refuse_other_file(&raw_path, &path, wanted));
                }
                if found.is_some() {
                    return Err(refused(format!("{wanted} appears twice")));
                }
                if uid != ROOT_ID || gid != ROOT_ID {
                    return Err(refused(format!(
                        "{wanted} is not owned by root ({uid}:{gid})"
                    )));
                }
                if mode & FILE_FORBIDDEN_BITS != 0 || mode & OWNER_READ == 0 {
                    return Err(refused(format!(
                        "{wanted} has mode {:o}: it must be readable by its owner, and neither \
                         executable nor writable by group or others",
                        mode & PERMISSION_BITS
                    )));
                }
                if size > max_file_bytes {
                    return Err(refused(format!(
                        "{wanted} is {size} bytes, over the {max_file_bytes}-byte bound"
                    )));
                }
                let mut data = (&mut layer).take(size);
                let value = match consume.take() {
                    Some(f) => f(&mut data),
                    None => return Err(refused(format!("{wanted} appears twice"))),
                };
                io::copy(&mut data, &mut io::sink())?;
                if data.limit() != 0 {
                    return Err(refused(format!("the archive ends inside {wanted}")));
                }
                skip_padding(&mut layer, size)?;
                found = Some(WalkedFile { len: size, value });
            }
            other => return Err(refuse_type(&raw_path, other)),
        }
    }
    found.ok_or_else(|| refused(format!("the layer does not hold {wanted}")))
}

/// Read one block. `Ok(false)` on a clean end of input before any byte of
/// it; a partial block is refused.
fn read_block<R: Read>(layer: &mut R, block: &mut [u8; TAR_BLOCK]) -> Result<bool> {
    let mut filled = 0;
    while filled < TAR_BLOCK {
        let n = layer.read(&mut block[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    match filled {
        0 => Ok(false),
        TAR_BLOCK => Ok(true),
        _ => Err(refused("the archive ends inside a header")),
    }
}

/// After the end-of-archive marker only zero padding may follow.
fn require_only_zeros<R: Read>(layer: &mut R) -> Result<()> {
    let mut buf = [0u8; TAR_BLOCK];
    loop {
        let n = layer.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        if buf[..n].iter().any(|b| *b != 0) {
            return Err(refused("data follows the end-of-archive marker"));
        }
    }
}

/// Skip the zero padding after `size` bytes of data.
fn skip_padding<R: Read>(layer: &mut R, size: u64) -> Result<()> {
    let block = TAR_BLOCK as u64;
    let pad = (block - size % block) % block;
    let skipped = io::copy(&mut layer.take(pad), &mut io::sink())?;
    if skipped != pad {
        return Err(refused("the archive ends inside an entry's padding"));
    }
    Ok(())
}

/// The header checksum, accepted as the unsigned or the signed byte sum (as
/// GNU tar and Go's reader both accept).
fn verify_checksum(block: &[u8; TAR_BLOCK]) -> Result<()> {
    let declared = numeric(block, CHECKSUM, "checksum")?;
    let field = CHECKSUM.0..CHECKSUM.0 + CHECKSUM.1;
    let (unsigned, signed) = block
        .iter()
        .enumerate()
        .fold((0u64, 0i64), |(u, s), (i, b)| {
            let b = if field.contains(&i) {
                CHECKSUM_FILL
            } else {
                *b
            };
            (u + u64::from(b), s + i64::from(b as i8))
        });
    let signed_matches = u64::try_from(signed).is_ok_and(|s| s == declared);
    if unsigned == declared || signed_matches {
        return Ok(());
    }
    Err(refused("a header checksum does not match"))
}

/// An octal numeric field: leading spaces, octal digits, then NUL or space.
/// Base-256 (GNU's encoding for large values) is refused: nothing this
/// layer may hold needs it.
fn numeric(block: &[u8; TAR_BLOCK], (offset, len): (usize, usize), name: &str) -> Result<u64> {
    let field = &block[offset..offset + len];
    if field.first().is_some_and(|b| b & BASE256_MARKER != 0) {
        return Err(refused(format!("the {name} field is base-256")));
    }
    let digits: Vec<u8> = field
        .iter()
        .copied()
        .skip_while(|b| *b == b' ')
        .take_while(|b| *b != 0 && *b != b' ')
        .collect();
    if digits.is_empty() {
        return Ok(0);
    }
    let text = std::str::from_utf8(&digits)
        .map_err(|_| refused(format!("the {name} field is not octal")))?;
    u64::from_str_radix(text, OCTAL).map_err(|_| refused(format!("the {name} field is not octal")))
}

/// A NUL-terminated text field.
fn text(field: &[u8]) -> Result<&str> {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map_err(|_| refused("an entry name is not UTF-8"))
}

/// The entry's path: ustar's `prefix/name`, or GNU's `name` alone (GNU uses
/// the prefix bytes for other fields).
fn header_path(block: &[u8; TAR_BLOCK], gnu: bool) -> Result<String> {
    let name = text(&block[NAME.0..NAME.0 + NAME.1])?;
    if gnu {
        return Ok(name.to_string());
    }
    let prefix = text(&block[PREFIX.0..PREFIX.0 + PREFIX.1])?;
    if prefix.is_empty() {
        return Ok(name.to_string());
    }
    Ok(format!("{prefix}/{name}"))
}

/// Normalize an entry path: one leading `./` is dropped, and a trailing `/`
/// is reported separately. Absolute paths and `..`, `.` or empty components
/// are refused. The archive root (`.` or `./`) normalizes to `""`.
fn normalize(raw: &str) -> Result<(String, bool)> {
    if raw.starts_with('/') {
        return Err(refused(format!("{raw:?} is an absolute path")));
    }
    if raw == "." || raw == "./" {
        return Ok((String::new(), true));
    }
    let relative = raw.strip_prefix("./").unwrap_or(raw);
    let (body, slash) = match relative.strip_suffix('/') {
        Some(b) => (b, true),
        None => (relative, false),
    };
    if body.is_empty() {
        return Err(refused(format!("{raw:?} is an empty path")));
    }
    if let Some(bad) = body
        .split('/')
        .find(|c| c.is_empty() || *c == "." || *c == "..")
    {
        return Err(refused(format!(
            "{raw:?} has a {:?} component (path traversal)",
            bad
        )));
    }
    Ok((body.to_string(), slash))
}

/// Whether `dir` is the archive root or a proper parent directory of
/// `wanted`.
fn is_parent(dir: &str, wanted: &str) -> bool {
    dir.is_empty()
        || wanted
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn refuse_other_file(raw: &str, path: &str, wanted: &str) -> Error {
    let base = path.rsplit('/').next().unwrap_or(path);
    if base.starts_with(WHITEOUT_PREFIX) {
        return refused(format!("{raw:?} is a whiteout"));
    }
    refused(format!("{raw:?} is a file other than {wanted}"))
}

fn refuse_type(raw: &str, typeflag: u8) -> Error {
    let kind = match typeflag {
        b'1' => "a hard link",
        b'2' => "a symlink",
        b'3' => "a character device",
        b'4' => "a block device",
        b'6' => "a FIFO",
        b'g' => "a global PAX header",
        b'L' | b'K' => "a GNU long name",
        b'S' => "a GNU sparse file",
        _ => "an entry of a type this layer may not hold",
    };
    refused(format!(
        "{raw:?} is {kind} (type {:?})",
        char::from(typeflag)
    ))
}

/// Parse PAX records, `"<len> <key>=<value>\n"`, keeping only the keys this
/// reader needs and refusing any key outside [`PAX_ALLOWED_KEYS`].
fn parse_pax(mut records: &[u8]) -> Result<PaxOverrides> {
    let mut out = PaxOverrides::default();
    let mut keys = BTreeSet::new();
    while !records.is_empty() {
        let space = records
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| refused("a PAX record has no length"))?;
        let len: usize = std::str::from_utf8(&records[..space])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| refused("a PAX record length is not a number"))?;
        if len <= space || len > records.len() || records[len - 1] != b'\n' {
            return Err(refused("a PAX record is malformed"));
        }
        let record = std::str::from_utf8(&records[space + 1..len - 1])
            .map_err(|_| refused("a PAX record is not UTF-8"))?;
        records = &records[len..];
        let (key, value) = record
            .split_once('=')
            .ok_or_else(|| refused("a PAX record has no '='"))?;
        if !PAX_ALLOWED_KEYS.contains(&key) {
            return Err(refused(format!("PAX record {key:?} is not accepted")));
        }
        if !keys.insert(key.to_string()) {
            return Err(refused(format!("PAX record {key:?} appears twice")));
        }
        let number = || {
            value
                .parse::<u64>()
                .map_err(|_| refused(format!("PAX record {key:?} is not a number")))
        };
        match key {
            "path" => out.path = Some(value.to_string()),
            "size" => out.size = Some(number()?),
            "uid" => out.uid = Some(number()?),
            "gid" => out.gid = Some(number()?),
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "layer_tar_tests.rs"]
mod layer_tar_tests;
