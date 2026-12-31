// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi, Copyright Aurora OSS
//! The RPCs of Play's web client. The files in `tokens/` (also from gplayapi) and the `*_TREE`
//! constants are opaque field selectors captured from that client: copy them exactly.
use crate::rpc::Rpc;
use serde_json::{json, Value};
use std::sync::LazyLock;

/// Play's document type for an Android app.
const APP: u8 = 7;

static SEARCH: LazyLock<Value> = LazyLock::new(|| parse(include_str!("tokens/search.json")));
static STREAM: LazyLock<Value> = LazyLock::new(|| parse(include_str!("tokens/stream.json")));
static METADATA_TREE: LazyLock<Value> = LazyLock::new(|| {
    parse("[[[1,null,1],null,[[[]]],null,null,null,null,[null,2],null,null,null,null,null,null,null,null,null,null,null,null,null,null,[1]],[null,[[[]]],null,null,[1]],[null,[[[]]],null,[1]],[null,[[[]]]],null,null,null,null,[[[[]]]],[[[[]]]]]")
});
static DATA_SAFETY_TREE: LazyLock<Value> = LazyLock::new(|| {
    parse("[[[1,null,1],null,[[null,[]]],null,null,null,null,[null,2],null,null,null,null,null,null,null,null,null,null,null,null,null,null,[1]],[null,[[null,[]]],null,null,[1]],[null,[[null,[]]],null,[1]],[null,[[null,[]]]],null,null,null,null,[[[null,[]]]],[[[null,[]]]]]")
});

/// Field numbers of the app message, one more than the index the mapper reads. Play rejects the
/// call for a number it does not know, so add only confirmed ones.
pub(crate) const DETAIL_FIELDS: &[u16] = &[
    1, 10, 14, 20, 49, 52, 58, 69, 70, 72, 73, 74, 79, 80, 96, 100, 141, 145, 146,
];
/// What a listing row needs; about a tenth of the size of the full set.
pub(crate) const LISTING_FIELDS: &[u16] = &[1, 10, 14, 20, 49, 52, 58, 69, 74, 80, 96, 141, 146];

fn parse(token: &str) -> Value {
    serde_json::from_str(token).expect("built-in token is valid JSON")
}

pub(crate) fn metadata(package: &str, fields: &[u16]) -> Rpc {
    app_message(package, fields, &METADATA_TREE)
}

pub(crate) fn data_safety(package: &str) -> Rpc {
    app_message(package, &[1, 100, 138], &DATA_SAFETY_TREE)
}

fn app_message(package: &str, fields: &[u16], tree: &Value) -> Rpc {
    Rpc {
        id: "Ws7gDc",
        args: json!([null, null, [fields], tree, null, [[package, APP]]]),
    }
}

pub(crate) fn search(query: &str) -> Rpc {
    let args = json!([[[], &*SEARCH, [query], 4, [null, 1], null, null, []]]);
    Rpc { id: "lGYRle", args }
}

pub(crate) fn search_next(token: &str) -> Rpc {
    Rpc {
        id: "qnKhOb",
        args: json!([[null, &*SEARCH, null, token]]),
    }
}

pub(crate) fn suggest(query: &str) -> Rpc {
    Rpc {
        id: "teXCtc",
        args: json!([null, [query], [10], [2, 1], 4]),
    }
}

/// `chart` in the web form, without the `apps_` prefix of the native API.
pub(crate) fn top(chart: &str, category: &str, limit: u32) -> Rpc {
    let mut stream = STREAM.clone();
    // `[8,[20,50]]`: the second number is the page size.
    if let Some(size) = stream.pointer_mut("/0/1/1") {
        *size = limit.into();
    }
    Rpc {
        id: "vyAe2",
        args: json!([[null, stream, [2, chart, category]]]),
    }
}

pub(crate) fn categories() -> Rpc {
    Rpc {
        id: "KT5WVe",
        args: json!([1]),
    }
}

pub(crate) fn similar(package: &str) -> Rpc {
    let args = json!([
        [null, [package, APP], null, [[3, [6]], null, null, [1, 8]]],
        [1]
    ]);
    Rpc { id: "ag2B9c", args }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_parse_and_the_query_lands_in_its_slot() {
        let query = "say \"hi\" \\o/\n\u{d55c}\u{ae00} \u{1f98a}";
        let args: Value = serde_json::from_str(&search(query).args.to_string()).unwrap();
        assert_eq!(args[0][2][0], query);
        assert_eq!(args[0][1][0], json!([10, [10, 50]]));
        assert_eq!(suggest(query).args[1][0], query);
        assert_eq!(search_next("tok").args[0][3], "tok");
    }

    #[test]
    fn chart_limit_replaces_the_page_size_only() {
        let args = top("topgrossing", "GAME", 7).args;
        assert_eq!(args[0][1][0], json!([8, [20, 7]]));
        assert_eq!(args[0][2], json!([2, "topgrossing", "GAME"]));
        assert_eq!(STREAM[0], json!([8, [20, 50]]));
    }

    #[test]
    fn app_message_shape() {
        let args = metadata("a.b", LISTING_FIELDS).args;
        assert_eq!(args[2][0].as_array().unwrap().len(), LISTING_FIELDS.len());
        assert_eq!(args[3].as_array().unwrap().len(), 10);
        assert_eq!(args[5], json!([["a.b", 7]]));
        assert_eq!(data_safety("a.b").args[3].as_array().unwrap().len(), 10);
        assert!(LISTING_FIELDS.iter().all(|f| DETAIL_FIELDS.contains(f)));
    }
}
