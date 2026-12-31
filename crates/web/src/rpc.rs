// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi, Copyright Aurora OSS
//! The `batchexecute` envelope: many RPCs in one POST, answered as frames in any order.
use borealis_core::{Error, Http, Locale, Request, Result};
use serde_json::{json, Value};
use std::{thread, time::Duration};

const URL: &str = "https://play.google.com/_/PlayStoreUi/data/batchexecute";
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// One call: Play's RPC id and its argument.
#[derive(Debug)]
pub(crate) struct Rpc {
    pub id: &'static str,
    pub args: Value,
}

/// Sends `rpcs` as one HTTP request. The answers line up with `rpcs`; one that failed inside an
/// otherwise good batch is an inner error.
pub(crate) fn call(http: &Http, locale: &Locale, rpcs: &[Rpc]) -> Result<Vec<Result<Value>>> {
    let request = Request {
        url: URL.into(),
        // The full tag, not just the language: `zh` alone answers in Simplified Chinese even
        // for Taiwan.
        query: vec![
            ("hl".into(), locale.bcp47()),
            ("gl".into(), locale.country.clone()),
        ],
        headers: vec![
            ("Origin".into(), "https://play.google.com".into()),
            (
                "Content-Type".into(),
                "application/x-www-form-urlencoded;charset=utf-8".into(),
            ),
        ],
        body: Some(encode(rpcs)),
    };
    let response = retry_once(RETRY_DELAY, || http.send(&request))?;
    parse(&response.body, rpcs)
}

fn retry_once<T>(delay: Duration, mut send: impl FnMut() -> Result<T>) -> Result<T> {
    send().or_else(|error| {
        let transient = match &error {
            Error::RateLimited(_) => false,
            // `retryable` covers every other status; a 4xx would only fail the same way again.
            Error::Server { code, .. } => *code >= 500,
            other => other.retryable(),
        };
        if !transient {
            return Err(error);
        }
        thread::sleep(delay);
        send()
    })
}

/// `f.req=[[["<rpc>","<argument JSON>",null,"<key>"],..]]`, form-encoded. The key is the RPC's
/// position in the batch.
fn encode(rpcs: &[Rpc]) -> Vec<u8> {
    let entry =
        |(i, rpc): (usize, &Rpc)| json!([rpc.id, rpc.args.to_string(), null, i.to_string()]);
    let entries: Vec<Value> = rpcs.iter().enumerate().map(entry).collect();
    let mut body = b"f.req=".to_vec();
    for byte in json!([entries]).to_string().bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => body.push(byte),
            b' ' => body.push(b'+'),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                body.extend([
                    b'%',
                    HEX[usize::from(byte >> 4)],
                    HEX[usize::from(byte & 15)],
                ]);
            }
        }
    }
    body
}

/// Reads the frames `["wrb.fr", <rpc>, <result as a JSON string>, _, _, <status>, <key>]`. The
/// body is line-oriented: an anti-hijacking line, chunk lengths, and lines of frames that also
/// hold bookkeeping siblings.
fn parse(body: &[u8], rpcs: &[Rpc]) -> Result<Vec<Result<Value>>> {
    let malformed = |what: String| Error::Parse(format!("malformed batchexecute answer: {what}"));
    let body = std::str::from_utf8(body).map_err(|e| malformed(e.to_string()))?;
    let mut answers: Vec<Option<Result<Value>>> = rpcs.iter().map(|_| None).collect();
    let mut any_frame = false;

    for line in body.lines().filter(|line| line.starts_with("[[\"")) {
        let frames: Vec<Value> =
            serde_json::from_str(line).map_err(|e| malformed(e.to_string()))?;
        for frame in frames.iter().filter(|f| f[0] == "wrb.fr") {
            any_frame = true;
            let Some(key) = frame[6].as_str().and_then(|key| key.parse::<usize>().ok()) else {
                continue;
            };
            let Some(answer) = answers.get_mut(key) else {
                continue;
            };
            if answer.is_none() {
                *answer = Some(match (frame[2].as_str(), frame[5][0].as_u64()) {
                    (Some(""), _) => Ok(Value::Null),
                    (Some(json), _) => {
                        serde_json::from_str(json).map_err(|e| malformed(e.to_string()))
                    }
                    (None, Some(status)) => Err(status_error(rpcs[key].id, status)),
                    (None, None) => Ok(Value::Null),
                });
            }
        }
    }
    if !any_frame {
        // For example the 200 page of a captive portal.
        return Err(malformed("no result frames".into()));
    }
    let missing = |rpc: &Rpc| Err(malformed(format!("no result for {}", rpc.id)));
    Ok(answers
        .into_iter()
        .zip(rpcs)
        .map(|(a, rpc)| a.unwrap_or_else(|| missing(rpc)))
        .collect())
}

/// A failed RPC carries a status in the numbering of gRPC. Only 3 (bad argument) and 5 (not
/// found) are confirmed against Play.
fn status_error(rpc: &str, status: u64) -> Error {
    let message = format!("Play answered {rpc} with status {status}");
    match status {
        3 => Error::Server { code: 400, message },
        5 => Error::NotFound(message),
        8 => Error::RateLimited(message),
        16 => Error::Unauthorized(message),
        14 => Error::Server { code: 503, message },
        _ => Error::Server { code: 500, message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(id: &'static str, args: Value) -> Rpc {
        Rpc { id, args }
    }

    fn form_decode(body: &[u8]) -> String {
        let mut out = Vec::new();
        let mut bytes = body.iter().copied();
        while let Some(b) = bytes.next() {
            out.push(match b {
                b'+' => b' ',
                b'%' => {
                    let hex = [bytes.next().unwrap(), bytes.next().unwrap()];
                    u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap()
                }
                b => b,
            });
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn any_text_survives_both_json_levels_and_the_form_encoding() {
        for text in [
            "firefox",
            "say \"hi\" \\o/",
            "line\nbreak\ttab",
            "\u{d55c}\u{ae00} \u{ac80}\u{c0c9}",
            "\u{1f98a} fox & co=1+1 100%",
            "\"]],[[\"evil",
        ] {
            let body = encode(&[rpc("a", json!([[text]])), rpc("b", json!([1]))]);
            assert!(body.is_ascii());
            assert_eq!(body.iter().filter(|&&b| b == b'&' || b == b'=').count(), 1);
            let decoded = form_decode(&body);
            let envelope: Value =
                serde_json::from_str(decoded.strip_prefix("f.req=").unwrap()).unwrap();
            assert_eq!(envelope[0].as_array().unwrap().len(), 2);
            assert_eq!(envelope[0][0][0], "a");
            assert_eq!(envelope[0][0][3], "0");
            assert_eq!(envelope[0][1][3], "1");
            let args: Value = serde_json::from_str(envelope[0][0][1].as_str().unwrap()).unwrap();
            assert_eq!(args[0][0], text);
        }
    }

    fn body(lines: &[Value]) -> Vec<u8> {
        let mut out = String::from(")]}'\n\n");
        for line in lines {
            let line = line.to_string();
            out.push_str(&format!("{}\n{line}\n", line.len()));
        }
        out.into_bytes()
    }

    fn three() -> [Rpc; 3] {
        [
            rpc("x", json!([])),
            rpc("y", json!([])),
            rpc("z", json!([])),
        ]
    }

    #[test]
    fn frames_are_matched_by_key_across_lines_and_siblings() {
        let raw = body(&[
            json!([
                ["wrb.fr", "z", "[\"third\"]", null, null, null, "2"],
                ["di", 12]
            ]),
            json!([["wrb.fr", "x", "[\"line\\nbreak\"]", null, null, null, "0"]]),
            json!([
                ["wrb.fr", "y", "null", null, null, null, "1"],
                ["af.httprm", 1, "2", 3]
            ]),
            json!([["wrb.fr", "x", "[\"repeat\"]", null, null, null, "0"]]),
            json!([
                ["wrb.fr", "q", "[]", null, null, null, "77"],
                ["wrb.fr", "q", "[]"]
            ]),
            json!([["e", 4, null, null, 99]]),
        ]);
        let answers: Vec<Value> = parse(&raw, &three())
            .unwrap()
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            answers,
            [json!(["line\nbreak"]), Value::Null, json!(["third"])]
        );
    }

    #[test]
    fn failures_inside_a_batch_stay_with_their_rpc() {
        let raw = body(&[json!([
            ["wrb.fr", "x", null, null, null, [5], "0"],
            ["wrb.fr", "y", null, null, null, [3], "1"],
        ])]);
        let answers = parse(&raw, &three()).unwrap();
        assert!(matches!(answers[0], Err(Error::NotFound(_))));
        assert!(matches!(answers[1], Err(Error::Server { code: 400, .. })));
        assert!(
            matches!(answers[2], Err(Error::Parse(_))),
            "an unanswered RPC is not silent"
        );
    }

    #[test]
    fn foreign_or_cut_off_bodies_are_parse_errors() {
        for raw in [
            &b"<html>log in to the wifi</html>"[..],
            b"",
            b"[[\"wrb.fr",
            b"\xff\xfe",
        ] {
            assert!(
                matches!(parse(raw, &three()), Err(Error::Parse(_))),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn retries_once_and_only_when_it_can_help() {
        let attempts = |error: fn() -> Error| {
            let mut n = 0;
            let result: Result<()> = retry_once(Duration::ZERO, || {
                n += 1;
                Err(error())
            });
            assert!(result.is_err());
            n
        };
        assert_eq!(attempts(|| Error::Network("reset".into())), 2);
        assert_eq!(
            attempts(|| Error::Server {
                code: 503,
                message: String::new()
            }),
            2
        );
        assert_eq!(
            attempts(|| Error::Server {
                code: 400,
                message: String::new()
            }),
            1
        );
        assert_eq!(attempts(|| Error::RateLimited(String::new())), 1);
        assert_eq!(attempts(|| Error::NotFound(String::new())), 1);
    }
}
