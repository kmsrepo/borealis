// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi, Copyright Aurora OSS
//! Public play.google.com web lane: search, charts, listings. No account, no session.
//!
//! This lane has no version code, download size, permissions or offer type; those [`App`] fields
//! keep their defaults, and `min_sdk`/`target_sdk` are 0 when Play does not state them. Apps in a
//! listing (every method but [`WebClient::details`]) also come without the long texts,
//! screenshots, certificates and developer contacts.
mod dig;
mod map;
mod request;
mod rpc;

use borealis_core::*;
use request::{DETAIL_FIELDS, LISTING_FIELDS};
use rpc::Rpc;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Public chart name and the one the web RPC takes.
const CHARTS: [(&str, &str); 3] = [
    ("top_free", "topselling_free"),
    ("top_grossing", "topgrossing"),
    ("top_paid", "topselling_paid"),
];
/// Largest `limit` of [`WebClient::top`].
pub const MAX_TOP: u32 = 100;
/// Full details run to about 30 KB each, a listing row to 2 KB, so rows go in larger batches:
/// one request covers a whole search page.
const DETAILS_PER_REQUEST: usize = 20;
const ROWS_PER_REQUEST: usize = 50;

#[derive(Clone)]
pub struct WebClient {
    http: Http,
    locale: Locale,
}

impl WebClient {
    pub fn new(http: Http, locale: Locale) -> Self {
        Self { http, locale }
    }

    /// Searches apps in Play's order. Pass [`AppPage::next`] with the same query for the next
    /// page; a token that is damaged, expired or from another query is [`Error::InvalidInput`].
    pub fn search(&self, query: &str, next: Option<&str>) -> Result<AppPage> {
        let query = check_query(query)?;
        let rpc = match next {
            Some(token) => request::search_next(page_token::open(query, token)?),
            None => request::search(query),
        };
        let payload = match (self.call_one(rpc), next) {
            (Err(Error::NotFound(_)), Some(_)) => {
                return Err(Error::InvalidInput(
                    "Play no longer accepts this page token, start the search again".into(),
                ))
            }
            (Err(Error::NotFound(_)), None) => Value::Null,
            (result, _) => result?,
        };
        let (packages, next) = map::search(&payload);
        Ok(AppPage {
            title: query.to_owned(),
            apps: self.rows(packages)?,
            next: next.map(|token| page_token::seal(query, &token)),
        })
    }

    /// Completions for a partial query, at most ten.
    pub fn suggest(&self, query: &str) -> Result<Vec<String>> {
        let payload = self.call_one(request::suggest(check_query(query)?))?;
        Ok(map::suggestions(&payload))
    }

    /// Full details in the order asked for. A package Play has no listing for in this country is
    /// left out, so compare by name when it matters.
    pub fn details(&self, packages: &[String]) -> Result<Vec<App>> {
        let mut seen = HashSet::new();
        let mut wanted = Vec::with_capacity(packages.len());
        for package in packages {
            if seen.insert(check_package(package)?) {
                wanted.push(package.clone());
            }
        }
        let mut found = self.fetch(&wanted, DETAIL_FIELDS, DETAILS_PER_REQUEST)?;
        Ok(wanted
            .iter()
            .filter_map(|package| found.remove(package))
            .collect())
    }

    /// `chart`: `top_free` | `top_grossing` | `top_paid`; `category`: an id from
    /// [`Self::categories`]; `limit`: 1 to [`MAX_TOP`]. Charts have a single page.
    pub fn top(&self, chart: &str, category: &str, limit: u32) -> Result<AppPage> {
        let web_chart = check_chart(chart)?;
        if !(1..=MAX_TOP).contains(&limit) {
            return Err(Error::InvalidInput(format!(
                "limit must be 1 to {MAX_TOP}, got {limit}"
            )));
        }
        let mut rpcs = vec![request::top(web_chart, category, limit)];
        // Play answers an unknown category with an empty chart, so check it against the live
        // list, in the same request. The three groups are always valid.
        if !matches!(category, "APPLICATION" | "GAME" | "FAMILY") {
            rpcs.push(request::categories());
        }
        let mut answers = self.call(&rpcs)?.into_iter();
        let chart_answer = answers.next();
        if let Some(list) = answers.next() {
            check_category(category, &parse_categories(&list?)?)?;
        }
        let mut packages = map::chart(&chart_answer.transpose()?.unwrap_or_default());
        packages.truncate(limit as usize);
        let title = format!("{chart} {category}");
        Ok(AppPage {
            title,
            apps: self.rows(packages)?,
            next: None,
        })
    }

    /// Every category of apps and games, plus the groups `APPLICATION`, `GAME` and `FAMILY`.
    /// Titles are in the client's language, except the one of `APPLICATION`, which Play lacks.
    pub fn categories(&self) -> Result<Vec<Category>> {
        parse_categories(&self.call_one(request::categories())?)
    }

    /// Titled groups such as "Similar apps" and "More by <developer>". Each is complete as far
    /// as this API goes: `next` is always `None`.
    pub fn similar(&self, package: &str) -> Result<Vec<AppPage>> {
        let payload = self.call_one(request::similar(check_package(package)?))?;
        let clusters = map::clusters(&payload);
        let mut wanted: Vec<String> = Vec::new();
        for name in clusters.iter().flat_map(|(_, names)| names) {
            if !wanted.contains(name) {
                wanted.push(name.clone());
            }
        }
        let rows: HashMap<String, App> = self
            .rows(wanted)?
            .into_iter()
            .map(|app| (app.package.clone(), app))
            .collect();
        let page = |(title, names): (String, Vec<String>)| AppPage {
            title,
            apps: names
                .iter()
                .filter_map(|name| rows.get(name).cloned())
                .collect(),
            next: None,
        };
        Ok(clusters.into_iter().map(page).collect())
    }

    /// The developer's "Data safety" declaration. All lists are empty when there is none.
    pub fn data_safety(&self, package: &str) -> Result<DataSafety> {
        let payload = self.call_one(request::data_safety(check_package(package)?))?;
        map::data_safety(package, &payload)
            .ok_or_else(|| Error::NotFound(format!("no listing for {package}")))
    }

    fn call(&self, rpcs: &[Rpc]) -> Result<Vec<Result<Value>>> {
        rpc::call(&self.http, &self.locale, rpcs)
    }

    fn call_one(&self, rpc: Rpc) -> Result<Value> {
        self.call(&[rpc])?.pop().unwrap_or(Ok(Value::Null))
    }

    /// Fills in listing rows, in the given order. A package without a listing keeps its name.
    fn rows(&self, packages: Vec<String>) -> Result<Vec<App>> {
        let mut found = self.fetch(&packages, LISTING_FIELDS, ROWS_PER_REQUEST)?;
        Ok(packages
            .iter()
            .map(|p| found.remove(p).unwrap_or_else(|| map::stub(p)))
            .collect())
    }

    /// Metadata of the packages Play knows, `batch` of them per HTTP request.
    fn fetch(
        &self,
        packages: &[String],
        fields: &[u16],
        batch: usize,
    ) -> Result<HashMap<String, App>> {
        let mut found = HashMap::with_capacity(packages.len());
        for chunk in packages.chunks(batch) {
            let rpcs: Vec<Rpc> = chunk.iter().map(|p| request::metadata(p, fields)).collect();
            for (package, answer) in chunk.iter().zip(self.call(&rpcs)?) {
                let app = match answer {
                    Err(Error::NotFound(_)) => None,
                    answer => map::app(package, &answer?),
                };
                found.extend(app.map(|app| (package.clone(), app)));
            }
        }
        Ok(found)
    }
}

fn check_query(query: &str) -> Result<&str> {
    match query.trim() {
        "" => Err(Error::InvalidInput("the query is empty".into())),
        query => Ok(query),
    }
}

fn check_chart(chart: &str) -> Result<&'static str> {
    CHARTS
        .iter()
        .find(|(name, _)| *name == chart)
        .map(|(_, web)| *web)
        .ok_or_else(|| {
            let valid = CHARTS.map(|(name, _)| name).join(", ");
            Error::InvalidInput(format!("unknown chart {chart:?}, use one of: {valid}"))
        })
}

fn check_category(category: &str, valid: &[Category]) -> Result<()> {
    if valid.iter().any(|c| c.id == category) {
        return Ok(());
    }
    let valid: Vec<&str> = valid.iter().map(|c| c.id.as_str()).collect();
    Err(Error::InvalidInput(format!(
        "unknown category {category:?}, use one of: {}",
        valid.join(", ")
    )))
}

fn parse_categories(payload: &Value) -> Result<Vec<Category>> {
    let found = map::categories(payload);
    // The first entry is ours, not Play's.
    if found.len() < 2 {
        return Err(Error::Parse("Play sent no category list".into()));
    }
    Ok(found)
}

/// [`AppPage::next`] of a search: `s1.<checksum>.<Play's token>`. The checksum covers the query
/// too: Play would answer another query's token with that query's results, and a token mangled in
/// a copy only with an unspecific error.
mod page_token {
    use super::{Error, Result};

    const VERSION: &str = "s1";

    pub fn seal(query: &str, token: &str) -> String {
        format!("{VERSION}.{:08x}.{token}", checksum(query, token))
    }

    pub fn open<'a>(query: &str, sealed: &'a str) -> Result<&'a str> {
        let mut parts = sealed.splitn(3, '.');
        let mut next = || parts.next().unwrap_or_default();
        let (version, sum, token) = (next(), next(), next());
        if version != VERSION
            || token.is_empty()
            || sum != format!("{:08x}", checksum(query, token))
        {
            return Err(Error::InvalidInput(
                "the page token is damaged or belongs to another query; pass `next` unchanged, \
                 with the same query"
                    .into(),
            ));
        }
        Ok(token)
    }

    /// FNV-1a. This catches mistakes; it is not a signature.
    fn checksum(query: &str, token: &str) -> u32 {
        let bytes = query.bytes().chain([0xff]).chain(token.bytes());
        bytes.fold(0x811c_9dc5, |hash, b| {
            (hash ^ u32::from(b)).wrapping_mul(0x0100_0193)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> WebClient {
        WebClient::new(Http::new(), Locale::default())
    }

    fn invalid<T>(result: Result<T>) -> String {
        match result {
            Err(Error::InvalidInput(message)) => message,
            Err(other) => panic!("expected InvalidInput, got {other:?}"),
            Ok(_) => panic!("expected InvalidInput, got a result"),
        }
    }

    #[test]
    fn client_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<WebClient>();
    }

    /// None of these may reach the network.
    #[test]
    fn bad_input_is_rejected_up_front() {
        let c = client();
        invalid(c.search(" \n", None));
        invalid(c.suggest(""));
        invalid(c.details(&["org.ok.app".into(), "../etc".into()]));
        invalid(c.similar("nope"));
        invalid(c.data_safety("a.b/c"));
        let message = invalid(c.top("movers_shakers", "GAME", 10));
        assert!(
            message.contains("top_free, top_grossing, top_paid"),
            "{message}"
        );
        invalid(c.top("top_free", "GAME", 0));
        invalid(c.top("top_free", "GAME", MAX_TOP + 1));
        assert!(c.details(&[]).unwrap().is_empty());
    }

    #[test]
    fn unknown_category_lists_the_valid_ones() {
        let valid = ["TOOLS", "GAME_WORD"].map(|id| Category {
            id: id.into(),
            title: "".into(),
        });
        assert!(check_category("TOOLS", &valid).is_ok());
        let message = invalid(check_category("tools", &valid));
        assert!(message.contains("TOOLS, GAME_WORD"), "{message}");
        assert!(matches!(
            parse_categories(&Value::Null),
            Err(Error::Parse(_))
        ));
    }

    #[test]
    fn page_tokens() {
        let query = "\u{d55c}\u{ae00} \"\u{1f98a}\"";
        let sealed = page_token::seal(query, "IABi.fK-_=");
        assert_eq!(page_token::open(query, &sealed).unwrap(), "IABi.fK-_=");
        invalid(page_token::open("other", &sealed));
        let c = client();
        for bad in [
            "",
            "s1",
            "s1..",
            "s1.00000000.",
            "garbage",
            "\u{1f98a}",
            &sealed[..sealed.len() - 1],
        ] {
            invalid(c.search(query, Some(bad)));
        }
    }
}
