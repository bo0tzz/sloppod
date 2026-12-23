//! Link previews of published pages (ADR 34, 2026-12-22): a page names its preview image as a path in its own
//! publication, since the agent that writes it never sees the link, and unfurlers need an absolute URL. When an HTML
//! file is served, the URLs of its OpenGraph and Twitter tags in its head are made absolute under the link it was
//! requested at. The snapshot keeps the bytes the owner approved; only the response differs.

use url::Url;

/// The `property` or `name` of the `<meta>` tags whose `content` is a URL that unfurlers fetch or link to.
const URL_PROPERTIES: &[&str] = &[
    "og:image",
    "og:image:url",
    "og:image:secure_url",
    "og:url",
    "twitter:image",
    "twitter:image:src",
];

/// `html` with the relative URLs of its head's OpenGraph and Twitter `<meta>` tags resolved against `page`, the URL
/// it's served at, where they resolve to a URL under `within`, its publication's link. Absolute values, relative ones
/// that resolve elsewhere, anything else in the page and bytes after its head stay as they are; `None` when nothing
/// changes.
pub fn absolute(html: &[u8], page: &Url, within: &str) -> Option<Vec<u8>> {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0;
    while let Some(at) = find(html, i, b"<") {
        let rest = &html[at..];
        if rest.starts_with(b"<!--") {
            i = find(html, at + 4, b"-->").map_or(html.len(), |end| end + 3);
            continue;
        }
        let lead = usize::from(matches!(rest.get(1), Some(b'/' | b'!')));
        let name_end = at
            + 1
            + lead
            + rest[1 + lead..]
                .iter()
                .take_while(|b| !b.is_ascii_whitespace() && !matches!(**b, b'/' | b'>'))
                .count();
        let name = &html[at + 1..name_end];
        if name.len() == lead {
            i = at + 1;
            continue;
        }
        if name.eq_ignore_ascii_case(b"body") || name.eq_ignore_ascii_case(b"/head") {
            break;
        }
        let (attributes, end) = attributes(html, name_end);
        if name.eq_ignore_ascii_case(b"meta")
            && let Some(edit) = meta(html, &attributes, page, within)
        {
            edits.push(edit);
        }
        i = end;
        // A script's, style's or title's text isn't markup: skip it whole.
        for raw in [&b"script"[..], b"style", b"title", b"textarea"] {
            if name.eq_ignore_ascii_case(raw) {
                i = end_tag(html, i, raw);
            }
        }
    }
    if edits.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(html.len() + 256);
    let mut from = 0;
    for (start, end, value) in edits {
        out.extend_from_slice(&html[from..start]);
        out.push(b'"');
        out.extend_from_slice(escape(&value).as_bytes());
        out.push(b'"');
        from = end;
    }
    out.extend_from_slice(&html[from..]);
    Some(out)
}

/// An attribute: its name, and its value's span (with its quotes) in the page, if it has one.
struct Attribute<'a> {
    name: &'a [u8],
    value: Option<(usize, usize)>,
}

impl Attribute<'_> {
    /// The value, unquoted and with its character references decoded.
    fn text(&self, html: &[u8]) -> Option<String> {
        let (start, end) = self.value?;
        let raw = &html[start..end];
        let raw = match raw.first() {
            Some(b'"' | b'\'') if raw.len() >= 2 => &raw[1..raw.len() - 1],
            _ => raw,
        };
        decode(std::str::from_utf8(raw).ok()?)
    }
}

/// The attributes of the tag whose name ends at `i`, and where the tag ends.
fn attributes(html: &[u8], mut i: usize) -> (Vec<Attribute<'_>>, usize) {
    let mut found = Vec::new();
    loop {
        while i < html.len() && (html[i].is_ascii_whitespace() || html[i] == b'/') {
            i += 1;
        }
        if i >= html.len() {
            return (found, i);
        }
        if html[i] == b'>' {
            return (found, i + 1);
        }
        let start = i;
        while i < html.len()
            && !matches!(html[i], b'=' | b'>' | b'/')
            && !html[i].is_ascii_whitespace()
        {
            i += 1;
        }
        let name = &html[start..i.max(start + 1).min(html.len())];
        i = i.max(start + 1);
        let mut j = i;
        while j < html.len() && html[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= html.len() || html[j] != b'=' {
            found.push(Attribute { name, value: None });
            continue;
        }
        j += 1;
        while j < html.len() && html[j].is_ascii_whitespace() {
            j += 1;
        }
        let value_start = j;
        match html.get(j) {
            Some(&q @ (b'"' | b'\'')) => {
                j = find(html, j + 1, &[q]).map_or(html.len(), |e| e + 1);
            }
            _ => {
                while j < html.len() && html[j] != b'>' && !html[j].is_ascii_whitespace() {
                    j += 1;
                }
            }
        }
        found.push(Attribute {
            name,
            value: Some((value_start, j)),
        });
        i = j;
    }
}

/// A `<meta>` tag's edit: its `content`'s span and the absolute URL for it, when it's one of [`URL_PROPERTIES`] with a
/// relative URL.
fn meta(
    html: &[u8],
    attributes: &[Attribute],
    page: &Url,
    within: &str,
) -> Option<(usize, usize, String)> {
    let attribute = |name: &str| {
        attributes
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name.as_bytes()))
    };
    let property = ["property", "name"]
        .into_iter()
        .filter_map(|n| attribute(n)?.text(html))
        .next()?;
    if !URL_PROPERTIES
        .iter()
        .any(|p| p.eq_ignore_ascii_case(property.trim()))
    {
        return None;
    }
    let content = attribute("content")?;
    let value = content.text(html)?;
    let value = value.trim();
    if value.is_empty()
        || !matches!(
            Url::parse(value),
            Err(url::ParseError::RelativeUrlWithoutBase)
        )
    {
        return None;
    }
    let resolved = page
        .join(value)
        .ok()
        .filter(|u| u.as_str().starts_with(within))?;
    let (start, end) = content.value?;
    Some((start, end, resolved.to_string()))
}

fn find(html: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    html.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Where the raw text from `from` ends: at its element's end tag, `</name` followed by whitespace, `/` or `>`.
fn end_tag(html: &[u8], mut from: usize, name: &[u8]) -> usize {
    let close = [b"</", name].concat();
    while let Some(at) = find_ignore_case(html, from, &close) {
        match html.get(at + close.len()) {
            None => return html.len(),
            Some(b) if b.is_ascii_whitespace() || matches!(b, b'/' | b'>') => return at,
            Some(_) => from = at + 1,
        }
    }
    html.len()
}

fn find_ignore_case(html: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    html.get(from..)?
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
        .map(|p| p + from)
}

/// The character references a URL in an attribute is likely to hold; `None` for one it doesn't know, which it leaves
/// the value to keep as written rather than guess.
fn decode(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.bytes().take(12).position(|b| b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => return None,
        }
    }
    out.push_str(rest);
    Some(out)
}

/// A URL as a double-quoted attribute's value.
fn escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://pub.example/public/tok/";

    fn page() -> Url {
        Url::parse("https://pub.example/public/tok/docs/index.html").unwrap()
    }

    fn rewrite(html: &str) -> String {
        String::from_utf8(absolute(html.as_bytes(), &page(), LINK).unwrap_or_else(|| html.into()))
            .unwrap()
    }

    #[test]
    fn relative_urls_in_the_head_become_absolute_under_the_page() {
        let html = r#"<!doctype html><html><head><title>T</title>
<meta property="og:title" content="preview.png">
<meta property="og:image" content="preview.png">
<META NAME='twitter:image' CONTENT='../img/a b.png'>
<meta content=/x.png property=og:image:secure_url />
<meta property="og:url" content="./">
</head><body><meta property="og:image" content="late.png"></body></html>"#;
        let out = rewrite(html);
        assert!(
            out.contains(r#"<meta property="og:title" content="preview.png">"#),
            "{out}"
        );
        assert!(out.contains(r#"<meta property="og:image" content="https://pub.example/public/tok/docs/preview.png">"#), "{out}");
        assert!(out.contains(r#"<META NAME='twitter:image' CONTENT="https://pub.example/public/tok/img/a%20b.png">"#), "{out}");
        // One that resolves outside the publication, as from its host's root, points at nothing of it: it stays.
        assert!(
            out.contains(r#"<meta content=/x.png property=og:image:secure_url />"#),
            "{out}"
        );
        assert!(
            out.contains(
                r#"<meta property="og:url" content="https://pub.example/public/tok/docs/">"#
            ),
            "{out}"
        );
        assert!(
            out.contains(r#"<meta property="og:image" content="late.png"></body>"#),
            "{out}"
        );
    }

    #[test]
    fn absolute_values_and_other_markup_stay() {
        let pages: [&[u8]; 10] = [
            br#"<head><meta-card property="og:image" content="a.png"></meta-card></head>"#,
            br#"<head><meta property="og:image" content="caf&eacute;.png"></head>"#,
            br#"<head><meta property="og:image" content="https://cdn.example/a.png"></head>"#,
            br#"<head><meta property="og:image" content="data:image/png;base64,AA"></head>"#,
            br#"<head><meta property="og:image" content=""></head>"#,
            br#"<head><!-- <meta property="og:image" content="a.png"> --></head>"#,
            br#"<head><script>"<meta property='og:image' content='a.png'>"</script></head>"#,
            br#"<head><meta property="og:image"></head>"#,
            br#"<head><meta property="og:image" content="../../../x.png"></head>"#,
            b"<head><meta property=\"og:image\" content=\"\xff.png\"></head>",
        ];
        for html in pages {
            assert_eq!(
                absolute(html, &page(), LINK),
                None,
                "{}",
                String::from_utf8_lossy(html)
            );
        }
    }

    #[test]
    fn references_are_decoded_and_escaped() {
        let out = rewrite(r#"<meta property="og:image" content="a.png?x=1&amp;y=&quot;2">"#);
        assert_eq!(
            out,
            r#"<meta property="og:image" content="https://pub.example/public/tok/docs/a.png?x=1&amp;y=%222">"#
        );
    }

    #[test]
    fn an_ampersand_before_multibyte_text_is_kept() {
        let out = rewrite(r#"<meta property="og:image" content="a.png?q=&ééééééé">"#);
        assert!(
            out.contains("/public/tok/docs/a.png?q=&amp;%C3%A9"),
            "{out}"
        );
    }

    #[test]
    fn a_title_s_text_is_not_markup() {
        let out = rewrite(
            r#"<head><title>Using <body> and <meta property="og:image" content="x.png"></title><meta property="og:image" content="p.png"></head>"#,
        );
        assert!(out.contains(r#"content="x.png""#), "{out}");
        assert!(
            out.contains(r#"content="https://pub.example/public/tok/docs/p.png""#),
            "{out}"
        );
    }

    #[test]
    fn raw_text_ends_only_at_its_own_end_tag() {
        let out = rewrite(
            r#"<head><script>let t = "</script-template><body><meta property='og:image' content='s.png'>";</script><meta property="og:image" content="p.png"></head>"#,
        );
        assert!(out.contains("content='s.png'"), "{out}");
        assert!(
            out.contains(r#"content="https://pub.example/public/tok/docs/p.png""#),
            "{out}"
        );
    }
}
