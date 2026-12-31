// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi (device/DeviceRegistry.kt, DeviceProfile.kt), Copyright Aurora OSS.
//! Device profiles: the configuration every request describes. Never this machine's own.
use borealis_core::{DeviceInfo, Error, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

/// Google Pixel 9a: arm64, Android 15. The profile the library's fixtures were recorded with.
pub const DEFAULT_DEVICE: &str = "px_9a";

const MAX_PROFILE_BYTES: u64 = 1024 * 1024;

macro_rules! bundled {
    ($($id:literal),* $(,)?) => {
        &[$(($id, include_str!(concat!("../devices/", $id, ".properties")))),*]
    };
}

const BUNDLED: &[(&str, &str)] = bundled![
    "acer_googlebook_14_moonstone",
    "asus_googlebook_14_lapis",
    "bravia_vu2",
    "dell_xps_googlebook_mica",
    "google_kiwi_x86_64",
    "hp_googlebook_14_quartz",
    "hw_mate20",
    "lenovo_googlebook_15_ruby",
    "mi_a1",
    "nk_drx",
    "nothing_p1",
    "op_8_pro",
    "oppo_r17",
    "poco_f1",
    "px_9_fold",
    "px_9a",
    "px_tablet",
    "rm_5_pro",
    "rm_5i",
    "rm_7",
    "rm_note_12_4g",
    "sm_a13_5g",
    "sm_f34_5g",
    "sm_j5_prime",
    "sm_s20_plus",
    "sm_s25u",
    "xm_11a",
    "xp_5_dual",
];

const REQUIRED: &[&str] = &[
    "UserReadableName",
    "Build.HARDWARE",
    "Build.RADIO",
    "Build.BOOTLOADER",
    "Build.FINGERPRINT",
    "Build.ID",
    "Build.BRAND",
    "Build.DEVICE",
    "Build.VERSION.SDK_INT",
    "Build.VERSION.RELEASE",
    "Build.MODEL",
    "Build.MANUFACTURER",
    "Build.PRODUCT",
    "TouchScreen",
    "Keyboard",
    "Navigation",
    "ScreenLayout",
    "HasHardKeyboard",
    "HasFiveWayNavigation",
    "GL.Version",
    "GSF.version",
    "Vending.version",
    "Vending.versionString",
    "Screen.Density",
    "Screen.Width",
    "Screen.Height",
    "Platforms",
    "SharedLibraries",
    "Features",
    "Locales",
    "CellOperator",
    "SimOperator",
    "Roaming",
    "Client",
    "TimeZone",
    "GL.Extensions",
];

/// Numeric when present; [`REQUIRED`] decides which must be present.
const NUMERIC: &[&str] = &[
    "Build.VERSION.SDK_INT",
    "GSF.version",
    "Vending.version",
    "Vending.versionCode",
    "TouchScreen",
    "Keyboard",
    "Navigation",
    "ScreenLayout",
    "GL.Version",
    "Screen.Density",
    "Screen.Width",
    "Screen.Height",
    "LowRamDevice",
    "MaxNumOfCPUCores",
];

/// A validated device configuration.
pub(crate) struct Profile {
    id: String,
    props: BTreeMap<String, String>,
}

impl Profile {
    /// `device` is a built-in id, else a path to a `.properties` file.
    pub fn load(device: &str) -> Result<Self> {
        if let Some((id, text)) = BUNDLED.iter().find(|(id, _)| *id == device) {
            return Self::parse(id, text);
        }
        let path = Path::new(device);
        if path.extension().is_none_or(|e| e != "properties") {
            let ids: Vec<_> = BUNDLED.iter().map(|(id, _)| *id).collect();
            return Err(Error::InvalidInput(format!(
                "unknown device {device:?}; use a .properties file or one of: {}",
                ids.join(", ")
            )));
        }
        if std::fs::metadata(path)?.len() > MAX_PROFILE_BYTES {
            return Err(Error::InvalidInput(format!(
                "device profile {device:?} is too large"
            )));
        }
        let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        Self::parse(&id, &text)
    }

    /// Messages name the offending keys only: the text may not be a profile at all.
    fn parse(id: &str, text: &str) -> Result<Self> {
        let props = parse_properties(text);
        let value = |key: &str| props.get(key).map(String::as_str);
        let bad = |what: &str, keys: Vec<&str>| {
            if keys.is_empty() {
                return Ok(());
            }
            Err(Error::InvalidInput(format!(
                "device profile {id:?} {what}: {}",
                keys.join(", ")
            )))
        };
        let pick = |keys: &[&'static str], fails: &dyn Fn(Option<&str>) -> bool| -> Vec<&str> {
            keys.iter().copied().filter(|k| fails(value(k))).collect()
        };
        bad(
            "is missing",
            pick(REQUIRED, &|v| v.is_none_or(|v| v.trim().is_empty())),
        )?;
        bad(
            "has a non-numeric value for",
            pick(NUMERIC, &|v| v.is_some_and(|v| v.parse::<i32>().is_err())),
        )?;
        bad(
            "has a non-numeric value for",
            pick(&["TotalMemoryBytes"], &|v| {
                v.is_some_and(|v| v.parse::<i64>().is_err())
            }),
        )?;
        // Values end up in HTTP headers.
        bad("has a control character in", {
            let ctl = props
                .iter()
                .filter(|(_, v)| v.chars().any(char::is_control));
            ctl.map(|(k, _)| k.as_str()).collect()
        })?;
        Ok(Self {
            id: id.to_owned(),
            props,
        })
    }

    pub fn get(&self, key: &str) -> &str {
        self.props.get(key).map_or("", String::as_str)
    }

    pub fn int(&self, key: &str) -> i32 {
        self.get(key).parse().unwrap_or(0)
    }

    pub fn flag(&self, key: &str) -> bool {
        self.get(key).eq_ignore_ascii_case("true")
    }

    pub fn list(&self, key: &str) -> Vec<String> {
        self.get(key)
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// SHA-256 over every property, so changing any of them starts a new session.
    pub fn fingerprint(&self) -> String {
        let lines: Vec<_> = self.props.iter().map(|(k, v)| format!("{k}={v}")).collect();
        crate::wire::hex(&Sha256::digest(lines.join("\n")))
    }

    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            id: self.id.clone(),
            name: self.get("UserReadableName").to_owned(),
            sdk: u32::try_from(self.int("Build.VERSION.SDK_INT")).unwrap_or(0),
            abis: self.list("Platforms"),
        }
    }
}

/// Every built-in profile, sorted by name. [`DEFAULT_DEVICE`] is one of them.
pub fn devices() -> Vec<DeviceInfo> {
    let mut all: Vec<_> = BUNDLED
        .iter()
        .filter_map(|(id, text)| Profile::parse(id, text).ok())
        .map(|p| p.info())
        .collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

/// The `java.util.Properties` text format.
fn parse_properties(text: &str) -> BTreeMap<String, String> {
    let mut props = BTreeMap::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let mut logical = line.trim_start().to_owned();
        if logical.is_empty() || logical.starts_with(['#', '!']) {
            continue;
        }
        // An odd number of trailing backslashes continues the line.
        while (logical.len() - logical.trim_end_matches('\\').len()) % 2 == 1 {
            logical.pop();
            match lines.next() {
                Some(more) => logical.push_str(more.trim_start()),
                None => break,
            }
        }
        let (key, value) = split_property(&logical);
        props.insert(unescape(key), unescape(value));
    }
    props
}

/// Splits at the first unescaped `=`, `:` or white space.
fn split_property(line: &str) -> (&str, &str) {
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if matches!(c, '=' | ':') || c.is_ascii_whitespace() {
            let rest = line[i..].trim_start();
            return (
                &line[..i],
                rest.strip_prefix(['=', ':']).unwrap_or(rest).trim_start(),
            );
        }
    }
    (line, "")
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('f') => out.push('\u{c}'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                let code = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32);
                out.push(code.unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_text() -> &'static str {
        BUNDLED
            .iter()
            .find(|(id, _)| *id == DEFAULT_DEVICE)
            .unwrap()
            .1
    }

    #[test]
    fn every_bundled_profile_parses_and_the_list_is_sorted() {
        let all = devices();
        assert_eq!(all.len(), 28);
        assert!(all.windows(2).all(|w| w[0].name <= w[1].name));
        assert!(all.iter().all(|d| d.sdk > 0 && !d.abis.is_empty()));
        let default = all.iter().find(|d| d.id == DEFAULT_DEVICE).unwrap();
        assert_eq!(
            (default.name.as_str(), default.sdk),
            ("Google Pixel 9a", 35)
        );
        assert_eq!(default.abis, ["arm64-v8a"]);
    }

    #[test]
    fn unknown_ids_and_missing_files_are_errors() {
        for bad in ["", "no_such_device", "../../../etc/passwd"] {
            assert!(
                matches!(Profile::load(bad), Err(Error::InvalidInput(_))),
                "{bad:?}"
            );
        }
        assert!(matches!(
            Profile::load("/no/such/file.properties"),
            Err(Error::Io(_))
        ));
    }

    #[test]
    fn a_file_profile_equals_the_bundled_one() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/devices/px_9a.properties");
        let (file, bundled) = (
            Profile::load(path).unwrap(),
            Profile::load("px_9a").unwrap(),
        );
        assert_eq!(file.id, "px_9a");
        assert_eq!(file.fingerprint(), bundled.fingerprint());
        assert_eq!(
            bundled.get("Build.FINGERPRINT"),
            "google/tegu/tegu:15/BD4A.250405.003/13238919:user/release-keys"
        );
    }

    #[test]
    fn the_fingerprint_covers_every_property() {
        let base = Profile::parse("a", default_text()).unwrap().fingerprint();
        assert_eq!(base.len(), 64);
        let tweaked = format!("{}\nTimeZone=UTC+1\n", default_text());
        assert_ne!(base, Profile::parse("a", &tweaked).unwrap().fingerprint());
        assert_ne!(base, Profile::load("sm_s25u").unwrap().fingerprint());
    }

    #[test]
    fn errors_name_every_bad_key_but_no_value() {
        let message = |extra: &str| {
            let text = format!("{}\n{extra}\n", default_text());
            Profile::parse("bad", &text).err().unwrap().to_string()
        };
        let missing = message("Build.ID=\nGSF.version= ");
        assert!(
            missing.contains("Build.ID") && missing.contains("GSF.version"),
            "{missing}"
        );
        let number = message("Build.VERSION.SDK_INT=secret");
        assert!(number.contains("Build.VERSION.SDK_INT") && !number.contains("secret"));
        assert!(message("Build.MODEL=a\\r\\nX-Evil: 1").contains("Build.MODEL"));
    }

    #[test]
    fn java_properties_syntax() {
        let p = parse_properties(
            "# c\n! c\n a = b\nc:d\ne f\ng\\:h=i\\=j\nk=one,\\\n   two\nl=\\u0041\\\\\nm\nn=x=y",
        );
        let get = |k: &str| p.get(k).unwrap().as_str();
        assert_eq!((get("a"), get("c"), get("e")), ("b", "d", "f"));
        assert_eq!((get("g:h"), get("k"), get("l")), ("i=j", "one,two", "A\\"));
        assert_eq!((get("m"), get("n")), ("", "x=y"));
        assert_eq!(p.len(), 8);
    }
}
