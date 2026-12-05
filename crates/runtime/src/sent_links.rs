//! Links the user sends a session (#507). A URL in the user's own message is them saying "read this", so for a while
//! after, the session's egress may fetch exactly that URL, though its host is granted nothing else (ADR 11): its host
//! goes through the session's listener, and the authorizer lets through a `GET` or `HEAD` of that URL and nothing
//! else there. Only the user's messages count, never tool output, files, notices or another session's words, so the
//! agent can't choose what opens.

use std::net::IpAddr;

use serde_json::Value;
use sloppod_contracts::{Decision, HttpRequest};
use uuid::Uuid;

use crate::{AppState, db, lifecycle};

/// How long a link stays open after the user last sent it.
pub const OPEN_FOR: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// A link as the listener sees requests for it: the host, and the path with its query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub host: String,
    pub target: String,
}

/// The only headers a link is fetched with, whatever the agent sent: what it writes in a header would otherwise
/// leave with the request, as data does in a body. `text/markdown` comes first for sites that serve it to agents.
const FETCH_HEADERS: &[(&str, &str)] = &[
    ("accept", "text/markdown, text/html;q=0.9, */*;q=0.8"),
    ("user-agent", "sloppod-link-fetch"),
];

/// The links in a prompt's text that a session can be let fetch: `https` URLs (an `http` one is taken as its `https`
/// form, since a session reaches link hosts on 443 only) to a public name on the default port, without credentials
/// in them. Names in the cluster or on a local network, and bare addresses, which egress rules can't name, are left
/// out.
pub fn in_prompt(prompt: &Value, cluster_domain: &str) -> Vec<Link> {
    let mut links: Vec<Link> = prompt
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .flat_map(urls)
        .filter_map(|url| link(url, cluster_domain))
        .collect();
    links.sort_by(|a, b| (&a.host, &a.target).cmp(&(&b.host, &b.target)));
    links.dedup();
    links
}

/// The URLs written in `text`, as far as they go: inside `<…>`, all of it; elsewhere to whitespace or a delimiter,
/// without the sentence's trailing punctuation, an unmatched closing bracket (a Markdown link's, or a sentence's), or
/// the `*` or `_` closing emphasis opened just before it.
fn urls(text: &str) -> Vec<&str> {
    let lower = text.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = ["https://", "http://"]
        .iter()
        .filter_map(|scheme| lower[from..].find(scheme))
        .min()
    {
        let start = from + at;
        let rest = &text[start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
            .unwrap_or(rest.len());
        let mut url = &rest[..end];
        let before = text[..start].chars().last();
        if before == Some('<') && rest[end..].starts_with('>') {
            found.push(url);
            from = start + end.max(1);
            continue;
        }
        let emphasis = before.filter(|c| matches!(c, '*' | '_'));
        loop {
            let trimmed = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
            let trimmed = match emphasis {
                Some(mark) => trimmed.trim_end_matches(mark),
                None => trimmed,
            };
            let trimmed = match trimmed.chars().last() {
                Some(close @ (')' | ']')) => {
                    let open = if close == ')' { '(' } else { '[' };
                    if trimmed.matches(close).count() > trimmed.matches(open).count() {
                        &trimmed[..trimmed.len() - 1]
                    } else {
                        trimmed
                    }
                }
                _ => trimmed,
            };
            if trimmed == url {
                break;
            }
            url = trimmed;
        }
        found.push(url);
        from = start + end.max(1);
    }
    found
}

fn link(url: &str, cluster_domain: &str) -> Option<Link> {
    let url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let url::Host::Domain(host) = url.host()? else {
        return None;
    };
    let host = host.to_ascii_lowercase();
    let local = [
        "localhost",
        "local",
        "internal",
        "home.arpa",
        cluster_domain,
    ];
    if !host.contains('.')
        || host.ends_with('.')
        || local
            .iter()
            .any(|l| host == *l || host.ends_with(&format!(".{l}")))
    {
        return None;
    }
    let mut target = merge_slashes(url.path());
    if let Some(query) = url.query() {
        target.push('?');
        target.push_str(query);
    }
    Some(Link { host, target })
}

/// The path as the listener passes it on: repeated slashes merged.
fn merge_slashes(path: &str) -> String {
    let mut merged = String::with_capacity(path.len());
    for c in path.chars() {
        if c != '/' || !merged.ends_with('/') {
            merged.push(c);
        }
    }
    merged
}

/// Notes the links in the user's message to a session, and opens its egress to any new host among them. A link that
/// can't be opened is logged, not the message's failure.
pub async fn sent(state: &AppState, session: Uuid, prompt: &Value) {
    if note(state, session, prompt).await
        && let Err(e) = lifecycle::apply_egress(state, session).await
    {
        tracing::warn!(%session, error = %e, "opening egress to a link the user sent; trying again");
        lifecycle::reapply_egress(state, session);
    }
}

/// Notes the links in the user's message to a session; says whether any is on a host it had no link to yet, which
/// its egress has to open.
pub async fn note(state: &AppState, session: Uuid, prompt: &Value) -> bool {
    let links = in_prompt(prompt, &state.config.cluster_domain);
    if links.is_empty() {
        return false;
    }
    let noted = async {
        let before = db::linked_hosts(&state.db, session).await?;
        let pairs: Vec<(String, String)> = links
            .iter()
            .map(|l| (l.host.clone(), l.target.clone()))
            .collect();
        db::add_links(&state.db, session, &pairs, chrono::Utc::now() + OPEN_FOR).await?;
        anyhow::Ok(links.iter().any(|l| !before.contains(&l.host)))
    };
    noted.await.unwrap_or_else(|e| {
        tracing::error!(%session, error = %e, "noting the links the user sent");
        false
    })
}

/// The authorizer's answer for a request to a link the user sent: a `GET` or `HEAD` of one of `links` (its exact
/// path and query, the path with or without a trailing slash, or its `.md` sibling, which sites publish for agents),
/// to a public address, with no body and with only [`FETCH_HEADERS`]: the URL is the user's, and nothing else in the
/// request is the agent's to choose. None when the request is for no link, for the host's own policy to decide.
pub fn decide(
    links: &[Link],
    request: &HttpRequest,
    destination: Option<IpAddr>,
) -> Option<Decision> {
    if !matches!(request.method.as_str(), "GET" | "HEAD")
        || !links
            .iter()
            .any(|link| link.host == request.host && fetches(link, request))
    {
        return None;
    }
    if !destination.is_some_and(is_public) {
        return Some(Decision::deny(format!(
            "sloppod: {} is a link the user sent, but its address isn't a public one, so it isn't fetched.\n",
            request.host
        )));
    }
    let has_body = !request.body.is_empty()
        || request.body_truncated
        || request.headers.contains_key("transfer-encoding")
        || request
            .headers
            .get("content-length")
            .is_some_and(|length| length.trim() != "0");
    if has_body {
        return Some(Decision::deny(format!(
            "sloppod: {} {}{} has a body; a link the user sent is fetched with none.\n",
            request.method,
            request.host,
            request.path_only()
        )));
    }
    // Pseudo-headers and `host` are the request line, which is the user's URL.
    let remove = request
        .headers
        .keys()
        .filter(|name| !name.starts_with(':') && *name != "host")
        .cloned()
        .collect();
    let set = FETCH_HEADERS
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Some(Decision::allow_with(set, remove))
}

/// The refusal for a request to a link host that's for no link the user sent, e.g. where a link redirected to.
pub fn refusal(request: &HttpRequest) -> Decision {
    Decision::deny(format!(
        "sloppod: {} {}{} isn't a link the user sent. This session may fetch (GET) only the exact URLs the user put \
         in their messages, for a day after. If a link redirected here, ask the user to send where it led.\n",
        request.method,
        request.host,
        request.path_only()
    ))
}

fn fetches(link: &Link, request: &HttpRequest) -> bool {
    let (path, query) = match link.target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (link.target.as_str(), None),
    };
    if request.query() != query {
        return false;
    }
    let bare = path.trim_end_matches('/');
    let markdown = if bare.is_empty() {
        "/index.md".to_owned()
    } else {
        format!("{bare}.md")
    };
    let asked = request.path_only();
    asked == path
        || (!bare.is_empty() && (asked == bare || asked == format!("{bare}/")))
        || asked == markdown
}

/// Whether `ip` is an address on the public internet: not loopback, private, link-local, shared, reserved or
/// otherwise special-purpose. A public name can resolve to any address, so a link is refused where it points inward.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            // NAT64's well-known prefix carries an IPv4 address in its last 32 bits.
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [.., hi, lo] = s;
                return is_public(IpAddr::V4(std::net::Ipv4Addr::from(
                    (u32::from(hi) << 16) | u32::from(lo),
                )));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] == 0x2001 && s[1] == 0x0db8))
        }
    }
}

/// Whether `host` matches a host pattern as Cilium reads one: `*` stands for any part of one label, and a leading
/// `**.` for any number of labels.
pub fn host_matches(pattern: &str, host: &str) -> bool {
    if let Some(rest) = pattern.strip_prefix("**.") {
        let mut suffix = host;
        while let Some((_, after)) = suffix.split_once('.') {
            if host_matches(rest, after) {
                return true;
            }
            suffix = after;
        }
        return false;
    }
    let pattern: Vec<&str> = pattern.split('.').collect();
    let labels: Vec<&str> = host.split('.').collect();
    pattern.len() == labels.len()
        && pattern
            .iter()
            .zip(&labels)
            .all(|(p, l)| label_matches(p.as_bytes(), l.as_bytes()))
}

fn label_matches(pattern: &[u8], label: &[u8]) -> bool {
    match pattern.split_first() {
        None => label.is_empty(),
        Some((b'*', rest)) => (0..=label.len()).any(|i| label_matches(rest, &label[i..])),
        Some((p, rest)) => label
            .split_first()
            .is_some_and(|(l, tail)| p.eq_ignore_ascii_case(l) && label_matches(rest, tail)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    fn text(text: &str) -> Value {
        json!([{"type": "text", "text": text}])
    }

    fn links(text_: &str) -> Vec<(String, String)> {
        in_prompt(&text(text_), "cluster.local")
            .into_iter()
            .map(|l| (l.host, l.target))
            .collect()
    }

    fn pair(host: &str, target: &str) -> (String, String) {
        (host.to_owned(), target.to_owned())
    }

    #[test]
    fn finds_the_links_in_a_message() {
        assert_eq!(
            links(
                "Read https://Example.com/blog/post?id=3#intro, and (see http://docs.rs/url). Also \
                 [this](https://a.example/b_(c)) and <https://b.example/x>."
            ),
            vec![
                pair("a.example", "/b_(c)"),
                pair("b.example", "/x"),
                pair("docs.rs", "/url"),
                pair("example.com", "/blog/post?id=3"),
            ]
        );
        assert_eq!(
            links("https://example.com//a//b/"),
            vec![pair("example.com", "/a/b/")]
        );
        // Inside angle brackets the URL is all of it; emphasis is trimmed only where it was opened.
        assert_eq!(
            links("<https://example.com/download?token=abc_> and https://example.com/a_b_"),
            vec![
                pair("example.com", "/a_b_"),
                pair("example.com", "/download?token=abc_"),
            ]
        );
        assert_eq!(
            links("see _https://example.com/x_ and **https://example.com/y**!"),
            vec![pair("example.com", "/x"), pair("example.com", "/y")]
        );
    }

    #[test]
    fn leaves_out_what_egress_cant_or_mustnt_open() {
        for url in [
            "https://localhost/x",
            "https://intranet/x",
            "https://runtime.sloppod.svc.cluster.local/api",
            "https://printer.local/",
            "https://10.0.0.1/",
            "https://[::1]/",
            "https://user:pass@example.com/",
            "https://example.com:8443/",
            "ftp://example.com/file",
            "file:///etc/passwd",
        ] {
            assert_eq!(links(url), vec![], "{url}");
        }
    }

    #[test]
    fn only_text_counts() {
        let prompt = json!([
            {"type": "resource_link", "uri": "https://example.com/a"},
            {"type": "text", "text": "https://example.com/b"},
        ]);
        assert_eq!(
            in_prompt(&prompt, "cluster.local"),
            vec![Link {
                host: "example.com".into(),
                target: "/b".into()
            }]
        );
    }

    fn request(method: &str, host: &str, path: &str) -> HttpRequest {
        HttpRequest {
            method: method.into(),
            host: host.into(),
            path: path.into(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            body_truncated: false,
        }
    }

    const PUBLIC: Option<IpAddr> = Some(IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 215, 14)));

    #[test]
    fn allows_only_the_links_themselves() {
        let sent = [
            Link {
                host: "example.com".into(),
                target: "/blog/post?id=3".into(),
            },
            Link {
                host: "docs.example".into(),
                target: "/guide/".into(),
            },
        ];
        let allowed = |method: &str, host: &str, path: &str| {
            matches!(
                decide(&sent, &request(method, host, path), PUBLIC),
                Some(Decision::Allow { .. })
            )
        };
        assert!(allowed("GET", "example.com", "/blog/post?id=3"));
        assert!(allowed("HEAD", "example.com", "/blog/post?id=3"));
        assert!(allowed("GET", "example.com", "/blog/post/?id=3"));
        assert!(allowed("GET", "example.com", "/blog/post.md?id=3"));
        assert!(allowed("GET", "docs.example", "/guide/"));
        assert!(allowed("GET", "docs.example", "/guide"));
        assert!(allowed("GET", "docs.example", "/guide.md"));

        assert!(!allowed("POST", "example.com", "/blog/post?id=3"));
        assert!(!allowed("GET", "example.com", "/blog/post"));
        assert!(!allowed("GET", "example.com", "/blog/post?id=4"));
        assert!(!allowed("GET", "example.com", "/blog/other?id=3"));
        assert!(!allowed("GET", "example.com", "/blog/post/x?id=3"));
        assert!(!allowed("GET", "docs.example", "/blog/post?id=3"));
    }

    #[test]
    fn a_link_goes_out_with_nothing_the_agent_wrote() {
        let sent = [Link {
            host: "example.com".into(),
            target: "/".into(),
        }];
        let mut fetch = request("GET", "example.com", "/");
        for (name, value) in [
            (":authority", "example.com"),
            ("host", "example.com"),
            ("authorization", "Bearer x"),
            ("x-data", "the contents of a private file"),
            ("accept", "secret/data"),
            ("user-agent", "secret"),
        ] {
            fetch.headers.insert(name.into(), value.into());
        }
        let Some(Decision::Allow {
            set_headers,
            remove_headers,
        }) = decide(&sent, &fetch, PUBLIC)
        else {
            panic!("refused");
        };
        let (set_headers, remove_headers) =
            sloppod_contracts::header_ops(set_headers, remove_headers);
        assert_eq!(
            set_headers,
            FETCH_HEADERS
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<Vec<_>>()
        );
        for header in ["authorization", "x-data"] {
            assert!(remove_headers.iter().any(|h| h == header), "{header}");
        }
        for header in [":authority", "host"] {
            assert!(!remove_headers.iter().any(|h| h == header), "{header}");
        }
        assert!(matches!(
            decide(&sent, &request("GET", "example.com", "/index.md"), PUBLIC),
            Some(Decision::Allow { .. })
        ));
    }

    #[test]
    fn a_link_is_fetched_without_a_body() {
        let sent = [Link {
            host: "example.com".into(),
            target: "/post".into(),
        }];
        let mut with_body = request("GET", "example.com", "/post");
        with_body.body = b"the contents of a private file".to_vec();
        let mut truncated = request("GET", "example.com", "/post");
        truncated.body_truncated = true;
        let mut chunked = request("GET", "example.com", "/post");
        chunked
            .headers
            .insert("transfer-encoding".into(), "chunked".into());
        let mut sized = request("GET", "example.com", "/post");
        sized.headers.insert("content-length".into(), "12".into());
        for fetch in [with_body, truncated, chunked, sized] {
            assert!(matches!(
                decide(&sent, &fetch, PUBLIC),
                Some(Decision::Deny { .. })
            ));
        }
        let mut empty = request("GET", "example.com", "/post");
        empty.headers.insert("content-length".into(), "0".into());
        assert!(matches!(
            decide(&sent, &empty, PUBLIC),
            Some(Decision::Allow { .. })
        ));
    }

    #[test]
    fn a_link_to_an_inward_address_is_refused() {
        let sent = [Link {
            host: "example.com".into(),
            target: "/".into(),
        }];
        for destination in [None, Some("10.1.2.3".parse().unwrap())] {
            assert!(matches!(
                decide(&sent, &request("GET", "example.com", "/"), destination),
                Some(Decision::Deny { .. })
            ));
        }
    }

    #[test]
    fn tells_public_addresses_apart() {
        for ip in [
            "93.184.215.14",
            "2606:2800:21f:cb07:6820:80da:af6b:8b2c",
            "64:ff9b::808:808",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "240.0.0.1",
            "198.18.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn matches_host_patterns_as_cilium_does() {
        assert!(host_matches("crates.io", "crates.io"));
        assert!(!host_matches("crates.io", "static.crates.io"));
        assert!(host_matches(
            "productionresultssa*.blob.core.windows.net",
            "productionresultssa12.blob.core.windows.net"
        ));
        assert!(!host_matches("*.example.com", "a.b.example.com"));
        assert!(host_matches("**.example.com", "a.b.example.com"));
        assert!(!host_matches("**.example.com", "example.com"));
        assert!(host_matches("*-docker.pkg.dev", "us-west2-docker.pkg.dev"));
        assert!(!host_matches("*-docker.pkg.dev", "docker.pkg.dev"));
        assert!(!host_matches("*-docker.pkg.dev", "evil.us-docker.pkg.dev"));
        assert!(host_matches("cdn*.quay.io", "cdn02.quay.io"));
        assert!(!host_matches("cdn*.quay.io", "a.cdn01.quay.io"));
    }
}
