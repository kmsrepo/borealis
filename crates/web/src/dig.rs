// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi, Copyright Aurora OSS
//! Safe access to Play's positional JSON. The payloads carry no key names and are ragged, so a
//! missing or differently typed node reads as empty and never panics.
use serde_json::Value;

/// A node of a payload, or nothing. JSON `null` counts as nothing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Node<'a>(Option<&'a Value>);

impl<'a> Node<'a> {
    pub fn new(value: &'a Value) -> Self {
        Self(Some(value).filter(|v| !v.is_null()))
    }

    /// Walks down by array index, one step per path element.
    pub fn at(self, path: &[usize]) -> Self {
        let step = |node: &'a Value, &index: &usize| field(node.as_array()?, index);
        Self(
            self.0
                .and_then(|root| path.iter().try_fold(root, step))
                .filter(|v| !v.is_null()),
        )
    }

    pub fn is_list(self) -> bool {
        self.0.is_some_and(Value::is_array)
    }

    pub fn str(self, path: &[usize]) -> &'a str {
        self.at(path).0.and_then(Value::as_str).unwrap_or_default()
    }

    /// Accepts a number or a numeric string.
    pub fn f64(self, path: &[usize]) -> f64 {
        let number = match self.at(path).0 {
            Some(Value::String(s)) => s.parse().ok(),
            Some(v) => v.as_f64(),
            None => None,
        };
        number.filter(|n: &f64| n.is_finite()).unwrap_or(0.0)
    }

    /// Goes through [`Self::f64`] because Play may write a count as `5.0E9`. Counts stay far
    /// below 2^53, so nothing is lost; a negative number reads as 0.
    pub fn u64(self, path: &[usize]) -> u64 {
        self.f64(path) as u64
    }

    pub fn bool(self, path: &[usize]) -> bool {
        self.at(path).0.and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn items(self, path: &[usize]) -> impl Iterator<Item = Node<'a>> {
        self.at(path)
            .0
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(Node::new)
    }
}

/// Reads one field of a JSPB message. When the high fields are sparse, Play ends the array early
/// with an object keyed by field number (index + 1): `[["name"], {"85": [..]}]`. A field value is
/// never itself an object, so a trailing object is always that extension.
fn field(array: &[Value], index: usize) -> Option<&Value> {
    match array.split_last() {
        Some((Value::Object(extension), dense)) if index >= dense.len() => {
            extension.get(&(index + 1).to_string())
        }
        _ => array.get(index),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_and_mistyped_nodes_read_as_empty() {
        let v = json!([null, "text", 7, [true, "x"], {}]);
        let n = Node::new(&v);
        assert_eq!(n.str(&[0]), "");
        assert_eq!(n.str(&[2]), "");
        assert_eq!(n.str(&[1, 0, 5]), "");
        assert_eq!(n.str(&[99]), "");
        assert_eq!(n.f64(&[1]), 0.0);
        assert!(!n.bool(&[2]));
        assert!(n.bool(&[3, 0]));
        assert_eq!(n.items(&[1]).count(), 0);
        assert_eq!(n.items(&[3]).count(), 2);
        assert!(!n.at(&[0]).is_list());
        assert_eq!(Node::new(&Value::Null).str(&[]), "");
        assert_eq!(Node::new(&json!("root")).str(&[]), "root");
    }

    #[test]
    fn numbers() {
        let v = json!([5.0e9, 5_000_000_000_u64, -3, "42", 4.5]);
        let n = Node::new(&v);
        assert_eq!(n.u64(&[0]), 5_000_000_000);
        assert_eq!(n.u64(&[1]), 5_000_000_000);
        assert_eq!(n.u64(&[2]), 0);
        assert_eq!(n.u64(&[3]), 42);
        assert_eq!(n.f64(&[4]), 4.5);
    }

    #[test]
    fn sparse_and_dense_messages_read_the_same() {
        let sparse = json!([["Ludo King"], {"85": [false, false, ["Albania"]]}]);
        let mut dense = vec![json!(["Ludo King"])];
        dense.resize(84, Value::Null);
        dense.push(json!([false, false, ["Albania"]]));
        let dense = Value::Array(dense);
        for payload in [&sparse, &dense] {
            let n = Node::new(payload);
            assert_eq!(n.str(&[0, 0]), "Ludo King");
            assert_eq!(n.str(&[84, 2, 0]), "Albania");
            assert!(!n.at(&[85]).is_list());
            assert!(!n.at(&[1]).is_list());
        }
        let only_extension = json!([{"85": ["x"]}]);
        assert_eq!(Node::new(&only_extension).str(&[84, 0]), "x");
        assert!(!Node::new(&only_extension).at(&[0]).is_list());
    }
}
