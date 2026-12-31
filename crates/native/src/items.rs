// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi (api/internal/ItemsAppApi.kt, mapping/v2/ItemMapper.kt,
// mapping/MinimumAndroidVersion.kt), Copyright Aurora OSS.
//! `/fdfe/getItems`: app metadata.
use crate::proto::v2::item_request::{info::Identifier, Info, ItemWrapper};
use crate::proto::v2::item_response::{GenericMetadata, Image, Item};
use crate::proto::v2::{ItemRequest, ItemResponse, StringWrapper};
use crate::wire::{field_mask, Headers};
use crate::{decode, post, PROTOBUF};
use borealis_core::{html, App, Request, Result};
use prost::Message;

pub(crate) const DEFAULT_OFFER_TYPE: u32 = 1;

/// The fields [`app`] reads, by number: `RegionalMetadata`, then `GenericMetadata`. Reading
/// another field means adding it here, or Play leaves it out.
const REGIONAL_FIELDS: &[u8] = &[1, 2, 7, 8, 10, 21, 30];
const GENERIC_FIELDS: &[u8] = &[2, 8, 9, 10, 11, 14, 15, 24, 26, 27, 28, 29, 31, 32, 45, 63];

pub(crate) fn request(packages: &[&str], mut headers: Headers) -> Request {
    let item = |package: &&str| ItemWrapper {
        info: Some(Info {
            identifier: Some(Identifier {
                id: package.to_string(),
            }),
        }),
        item: None,
    };
    let body = ItemRequest {
        items: packages.iter().map(item).collect(),
    };
    headers.push((
        "x-dfe-item-field-mask".into(),
        field_mask(REGIONAL_FIELDS, GENERIC_FIELDS),
    ));
    post("fdfe/getItems", PROTOBUF, headers, body.encode_to_vec())
}

/// The answer has no envelope. An item without a package name is one Play has nothing for.
pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<App>> {
    let response: ItemResponse = decode("getItems", bytes)?;
    Ok(response.item.into_iter().filter_map(app).collect())
}

fn app(item: Item) -> Option<App> {
    let metadata = item.metadata?;
    let package = text(metadata.package_name);
    if package.trim().is_empty() {
        return None;
    }
    let regional = metadata.regional_metadata.unwrap_or_default();
    let generic = metadata.generic_metadata.unwrap_or_default();

    let developer = developer_name(&generic);
    let version = generic.version_info.unwrap_or_default();
    let contact = generic.developer_info.unwrap_or_default();
    let update = generic.update_info.unwrap_or_default();
    let rating = regional.rating.unwrap_or_default();
    let offer = regional
        .price
        .and_then(|p| p.offer_wrapper?.offer.into_iter().next());
    let money = offer
        .as_ref()
        .and_then(|o| o.amount.as_ref()?.money.as_ref());
    let devices = generic.compatibility.unwrap_or_default().device;
    let certificates = generic
        .certificate_wrapper
        .unwrap_or_default()
        .certificate_set;

    Some(App {
        url: format!("https://play.google.com/store/apps/details?id={package}"),
        package,
        title: text(regional.app_name),
        developer,
        summary: html::to_text(&text(generic.promotional_description)),
        description: html::to_text(&text(regional.description)),
        category: regional.category.unwrap_or_default().name,
        version_name: version.version_string,
        version_code: count(version.version_code),
        updated: update.last_updated,
        changes: html::to_text(&update.changelog),
        price: money
            .map(|m| m.formatted_amount.clone())
            .unwrap_or_default(),
        // Play leaves the offer out where the app is not sold, which is not the same as free.
        free: offer.is_some() && money.is_none_or(|m| m.micros == 0),
        offer_type: match u32::try_from(version.offer_type) {
            Ok(0) | Err(_) => DEFAULT_OFFER_TYPE,
            Ok(offer_type) => offer_type,
        },
        contains_ads: generic.contains_ads.is_some(),
        in_app_purchases: generic.in_app_purchases.unwrap_or_default().price_range,
        rating: rating.star_rating,
        rating_count: rating.rating_count,
        installs: count(generic.downloads.unwrap_or_default().count_rounded),
        content_rating: regional.content_rating.unwrap_or_default().title,
        min_sdk: min_sdk(devices.iter().map(|d| d.required_os.as_str())),
        target_sdk: u32::try_from(generic.dependencies.unwrap_or_default().target_sdk).unwrap_or(0),
        download_size: count(generic.apk_metadata_wrapper.unwrap_or_default().total_size),
        permissions: generic
            .permission_wrapper
            .unwrap_or_default()
            .permissions
            .into_iter()
            .map(|p| p.data)
            .collect(),
        certificate_sha256: certificates
            .into_iter()
            .map(|c| c.sha256)
            .filter(|sha256| !sha256.is_empty())
            .collect(),
        icon_url: image_urls(regional.icon)
            .into_iter()
            .next()
            .unwrap_or_default(),
        screenshots: image_urls(generic.images),
        developer_website: contact.website,
        developer_email: contact.email,
        privacy_policy: generic
            .privacy_policy
            .and_then(|p| p.target?.policy)
            .unwrap_or_default()
            .url,
    })
}

/// In the EEA `developer_name` is the merchant of record ("Google Commerce Ltd"), so the
/// listing's own tag comes first; the legal entity is the last resort.
fn developer_name(generic: &GenericMetadata) -> String {
    let tag = generic.developer_tag.as_ref().map(|t| &t.name);
    let name = generic.developer_name.as_ref().map(|n| &n.data);
    let legal = generic
        .developer_info
        .as_ref()
        .and_then(|d| d.metadata.as_ref())
        .map(|m| &m.name);
    [tag, name, legal]
        .into_iter()
        .flatten()
        .find(|name| !name.trim().is_empty())
        .cloned()
        .unwrap_or_default()
}

fn text(wrapper: Option<StringWrapper>) -> String {
    wrapper.unwrap_or_default().data
}

fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn image_urls(image: Option<Image>) -> Vec<String> {
    image
        .unwrap_or_default()
        .metadata
        .into_iter()
        .filter_map(|m| m.metadata)
        .map(|m| m.url)
        .filter(|url| !url.is_empty())
        .collect()
}

/// The lowest API level a listing names, 0 when it names none ("Varies with device"). Play sends
/// only display text in the session's language: "9 and up", "Android 9 and up".
fn min_sdk<'a>(required_os: impl Iterator<Item = &'a str>) -> u32 {
    required_os.filter_map(api_level).min().unwrap_or(0)
}

fn api_level(required_os: &str) -> Option<u32> {
    let mut words = required_os.split_whitespace();
    let first = words.next()?;
    let word = if first.eq_ignore_ascii_case("android") {
        words.next()?
    } else {
        first
    };
    let version: String = word
        .chars()
        .map_while(|c| if c == '.' { Some(c) } else { ascii_digit(c) })
        .collect();
    let parts: Vec<u32> = version.split('.').map_while(|p| p.parse().ok()).collect();
    let part = |i: usize| parts.get(i).copied().unwrap_or(0);
    Some(match (part(0), part(1), part(2)) {
        // Android 12L has the version number 12.1.
        (12, _, _) if word.to_ascii_uppercase().starts_with("12L") => 32,
        (major @ 13..=17, _, _) => major + 20,
        (12, 1, _) => 32,
        (12, _, _) => 31,
        (11, _, _) => 30,
        (10, _, _) => 29,
        (9, _, _) => 28,
        (8, 1, _) => 27,
        (8, _, _) => 26,
        (7, 1, _) => 25,
        (7, _, _) => 24,
        (6, _, _) => 23,
        (5, 1, _) => 22,
        (5, _, _) => 21,
        (4, 4, _) => 19,
        (4, 3, _) => 18,
        (4, 2, _) => 17,
        (4, 1, _) => 16,
        (4, 0, 3..) => 15,
        (4, 0, _) => 14,
        (3, 2, _) => 13,
        (3, 1, _) => 12,
        (3, 0, _) => 11,
        (2, 3, 3..) => 10,
        (2, 3, _) => 9,
        (2, 2, _) => 8,
        (2, 1, _) => 7,
        (2, 0, 1) => 6,
        (2, 0, _) => 5,
        (1, 6, _) => 4,
        (1, 5, _) => 3,
        (1, 1, _) => 2,
        (1, 0, _) => 1,
        _ => return None,
    })
}

/// Some locales write the version in their own digits; these are the zeros of those Play's
/// languages use (Arabic, Persian, Devanagari, Bengali, Burmese).
fn ascii_digit(c: char) -> Option<char> {
    const ZEROS: [char; 6] = ['0', '\u{660}', '\u{6f0}', '\u{966}', '\u{9e6}', '\u{1040}'];
    ZEROS.iter().find_map(|&zero| {
        let value = u32::from(c).checked_sub(u32::from(zero))?;
        char::from_digit(value, 10)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::v2::item_response::{item::MetadataWrapper, Price, RegionalMetadata};
    use crate::proto::v2::Tag;

    macro_rules! fixture {
        ($name:literal) => {
            include_bytes!(concat!("../tests/fixtures/", $name, ".pb")).as_slice()
        };
    }

    fn only(bytes: &[u8]) -> App {
        let mut apps = parse(bytes).unwrap();
        assert_eq!(apps.len(), 1);
        apps.remove(0)
    }

    fn app_with(regional: RegionalMetadata, generic: GenericMetadata) -> App {
        app(Item {
            metadata: Some(MetadataWrapper {
                package_name: Some(StringWrapper {
                    data: "com.example.app".into(),
                }),
                regional_metadata: Some(regional),
                generic_metadata: Some(generic),
            }),
        })
        .unwrap()
    }

    /// Values from CrossLaneCountsTest, CrossLaneAppInfoTest and the fixture itself.
    #[test]
    fn spotify() {
        let app = only(fixture!("getitems-spotify"));
        assert_eq!(app.package, "com.spotify.music");
        assert_eq!(
            app.url,
            "https://play.google.com/store/apps/details?id=com.spotify.music"
        );
        assert_eq!(app.developer, "Spotify AB");
        assert_eq!(
            (app.version_code, app.version_name.as_str()),
            (146_816_068, "9.1.88.2204")
        );
        assert_eq!(
            (app.installs, app.rating_count),
            (1_000_000_000, 34_234_411)
        );
        assert_eq!(app.in_app_purchases, "₪23.90 - ₪349.90 per item");
        assert_eq!(app.updated, "Sep 28, 2026");
        assert_eq!((app.min_sdk, app.target_sdk), (24, 37));
        assert_eq!(app.download_size, 124_699_951);
        assert!(app.free && app.contains_ads && app.price.is_empty());
        assert_eq!(app.offer_type, 1);
    }

    #[test]
    fn clash_fills_every_field() {
        let app = only(fixture!("getitems-clash"));
        assert_eq!(
            (app.title.as_str(), app.developer.as_str()),
            ("Clash of Clans", "Supercell")
        );
        assert_eq!(
            (app.category.as_str(), app.content_rating.as_str()),
            ("Strategy", "PEGI 7")
        );
        assert_eq!(
            app.summary,
            "Epic multiplayer strategy war game. Adventure, build and battle in real time."
        );
        assert!(app
            .description
            .starts_with("Join and battle millions of players worldwide."));
        assert!(app.changes.starts_with("More Upgrades. More Power."));
        assert!(app
            .icon_url
            .starts_with("https://play-lh.googleusercontent.com/gX_sXesdzLc9"));
        assert_eq!(app.screenshots.len(), 6);
        assert_eq!(app.permissions.len(), 20);
        assert!(app
            .permissions
            .contains(&"android.permission.INTERNET".to_owned()));
        assert_eq!(
            app.certificate_sha256,
            ["nqFG2TXAvi5LV2OW5qXh3m3Laaca9OQXsKW4_o4NTZw"]
        );
        assert_eq!(app.developer_email, "gp-info@supercell.com");
        assert_eq!(
            app.developer_website,
            "https://help.supercellsupport.com/clash-of-clans/en/"
        );
        assert_eq!(
            app.privacy_policy,
            "https://supercell.com/en/privacy-policy/"
        );
        assert_eq!((app.rating, app.rating_count), (4.641_135, 55_503_920));
        assert_eq!(
            (app.min_sdk, app.target_sdk, app.contains_ads),
            (24, 36, false)
        );
    }

    #[test]
    fn maps_and_an_app_play_withholds_here() {
        let maps = only(fixture!("getitems-maps"));
        assert_eq!(
            (maps.download_size, maps.target_sdk, maps.min_sdk),
            (122_701_815, 37, 28)
        );
        let hulu = only(fixture!("getitems-hulu-in"));
        assert_eq!((hulu.version_code, hulu.min_sdk), (60_010_305, 25));
        assert!(hulu.contains_ads);
    }

    /// ItemPriceTest.
    #[test]
    fn prices() {
        let priced = |bytes: &[u8]| {
            let price = Some(Price::decode(bytes).unwrap());
            app_with(
                RegionalMetadata {
                    price,
                    ..Default::default()
                },
                Default::default(),
            )
        };
        let free = priced(fixture!("price-free"));
        assert!(free.free && free.price.is_empty());
        let paid = priced(fixture!("price-paid"));
        assert!(!paid.free);
        assert_eq!(paid.price, "₹40.00");
        assert!(!priced(&[]).free, "no offer is not free");
    }

    /// ItemDeveloperNameTest.
    #[test]
    fn developer_names() {
        let base = GenericMetadata::decode(fixture!("developer-names")).unwrap();
        let app = app_with(Default::default(), base.clone());
        assert_eq!(app.developer, "Mojang");
        assert_eq!(app.developer_email, "help@minecraft.net");
        assert_eq!(app.developer_website, "http://help.mojang.com");

        let mut eea = base.clone();
        eea.developer_tag = Some(Tag {
            name: "Mojang".into(),
            ..Default::default()
        });
        eea.developer_name = Some(StringWrapper {
            data: "Google Commerce Ltd".into(),
        });
        assert_eq!(app_with(Default::default(), eea).developer, "Mojang");

        let unnamed = GenericMetadata {
            developer_name: None,
            ..base
        };
        assert_eq!(
            app_with(Default::default(), unnamed).developer,
            "Microsoft Corporation"
        );
    }

    /// ItemCorpusFieldsTest.
    #[test]
    fn summary_and_privacy_policy() {
        let generic = GenericMetadata::decode(fixture!("generic-links")).unwrap();
        let app = app_with(Default::default(), generic);
        assert_eq!(
            app.summary,
            "Real-time GPS navigation & local suggestions for food, events, & activities"
        );
        assert_eq!(app.privacy_policy, "http://www.google.com/policies/privacy");
    }

    #[test]
    fn unknown_packages_are_absent_and_junk_is_an_error() {
        assert!(parse(&[]).unwrap().is_empty());
        let nameless = ItemResponse {
            item: vec![Item { metadata: None }, Item::default()],
        };
        assert!(parse(&nameless.encode_to_vec()).unwrap().is_empty());
        assert!(parse(b"<html>captive portal</html>").is_err());
        let whole = fixture!("getitems-clash");
        assert!(parse(&whole[..whole.len() / 2]).is_err());
    }

    #[test]
    fn a_request_names_every_package_once() {
        let request = request(&["a.b", "c.d"], Vec::new());
        assert_eq!(request.url, "https://play.googleapis.com/fdfe/getItems");
        let body = ItemRequest::decode(&request.body.unwrap()[..]).unwrap();
        let id = |i: &ItemWrapper| i.info.clone().unwrap().identifier.unwrap().id;
        assert_eq!(
            body.items.iter().map(id).collect::<Vec<_>>(),
            ["a.b", "c.d"]
        );
    }

    #[test]
    fn android_versions_become_api_levels() {
        for (text, level) in [
            ("9 and up", 28),
            ("Android 9 and up", 28),
            ("7.0 and up", 24),
            ("7.1 and up", 25),
            ("4.0.3 and up", 15),
            ("12L and up", 32),
            ("16 and up", 36),
            ("٧٫٠ والأحدث", 24),
            ("९ और इसके बाद का", 28),
            ("8.1 이상", 27),
            ("Varies with device", 0),
            ("", 0),
            ("99999999999999999999 and up", 0),
        ] {
            assert_eq!(min_sdk([text].into_iter()), level, "{text}");
        }
        assert_eq!(min_sdk(["9 and up", "7.0 and up", "?"].into_iter()), 24);
    }
}
