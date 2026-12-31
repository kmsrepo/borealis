// SPDX-License-Identifier: GPL-3.0-or-later
//! Verified downloads and adb installs.
use borealis_core::*;
use serde::Serialize;
use std::path::PathBuf;

pub mod adb;
mod files;
mod transfer;

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Files land in `<out_dir>/<package>/<version_code>/`.
    pub out_dir: PathBuf,
    pub parallel: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadedFile {
    pub path: PathBuf,
    pub kind: FileKind,
    pub size: u64,
    pub sha256: String,
    /// `sha256` | `sha1` | `size_only`: the strongest check Play's metadata allowed.
    pub verified_by: String,
    /// Already present and verified, so not fetched again.
    pub reused: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadReport {
    pub package: String,
    pub version_code: u64,
    pub dir: PathBuf,
    pub files: Vec<DownloadedFile>,
}

/// Downloads every file of `delivery`, or fails with the first error.
///
/// `progress(done_bytes, total_bytes)` may be called from several threads, one call at a time;
/// `done_bytes` never decreases. `cancelled` is polled about every 50 ms; once it returns true the
/// call ends with [`Error::Denied`] and leaves its partial files, so a later call can resume.
pub fn download(
    http: &Http,
    delivery: &Delivery,
    opts: &DownloadOptions,
    progress: &(dyn Fn(u64, u64) + Sync),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<DownloadReport> {
    transfer::run(
        http.agent(),
        &transfer::Tuning::default(),
        delivery,
        opts,
        progress,
        cancelled,
    )
}
