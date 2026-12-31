// SPDX-License-Identifier: GPL-3.0-or-later
//! Checks tool arguments against the JSON Schema we publish, so the two cannot drift apart.
//! Covers exactly the keywords used in `tools.rs`.
use borealis_core::{check_package, Error, Result};
use serde_json::Value;

/// The published form of the package name rule; `check_package` enforces it.
pub const PACKAGE_PATTERN: &str = r"^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$";

pub fn check(schema: &Value, value: &Value, at: &str) -> Result<()> {
    let fail = |why: String| Err(Error::InvalidInput(format!("{at} {why}")));
    let limit = |key: &str| schema[key].as_u64();
    match schema["type"].as_str() {
        Some("object") => {
            let Some(map) = value.as_object() else {
                return fail("must be an object".into());
            };
            for name in schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !map.contains_key(name) {
                    return fail(format!("needs {name:?}"));
                }
            }
            for (name, value) in map {
                match schema["properties"].get(name) {
                    Some(schema) => check(schema, value, name)?,
                    None => {
                        let known: Vec<&str> = schema["properties"]
                            .as_object()
                            .into_iter()
                            .flatten()
                            .map(|(k, _)| k.as_str())
                            .collect();
                        return fail(format!("has no {name:?}; known: {}", known.join(", ")));
                    }
                }
            }
        }
        Some("array") => {
            let Some(list) = value.as_array() else {
                return fail("must be an array".into());
            };
            let len = list.len() as u64;
            if limit("minItems").is_some_and(|m| len < m)
                || limit("maxItems").is_some_and(|m| len > m)
            {
                return fail(format!(
                    "must have {} to {} items",
                    schema["minItems"], schema["maxItems"]
                ));
            }
            for item in list {
                check(&schema["items"], item, at)?;
            }
        }
        Some("string") => {
            let Some(s) = value.as_str() else {
                return fail("must be a string".into());
            };
            let len = s.chars().count() as u64;
            if limit("minLength").is_some_and(|m| len < m)
                || limit("maxLength").is_some_and(|m| len > m)
            {
                return fail(format!(
                    "must be {} to {} characters long",
                    schema["minLength"], schema["maxLength"]
                ));
            }
            if schema["pattern"] == PACKAGE_PATTERN {
                check_package(s)?;
            }
            if let Some(allowed) = schema["enum"].as_array() {
                if !allowed.contains(value) {
                    return fail(format!("must be one of {}", schema["enum"]));
                }
            }
        }
        Some("integer") => {
            let Some(n) = integer(value) else {
                return fail("must be a non-negative integer".into());
            };
            if limit("minimum").is_some_and(|m| n < m) || limit("maximum").is_some_and(|m| n > m) {
                return fail(format!(
                    "must be between {} and {}",
                    schema["minimum"], schema["maximum"]
                ));
            }
        }
        Some("boolean") if !value.is_boolean() => return fail("must be true or false".into()),
        _ => {}
    }
    Ok(())
}

/// JSON Schema counts 5.0 as an integer, and some clients send it that way.
pub fn integer(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let f = v.as_f64()?;
        (f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0).then_some(f as u64)
    })
}
