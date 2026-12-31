// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi (net/PsRhSigner.kt, AnonymousHeaders.kt, ItemFieldMask.kt, DfeSigner.kt,
// device/UserAgents.kt, internal/GzipBase64.kt), Copyright Aurora OSS.
//! What the anonymous lane puts in request headers, and the encodings it shares with responses.
use crate::device::Profile;
use crate::proto::v2::{self, FieldMask, RequestHeader, StringWrapper, Timestamp};
use crate::session::Session;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use borealis_core::Locale;
use flate2::{write::GzEncoder, Compression};
use prost::Message;
use std::hash::{BuildHasher, RandomState};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) type Headers = Vec<(String, String)>;

/// Sent by Play's client for a profile without `Vending.versionCode`; no bundled one has it.
const DEFAULT_VENDING_VERSION_CODE: i32 = 82_201_710;

pub(crate) fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Play mixes the URL-safe and the standard alphabet, with and without padding.
pub(crate) fn base64_decode(value: &str) -> Option<Vec<u8>> {
    let url_safe = value
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_");
    URL_SAFE_NO_PAD.decode(url_safe).ok()
}

fn gzip_base64(message: &impl Message) -> String {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    // Writing to a Vec cannot fail.
    let _ = gz.write_all(&message.encode_to_vec());
    URL_SAFE_NO_PAD.encode(gz.finish().unwrap_or_default())
}

pub(crate) fn play_user_agent(device: &Profile) -> String {
    format!(
        "Android-Finsky/{} (api=3,versionCode={},sdk={},device={},hardware={},product={},\
         platformVersionRelease={},model={},buildId={},isWideScreen=0,supportedAbis={})",
        device.get("Vending.versionString"),
        device.get("Vending.version"),
        device.get("Build.VERSION.SDK_INT"),
        device.get("Build.DEVICE"),
        device.get("Build.HARDWARE"),
        device.get("Build.PRODUCT"),
        device.get("Build.VERSION.RELEASE"),
        device.get("Build.MODEL"),
        device.get("Build.ID"),
        device.list("Platforms").join(";"),
    )
}

/// getItems and delivery expect this one, not [`play_user_agent`].
fn dalvik_user_agent(device: &Profile) -> String {
    format!(
        "Dalvik/2.1.0 (Linux; U; Android {}; {} {} Build/{})",
        device.get("Build.VERSION.SDK_INT"),
        device.get("Build.BRAND"),
        device.get("Build.MODEL"),
        device.get("Build.ID"),
    )
}

/// Headers of getItems and delivery. `extra` locales only add language splits to a delivery;
/// metadata stays in `locale`.
pub(crate) fn anonymous_headers(
    device: &Profile,
    locale: &Locale,
    extra: &[Locale],
    session: &Session,
) -> Headers {
    let mut languages = vec![locale.bcp47()];
    for tag in extra.iter().map(Locale::bcp47) {
        if !languages.contains(&tag) {
            languages.push(tag);
        }
    }
    vec![
        ("user-agent".into(), dalvik_user_agent(device)),
        ("accept-language".into(), locale.bcp47()),
        ("x-dfe-userlanguages".into(), languages.join(",")),
        ("x-ps-rh".into(), ps_rh(device, locale, session)),
    ]
}

/// The signed-in lane's header set, which uploadDeviceConfig wants even without an account.
pub(crate) fn dfe_headers(
    device: &Profile,
    locale: &Locale,
    gsf_id: u64,
    consistency_token: &str,
) -> Headers {
    let mut headers = vec![
        ("user-agent".into(), play_user_agent(device)),
        ("x-dfe-device-id".into(), format!("{gsf_id:x}")),
        ("accept-language".into(), locale.bcp47()),
        ("x-dfe-encoded-targets".into(), ENCODED_TARGETS.into()),
        ("x-dfe-phenotype".into(), PHENOTYPE.into()),
        ("x-dfe-client-id".into(), "am-android-google".into()),
        ("x-dfe-network-type".into(), "4".into()),
        ("x-dfe-content-filters".into(), String::new()),
        ("x-limit-ad-tracking-enabled".into(), "false".into()),
        ("x-ad-id".into(), String::new()),
        ("x-dfe-userlanguages".into(), locale.underscored()),
        ("x-dfe-request-params".into(), "timeoutMs=4000".into()),
        ("x-dfe-mccmnc".into(), device.get("SimOperator").into()),
    ];
    if !consistency_token.is_empty() {
        let token = consistency_token.to_owned();
        headers.push(("x-dfe-device-checkin-consistency-token".into(), token));
    }
    headers
}

/// `X-PS-RH`: the device identity that stands in for an account on the anonymous lane.
fn ps_rh(device: &Profile, locale: &Locale, session: &Session) -> String {
    let ms = now_ms();
    let now = Timestamp {
        seconds: ms / 1000,
        nanos: (ms % 1000) as u32 * 1_000_000,
    };
    let timestamps = v2::TimestampContainer {
        entry_wrapper: None,
        nested_timestamp: Some(v2::NestedTimestamp {
            wrapper: Some(v2::TimestampWrapper {
                timestamp: Some(now),
            }),
            timestamp: Some(now),
        }),
    };
    let country = v2::TimestampEntry {
        entry: locale.country.clone(),
        timestamp: Some(now),
    };
    let locality = v2::Locality {
        unknown1: Some(1),
        unknown2: Some(2),
        country_code: Some(String::new()),
        region: Some(country.clone()),
        country: Some(country),
        unknown3: Some(0),
    };
    let text = |key: &str| Some(device.get(key).to_owned());
    let vending = match device.int("Vending.versionCode") {
        0 => DEFAULT_VENDING_VERSION_CODE,
        code => code,
    };
    gzip_base64(&RequestHeader {
        encoded_timestamps: Some(StringWrapper {
            data: gzip_base64(&timestamps),
        }),
        triple: None,
        locality: Some(v2::LocalityWrapper {
            encoded_locality_proto: Some(gzip_base64(&locality)),
        }),
        unknown: Some(v2::IntWrapper { integer: Some(5) }),
        empty: Some(String::new()),
        languages: None,
        device_meta: Some(v2::DeviceMeta {
            android: Some(v2::AndroidVersionMeta {
                android_sdk: u32::try_from(device.int("Build.VERSION.SDK_INT")).ok(),
                build_number: text("Build.ID"),
                android_version: text("Build.VERSION.RELEASE"),
                unknown: u64::try_from(vending).ok(),
            }),
            unknown1: Some(v2::UnknownByte12 { bytes: None }),
            unknown2: Some(1),
        }),
        user_agent: Some(v2::UserAgent {
            device_name: text("Build.DEVICE"),
            device_hardware: text("Build.HARDWARE"),
            device_model_name: text("Build.MODEL"),
            finsky_version: Some(format!("Finsky/{}", device.get("Vending.versionString"))),
            device_product_name: text("Build.PRODUCT"),
            android_id: Some(session.gsf_id),
            build_fingerprint: text("Build.FINGERPRINT"),
        }),
        uuid: Some(v2::Uuid {
            uuid: Some(request_id()),
            unknown: Some(2),
        }),
    })
}

/// A version 4 UUID. It only tells requests apart, so the standard library's randomly seeded
/// hasher is random enough.
fn request_id() -> String {
    let bits = |n: u8| RandomState::new().hash_one(n);
    let (a, b) = (bits(0), bits(1));
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xfff,
        0x8000 | ((b >> 48) & 0x3fff),
        b & 0xffff_ffff_ffff,
    )
}

/// `x-dfe-item-field-mask`: the `RegionalMetadata` and `GenericMetadata` field numbers getItems
/// should fill, as two little-endian bit sets.
///
/// The standard alphabet matters: Play answers a URL-safe mask with HTTP 500. So does the choice
/// of bits: one Play does not know (`GenericMetadata` 121) makes it answer with no item at all.
pub(crate) fn field_mask(regional: &[u8], generic: &[u8]) -> String {
    let bits = |fields: &[u8]| {
        let len = fields
            .iter()
            .max()
            .map_or(0, |max| usize::from(max / 8) + 1);
        let mut set = vec![0u8; len];
        for field in fields {
            set[usize::from(field / 8)] |= 1 << (field % 8);
        }
        set
    };
    let mask = FieldMask {
        shared_fields: bits(regional),
        type_specific_fields: bits(generic),
    };
    STANDARD_NO_PAD.encode(mask.encode_to_vec())
}

// Experiment and phenotype blobs of a real Play client, sent verbatim by gplayapi.
#[rustfmt::skip]
const ENCODED_TARGETS: &str = "\
CAESN/qigQYC2AMBFfUbyA7SM5Ij/CvfBoIDgxHqGP8R3xzIBvoQtBKFDZ4HAY4FrwSVMasHBO0O2Q8akgYRAQECAQO7AQ\
EpKZ0CnwECAwRrAQYBr9PPAoK7sQMBAQMCBAkIDAgBAwEDBAICBAUZEgMEBAMLAQEBBQEBAcYBARYED+cBfS8CHQEKkAEM\
MxcBIQoUDwYHIjd3DQ4MFk0JWGYZEREYAQOLAYEBFDMIEYMBAgICAgICOxkCD18LGQKEAcgDBIQBAgGLARkYCy8oBTJlBC\
UocxQn0QUBDkkGxgNZQq0BZSbeAmIDgAEBOgGtAaMCDAOQAZ4BBIEBKUtQUYYBQscDDxPSARA1oAEHAWmnAsMB2wFyywGL\
Axol+wImlwOOA80CtwN26A0WjwJVbQEJPAH+BRDeAfkHK/ABASEBCSAaHQemAzkaRiu2Ad8BdXeiAwEBGBUBBN4LEIABK4\
gB2AFLfwECAdoENq0CkQGMBsIBiQEtiwGgA1zyAUQ4uwS8AwhsvgPyAcEDF27vApsBHaICGhl3GSKxAR8MC6cBAgItmQYG\
9QIeywLvAeYBDArLAh8HASI4ELICDVmVBgsY/gHWARtcAsMBpALiAdsBA7QBpAJmIArpByn0AyAKBwHTARIHAX8D+AMBcR\
IBBbEDmwUBMacCHAciNp0BAQF0OgQLJDuSAh54kwFSP0eeAQQ4M5EBQgMEmwFXywFo0gFyWwMcapQBBugBPUW2AVgBKmy3\
AR6PAbMBGQxrUJECvQR+8gFoWDsYgQNwRSczBRXQAgtRswEW0ALMAREYAUEBIG6yATYCRE8OxgER8gMBvQEDRkwLc8MBTw\
HZAUOnAXiiBakDIbYBNNcCIUmuArIBSakBrgFHKs0EgwV/G3AD0wE6LgECtQJ4xQFwFbUCjQPkBS6vAQqEAUZF3QIM9wEh\
CoYCQhXsBCyZArQDugIziALWAdIBlQHwBdUErQE6qQaSA4EEIvYBHir9AQVLmgMCApsCKAwHuwgrENsBAjNYswEVmgIt7Q\
JnN4wDEnta+wGfAcUBxgEtEFXQAQWdAUAeBcwBAQM7rAEJATJ0LENrdh73A6UBhAE+qwEeASxLZUMhDREuH0CGARbd7K0G\
lQo";
#[rustfmt::skip]
const PHENOTYPE: &str = "\
H4sIAAAAAAAAAB3OO3KjMAAA0KRNuWXukBkBQkAJ2MhgAZb5u2GCwQZbCH_EJ77QHmgvtDtbv-Z9_H63zXXU0NVPB1odly\
Gy7751Q3CitlPDvFd8lxhz3tpNmz7P92CFw73zdHU2Ie0Ad2kmR8lxhiErTFLt3RPGfJQHSDy7Clw10bg8kqf2owLokN4S\
ecJTLoSwBnzQSd652_MOf2d1vKBNVedzg4ciPoLz2mQ8efGAgYeLou-l-PXn_7Sna1MfhHuySxt-4esulEDp8Sbq54CPPK\
jpANW-lkU2IZ0F92LBI-ukCKSptqeq1eXU96LD9nZfhKHdtjSWwJqUm_2r6pMHOxk01saVanmNopjX3YxQafC4iC6T55aR\
bC8nTI98AF_kItIQAJb5EQxnKTO7TZDWnr01HVPxelb9A2OWX6poidMWl16K54kcu_jhXw-JSBQkVcD_fPsLSZu6joIBAA\
A";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEFAULT_DEVICE;
    use flate2::read::GzDecoder;
    use std::io::Read;

    fn gunzip<M: Message + Default>(value: &str) -> M {
        let mut raw = Vec::new();
        GzDecoder::new(&base64_decode(value).unwrap()[..])
            .read_to_end(&mut raw)
            .unwrap();
        M::decode(&raw[..]).unwrap()
    }

    fn header(gsf_id: u64) -> RequestHeader {
        let device = Profile::load(DEFAULT_DEVICE).unwrap();
        let session = Session {
            gsf_id,
            minted_at_ms: 0,
        };
        let headers = anonymous_headers(&device, &Locale::default(), &[], &session);
        gunzip(&headers.iter().find(|(k, _)| k == "x-ps-rh").unwrap().1)
    }

    #[test]
    fn ps_rh_describes_the_profile() {
        let header = header(0x3f00_0000_0000_0001);
        let agent = header.user_agent.unwrap();
        assert_eq!(agent.device_name(), "tegu");
        assert_eq!(agent.device_model_name(), "Pixel 9a");
        assert_eq!(
            agent.finsky_version(),
            "Finsky/45.8.21-31 [0] [PR] 747433787"
        );
        assert_eq!(agent.android_id(), 0x3f00_0000_0000_0001);
        let meta = header.device_meta.unwrap();
        assert_eq!(meta.unknown1.unwrap().bytes, None);
        assert_eq!(meta.unknown2, Some(1));
        let android = meta.android.unwrap();
        assert_eq!(
            (android.android_sdk(), android.android_version()),
            (35, "15")
        );
        assert_eq!(android.unknown(), 82_201_710);
    }

    #[test]
    fn ps_rh_keeps_its_presence_only_fields() {
        let header = header(1);
        assert_eq!(header.empty.as_deref(), Some(""));
        assert_eq!(header.unknown.unwrap().integer, Some(5));
        assert_eq!(header.uuid.unwrap().unknown, Some(2));

        let stamps: v2::TimestampContainer = gunzip(&header.encoded_timestamps.unwrap().data);
        assert!(stamps.entry_wrapper.is_none());
        let nested = stamps.nested_timestamp.unwrap();
        assert_eq!(nested.timestamp, nested.wrapper.unwrap().timestamp);
        assert!(nested.timestamp.unwrap().seconds > 1_700_000_000);

        let locality = header.locality.unwrap();
        let locality: v2::Locality = gunzip(locality.encoded_locality_proto());
        assert_eq!(locality.country_code.as_deref(), Some(""));
        assert_eq!(locality.unknown3, Some(0));
        assert_eq!(locality.region.unwrap().entry, "US");
        assert_eq!(locality.country.unwrap().entry, "US");
    }

    #[test]
    fn a_gsf_id_above_i64_max_survives() {
        assert_eq!(header(u64::MAX).user_agent.unwrap().android_id(), u64::MAX);
    }

    #[test]
    fn languages_and_user_agent() {
        let device = Profile::load(DEFAULT_DEVICE).unwrap();
        let session = Session {
            gsf_id: 1,
            minted_at_ms: 0,
        };
        let extra = ["de-DE", "en-US", "ko-KR"].map(|l| Locale::parse(l).unwrap());
        let headers = anonymous_headers(&device, &Locale::default(), &extra, &session);
        let get = |k: &str| headers.iter().find(|(n, _)| n == k).unwrap().1.as_str();
        assert_eq!(get("x-dfe-userlanguages"), "en-US,de-DE,ko-KR");
        assert_eq!(get("accept-language"), "en-US");
        assert_eq!(
            get("user-agent"),
            "Dalvik/2.1.0 (Linux; U; Android 35; google Pixel 9a Build/BD4A.250405.003)"
        );
        assert!(play_user_agent(&device).ends_with(
            "platformVersionRelease=15,model=Pixel 9a,buildId=BD4A.250405.003,isWideScreen=0,\
             supportedAbis=arm64-v8a)"
        ));
    }

    /// The value upstream's ItemsAppApiProtocolTest pins for its full field set.
    #[test]
    fn field_mask_matches_upstream_byte_for_byte() {
        let regional = [
            1, 2, 6, 7, 8, 9, 10, 11, 12, 14, 15, 17, 18, 19, 21, 25, 26, 27, 28, 29, 30, 31, 32,
            33, 34, 38, 40, 41,
        ];
        let generic = [
            1, 2, 3, 4, 8, 9, 10, 11, 12, 13, 14, 15, 16, 20, 22, 23, 24, 25, 26, 27, 28, 29, 30,
            31, 32, 34, 36, 37, 40, 41, 42, 43, 44, 45, 47, 48, 55, 56, 58, 59, 60, 61, 62, 63, 64,
            66, 67, 68, 70, 72, 73, 75, 76, 77, 79, 81, 82, 83, 84, 86, 88, 90, 91, 92, 95, 97,
            100, 103, 105, 111, 112, 116,
        ];
        assert_eq!(
            field_mask(&regional, &generic),
            "GgbG3y7+RwMiDx7/0f81v4H9XbtenZKCEQ"
        );
        assert_eq!(field_mask(&[], &[]), "");
    }

    #[test]
    fn base64_accepts_both_alphabets_and_optional_padding() {
        for value in ["+/8=", "-_8=", "-_8"] {
            assert_eq!(base64_decode(value), Some(vec![0xfb, 0xff]), "{value}");
        }
        assert_eq!(base64_decode(""), Some(vec![]));
        assert_eq!(base64_decode("Zm9v*mFy"), None);
        assert_eq!(base64_decode("Zm9vé"), None);
    }

    #[test]
    fn request_ids_are_version_4_uuids() {
        let id = request_id();
        assert_eq!(
            id.split('-').map(str::len).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert_eq!(id.as_bytes()[14], b'4');
        assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert_ne!(id, request_id());
    }
}
