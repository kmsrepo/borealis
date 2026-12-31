// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi (api/internal/AnonymousDeliveryApi.kt, mapping/v2/DeliveryMapperV2.kt),
// Copyright Aurora OSS.
//! `/fdfe/delivery`: download URLs for one version of an app.
use crate::proto::v2::{AppDelivery, PlayResponse};
use crate::wire::{base64_decode, hex, Headers};
use crate::{decode, BASE_URL};
use borealis_core::{Delivery, DeliveryFile, Error, FileKind, Request, Result};
use std::collections::HashSet;

const MAX_NAME: usize = 120;

/// Names no installed version and no patch format, so Play offers whole files.
pub(crate) fn request(package: &str, version: u64, offer_type: u32, headers: Headers) -> Request {
    let query = vec![
        ("doc".into(), package.into()),
        ("vc".into(), version.to_string()),
        ("ot".into(), offer_type.to_string()),
    ];
    Request {
        url: format!("{BASE_URL}/fdfe/delivery"),
        query,
        headers,
        body: None,
    }
}

pub(crate) fn parse(package: &str, version: u64, bytes: &[u8]) -> Result<Delivery> {
    let response: PlayResponse = decode("delivery", bytes)?;
    let answer = response
        .payload
        .and_then(|p| p.delivery_response)
        .unwrap_or_default();
    match answer.status {
        1 => files(package, version, answer.app_delivery.unwrap_or_default()),
        2 => Err(Error::NotSupported(format!(
            "{package} is not offered here"
        ))),
        3 => Err(Error::NotPurchased(package.into())),
        7 => Err(Error::NotFound(format!(
            "{package} was removed from Google Play"
        ))),
        9 => Err(Error::NotSupported(format!("{package} is incompatible"))),
        status => Err(Error::Parse(format!(
            "delivery status {status} for {package}"
        ))),
    }
}

/// Every APK, split and expansion file Play lists, or an error naming the one that has no
/// uncompressed download. Left out on purpose: dex metadata, incremental-install signatures and
/// "nuggets", which only speed an installation up.
///
/// Install-time asset packs arrive among the splits, unmarked, and are installed like one, so
/// they are [`FileKind::Split`]. Packs an app fetches later are not part of a delivery.
fn files(package: &str, requested: u64, data: AppDelivery) -> Result<Delivery> {
    if data
        .encryption_params
        .is_some_and(|e| !e.encryption_key.is_empty())
    {
        return Err(Error::NotSupported(format!(
            "{package} is delivered encrypted"
        )));
    }
    let has_base = !data.download_url.is_empty() || data.file_patch.is_some();
    if !has_base && data.extra_files.is_empty() && data.split_delivery.is_empty() {
        return Err(Error::NotFound(format!(
            "Play returned no files for {package}"
        )));
    }
    let version = u64::try_from(data.served_version_code)
        .ok()
        .filter(|v| *v > 0);
    let version = version.unwrap_or(requested);

    let mut names = Names::default();
    let mut files = vec![file(
        names.apk("base").unwrap_or_default(),
        FileKind::Base,
        data.download_url,
        data.download_size,
        &data.sha1,
        &data.sha256_hash,
    )?];
    for extra in data.extra_files {
        let slot = match extra.file_type {
            0 => "main",
            1 => "patch",
            other => {
                return Err(Error::Parse(format!(
                    "{package}: unknown extra file type {other}"
                )))
            }
        };
        // Games look for the exact name, which carries the version that uploaded the file.
        let uploaded = u64::try_from(extra.version_code).ok().filter(|v| *v > 0);
        let name = format!("{slot}.{}.{package}.obb", uploaded.unwrap_or(version));
        if !names.claim(&name) {
            return Err(Error::Parse(format!(
                "{package}: two expansion files named {name}"
            )));
        }
        files.push(file(
            name,
            FileKind::Obb,
            extra.download_url,
            extra.size,
            &extra.sha1,
            "",
        )?);
    }
    for split in data.split_delivery {
        let name = names
            .apk(&split.name)
            .ok_or_else(|| Error::Parse(format!("{package}: a split APK has no name")))?;
        files.push(file(
            name,
            FileKind::Split,
            split.download_url,
            split.download_size,
            &split.sha1,
            &split.sha256,
        )?);
    }
    Ok(Delivery {
        package: package.into(),
        version_code: version,
        files,
    })
}

fn file(
    name: String,
    kind: FileKind,
    url: String,
    size: i64,
    sha1: &str,
    sha256: &str,
) -> Result<DeliveryFile> {
    if !url.starts_with("https://") {
        let why = if url.is_empty() {
            "no uncompressed download"
        } else {
            "an insecure URL"
        };
        return Err(Error::Parse(format!("Play offers {why} for {name}")));
    }
    // Downloads are checked against the size, so one Play left out (0) is as bad as a wrong one.
    let size = u64::try_from(size)
        .ok()
        .filter(|size| *size > 0)
        .ok_or_else(|| Error::Parse(format!("Play sent no usable size for {name}")))?;
    let hash = |value: &str, len: usize| match base64_decode(value) {
        Some(bytes) if bytes.is_empty() || bytes.len() == len => Ok(hex(&bytes)),
        _ => Err(Error::Parse(format!(
            "Play sent a malformed hash for {name}"
        ))),
    };
    let (sha1, sha256) = (hash(sha1, 20)?, hash(sha256, 32)?);
    Ok(DeliveryFile {
        name,
        kind,
        url,
        size,
        sha1,
        sha256,
    })
}

/// The names used so far in one delivery, compared as a case-insensitive file system would.
#[derive(Default)]
struct Names(HashSet<String>);

impl Names {
    fn claim(&mut self, name: &str) -> bool {
        self.0.insert(name.to_ascii_lowercase())
    }

    /// A safe, unused `.apk` name for a split; `None` if nothing usable is left of `raw`. The
    /// split's real name is in its manifest, so changing the file's does not matter.
    fn apk(&mut self, raw: &str) -> Option<String> {
        let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        let mut stem: String = raw
            .chars()
            .take(MAX_NAME)
            .map(|c| if safe(c) { c } else { '_' })
            .collect();
        while stem.contains("..") {
            stem = stem.replace("..", ".");
        }
        let stem = stem.trim_start_matches(['.', '-']).trim_end_matches('.');
        if stem.is_empty() {
            return None;
        }
        let mut name = format!("{stem}.apk");
        let mut n = 1;
        while !self.claim(&name) {
            n += 1;
            name = format!("{stem}-{n}.apk");
        }
        Some(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::v2::{DeliveryResponse, FileMetadata, FilePatch, Payload, SplitDelivery};
    use crate::proto::v2::{DexMetadata, EncryptionParams};
    use prost::Message;

    const RECORDED: &[u8] = include_bytes!("../tests/fixtures/delivery-split.pb");
    const URL: &str = "https://play.example/signed-token";

    fn answer(status: i32, app_delivery: Option<AppDelivery>) -> Result<Delivery> {
        let response = PlayResponse {
            payload: Some(Payload {
                delivery_response: Some(DeliveryResponse {
                    status,
                    app_delivery,
                }),
                ..Default::default()
            }),
        };
        parse("com.foo", 42, &response.encode_to_vec())
    }

    fn base() -> AppDelivery {
        AppDelivery {
            download_url: URL.into(),
            download_size: 1000,
            ..Default::default()
        }
    }

    fn split(name: &str) -> SplitDelivery {
        SplitDelivery {
            name: name.into(),
            download_url: URL.into(),
            download_size: 30,
            ..Default::default()
        }
    }

    fn obb(file_type: i32, version_code: i64) -> FileMetadata {
        FileMetadata {
            file_type,
            version_code,
            size: 20,
            download_url: URL.into(),
            ..Default::default()
        }
    }

    fn names(delivery: &Delivery) -> Vec<&str> {
        delivery.files.iter().map(|f| f.name.as_str()).collect()
    }

    #[test]
    fn the_recorded_split_delivery() {
        let delivery = parse("com.google.android.apps.maps", 1_068_797_714, RECORDED).unwrap();
        assert_eq!(delivery.version_code, 1_068_797_714);
        assert_eq!(
            names(&delivery),
            [
                "base.apk",
                "config.arm64_v8a.apk",
                "config.en.apk",
                "config.xxhdpi.apk"
            ]
        );
        let sizes: Vec<_> = delivery.files.iter().map(|f| f.size).collect();
        assert_eq!(sizes, [77_565_561, 42_452_650, 1_290_450, 1_471_307]);
        let base = &delivery.files[0];
        assert_eq!(base.kind, FileKind::Base);
        assert_eq!(base.sha1, "02d71c9ed0a54cd969f84284dd399c11eb38cf08");
        assert_eq!(
            base.sha256,
            "3de43eed087dbb01908bd71af574e587d9a1db256819c512d11ce5146c91cabf"
        );
        assert!(delivery.files[1..]
            .iter()
            .all(|f| f.kind == FileKind::Split));
        assert!(delivery
            .files
            .iter()
            .all(|f| f.sha1.len() == 40 && f.sha256.len() == 64));
    }

    /// DeliveryMapperTest: an expansion file keeps the version that uploaded it.
    #[test]
    fn expansion_files_have_the_names_games_look_for() {
        let mut data = base();
        data.extra_files = vec![obb(0, 40), obb(1, 0)];
        data.split_delivery = vec![split("config.arm64_v8a")];
        let delivery = answer(1, Some(data.clone())).unwrap();
        assert_eq!(
            names(&delivery),
            [
                "base.apk",
                "main.40.com.foo.obb",
                "patch.42.com.foo.obb",
                "config.arm64_v8a.apk"
            ]
        );
        assert_eq!(delivery.files[2].kind, FileKind::Obb);

        data.served_version_code = 43;
        let delivery = answer(1, Some(data)).unwrap();
        assert_eq!(
            (delivery.version_code, names(&delivery)[2]),
            (43, "patch.43.com.foo.obb")
        );
    }

    #[test]
    fn delivery_statuses() {
        assert!(matches!(answer(2, None), Err(Error::NotSupported(_))));
        assert!(matches!(answer(3, None), Err(Error::NotPurchased(_))));
        assert!(matches!(answer(7, None), Err(Error::NotFound(_))));
        assert!(matches!(answer(9, None), Err(Error::NotSupported(_))));
        assert!(matches!(answer(5, None), Err(Error::Parse(_))));
        assert!(matches!(answer(1, None), Err(Error::NotFound(_))));
        assert!(matches!(parse("com.foo", 42, &[]), Err(Error::Parse(_))));
        assert!(matches!(
            parse("com.foo", 42, b"<html>"),
            Err(Error::Parse(_))
        ));
    }

    #[test]
    fn a_file_that_cannot_be_represented_fails_the_delivery() {
        let patch = FilePatch {
            download_url: URL.into(),
            ..Default::default()
        };
        let encrypted = EncryptionParams {
            encryption_key: "k".into(),
            ..Default::default()
        };
        let mut cases = vec![
            AppDelivery {
                download_url: String::new(),
                file_patch: Some(patch),
                ..base()
            },
            AppDelivery {
                split_delivery: vec![split("a")],
                ..Default::default()
            },
            AppDelivery {
                delta_download_url: URL.into(),
                download_url: String::new(),
                ..base()
            },
            AppDelivery {
                download_url: "http://play.example/signed-token".into(),
                ..base()
            },
            AppDelivery {
                download_size: -1,
                ..base()
            },
            AppDelivery {
                sha1: "Zm9v*mFy".into(),
                ..base()
            },
            AppDelivery {
                sha256_hash: "AQID".into(),
                ..base()
            },
            AppDelivery {
                encryption_params: Some(encrypted),
                ..base()
            },
            AppDelivery {
                extra_files: vec![obb(4, 1)],
                ..base()
            },
            AppDelivery {
                extra_files: vec![obb(0, 1), obb(0, 1)],
                ..base()
            },
            AppDelivery {
                split_delivery: vec![split("")],
                ..base()
            },
        ];
        let compressed_only = SplitDelivery {
            download_url: String::new(),
            delta_download_url: URL.into(),
            ..split("a")
        };
        cases.push(AppDelivery {
            split_delivery: vec![compressed_only],
            ..base()
        });
        for (i, data) in cases.into_iter().enumerate() {
            let error = answer(1, Some(data))
                .err()
                .unwrap_or_else(|| panic!("case {i} passed"));
            assert!(
                !error.to_string().contains("signed-token"),
                "case {i}: {error}"
            );
        }
    }

    #[test]
    fn a_file_without_a_size_is_named_in_the_error() {
        let sizeless = |name: &str| SplitDelivery {
            download_size: 0,
            ..split(name)
        };
        let obb = FileMetadata {
            size: 0,
            ..obb(0, 40)
        };
        let mut data = vec![(base(), "base.apk"), (base(), "main.40.com.foo.obb")];
        data.push((base(), "config.en.apk"));
        data[0].0.download_size = 0;
        data[1].0.extra_files = vec![obb];
        data[2].0.split_delivery = vec![split("config.xxhdpi"), sizeless("config.en")];
        for (data, name) in data {
            let error = answer(1, Some(data)).err().unwrap();
            assert!(matches!(error, Error::Parse(_)), "{error}");
            assert!(error.to_string().contains(name), "{error}");
        }
    }

    /// Dex metadata only lets the installer precompile, so it is not a missing file.
    #[test]
    fn install_accelerators_are_not_files() {
        let dex_metadata = Some(DexMetadata {
            download_url: URL.into(),
            ..Default::default()
        });
        let delivery = answer(
            1,
            Some(AppDelivery {
                dex_metadata,
                ..base()
            }),
        )
        .unwrap();
        assert_eq!(names(&delivery), ["base.apk"]);
    }

    #[test]
    fn server_names_become_safe_and_unique() {
        let raw = [
            "config.en",
            "config.en",
            "CONFIG.EN",
            "base",
            "../../etc/passwd",
            "..\\..\\x",
            ".hidden",
            "-rf",
            "a....b.",
            "a\0b\n:*?",
            "한글",
        ];
        let data = AppDelivery {
            split_delivery: raw.map(split).to_vec(),
            ..base()
        };
        let delivery = answer(1, Some(data)).unwrap();
        assert_eq!(
            names(&delivery)[1..],
            [
                "config.en.apk",
                "config.en-2.apk",
                "CONFIG.EN-3.apk",
                "base-2.apk",
                "_._etc_passwd.apk",
                "_._x.apk",
                "hidden.apk",
                "rf.apk",
                "a.b.apk",
                "a_b____.apk",
                "__.apk",
            ]
        );
        let mut names = Names::default();
        assert!(names.apk(&"x".repeat(10_000)).unwrap().len() < 200);
        for empty in ["", ".", "...", "-.-"] {
            assert_eq!(names.apk(empty), None, "{empty:?}");
        }
    }
}
