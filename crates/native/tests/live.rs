// SPDX-License-Identifier: GPL-3.0-or-later
//! Talks to Google Play: `cargo test -p borealis-native --test live -- --ignored --nocapture`.
//! The session cache lives in the target directory, so repeated runs do not check in again.
use borealis_core::{FileKind, Http, Locale};
use borealis_native::{NativeClient, Options, DEFAULT_DEVICE};
use std::path::Path;

const FIREFOX: &str = "org.mozilla.firefox";
const VLC: &str = "org.videolan.vlc";

fn client(http: &Http) -> NativeClient {
    let options = Options {
        device: DEFAULT_DEVICE.into(),
        locale: Locale::default(),
        extra_locales: Vec::new(),
        cache_dir: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("borealis-session")),
    };
    NativeClient::new(http.clone(), options).unwrap()
}

/// A ranged GET of a file's first bytes: the status, the bytes and the whole file's length.
fn first_bytes(http: &Http, url: &str) -> (u16, Vec<u8>, Option<u64>) {
    let request = http.agent().get(url).header("range", "bytes=0-15");
    let mut response = request.call().unwrap();
    let range = response.headers().get("content-range");
    let total = range.and_then(|range| range.to_str().ok()?.rsplit('/').next()?.parse().ok());
    let status = response.status().as_u16();
    let mut start = [0; 16];
    std::io::Read::read_exact(&mut response.body_mut().as_reader(), &mut start).unwrap();
    (status, start.to_vec(), total)
}

#[test]
#[ignore = "needs the network"]
fn details_and_delivery() {
    let http = Http::new();
    let client = client(&http);

    let packages = [FIREFOX, VLC, "org.example.no.such.app"].map(str::to_owned);
    let apps = client.details(&packages).unwrap();
    assert_eq!(
        apps.iter().map(|a| a.package.as_str()).collect::<Vec<_>>(),
        [FIREFOX, VLC]
    );
    for app in &apps {
        println!(
            "{} {:?} by {:?}: {} ({}), sdk {}..{}, {} bytes, {} permissions, {} installs, {}",
            app.package,
            app.title,
            app.developer,
            app.version_name,
            app.version_code,
            app.min_sdk,
            app.target_sdk,
            app.download_size,
            app.permissions.len(),
            app.installs,
            app.updated,
        );
        assert!(app.free && app.version_code > 0 && app.target_sdk > 0 && app.min_sdk > 0);
        assert!(!app.title.is_empty() && !app.developer.is_empty() && !app.icon_url.is_empty());
        assert!(!app.description.is_empty() && !app.permissions.is_empty());
        assert!(!app.certificate_sha256.is_empty() && !app.screenshots.is_empty());
    }

    let delivery = client.delivery(VLC, Some(apps[1].version_code)).unwrap();
    assert_eq!(delivery.version_code, apps[1].version_code);
    for file in &delivery.files {
        println!(
            "{} {:?} {} bytes, sha256 {}",
            file.name, file.kind, file.size, file.sha256
        );
        assert_eq!((file.sha1.len(), file.sha256.len()), (40, 64));
    }
    assert_eq!(
        delivery.files.iter().map(|f| f.size).sum::<u64>(),
        apps[1].download_size
    );

    assert_eq!(delivery.files[0].kind, FileKind::Base);
    for file in &delivery.files {
        let (status, start, total) = first_bytes(&http, &file.url);
        println!(
            "ranged GET of {}: HTTP {status}, starts with {:02x?}, {total:?} bytes in all",
            file.name,
            &start[..4]
        );
        assert_eq!((status, &start[..4]), (206, b"PK\x03\x04".as_slice()));
        assert_eq!(total, Some(file.size));
    }
}
