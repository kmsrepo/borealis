// SPDX-License-Identifier: GPL-3.0-or-later
//! Turns the small HTML subset Play uses in store texts into plain text.

/// Drops tags, keeps line breaks and decodes entities (once). Control characters other than
/// newline and tab are removed, so the result is safe to print on a terminal.
pub fn to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(['<', '&']) {
        push(&mut out, &rest[..start]);
        rest = &rest[start..];
        let used = if rest.starts_with('<') {
            tag(rest, &mut out)
        } else {
            entity(rest).map(|(len, c)| {
                push(&mut out, c.encode_utf8(&mut [0; 4]));
                len
            })
        };
        // Not markup after all: keep the character itself. Both are one byte long.
        let used = used.unwrap_or_else(|| {
            out.push_str(&rest[..1]);
            1
        });
        rest = &rest[used..];
    }
    push(&mut out, rest);
    out.trim().to_owned()
}

fn push(out: &mut String, text: &str) {
    out.extend(
        text.chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
    );
}

/// Handles the tag `rest` starts with and returns its length, or `None` if it is not a tag.
fn tag(rest: &str, out: &mut String) -> Option<usize> {
    let body = &rest[1..rest.find('>')?];
    let name = body.strip_prefix('/').unwrap_or(body);
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '!') {
        return None;
    }
    let name = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    match name.to_ascii_lowercase().as_str() {
        "br" => out.push('\n'),
        "p" | "div" | "li" | "ul" | "ol" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            if !out.is_empty() && !out.ends_with('\n') =>
        {
            out.push('\n');
        }
        _ => {}
    }
    Some(body.len() + 2)
}

/// Decodes the entity `rest` starts with into its length and character.
fn entity(rest: &str) -> Option<(usize, char)> {
    const LONGEST: usize = 12;
    let end = rest.bytes().take(LONGEST).position(|b| b == b';')?;
    let name = &rest[1..end];
    let c = match name.strip_prefix('#') {
        Some(number) => {
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?)?
        }
        None => match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => ' ',
            "ndash" => '\u{2013}',
            "mdash" => '\u{2014}',
            "lsquo" => '\u{2018}',
            "rsquo" => '\u{2019}',
            "ldquo" => '\u{201c}',
            "rdquo" => '\u{201d}',
            "laquo" => '\u{ab}',
            "raquo" => '\u{bb}',
            "hellip" => '\u{2026}',
            "bull" => '\u{2022}',
            "middot" => '\u{b7}',
            "copy" => '\u{a9}',
            "reg" => '\u{ae}',
            "trade" => '\u{2122}',
            "deg" => '\u{b0}',
            "times" => '\u{d7}',
            "euro" => '\u{20ac}',
            "pound" => '\u{a3}',
            _ => return None,
        },
    };
    // A numeric non-breaking space reads like the named one.
    Some((end + 1, if c == '\u{a0}' { ' ' } else { c }))
}

#[cfg(test)]
mod tests {
    use super::to_text;

    #[test]
    fn breaks_and_tags() {
        assert_eq!(
            to_text("<b>One</b><br>Two<br/><br />Three<BR>"),
            "One\nTwo\n\nThree"
        );
        assert_eq!(
            to_text("<p>a</p><p class=\"x\">b</p><ul><li>c</li><li>d</li></ul>"),
            "a\nb\nc\nd"
        );
        assert_eq!(
            to_text("see <a href=\"https://x.y/?a=1&amp;b=2\">this</a>!"),
            "see this!"
        );
        assert_eq!(to_text("line\nkept"), "line\nkept");
    }

    #[test]
    fn entities() {
        assert_eq!(
            to_text("a &amp; b &lt;c&gt; don&#39;t &#x1F600;"),
            "a & b <c> don't \u{1f600}"
        );
        assert_eq!(to_text("&amp;lt;b&amp;gt;"), "&lt;b&gt;");
        assert_eq!(to_text("x&nbsp;y&#160;z"), "x y z");
        assert_eq!(
            to_text("&unknown; &#xD800; &#99999999999; AT&T; &"),
            "&unknown; &#xD800; &#99999999999; AT&T; &"
        );
    }

    #[test]
    fn stray_markup_and_multibyte_text_survive() {
        assert_eq!(to_text("I <3 this, 1 < 2"), "I <3 this, 1 < 2");
        assert_eq!(to_text("a <b"), "a <b");
        assert_eq!(
            to_text("&\u{ac00}\u{ac00}\u{ac00}\u{ac00}\u{ac00}; <\u{1f600}>"),
            "&\u{ac00}\u{ac00}\u{ac00}\u{ac00}\u{ac00}; <\u{1f600}>"
        );
        assert_eq!(to_text(""), "");
    }

    #[test]
    fn control_characters_are_dropped() {
        assert_eq!(
            to_text("a\u{1b}[31mb&#27;[0m\r\nc\td&#0;"),
            "a[31mb[0m\nc\td"
        );
    }
}
