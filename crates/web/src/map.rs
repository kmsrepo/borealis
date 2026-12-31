// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi, Copyright Aurora OSS
//! Maps payloads to the shared model. An index here is only as good as the live capture that
//! confirmed it; a wrong one reads as empty.
use crate::dig::Node;
use borealis_core::{html, App, Category, DataSafety, DataSafetyItem};
use serde_json::Value;

const APP_INFO: &[usize] = &[1, 2];
const CATEGORY_URL: &str = "/store/apps/category/";

/// An app known only by name.
pub(crate) fn stub(package: &str) -> App {
    App {
        package: package.to_owned(),
        url: format!("https://play.google.com/store/apps/details?id={package}"),
        ..App::default()
    }
}

/// `None` when Play has no listing for the package. Fields this lane cannot supply (version code,
/// size, permissions, offer type) keep their defaults.
pub(crate) fn app(package: &str, payload: &Value) -> Option<App> {
    let info = Node::new(payload).at(APP_INFO);
    let title = info.str(&[0, 0]);
    if title.trim().is_empty() {
        return None;
    }
    let offer = info.at(&[57, 0, 0, 0, 0, 1, 0]);
    let (min_sdk, target_sdk) = sdk_levels(info.at(&[140, 1]));
    Some(App {
        title: title.to_owned(),
        developer: info.str(&[68, 0]).to_owned(),
        summary: html::to_text(info.str(&[73, 0, 1])),
        description: html::to_text(info.str(&[72, 0, 1])),
        category: info.str(&[79, 0, 0, 2]).to_owned(),
        version_name: info.str(&[140, 0, 0, 0]).to_owned(),
        updated: info.str(&[145, 0, 0]).to_owned(),
        changes: html::to_text(info.str(&[144, 1, 1])),
        price: offer.str(&[2]).to_owned(),
        // Without an offer, as for an app not released yet, nothing says it is free.
        free: offer.is_list() && offer.f64(&[0]) == 0.0,
        contains_ads: !info.str(&[48, 0]).is_empty(),
        in_app_purchases: info.str(&[19, 0]).to_owned(),
        rating: info.f64(&[51, 0, 1]) as f32,
        rating_count: info.u64(&[51, 2, 1]),
        installs: info.u64(&[13, 2]),
        content_rating: info.str(&[9, 0]).to_owned(),
        min_sdk,
        target_sdk,
        certificate_sha256: strings(info.items(&[71, 0]).map(|set| set.str(&[1, 0, 0]))),
        icon_url: image(info.at(&[95, 0])).to_owned(),
        // Play repeats a picture it shows for more than one device type.
        screenshots: unique(info.items(&[78, 0]).map(image)),
        developer_website: info.str(&[69, 0, 5, 2]).to_owned(),
        developer_email: info.str(&[69, 1, 0]).to_owned(),
        privacy_policy: info.str(&[99, 0, 5, 2]).to_owned(),
        ..stub(package)
    })
}

fn image(node: Node<'_>) -> &str {
    node.str(&[3, 2])
}

fn strings<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    values
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `(min, target)`, 0 when unknown. Entries are `[sdk]` or `[sdk, "<Android version>"]`, and only
/// the minimum has the version label. When an app varies by device, the minimum sits alone in the
/// slot that otherwise holds the target, so the label decides.
fn sdk_levels(node: Node<'_>) -> (u32, u32) {
    let (mut min, mut target) = (0, 0);
    for entry in [node.at(&[0, 0]), node.at(&[1, 0, 0])] {
        let slot = if entry.str(&[1]).is_empty() {
            &mut target
        } else {
            &mut min
        };
        if *slot == 0 {
            *slot = entry.u64(&[0]).try_into().unwrap_or(0);
        }
    }
    (min, target)
}

/// The non-empty values without repeats, in order.
fn unique<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for value in values.filter(|value| !value.is_empty()) {
        if !found.iter().any(|seen| seen == value) {
            found.push(value.to_owned());
        }
    }
    found
}

/// Package names of a search page and Play's token for the next one. A first page nests its
/// sections one level deeper than a continuation. (Upstream tells them apart by the section title
/// "Apps", which fails for other languages.)
pub(crate) fn search(payload: &Value) -> (Vec<String>, Option<String>) {
    let root = Node::new(payload);
    let sections = root.items(&[0, 1]).chain([root.at(&[0])]);
    for listing in sections.map(|section| section.at(&[0])) {
        let found = unique(listing.items(&[0]).map(|entry| entry.str(&[12, 0])));
        if !found.is_empty() {
            let next = listing.str(&[7, 1]);
            return (found, (!next.is_empty()).then(|| next.to_owned()));
        }
    }
    (Vec::new(), None)
}

pub(crate) fn suggestions(payload: &Value) -> Vec<String> {
    strings(Node::new(payload).items(&[0]).map(|entry| entry.str(&[0])))
}

pub(crate) fn chart(payload: &Value) -> Vec<String> {
    unique(
        Node::new(payload)
            .items(&[0, 1, 0, 28, 0])
            .map(|entry| entry.str(&[0, 0, 0])),
    )
}

/// Title and package names of each "similar apps" cluster that has any.
pub(crate) fn clusters(payload: &Value) -> Vec<(String, Vec<String>)> {
    Node::new(payload)
        .items(&[1, 1])
        .map(|entry| {
            let apps = unique(entry.items(&[21, 0]).map(|app| app.str(&[0, 0])));
            (entry.str(&[21, 1, 0]).to_owned(), apps)
        })
        .filter(|(_, apps)| !apps.is_empty())
        .collect()
}

/// Three groups (apps, games, kids), each an optional heading and its entries. Entries that are
/// not a category (the list of third-party stores) are left out, and the kids age ranges, which
/// share one id, collapse into their heading.
pub(crate) fn categories(payload: &Value) -> Vec<Category> {
    // The apps group has no heading of its own, but its id is a valid chart category.
    let mut found = vec![Category {
        id: "APPLICATION".into(),
        title: "Apps".into(),
    }];
    for group in Node::new(payload).items(&[0, 1, 0, 3]) {
        for entry in [group].into_iter().chain(group.items(&[3])) {
            let Some(path) = entry.str(&[1, 0]).strip_prefix(CATEGORY_URL) else {
                continue;
            };
            let id = path.split(['?', '#', '/']).next().unwrap_or_default();
            if !id.is_empty() && !found.iter().any(|c| c.id == id) {
                found.push(Category {
                    id: id.into(),
                    title: entry.str(&[1, 1]).into(),
                });
            }
        }
    }
    found
}

/// `None` when Play has no listing for the package.
pub(crate) fn data_safety(package: &str, payload: &Value) -> Option<DataSafety> {
    let info = Node::new(payload).at(APP_INFO);
    if info.str(&[0, 0]).is_empty() {
        return None;
    }
    let section = info.at(&[137]);
    Some(DataSafety {
        package: package.to_owned(),
        shared: data_items(section.at(&[4, 0])),
        collected: data_items(section.at(&[4, 1])),
        security_practices: strings(section.items(&[9, 2]).map(|entry| entry.str(&[1]))),
        privacy_policy: info.str(&[99, 0, 5, 2]).to_owned(),
    })
}

fn data_items(node: Node<'_>) -> Vec<DataSafetyItem> {
    let of_category = |category: Node<'_>| {
        let name = category.str(&[0, 1]).to_owned();
        let item = move |data: Node<'_>| DataSafetyItem {
            category: name.clone(),
            data: data.str(&[0]).to_owned(),
            purpose: data.str(&[2]).to_owned(),
            optional: data.bool(&[1]),
        };
        category.items(&[4]).map(item).collect::<Vec<_>>()
    };
    node.items(&[0]).flat_map(of_category).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    /// Builds a message from (index, value) pairs, dense up to the highest index.
    fn message(fields: &[(usize, Value)]) -> Value {
        let len = fields.iter().map(|(i, _)| i + 1).max().unwrap_or(0);
        let mut out = vec![Value::Null; len];
        for (i, value) in fields {
            out[*i] = value.clone();
        }
        Value::Array(out)
    }

    /// The same message the way Play writes it when only a few fields are set.
    fn sparse(fields: &[(usize, Value)]) -> Value {
        let extension: Map<String, Value> = fields
            .iter()
            .map(|(i, v)| ((i + 1).to_string(), v.clone()))
            .collect();
        json!([extension])
    }

    fn art(url: &str) -> Value {
        json!([null, 2, [512, 512], [null, null, url]])
    }

    fn link(url: &str) -> Value {
        json!([null, null, null, null, null, [null, null, url]])
    }

    fn fields(micros: u64, price: &str) -> Vec<(usize, Value)> {
        vec![
            (0, json!(["Fox & Friends"])),
            (9, json!(["Everyone"])),
            (13, json!(["1,000+", 1000, 1234, "1K+"])),
            (19, json!(["$0.99 per item", [false]])),
            (48, json!(["Contains ads"])),
            (
                51,
                json!([["4.7", 4.66], [null, ["1", 1]], ["6,644", 6644], ["2", 2]]),
            ),
            (57, json!([[[[[null, [[micros, "USD", price]]]]]]])),
            (68, json!(["Example Dev", null, "42"])),
            (
                69,
                json!([link("https://dev.example"), ["dev@example.com"]]),
            ),
            (71, json!([[[[["sha1"]], [["sha256-x"]]]]])),
            (72, json!([[null, "<b>Hi</b><br>there &amp; back"]])),
            (73, json!([[null, "short &amp; sweet"]])),
            (
                78,
                json!([[
                    art("https://img/1"),
                    art("https://img/2"),
                    art("https://img/1")
                ]]),
            ),
            (79, json!([[["Tools", null, "TOOLS"]]])),
            (95, json!([art("https://img/icon")])),
            (99, json!([link("https://dev.example/privacy")])),
            (140, json!([[["1.2.3"]], [[[36]], [[[26, "8.0"]]]]])),
            (144, json!([null, [null, "- one<br>- don&#39;t"]])),
            (145, json!([["Dec 19, 2026", [1, 2]]])),
        ]
    }

    #[test]
    fn maps_an_app_from_dense_and_sparse_messages() {
        let fields = fields(0, "");
        for info in [message(&fields), sparse(&fields)] {
            let a = app("org.example.fox", &json!([[], [null, null, info]])).unwrap();
            assert_eq!(a.package, "org.example.fox");
            assert_eq!(
                a.url,
                "https://play.google.com/store/apps/details?id=org.example.fox"
            );
            assert_eq!(a.title, "Fox & Friends");
            assert_eq!(a.developer, "Example Dev");
            assert_eq!(a.summary, "short & sweet");
            assert_eq!(a.description, "Hi\nthere & back");
            assert_eq!(a.changes, "- one\n- don't");
            assert_eq!(a.category, "TOOLS");
            assert_eq!(a.version_name, "1.2.3");
            assert_eq!(a.updated, "Dec 19, 2026");
            assert_eq!((a.min_sdk, a.target_sdk), (26, 36));
            assert_eq!((a.rating, a.rating_count, a.installs), (4.66, 6644, 1234));
            assert!(a.free && a.contains_ads);
            assert_eq!(a.price, "");
            assert_eq!(a.in_app_purchases, "$0.99 per item");
            assert_eq!(a.content_rating, "Everyone");
            assert_eq!(a.certificate_sha256, ["sha256-x"]);
            assert_eq!(a.icon_url, "https://img/icon");
            assert_eq!(a.screenshots, ["https://img/1", "https://img/2"]);
            assert_eq!(a.developer_website, "https://dev.example");
            assert_eq!(a.developer_email, "dev@example.com");
            assert_eq!(a.privacy_policy, "https://dev.example/privacy");
            assert_eq!((a.version_code, a.offer_type, a.download_size), (0, 0, 0));
        }
    }

    #[test]
    fn paid_unpriced_and_missing_apps() {
        let wrap = |info: Value| json!([[], [null, null, info]]);
        let paid = app("a.b", &wrap(message(&fields(6_990_000, "$6.99")))).unwrap();
        assert!(!paid.free);
        assert_eq!(paid.price, "$6.99");

        let bare = app("a.b", &wrap(json!([["Only a title"]]))).unwrap();
        assert!(!bare.free, "no offer is not a free offer");
        assert_eq!(
            (bare.min_sdk, bare.target_sdk, bare.rating_count),
            (0, 0, 0)
        );

        assert_eq!(app("a.b", &Value::Null), None);
        assert_eq!(app("a.b", &wrap(json!([]))), None);
    }

    #[test]
    fn a_lone_labelled_sdk_is_the_minimum() {
        let v = json!([[[29, "10"]], [null, []]]);
        assert_eq!(sdk_levels(Node::new(&v)), (29, 0));
    }

    fn search_entry(package: &str) -> Value {
        message(&[(12, json!([package, 7]))])
    }

    #[test]
    fn search_pages_in_both_shapes() {
        let entries = json!([
            search_entry("b.b"),
            search_entry("a.a"),
            [],
            search_entry("b.b")
        ]);
        let listing = |title: &str, token: Value| {
            message(&[
                (0, entries.clone()),
                (1, json!(title)),
                (7, json!([null, token])),
            ])
        };
        let expected = vec!["b.b".to_owned(), "a.a".to_owned()];

        let first = json!([
            [null, [[null], [listing("", json!("tok"))]], null, []],
            ["x"]
        ]);
        assert_eq!(search(&first), (expected.clone(), Some("tok".into())));
        for title in ["Apps", "\u{c571}"] {
            let continuation = json!([[listing(title, Value::Null), null, null, ["id"]]]);
            assert_eq!(search(&continuation), (expected.clone(), None), "{title}");
        }
        for empty in [
            json!([[null, null, null, [], false]]),
            json!([]),
            Value::Null,
        ] {
            assert_eq!(search(&empty), (vec![], None));
        }
    }

    #[test]
    fn suggestions_charts_and_clusters() {
        assert_eq!(
            suggestions(&json!([[["fire", null], [null], ["fire tv"]]])),
            ["fire", "fire tv"]
        );
        assert!(suggestions(&Value::Null).is_empty());

        let chart_entry = |p: &str| json!([[[p, 7], art("i")]]);
        let list = message(&[(28, json!([[chart_entry("a.a"), chart_entry("b.b")]]))]);
        assert_eq!(chart(&json!([[null, [list]]])), ["a.a", "b.b"]);
        assert!(chart(&json!([[null, null, null, [], false]])).is_empty());

        let cluster = |title: &str, apps: Value| message(&[(21, json!([apps, [title]]))]);
        let payload = json!([
            null,
            [
                null,
                [
                    cluster("More", json!([[["a.a", 7]], [["b.b", 7]]])),
                    cluster("Empty", json!([])),
                ]
            ]
        ]);
        assert_eq!(
            clusters(&payload),
            [("More".to_owned(), vec!["a.a".to_owned(), "b.b".to_owned()])]
        );
    }

    #[test]
    fn category_ids() {
        let entry = |path: &str, title: &str| json!([6, [path, title], title]);
        let payload = json!([[
            null,
            [[
                null,
                null,
                null,
                [
                    [
                        5,
                        null,
                        null,
                        [
                            entry("/store/apps/category/TOOLS", "Tools"),
                            entry("/store/appstores", "Third-party app stores"),
                        ]
                    ],
                    [
                        5,
                        ["/store/apps/category/GAME", "Games"],
                        "Games",
                        [entry("/store/apps/category/GAME_WORD", "Word"),]
                    ],
                    [
                        5,
                        ["/store/apps/category/FAMILY", "Kids"],
                        "Kids",
                        [entry(
                            "/store/apps/category/FAMILY?age=AGE_RANGE1",
                            "Ages up to 5"
                        ),]
                    ],
                ]
            ]]
        ]]);
        let found = categories(&payload);
        let ids: Vec<_> = found
            .iter()
            .map(|c| (c.id.as_str(), c.title.as_str()))
            .collect();
        assert_eq!(
            ids,
            [
                ("APPLICATION", "Apps"),
                ("TOOLS", "Tools"),
                ("GAME", "Games"),
                ("GAME_WORD", "Word"),
                ("FAMILY", "Kids"),
            ]
        );
    }

    #[test]
    fn data_safety_sections() {
        let shared = json!([null, "No data shared with third parties"]);
        let collected = json!([
            [
                [
                    [null, "App activity"],
                    null,
                    null,
                    null,
                    [
                        ["App interactions", true, "Analytics"],
                        ["Other", false, "App functionality"],
                    ]
                ],
                [
                    [null, "Device IDs"],
                    null,
                    null,
                    null,
                    [["Device IDs", true, "Analytics"]]
                ],
            ],
            "Data collected"
        ]);
        let practices = json!([null, "Security practices", [[null, "Encrypted in transit"]]]);
        let section = message(&[(4, json!([shared, collected])), (9, practices)]);
        let info = sparse(&[
            (0, json!(["Fox"])),
            (99, json!([link("https://p.example")])),
            (137, section),
        ]);
        let report = data_safety("a.b", &json!([[], [null, null, info]])).unwrap();
        assert!(report.shared.is_empty());
        assert_eq!(report.collected.len(), 3);
        assert_eq!(report.collected[1].category, "App activity");
        assert_eq!(report.collected[1].data, "Other");
        assert_eq!(report.collected[1].purpose, "App functionality");
        assert!(report.collected[0].optional && !report.collected[1].optional);
        assert_eq!(report.security_practices, ["Encrypted in transit"]);
        assert_eq!(report.privacy_policy, "https://p.example");
        assert!(data_safety("a.b", &Value::Null).is_none());
    }
}
