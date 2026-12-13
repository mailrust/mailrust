// SPDX-License-Identifier: AGPL-3.0-only
//! Development mode: styles, templates and dictionaries from disk.
//!
//! In production all of it is baked into the binary: the product installs as one file,
//! and nothing has to be laid out next to it. But while styling, this means
//! a rebuild for every padding tweak: half a minute of waiting for one pixel,
//! dozens of times an evening.
//!
//! With `MAILRUST_DEV_DIR=/path/to/sources` files are read from disk on every
//! request, and an edit shows after a page reload. Without the variable nothing
//! changes: not a single disk access, the same baked strings.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The sources folder, or `None` if the mode is off.
pub fn dir() -> Option<&'static Path> {
    static CELL: OnceLock<Option<PathBuf>> = OnceLock::new();
    CELL.get_or_init(|| {
        let dir = std::env::var_os("MAILRUST_DEV_DIR").map(PathBuf::from)?;
        tracing::warn!(
            "development mode: styles, templates and dictionaries are read from {}",
            dir.display()
        );
        Some(dir)
    })
    .as_deref()
}

/// A file from the sources folder. `None` means the mode is off or there is no file:
/// in both cases the caller takes the baked copy.
pub fn read(relative: &str) -> Option<String> {
    let path = dir()?.join(relative);
    match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) => {
            tracing::warn!("{} not read: {e}", path.display());
            None
        }
    }
}
