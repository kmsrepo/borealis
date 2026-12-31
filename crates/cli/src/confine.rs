// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps the MCP download tools inside the download root chosen by the user.
use borealis_core::{check_package, Delivery, Error, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

const MAX_LEN: usize = 200;
const MAX_DEPTH: usize = 8;

/// Creates `<root>/<sub>` and returns its real path. `sub` comes from a model, so it may only
/// name plain directories; nothing on the way down may be a symlink.
pub fn subdirectory(root: &Path, sub: Option<&str>) -> Result<PathBuf> {
    let names = match sub {
        Some(sub) => components(sub)?,
        None => Vec::new(),
    };
    fs::create_dir_all(root)?;
    let root = root.canonicalize()?;
    let mut dir = root.clone();
    for name in names {
        dir.push(name);
        match fs::create_dir(&dir) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
            _ => plain(&dir, true)?,
        }
    }
    // Belt and braces: the walk above should already guarantee this.
    if !dir.canonicalize()?.starts_with(&root) {
        return Err(outside(&dir));
    }
    Ok(dir)
}

/// Rejects symlinks planted where the downloader is about to write.
pub fn check_targets(dir: &Path, delivery: &Delivery) -> Result<()> {
    let mut target = dir.join(check_package(&delivery.package)?);
    plain(&target, true)?;
    target.push(delivery.version_code.to_string());
    plain(&target, true)?;
    for file in &delivery.files {
        if components(&file.name)?.len() != 1 {
            return Err(Error::Denied(format!(
                "unsafe file name from Play: {:?}",
                file.name
            )));
        }
        plain(&target.join(&file.name), false)?;
    }
    Ok(())
}

fn components(sub: &str) -> Result<Vec<&str>> {
    let bad = |why: &str| {
        Err(Error::Denied(format!("subdirectory {sub:?} {why}; name a directory inside the download root, such as \"tools/browsers\"")))
    };
    if sub.is_empty() || sub.len() > MAX_LEN {
        return bad("is empty or too long");
    }
    if sub.contains('\\') || sub.chars().any(char::is_control) {
        return bad("contains a backslash or control character");
    }
    let mut names = Vec::new();
    for part in Path::new(sub).components() {
        match part {
            Component::Normal(name) => names.extend(name.to_str()),
            _ => return bad("is absolute or contains \".\" or \"..\""),
        }
    }
    if names.is_empty() || names.len() > MAX_DEPTH {
        return bad("has too many levels");
    }
    Ok(names)
}

/// A missing path is fine; an existing one must be a real directory or a real file.
fn plain(path: &Path, dir: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(meta) if meta.file_type().is_symlink() => Err(outside(path)),
        Ok(meta) if meta.is_dir() != dir => {
            Err(Error::Denied(format!("{} is in the way", path.display())))
        }
        Ok(_) => Ok(()),
    }
}

fn outside(path: &Path) -> Error {
    Error::Denied(format!(
        "{} is a symlink or leaves the download root",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{delivery, TempDir};
    use std::os::unix::fs::symlink;

    #[test]
    fn names_only_plain_directories() {
        let t = TempDir::new();
        let root = t.path().join("root");
        assert_eq!(
            subdirectory(&root, None).unwrap(),
            root.canonicalize().unwrap()
        );
        let sub = subdirectory(&root, Some("a/b c")).unwrap();
        assert!(sub.ends_with("root/a/b c") && sub.is_dir());
        assert!(
            subdirectory(&root, Some("a/b c")).is_ok(),
            "existing directories are reused"
        );
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "a/../../x",
            "a/..",
            "./a",
            "/etc",
            "/",
            "a\\..\\b",
            "a\0b",
            "a\nb",
            "1/2/3/4/5/6/7/8/9",
        ] {
            let err = subdirectory(&root, Some(bad)).unwrap_err();
            assert_eq!(err.code(), "denied", "{bad:?}: {err}");
        }
        assert!(subdirectory(&root, Some(&"x".repeat(MAX_LEN + 1))).is_err());
        let left: Vec<_> = fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["root"], "nothing was created outside the root");
    }

    #[test]
    fn rejects_symlinks() {
        let t = TempDir::new();
        let (root, out) = (t.path().join("root"), t.path().join("out"));
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir(&out).unwrap();
        symlink(&out, root.join("link")).unwrap();
        symlink(root.join("real"), root.join("inner")).unwrap();
        fs::write(root.join("file"), "").unwrap();
        for bad in ["link", "link/x", "inner", "file"] {
            assert_eq!(
                subdirectory(&root, Some(bad)).unwrap_err().code(),
                "denied",
                "{bad}"
            );
        }
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
        // A root that is itself a symlink was chosen by the user and is resolved once.
        symlink(&root, t.path().join("alias")).unwrap();
        assert!(subdirectory(&t.path().join("alias"), Some("real")).is_ok());
    }

    #[test]
    fn rejects_symlinked_targets() {
        let t = TempDir::new();
        let root = subdirectory(&t.path().join("root"), None).unwrap();
        let d = delivery("org.example.app", 7);
        assert!(check_targets(&root, &d).is_ok(), "nothing there yet");
        symlink(t.path(), root.join("org.example.app")).unwrap();
        assert!(check_targets(&root, &d).is_err());
        fs::remove_file(root.join("org.example.app")).unwrap();
        fs::create_dir_all(root.join("org.example.app/7")).unwrap();
        assert!(check_targets(&root, &d).is_ok());
        symlink(
            t.path().join("victim"),
            root.join("org.example.app/7/base.apk"),
        )
        .unwrap();
        assert!(
            check_targets(&root, &d).is_err(),
            "dangling links count too"
        );
        let mut evil = delivery("org.example.other", 1);
        evil.files[0].name = "../../x.apk".into();
        assert!(check_targets(&root, &evil).is_err());
    }
}
