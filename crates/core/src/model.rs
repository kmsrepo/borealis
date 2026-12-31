// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Locale {
    pub language: String,
    pub country: String,
}
impl Default for Locale {
    fn default() -> Self {
        Self {
            language: "en".into(),
            country: "US".into(),
        }
    }
}
impl Locale {
    /// Accepts `ko-KR`, `ko_KR`.
    pub fn parse(s: &str) -> Result<Self> {
        let bad = || Error::InvalidInput(format!("locale must look like en-US, got {s:?}"));
        let (l, c) = s.split_once(['-', '_']).ok_or_else(bad)?;
        let alpha = |p: &str, r: std::ops::RangeInclusive<usize>| {
            r.contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphabetic())
        };
        if !alpha(l, 2..=3) || !alpha(c, 2..=2) {
            return Err(bad());
        }
        Ok(Self {
            language: l.to_ascii_lowercase(),
            country: c.to_ascii_uppercase(),
        })
    }
    pub fn bcp47(&self) -> String {
        format!("{}-{}", self.language, self.country)
    }
    pub fn underscored(&self) -> String {
        format!("{}_{}", self.language, self.country)
    }
}

/// Validates an Android package name. Call before using one in a path, URL or adb argument.
pub fn check_package(name: &str) -> Result<&str> {
    let seg = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    if name.len() <= 255 && name.contains('.') && name.split('.').all(seg) {
        Ok(name)
    } else {
        Err(Error::InvalidInput(format!(
            "not a valid package name: {name:?}"
        )))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct App {
    pub package: String,
    pub title: String,
    pub developer: String,
    pub summary: String,
    pub description: String,
    pub category: String,
    pub version_name: String,
    pub version_code: u64,
    pub updated: String,
    pub changes: String,
    pub price: String,
    pub free: bool,
    pub offer_type: u32,
    pub contains_ads: bool,
    pub in_app_purchases: String,
    pub rating: f32,
    pub rating_count: u64,
    pub installs: u64,
    pub content_rating: String,
    pub min_sdk: u32,
    pub target_sdk: u32,
    pub download_size: u64,
    pub permissions: Vec<String>,
    /// SHA-256 of the signing certificates when Play supplies them, as Play encodes them.
    pub certificate_sha256: Vec<String>,
    pub icon_url: String,
    pub screenshots: Vec<String>,
    pub developer_website: String,
    pub developer_email: String,
    pub privacy_policy: String,
    pub url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppPage {
    pub title: String,
    pub apps: Vec<App>,
    /// Opaque; pass back to get the next page.
    pub next: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Category {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DataSafety {
    pub package: String,
    pub collected: Vec<DataSafetyItem>,
    pub shared: Vec<DataSafetyItem>,
    pub security_practices: Vec<String>,
    pub privacy_policy: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DataSafetyItem {
    pub category: String,
    pub data: String,
    pub purpose: String,
    pub optional: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Base,
    Split,
    Obb,
    AssetPack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryFile {
    /// Safe file name with no path separators, e.g. `base.apk`, `config.arm64_v8a.apk`.
    pub name: String,
    pub kind: FileKind,
    pub url: String,
    pub size: u64,
    /// Lower-case hex; empty when Play sent none.
    pub sha1: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delivery {
    pub package: String,
    pub version_code: u64,
    pub files: Vec<DeliveryFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub sdk: u32,
    pub abis: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledApp {
    pub package: String,
    pub version_code: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn package_names() {
        assert!(check_package("org.mozilla.firefox").is_ok());
        for bad in [
            "", "firefox", "a..b", "../x.y", "a.b;rm", "-s.b", "a.1b", "a.b/c", "a.b\n",
        ] {
            assert!(check_package(bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn locales() {
        assert_eq!(Locale::parse("ko_kr").unwrap().bcp47(), "ko-KR");
        assert!(Locale::parse("korean").is_err());
    }
}
