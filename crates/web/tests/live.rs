// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests against the real store. Run them sparingly:
//! `cargo test -p borealis-web --test live -- --ignored --nocapture --test-threads=1`
use borealis_core::{App, AppPage, Error, Http, Locale};
use borealis_web::WebClient;

fn client(locale: &str) -> WebClient {
    WebClient::new(Http::new(), Locale::parse(locale).unwrap())
}

fn show(page: &AppPage) {
    println!(
        "{:?}: {} apps, more: {}",
        page.title,
        page.apps.len(),
        page.next.is_some()
    );
    for a in page.apps.iter().take(3) {
        println!(
            "  {} | {} | {} | {} ({}) | {} | {:?} free={} | {}",
            a.package,
            a.title,
            a.developer,
            a.rating,
            a.rating_count,
            a.installs,
            a.price,
            a.free,
            a.summary
        );
    }
}

/// Rows must be filled in, allowing for the odd app without a listing.
fn assert_filled(apps: &[App]) {
    let filled = |a: &&App| {
        !a.title.is_empty()
            && !a.developer.is_empty()
            && !a.summary.is_empty()
            && !a.icon_url.is_empty()
    };
    let n = apps.iter().filter(filled).count();
    assert!(
        !apps.is_empty() && n * 10 >= apps.len() * 9,
        "{n} of {} rows filled",
        apps.len()
    );
}

#[test]
#[ignore = "network"]
fn search_with_second_page() {
    let c = client("en-US");
    let first = c.search("firefox", None).unwrap();
    show(&first);
    assert!(first
        .apps
        .iter()
        .any(|a| a.package == "org.mozilla.firefox"));
    assert_filled(&first.apps);
    let second = c.search("firefox", first.next.as_deref()).unwrap();
    show(&second);
    assert_filled(&second.apps);
    assert_ne!(first.apps[0].package, second.apps[0].package);
}

#[test]
#[ignore = "network"]
fn search_in_korean() {
    let c = client("ko-KR");
    let first = c.search("\u{c9c0}\u{b3c4}", None).unwrap();
    show(&first);
    assert_filled(&first.apps);
    let second = c.search("\u{c9c0}\u{b3c4}", first.next.as_deref()).unwrap();
    show(&second);
    assert_filled(&second.apps);
}

#[test]
#[ignore = "network"]
fn suggest() {
    let found = client("en-US").suggest("fire").unwrap();
    println!("{found:?}");
    assert!(found.iter().any(|s| s.contains("fire")));
}

#[test]
#[ignore = "network"]
fn details_leave_out_unknown_packages() {
    let wanted = ["org.mozilla.firefox", "com.does.not.exist.zzz"].map(String::from);
    let found = client("en-US").details(&wanted).unwrap();
    assert_eq!(found.len(), 1);
    let app = &found[0];
    println!("{app:#?}");
    assert_eq!(app.package, "org.mozilla.firefox");
    assert_eq!(app.category, "COMMUNICATION");
    assert!(app.free && app.installs > 100_000_000 && app.rating_count > 1_000_000);
    assert!(app.description.contains('\n') && !app.description.contains("<br"));
    assert!(app.min_sdk > 0 && app.target_sdk > app.min_sdk);
    assert!(!app.screenshots.is_empty() && !app.certificate_sha256.is_empty());
}

#[test]
#[ignore = "network"]
fn top_free() {
    let page = client("en-US").top("top_free", "GAME_PUZZLE", 60).unwrap();
    show(&page);
    assert_eq!(page.apps.len(), 60);
    assert_filled(&page.apps);
}

#[test]
#[ignore = "network"]
fn top_in_unknown_category() {
    let error = client("en-US").top("top_free", "NOPE", 5).unwrap_err();
    println!("{error}");
    assert!(matches!(error, Error::InvalidInput(m) if m.contains("GAME_PUZZLE")));
}

#[test]
#[ignore = "network"]
fn categories() {
    let found = client("en-US").categories().unwrap();
    println!(
        "{:?}",
        found.iter().map(|c| c.id.as_str()).collect::<Vec<_>>()
    );
    for id in ["APPLICATION", "TOOLS", "GAME", "GAME_PUZZLE", "FAMILY"] {
        assert!(
            found.iter().any(|c| c.id == id && !c.title.is_empty()),
            "{id}"
        );
    }
}

#[test]
#[ignore = "network"]
fn similar() {
    let pages = client("en-US").similar("org.mozilla.firefox").unwrap();
    pages.iter().for_each(show);
    assert!(!pages.is_empty());
    pages.iter().for_each(|page| assert_filled(&page.apps));
}

#[test]
#[ignore = "network"]
fn data_safety() {
    let report = client("en-US").data_safety("org.mozilla.firefox").unwrap();
    println!("{report:#?}");
    assert!(!report.collected.is_empty() && !report.security_practices.is_empty());
    assert!(report.privacy_policy.starts_with("https://"));
}
