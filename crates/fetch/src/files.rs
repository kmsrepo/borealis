// SPDX-License-Identifier: GPL-3.0-or-later
//! Validation of server-supplied metadata, and the on-disk side of a download.
use borealis_core::{Delivery, DeliveryFile, Error, Result};
use rustix::fs::OFlags;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(crate) const CHUNK: usize = 64 * 1024;
const PART: &str = ".part";
/// Leaves room for the `.part` suffix within the usual 255-byte limit.
const MAX_NAME: usize = 240;

pub(crate) fn io_at(path: &Path, e: io::Error) -> Error {
    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// File names come from a server and end up in a path, so only plain ones are accepted.
fn check_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name.len() > MAX_NAME
        || name.starts_with('.')
        || name.contains("..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
        // Would collide with the partial file of a sibling.
        || name.to_ascii_lowercase().ends_with(PART);
    if bad {
        let shown: String = name.chars().take(80).collect();
        return Err(Error::Parse(format!(
            "unsafe file name in the delivery: {shown:?}"
        )));
    }
    Ok(())
}

fn check_hash(file: &DeliveryFile, kind: &str, hex: &str, len: usize) -> Result<()> {
    if hex.is_empty() || (hex.len() == len && hex.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Ok(());
    }
    // Falling back to a weaker check here would hide a broken or hostile response.
    Err(Error::Parse(format!(
        "{}: malformed {kind} in the delivery",
        file.name
    )))
}

/// Checks all metadata before anything is created or fetched; returns the total size.
pub(crate) fn check_delivery(delivery: &Delivery, https_only: bool) -> Result<u64> {
    borealis_core::check_package(&delivery.package)?;
    if delivery.files.is_empty() {
        return Err(Error::Parse("the delivery lists no files".into()));
    }
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for file in &delivery.files {
        check_name(&file.name)?;
        // Case-insensitively, because shared storage on Android is.
        if !seen.insert(file.name.to_lowercase()) {
            return Err(Error::Parse(format!(
                "{} is listed twice in the delivery",
                file.name
            )));
        }
        let https = file
            .url
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
        if https_only && !https {
            return Err(Error::Denied(format!(
                "{}: the download link is not https",
                file.name
            )));
        }
        if file.size == 0 {
            return Err(Error::Parse(format!(
                "{}: the delivery declares no size",
                file.name
            )));
        }
        check_hash(file, "sha256", &file.sha256, 64)?;
        check_hash(file, "sha1", &file.sha1, 40)?;
        total = total
            .checked_add(file.size)
            .ok_or_else(|| Error::Parse("the declared sizes are not plausible".into()))?;
    }
    Ok(total)
}

/// Keeps two downloads of the same version from writing the same files. Released on drop.
pub(crate) fn lock_dir(dir: &Path) -> Result<File> {
    let handle = File::open(dir).map_err(|e| io_at(dir, e))?;
    match handle.try_lock() {
        Err(TryLockError::WouldBlock) => Err(Error::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("another download is already writing to {}", dir.display()),
        ))),
        // Some file systems cannot lock a directory; carry on without the protection.
        Ok(()) | Err(TryLockError::Error(_)) => Ok(handle),
    }
}

pub(crate) fn free_space(dir: &Path) -> Option<u64> {
    let s = rustix::fs::statvfs(dir).ok()?;
    s.f_bavail.checked_mul(s.f_frsize)
}

/// `None` if nothing is there; an error for a symlink, directory or other special file.
pub(crate) fn regular_len(path: &Path) -> Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(Some(m.len())),
        Ok(_) => Err(Error::Denied(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_at(path, e)),
    }
}

fn open_nofollow(path: &Path, options: &mut OpenOptions) -> Result<File> {
    let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32;
    let file = options
        .custom_flags(flags)
        .open(path)
        .map_err(|e| io_at(path, e))?;
    if !file.metadata().map_err(|e| io_at(path, e))?.is_file() {
        return Err(Error::Denied(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// Digests of the bytes seen so far.
pub(crate) struct Hashes {
    sha256: Sha256,
    /// Only computed when it is what the file will be checked against.
    sha1: Option<Sha1>,
}

/// A file whose content matched the delivery.
pub(crate) struct Verified {
    pub sha256: String,
    pub by: &'static str,
}

impl Hashes {
    fn new(file: &DeliveryFile) -> Self {
        let sha1 = (file.sha256.is_empty() && !file.sha1.is_empty()).then(Sha1::new);
        Self {
            sha256: Sha256::new(),
            sha1,
        }
    }
    fn update(&mut self, bytes: &[u8]) {
        self.sha256.update(bytes);
        if let Some(h) = &mut self.sha1 {
            h.update(bytes);
        }
    }
    fn verify(&self, file: &DeliveryFile) -> Result<Verified> {
        let sha256 = hex(&self.sha256.clone().finalize());
        let (by, want, got) = match &self.sha1 {
            Some(h) => ("sha1", &file.sha1, hex(&h.clone().finalize())),
            None if !file.sha256.is_empty() => ("sha256", &file.sha256, sha256.clone()),
            None => {
                return Ok(Verified {
                    sha256,
                    by: "size_only",
                })
            }
        };
        if !want.eq_ignore_ascii_case(&got) {
            let name = &file.name;
            return Err(Error::Integrity(format!(
                "{name}: {by} is {got}, expected {want}"
            )));
        }
        Ok(Verified { sha256, by })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Feeds the file to `sink` through one fixed buffer; `sink` may abort with an error.
fn read_all(path: &Path, file: &mut File, mut sink: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let mut buf = vec![0; CHUNK];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => sink(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_at(path, e)),
        }
    }
}

/// Re-checks a finished file. `None` means it is absent or wrong and has to be fetched.
pub(crate) fn verify_finished(
    path: &Path,
    file: &DeliveryFile,
    keep_going: impl Fn() -> Result<()>,
) -> Result<Option<Verified>> {
    if regular_len(path)? != Some(file.size) {
        return Ok(None);
    }
    let mut handle = open_nofollow(path, OpenOptions::new().read(true))?;
    let (mut hashes, mut len) = (Hashes::new(file), 0u64);
    read_all(path, &mut handle, |bytes| {
        hashes.update(bytes);
        len += bytes.len() as u64;
        keep_going()
    })?;
    Ok(if len == file.size {
        hashes.verify(file).ok()
    } else {
        None
    })
}

pub(crate) fn part_path(dest: &Path) -> PathBuf {
    let mut p = dest.as_os_str().to_owned();
    p.push(PART);
    p.into()
}

/// The `.part` file of one download, positioned after the `pos` bytes that are already hashed.
pub(crate) struct Partial {
    path: PathBuf,
    file: File,
    hashes: Hashes,
    pub pos: u64,
}

impl Partial {
    /// Opens or creates the partial file and re-hashes what an earlier run left in it.
    pub fn open(
        dest: &Path,
        want: &DeliveryFile,
        mut on_pos: impl FnMut(u64) -> Result<()>,
    ) -> Result<Self> {
        let path = part_path(dest);
        let len = regular_len(&path)?.unwrap_or(0);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let file = open_nofollow(&path, &mut options)?;
        let mut part = Self {
            path,
            file,
            hashes: Hashes::new(want),
            pos: 0,
        };
        if len > want.size {
            part.reset(want)?;
        }
        let Self {
            path,
            file,
            hashes,
            pos,
        } = &mut part;
        read_all(path, file, |bytes| {
            hashes.update(bytes);
            *pos += bytes.len() as u64;
            on_pos(*pos)
        })?;
        Ok(part)
    }

    /// Drops everything received so far.
    pub fn reset(&mut self, want: &DeliveryFile) -> Result<()> {
        self.file.set_len(0).map_err(|e| io_at(&self.path, e))?;
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| io_at(&self.path, e))?;
        self.hashes = Hashes::new(want);
        self.pos = 0;
        Ok(())
    }

    pub fn append(&mut self, bytes: &[u8]) -> Result<()> {
        self.file
            .write_all(bytes)
            .map_err(|e| io_at(&self.path, e))?;
        self.hashes.update(bytes);
        self.pos += bytes.len() as u64;
        Ok(())
    }

    pub fn verify(&self, want: &DeliveryFile) -> Result<Verified> {
        if self.pos != want.size {
            let (name, size) = (&want.name, want.size);
            return Err(Error::Integrity(format!(
                "{name}: {} bytes, expected {size}",
                self.pos
            )));
        }
        self.hashes.verify(want)
    }

    /// Verifies, makes durable and renames into place, in that order.
    pub fn commit(&self, dest: &Path, want: &DeliveryFile) -> Result<Verified> {
        let verified = self.verify(want)?;
        self.file.sync_all().map_err(|e| io_at(&self.path, e))?;
        regular_len(dest)?;
        fs::rename(&self.path, dest).map_err(|e| io_at(dest, e))?;
        // Durability of the rename itself; not every file system supports it.
        if let Some(dir) = dest.parent().and_then(|d| File::open(d).ok()) {
            let _ = dir.sync_all();
        }
        Ok(verified)
    }

    pub fn delete(&self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use borealis_core::FileKind;

    fn file(name: &str) -> DeliveryFile {
        DeliveryFile {
            name: name.into(),
            kind: FileKind::Base,
            url: "https://example.test/a?sig=SECRET".into(),
            size: 1,
            sha1: String::new(),
            sha256: String::new(),
        }
    }
    fn delivery(files: Vec<DeliveryFile>) -> Delivery {
        Delivery {
            package: "org.example.app".into(),
            version_code: 7,
            files,
        }
    }
    fn check(files: Vec<DeliveryFile>) -> Result<u64> {
        check_delivery(&delivery(files), true)
    }

    #[test]
    fn names() {
        for ok in [
            "base.apk",
            "config.arm64_v8a.apk",
            "main.12.org.example.app.obb",
            "a b.apk",
        ] {
            assert!(check_name(ok).is_ok(), "{ok:?}");
        }
        let long = "a".repeat(241);
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "../a.apk",
            "a/b.apk",
            "/etc/passwd",
            "a\\b.apk",
            "a..apk",
            "a\0.apk",
            "a\n.apk",
            "a.apk.part",
            "a.apk.PART",
            &long,
        ] {
            assert!(matches!(check_name(bad), Err(Error::Parse(_))), "{bad:?}");
        }
    }

    #[test]
    fn delivery_metadata() {
        assert_eq!(check(vec![file("a.apk"), file("b.apk")]).unwrap(), 2);
        assert!(check(vec![]).is_err());
        assert!(check(vec![file("a.apk"), file("A.apk")]).is_err());

        let mut d = delivery(vec![file("a.apk")]);
        d.package = "../../etc".into();
        assert!(matches!(
            check_delivery(&d, true),
            Err(Error::InvalidInput(_))
        ));

        for url in [
            "http://example.test/a?sig=SECRET",
            "file:///etc/passwd",
            "https:/x",
            "é",
            "",
        ] {
            let e = check(vec![DeliveryFile {
                url: url.into(),
                ..file("a.apk")
            }])
            .unwrap_err();
            assert!(matches!(e, Error::Denied(_)), "{url}: {e}");
            assert!(!e.to_string().contains("SECRET"));
        }
        for bad in [
            DeliveryFile {
                size: 0,
                ..file("a.apk")
            },
            DeliveryFile {
                sha256: "abc".into(),
                ..file("a.apk")
            },
            DeliveryFile {
                sha256: "z".repeat(64),
                ..file("a.apk")
            },
            DeliveryFile {
                sha1: "a".repeat(39),
                ..file("a.apk")
            },
        ] {
            assert!(matches!(check(vec![bad]), Err(Error::Parse(_))));
        }
        let huge = |n| DeliveryFile {
            size: u64::MAX,
            ..file(n)
        };
        assert!(matches!(
            check(vec![huge("a.apk"), huge("b.apk")]),
            Err(Error::Parse(_))
        ));
    }

    #[test]
    fn directory_lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_dir(dir.path()).unwrap();
        assert!(matches!(lock_dir(dir.path()), Err(Error::Io(_))));
        drop(held);
        assert!(lock_dir(dir.path()).is_ok());
    }

    #[test]
    fn reports_free_space() {
        assert!(free_space(Path::new("/")).is_some());
    }
}
