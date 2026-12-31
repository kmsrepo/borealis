// SPDX-License-Identifier: GPL-3.0-or-later
//! Turns results into JSON for programs and models, and into text for people.
use borealis_core::*;
use borealis_fetch::DownloadReport;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::fmt::Write;

const SUMMARY_CHARS: usize = 160;
const DESCRIPTION_CHARS: usize = 700;
const CHANGES_CHARS: usize = 300;
const PERMISSIONS: usize = 25;
const SAFETY_ITEMS: usize = 60;

// ---- text hygiene -------------------------------------------------------------------------

/// Removes control characters and invisible Unicode that third-party text could use to drive a
/// terminal or to hide instructions from the user.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter(|&c| match c {
            '\n' | '\t' => true,
            '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' => false,
            '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e0fff}' => false,
            c => !c.is_control(),
        })
        .collect()
}

pub fn clean_value(v: &mut Value) {
    match v {
        Value::String(s) => *s = clean(s),
        Value::Array(a) => a.iter_mut().for_each(clean_value),
        Value::Object(o) => o.values_mut().for_each(clean_value),
        _ => {}
    }
}

/// One line of cleaned text.
fn line(s: &str) -> String {
    clean(s).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(s: &str, max: usize) -> (String, bool) {
    match s.char_indices().nth(max) {
        Some((at, _)) => (format!("{}…", s[..at].trim_end()), true),
        None => (s.to_owned(), false),
    }
}

/// Error messages may quote a signed download URL; keep only its host.
pub fn redact_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || "\"'<>)".contains(c))
            .unwrap_or(tail.len());
        let url = &tail[..end];
        match url.find(['/', '?', '#']) {
            Some(host) => {
                out.push_str(&url[..host]);
                out.push_str("/...");
            }
            None => out.push_str(url),
        }
        rest = &tail[end..];
    }
    out + rest
}

pub fn error_json(e: &Error) -> Value {
    json!({ "error": {
        "code": e.code(),
        "message": clean(&redact_urls(&e.to_string())),
        "retryable": e.retryable(),
    }})
}

// ---- JSON ---------------------------------------------------------------------------------

/// Serializes `v` without the fields Play left empty.
fn compact(v: &impl Serialize) -> Map<String, Value> {
    let Ok(Value::Object(mut map)) = serde_json::to_value(v) else {
        return Map::new();
    };
    map.retain(|_, v| match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    });
    map
}

/// `free: false` without a price is what an unknown price looks like.
pub fn is_free(app: &App) -> Option<bool> {
    (app.free || !app.price.is_empty()).then_some(app.free)
}

fn app_map(app: &App) -> Map<String, Value> {
    let mut map = compact(app);
    if is_free(app).is_none() {
        map.remove("free");
    }
    if let Some(r) = map.get_mut("rating") {
        // f32 -> f64 would otherwise print as 4.599999904632568.
        *r = json!((f64::from(app.rating) * 100.0).round() / 100.0);
    }
    map
}

/// Every field Play supplied.
pub fn app_full(app: &App) -> Value {
    Value::Object(app_map(app))
}

/// The few fields that matter when choosing from a list.
pub fn app_brief(app: &App) -> Value {
    const KEEP: [&str; 9] = [
        "package",
        "title",
        "developer",
        "summary",
        "category",
        "rating",
        "installs",
        "free",
        "price",
    ];
    let mut map = app_map(app);
    map.retain(|k, _| KEEP.contains(&k.as_str()));
    if app.free {
        map.remove("price");
    }
    if !app.summary.is_empty() {
        map.insert(
            "summary".into(),
            cut(&line(&app.summary), SUMMARY_CHARS).0.into(),
        );
    }
    Value::Object(map)
}

/// Details sized for a model: long texts shortened, media and certificates left out.
pub fn app_detail(app: &App) -> Value {
    let mut map = app_map(app);
    for drop in [
        "icon_url",
        "screenshots",
        "certificate_sha256",
        "offer_type",
    ] {
        map.remove(drop);
    }
    let mut shortened = Vec::new();
    for (key, max) in [
        ("description", DESCRIPTION_CHARS),
        ("changes", CHANGES_CHARS),
    ] {
        if let Some(Value::String(s)) = map.get_mut(key) {
            let (text, was_cut) = cut(s, max);
            *s = text;
            if was_cut {
                shortened.push(key);
            }
        }
    }
    if app.permissions.len() > PERMISSIONS {
        map.insert("permissions".into(), json!(app.permissions[..PERMISSIONS]));
        map.insert("permission_count".into(), json!(app.permissions.len()));
        shortened.push("permissions");
    }
    if !shortened.is_empty() {
        map.insert("shortened".into(), json!(shortened));
    }
    Value::Object(map)
}

/// Play sends the same empty answer whether nothing was declared or there is no declaration.
fn undeclared(d: &DataSafety) -> bool {
    d.collected.is_empty() && d.shared.is_empty()
}
const UNDECLARED: &str =
    "No data types are listed. The developer may have made no declaration, so this does not mean that the app collects no data.";

pub fn safety(d: &DataSafety, full: bool) -> Value {
    let max = if full { usize::MAX } else { SAFETY_ITEMS };
    let items = |list: &[DataSafetyItem]| -> Vec<Value> {
        list.iter()
            .take(max)
            .map(|i| Value::Object(compact(i)))
            .collect()
    };
    let mut map = compact(d);
    map.insert("collected".into(), json!(items(&d.collected)));
    map.insert("shared".into(), json!(items(&d.shared)));
    if undeclared(d) {
        map.insert("note".into(), json!(UNDECLARED));
    }
    if d.collected.len().max(d.shared.len()) > max {
        map.insert("collected_count".into(), json!(d.collected.len()));
        map.insert("shared_count".into(), json!(d.shared.len()));
    }
    Value::Object(map)
}

/// `urls` must stay false for anything a model reads.
pub fn files(d: &Delivery, urls: bool) -> Value {
    let files: Vec<Value> = d
        .files
        .iter()
        .map(|f| {
            let mut map = compact(f);
            if !urls {
                map.remove("url");
            }
            Value::Object(map)
        })
        .collect();
    json!({
        "package": d.package,
        "version_code": d.version_code,
        "total_size": total_size(d),
        "files": files,
    })
}

pub fn total_size(d: &Delivery) -> u64 {
    d.files.iter().fold(0, |sum, f| sum.saturating_add(f.size))
}

pub fn report(r: &DownloadReport) -> Value {
    json!({
        "package": r.package,
        "version_code": r.version_code,
        "dir": r.dir,
        "files": r.files.iter().map(|f| json!({
            "path": f.path,
            "kind": f.kind,
            "size": f.size,
            "sha256": f.sha256,
            "verified_by": f.verified_by,
            "reused": f.reused,
        })).collect::<Vec<_>>(),
    })
}

// ---- text ---------------------------------------------------------------------------------

pub fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.0} kB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

fn count(n: u64) -> String {
    match n {
        0..10_000 => n.to_string(),
        10_000..1_000_000 => format!("{}K", n / 1_000),
        1_000_000..1_000_000_000 => format!("{}M", n / 1_000_000),
        _ => format!("{:.1}B", n as f64 / 1e9),
    }
}

fn price(app: &App) -> String {
    match is_free(app) {
        Some(true) => "free".into(),
        Some(false) => line(&app.price),
        None => String::new(),
    }
}

pub fn app_list(apps: &[App]) -> String {
    let mut out = String::new();
    for app in apps {
        let mut facts = vec![line(&app.developer)];
        if app.rating > 0.0 {
            facts.push(format!("{:.1}/5", app.rating));
        }
        if app.installs > 0 {
            facts.push(format!("{} installs", count(app.installs)));
        }
        facts.push(price(app));
        facts.retain(|f| !f.is_empty());
        let _ = writeln!(
            out,
            "{}  {}\n    {}",
            line(&app.package),
            line(&app.title),
            facts.join(", ")
        );
        if !app.summary.is_empty() {
            let _ = writeln!(out, "    {}", cut(&line(&app.summary), SUMMARY_CHARS).0);
        }
    }
    out
}

fn field(out: &mut String, name: &str, value: &str) {
    if !value.is_empty() {
        let _ = writeln!(out, "  {name:<12} {value}");
    }
}

pub fn app_text(app: &App, full: bool) -> String {
    let num = |n: u64| if n == 0 { String::new() } else { n.to_string() };
    let mut out = format!("{} ({})\n", line(&app.title), line(&app.package));
    let version = match (app.version_name.is_empty(), app.version_code) {
        (_, 0) => line(&app.version_name),
        (true, code) => code.to_string(),
        (false, code) => format!("{} ({code})", line(&app.version_name)),
    };
    field(&mut out, "developer", &line(&app.developer));
    field(&mut out, "category", &line(&app.category));
    field(&mut out, "version", &version);
    field(&mut out, "updated", &line(&app.updated));
    field(
        &mut out,
        "size",
        &if app.download_size > 0 {
            size(app.download_size)
        } else {
            String::new()
        },
    );
    field(&mut out, "price", &price(app));
    field(&mut out, "in-app", &line(&app.in_app_purchases));
    field(&mut out, "ads", if app.contains_ads { "yes" } else { "" });
    if app.rating > 0.0 {
        field(
            &mut out,
            "rating",
            &format!("{:.1}/5 ({} ratings)", app.rating, count(app.rating_count)),
        );
    }
    field(
        &mut out,
        "installs",
        &if app.installs > 0 {
            count(app.installs)
        } else {
            String::new()
        },
    );
    field(&mut out, "min sdk", &num(app.min_sdk.into()));
    field(&mut out, "target sdk", &num(app.target_sdk.into()));
    field(&mut out, "website", &line(&app.developer_website));
    field(&mut out, "privacy", &line(&app.privacy_policy));
    field(&mut out, "page", &line(&app.url));
    for (name, text, max) in [
        ("What's new", &app.changes, CHANGES_CHARS),
        (
            "Description",
            if app.description.is_empty() {
                &app.summary
            } else {
                &app.description
            },
            DESCRIPTION_CHARS,
        ),
    ] {
        if !text.is_empty() {
            let (text, was_cut) = cut(clean(text).trim(), if full { usize::MAX } else { max });
            let hint = if was_cut {
                "\n(shortened; use --full)"
            } else {
                ""
            };
            let _ = writeln!(out, "\n{name}:\n{text}{hint}");
        }
    }
    if !app.permissions.is_empty() {
        let _ = writeln!(out, "\nPermissions ({}):", app.permissions.len());
        for p in &app.permissions {
            let _ = writeln!(out, "  {}", line(p));
        }
    }
    out
}

pub fn safety_text(d: &DataSafety) -> String {
    let mut out = format!(
        "Data safety of {} (declared by the developer)\n",
        line(&d.package)
    );
    if undeclared(d) {
        let _ = writeln!(out, "\n{UNDECLARED}");
    }
    for (name, items) in [
        ("Shared with third parties", &d.shared),
        ("Collected", &d.collected),
    ] {
        if items.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{name}:");
        for i in items {
            let purpose = if i.purpose.is_empty() {
                String::new()
            } else {
                format!(" ({})", line(&i.purpose))
            };
            let optional = if i.optional { ", optional" } else { "" };
            let _ = writeln!(
                out,
                "  {}: {}{purpose}{optional}",
                line(&i.category),
                line(&i.data)
            );
        }
    }
    if !d.security_practices.is_empty() {
        let _ = writeln!(out, "\nSecurity practices:");
        for p in &d.security_practices {
            let _ = writeln!(out, "  {}", line(p));
        }
    }
    if !d.privacy_policy.is_empty() {
        let _ = writeln!(out, "\nPrivacy policy: {}", line(&d.privacy_policy));
    }
    out
}

/// Left-aligned columns separated by two spaces.
pub fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let width = |c: usize| {
        rows.iter()
            .filter_map(|r| r.get(c))
            .map(|s| s.chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..columns).map(width).collect();
    let mut out = String::new();
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        let _ = writeln!(out, "{}", cells.join("  ").trim_end());
    }
    out
}

pub fn kind(k: FileKind) -> &'static str {
    match k {
        FileKind::Base => "base",
        FileKind::Split => "split",
        FileKind::Obb => "obb",
        FileKind::AssetPack => "asset_pack",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{app, delivery};

    #[test]
    fn cleans_hostile_text() {
        assert_eq!(
            clean("a\x1b[31mb\u{202e}c\u{e0041}\nd\u{200b}"),
            "a[31mbc\nd"
        );
        assert_eq!(clean("한국어 👩\u{200d}💻"), "한국어 👩\u{200d}💻");
        assert_eq!(line(" a \n\n b "), "a b");
    }

    #[test]
    fn redacts_urls_in_messages() {
        let s =
            redact_urls("GET https://play.example/x?token=SECRET failed (see http://a.b/c?d) at 3");
        assert_eq!(
            s,
            "GET https://play.example/... failed (see http://a.b/...) at 3"
        );
        assert_eq!(redact_urls("no url: 1://"), "no url: 1://");
        assert_eq!(redact_urls("https://host?sig=1"), "https://host/...");
    }

    #[test]
    fn shapes_apps() {
        let mut a = app("org.example.app");
        a.rating = 4.6;
        a.description = "é".repeat(DESCRIPTION_CHARS + 1);
        a.permissions = (0..PERMISSIONS + 1).map(|i| format!("p{i}")).collect();
        let full = app_full(&a);
        assert_eq!(full["rating"], json!(4.6));
        assert!(full.get("changes").is_none(), "empty fields are left out");
        assert_eq!(full["contains_ads"], json!(false), "booleans stay");
        assert_eq!(full["free"], json!(true));
        let unknown = App {
            free: false,
            price: String::new(),
            ..a.clone()
        };
        assert!(app_full(&unknown).get("free").is_none() && price(&unknown).is_empty());
        let paid = App {
            free: false,
            price: "$2".into(),
            ..a.clone()
        };
        assert_eq!(
            (&app_brief(&paid)["free"], &app_brief(&paid)["price"]),
            (&json!(false), &json!("$2"))
        );
        assert!(full.get("min_sdk").is_none(), "0 means unknown");
        let d = app_detail(&a);
        assert_eq!(
            d["description"].as_str().unwrap().chars().count(),
            DESCRIPTION_CHARS + 1
        );
        assert_eq!(d["shortened"], json!(["description", "permissions"]));
        assert_eq!(d["permission_count"], json!(PERMISSIONS + 1));
        assert!(app_brief(&a).get("description").is_none());
    }

    #[test]
    fn an_empty_declaration_is_not_a_clean_bill() {
        let none = DataSafety {
            package: "org.a.a".into(),
            ..DataSafety::default()
        };
        assert!(safety(&none, false)["note"]
            .as_str()
            .unwrap()
            .contains("no declaration"));
        assert!(safety_text(&none).contains("no declaration"));
        let some = DataSafety {
            shared: vec![DataSafetyItem::default()],
            ..none
        };
        assert!(safety(&some, false).get("note").is_none());
    }

    #[test]
    fn hides_urls_unless_asked() {
        let d = delivery("org.example.app", 7);
        assert!(!files(&d, false).to_string().contains("http"));
        assert!(files(&d, true).to_string().contains("SECRET"));
    }

    #[test]
    fn formats() {
        assert_eq!(size(999), "999 B");
        assert_eq!(size(45_200_000), "45.2 MB");
        assert_eq!(count(1_500_000), "1M");
        assert_eq!(cut("한국어", 2), ("한국…".into(), true));
        assert_eq!(
            table(&[vec!["a".into(), "b".into()], vec!["cc".into(), "d".into()]]),
            "a   b\ncc  d\n"
        );
    }
}
