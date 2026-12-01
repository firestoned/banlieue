// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Writing a file on `COS_OEM` so a crash never leaves half of it: a
//! temporary file, `fsync`, `rename`, then `fsync` of the directory.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Permission bits of a mode.
const PERMISSION_BITS: u32 = 0o777;

/// Write `bytes` to `dir/name` with `mode`, through `dir/temp_name` (which
/// must not end in `.yaml`, so Kairos never applies it). Writing the bytes
/// the file already holds changes nothing but a wrong mode; returns whether
/// the content changed.
///
/// # Errors
/// Any I/O error; the target is never left partially written.
pub fn write_atomically(
    dir: &Path,
    name: &str,
    temp_name: &str,
    bytes: &[u8],
    mode: u32,
) -> io::Result<bool> {
    let target = dir.join(name);
    if let Ok(existing) = fs::read(&target)
        && existing == bytes
    {
        if fs::metadata(&target)?.permissions().mode() & PERMISSION_BITS != mode {
            fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
        }
        return Ok(false);
    }
    let temp = dir.join(temp_name);
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)?;
    // The umask cannot widen the mode, but set it explicitly anyway.
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, &target)?;
    File::open(dir)?.sync_all()?;
    Ok(true)
}

#[cfg(test)]
#[path = "oemfile_tests.rs"]
mod oemfile_tests;
