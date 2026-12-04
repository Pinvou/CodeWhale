//! Shared DuckDuckGo / Bing SERP scrapers and spam filter.
//!
//! Covers the Bing HTML SERP, the Bing `format=rss` channel, and the
//! DuckDuckGo HTML SERP. Only the user agent is shared with `web_run` in
//! production; `web_run`'s DuckDuckGo parser use is test-only drift
//! protection. The Bing parsers — HTML SERP and `format=rss` — serve the
//! search lane both `web_search` and `web.run`'s search action reach
//! through `execute_search`, so their behavior is pinned by this module's
//! tests rather than by a shared direct caller. The element regexes run on
//! raw item blocks, so markup-literal text inside a `<![CDATA[…]]>`
//! description can still be mistaken for the real `<title>`/`<link>` — the
//! escaped (`&lt;title&gt;`) form Bing actually emits is immune; a true
//! XML parser is the only complete fix and is deliberately not pulled in
//! for this shape.

use base64::{Engine as _, engine::general_purpose};
use regex::Regex;
use std::sync::OnceLock;

/// Shared browser-like user agent for public SERP scraping and image search.
/// Both `web_search` and `web_run` send this so scrape behavior (including
/// bot-challenge rates) stays identical between the two surfaces.
pub(crate) const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";

/// One parsed search hit: title, absolute URL, optional snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapedSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
}

// Cached regex patterns for HTML parsing
static TITLE_RE: OnceLock<Regex> = OnceLock::new();
static SNIPPET_RE: OnceLock<Regex> = OnceLock::new();
static TAG_RE: OnceLock<Regex> = OnceLock::new();
static BING_RESULT_RE: OnceLock<Regex> = OnceLock::new();
static BING_TITLE_RE: OnceLock<Regex> = OnceLock::new();
static BING_SNIPPET_RE: OnceLock<Regex> = OnceLock::new();
static BING_RSS_ITEM_RE: OnceLock<Regex> = OnceLock::new();
static BING_RSS_TITLE_RE: OnceLock<Regex> = OnceLock::new();
static BING_RSS_LINK_RE: OnceLock<Regex> = OnceLock::new();
static BING_RSS_DESCRIPTION_RE: OnceLock<Regex> = OnceLock::new();

fn get_title_re() -> &'static Regex {
    TITLE_RE.get_or_init(|| {
        Regex::new(r#"<a[^>]*class=\"result__a\"[^>]*href=\"([^\"]+)\"[^>]*>(.*?)</a>"#)
            .expect("title regex pattern is valid")
    })
}

fn get_snippet_re() -> &'static Regex {
    SNIPPET_RE.get_or_init(|| {
        Regex::new(
            r#"<a[^>]*class=\"result__snippet\"[^>]*>(.*?)</a>|<div[^>]*class=\"result__snippet\"[^>]*>(.*?)</div>"#,
        )
        .expect("snippet regex pattern is valid")
    })
}

fn get_tag_re() -> &'static Regex {
    TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("tag regex pattern is valid"))
}

fn get_bing_result_re() -> &'static Regex {
    BING_RESULT_RE.get_or_init(|| {
        Regex::new(r#"(?is)<li[^>]*class=\"[^\"]*\bb_algo\b[^\"]*\"[^>]*>(.*?)</li>"#)
            .expect("bing result regex pattern is valid")
    })
}

fn get_bing_title_re() -> &'static Regex {
    BING_TITLE_RE.get_or_init(|| {
        Regex::new(r#"(?is)<h2[^>]*>.*?<a[^>]*href=\"([^\"]+)\"[^>]*>(.*?)</a>"#)
            .expect("bing title regex pattern is valid")
    })
}

fn get_bing_snippet_re() -> &'static Regex {
    BING_SNIPPET_RE.get_or_init(|| {
        Regex::new(r#"(?is)<div[^>]*class=\"[^\"]*\bb_caption\b[^\"]*\"[^>]*>.*?<p[^>]*>(.*?)</p>"#)
            .expect("bing snippet regex pattern is valid")
    })
}

fn get_bing_rss_item_re() -> &'static Regex {
    BING_RSS_ITEM_RE.get_or_init(|| {
        // Attributes on `<item>` (e.g. RDF's `rdf:about`) must not hide the
        // element, but a self-closing `<item/>` carries no content: requiring
        // whitespace before any attribute keeps it from matching as an
        // opening tag and swallowing the following real item's block.
        Regex::new(r#"(?is)<item(?:\s[^>]*)?>(.*?)</item>"#)
            .expect("bing rss item regex pattern is valid")
    })
}

fn get_bing_rss_title_re() -> &'static Regex {
    BING_RSS_TITLE_RE.get_or_init(|| {
        // Same attribute tolerance as `<item>`/`<link>`: intermediary-served
        // channels can attach attributes (`<title type="html">`), and a
        // title is mandatory — an unmatched title would drop the whole item.
        Regex::new(r#"(?is)<title(?:\s[^>]*)?>(.*?)</title>"#)
            .expect("bing rss title regex pattern is valid")
    })
}

fn get_bing_rss_link_re() -> &'static Regex {
    BING_RSS_LINK_RE.get_or_init(|| {
        // The RSS `<link>` element can carry attributes on intermediary-served
        // channels, so whitespace-led attributes are accepted. A self-closing
        // `<link/>` is deliberately NOT matched as an opening tag: it carries
        // no URL, and treating it as an opener would swallow the text up to
        // the next real `</link>` (or yield an empty href).
        Regex::new(r#"(?is)<link(?:\s[^>]*)?>(.*?)</link>"#)
            .expect("bing rss link regex pattern is valid")
    })
}

fn get_bing_rss_description_re() -> &'static Regex {
    BING_RSS_DESCRIPTION_RE.get_or_init(|| {
        // Attribute tolerance as above; an unmatched description only drops
        // the snippet, but the tolerance costs nothing and keeps the four
        // RSS patterns symmetric.
        Regex::new(r#"(?is)<description(?:\s[^>]*)?>(.*?)</description>"#)
            .expect("bing rss description regex pattern is valid")
    })
}

/// Parse DuckDuckGo HTML SERP results. Known spam-domain hits are omitted.
pub fn parse_duckduckgo_results(html: &str, max_results: usize) -> Vec<ScrapedSearchResult> {
    let title_re = get_title_re();
    let snippet_re = get_snippet_re();
    let snippets: Vec<String> = snippet_re
        .captures_iter(html)
        .filter_map(|cap| cap.get(1).or_else(|| cap.get(2)))
        .map(|m| normalize_text(m.as_str()))
        .collect();

    let mut results = Vec::new();
    for (idx, cap) in title_re.captures_iter(html).enumerate() {
        if results.len() >= max_results {
            break;
        }
        let href = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let title_raw = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let title = normalize_text(title_raw);
        if title.is_empty() {
            continue;
        }
        let url = normalize_duckduckgo_url(href);
        if is_known_spam_url(&url) {
            continue;
        }
        let snippet = snippets
            .get(idx)
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());

        results.push(ScrapedSearchResult {
            title,
            url,
            snippet,
        });
    }

    results
}

/// Parse Bing HTML SERP results. Known spam-domain hits are omitted.
pub fn parse_bing_results(html: &str, max_results: usize) -> Vec<ScrapedSearchResult> {
    let mut results = Vec::new();
    for cap in get_bing_result_re().captures_iter(html) {
        if results.len() >= max_results {
            break;
        }
        let Some(block) = cap.get(1).map(|m| m.as_str()) else {
            continue;
        };
        let Some(title_cap) = get_bing_title_re().captures(block) else {
            continue;
        };
        let href = title_cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let title_raw = title_cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let title = normalize_text(title_raw);
        if title.is_empty() {
            continue;
        }
        let snippet = get_bing_snippet_re()
            .captures(block)
            .and_then(|snippet_cap| snippet_cap.get(1))
            .map(|m| normalize_text(m.as_str()))
            .filter(|s| !s.is_empty());

        let url = normalize_bing_url(href);
        if is_known_spam_url(&url) {
            continue;
        }
        results.push(ScrapedSearchResult {
            title,
            url,
            snippet,
        });
    }
    results
}

/// Parse the Bing `format=rss` SERP channel: an RSS 2.0 feed whose fixed
/// `<item>` blocks carry title/link/description with direct URLs (no
/// `/ck/a` click tracking and a fraction of the HTML SERP size). Text
/// ordering differs from [`normalize_text`]: the RSS description carries
/// escaped HTML (`&lt;b&gt;`), so entities must be decoded before the tags
/// can be stripped. Links still go through [`normalize_bing_url`], which
/// handles both direct URLs and `/ck/a` wrappers. Known spam-domain hits
/// are omitted. The scanner matches `<item>` on the raw body before
/// per-field CDATA unwrapping, so a `</item>` inside a CDATA section can
/// split or fabricate items; Bing's channel escapes markup rather than
/// using CDATA, and the field-level unwrapping covers the shapes it
/// actually emits.
pub fn parse_bing_rss_results(body: &str, max_results: usize) -> Vec<ScrapedSearchResult> {
    let mut results = Vec::new();
    for cap in get_bing_rss_item_re().captures_iter(body) {
        if results.len() >= max_results {
            break;
        }
        let Some(block) = cap.get(1).map(|m| m.as_str()) else {
            continue;
        };
        let Some(title_cap) = get_bing_rss_title_re().captures(block) else {
            continue;
        };
        let title = normalize_rss_text(title_cap.get(1).map(|m| m.as_str()).unwrap_or(""));
        if title.is_empty() {
            continue;
        }
        let href = get_bing_rss_link_re()
            .captures(block)
            .and_then(|link_cap| link_cap.get(1))
            .map(|m| m.as_str())
            .unwrap_or("");
        // Trim before treating the link as present AND before storing it:
        // `<link> url </link>` must neither slip through the guard nor be
        // cited with its padding.
        let url = normalize_bing_url(href.trim());
        if url.is_empty() {
            continue;
        }
        if is_known_spam_url(&url) {
            continue;
        }
        let snippet = get_bing_rss_description_re()
            .captures(block)
            .and_then(|desc_cap| desc_cap.get(1))
            .map(|m| normalize_rss_text(m.as_str()))
            .filter(|s| !s.is_empty());
        results.push(ScrapedSearchResult {
            title,
            url,
            snippet,
        });
    }
    results
}

/// Whether a response body is the Bing `format=rss` channel rather than an
/// HTML SERP (or a challenge interstitial). HTML pages carry `<link>` for
/// stylesheets but never an `<item>` element, so only the pair identifies
/// RSS when the XML prologue was trimmed by an intermediary.
pub fn looks_like_bing_rss(body: &str) -> bool {
    body.contains("<rss") || (body.contains("<item>") && body.contains("<link"))
}

/// Detect Bing bot-challenge interstitials. Two guards keep this from
/// discarding real results: the markers are interstitial copy that ordinary
/// pages do not carry — benign challenge-page script asset names such as
/// `PoWChallengeSolver` or `sj_cook` deliberately do NOT match — and
/// callers must gate on "zero parsed results" before consulting this
/// signal, exactly like [`is_duckduckgo_challenge`]. A result page that
/// happens to quote one of these words never reaches this check with
/// results attached. `query` is the user's search text, stripped from the
/// body before matching: a genuine zero-result page echoes the query back
/// ("Bing: <query> 没有找到..."), so a query that itself contains a marker
/// word ("验证码 平台") must not be misread as a challenge. The echo takes
/// more forms than the literal copy — Bing also embeds the query
/// percent-encoded in URLs (terms joined by `+`, spaces as `%20`, either
/// hex case) and HTML-escaped in attributes (including
/// `&quot;`/`&#39;`) — so every deterministic echo form is removed
/// before matching, and only page content that survives all of them can
/// flag a challenge. One residual is accepted: a genuine zero-result page
/// also lists related-search suggestions derived from the query, and a
/// suggestion containing a bare marker word survives every echo form —
/// such a page flags an actionable-but-wrong challenge error instead of
/// an honest empty result.
pub fn is_bing_challenge(body: &str, query: &str) -> bool {
    let body: std::borrow::Cow<'_, str> = if query.trim().is_empty() {
        std::borrow::Cow::Borrowed(body)
    } else {
        // Remove the raw echo first, then the derived echo forms: the
        // plus-joined percent-encoded URL form, the `%20`-joined form, and
        // the HTML-escaped form. Bing's edge serves lowercase hex in
        // echoed URLs (`%e4%b8%89`) while the canonical encoder emits
        // uppercase, so each percent form is scrubbed in both spellings.
        // Marker matching below stays case-insensitive as before.
        let mut owned = body.replace(query, "");
        let mut forms: Vec<String> = Vec::with_capacity(3);
        let terms: Vec<&str> = query.split_whitespace().collect();
        if terms.len() > 1 {
            forms.push(
                terms
                    .iter()
                    .map(|term| urlencoding::encode(term))
                    .collect::<Vec<_>>()
                    .join("+"),
            );
        }
        forms.push(urlencoding::encode(query).into_owned());
        forms.push(
            query
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#39;"),
        );
        for form in forms {
            if form.is_empty() || form == query {
                continue;
            }
            let lower_form = form.to_lowercase();
            for spelling in [form, lower_form] {
                owned = owned.replace(&spelling, "");
            }
        }
        std::borrow::Cow::Owned(owned)
    };
    let lower = body.to_lowercase();
    lower.contains("captcha")
        || lower.contains("verify you are human")
        || lower.contains("unusual traffic")
        || body.contains("人机验证")
        || body.contains("验证码")
        || body.contains("请完成验证")
}

/// Detect DuckDuckGo bot-challenge interstitial HTML.
pub fn is_duckduckgo_challenge(html: &str) -> bool {
    html.contains("anomaly-modal") || html.contains("Unfortunately, bots use DuckDuckGo too")
}

/// Evidence-based filter for the domain family in #964. A broad same-domain
/// ratio is not a spam signal: site-scoped searches and documentation hosts
/// legitimately return many results from one registrable domain.
fn is_known_spam_url(url: &str) -> bool {
    const KNOWN_SPAM_DOMAINS: &[&str] = &["forumgratuit.org"];

    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    KNOWN_SPAM_DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn normalize_duckduckgo_url(href: &str) -> String {
    if let Some(uddg) = extract_query_param(href, "uddg") {
        let decoded = percent_decode(&uddg);
        if !decoded.is_empty() {
            return decoded;
        }
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    if href.starts_with('/') {
        return format!("https://duckduckgo.com{href}");
    }
    href.to_string()
}

/// Normalize a Bing SERP result href, unwrapping `/ck/a?...&u=<base64>` redirects.
pub fn normalize_bing_url(href: &str) -> String {
    // Bing wraps every SERP result URL in a `/ck/a?...&u=<base64>` click-tracking
    // redirect, and in the raw HTML the separators are `&amp;` entities. Without
    // decoding entities first, `extract_query_param` looks for `u` but the actual
    // key is `amp;u`, so the real URL is never recovered and callers receive Bing's
    // tracking URL instead of the cited source. Decode entities before parsing.
    let href = decode_html_entities(href);
    let href = href.as_str();
    if let Some(encoded) = extract_query_param(href, "u") {
        let decoded = percent_decode(&encoded);
        let token = decoded.strip_prefix("a1").unwrap_or(&decoded);
        let mut padded = token.replace('-', "+").replace('_', "/");
        while !padded.len().is_multiple_of(4) {
            padded.push('=');
        }
        if let Ok(bytes) = general_purpose::STANDARD.decode(padded)
            && let Ok(url) = String::from_utf8(bytes)
            && (url.starts_with("http://") || url.starts_with("https://"))
        {
            return url;
        }
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    if href.starts_with('/') {
        return format!("https://www.bing.com{href}");
    }
    href.to_string()
}

fn normalize_text(text: &str) -> String {
    let stripped = strip_html_tags(text);
    let decoded = decode_html_entities(&stripped);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// RSS counterpart of [`normalize_text`] with the decode/strip order
/// reversed: the feed escapes inner markup as `&lt;b&gt;`, so entities must
/// become real tags before they can be stripped — the HTML order would
/// leave decoded angle-bracket text behind unstripped. CDATA wrappers are
/// unwrapped first (their inner text is taken verbatim), or the whole block
/// would either be dropped by the tag stripper or kept as literal
/// `<![CDATA[` debris.
fn normalize_rss_text(text: &str) -> String {
    let unwrapped = strip_cdata_wrappers(text);
    let decoded = decode_html_entities(&unwrapped);
    let stripped = strip_html_tags(&decoded);
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Take the inner text of every `<![CDATA[ ... ]]>` wrapper, leaving
/// surrounding plain text untouched.
fn strip_cdata_wrappers(text: &str) -> String {
    static CDATA_RE: OnceLock<Regex> = OnceLock::new();
    let re = CDATA_RE.get_or_init(|| {
        Regex::new(r"(?s)<!\[CDATA\[(.*?)\]\]>").expect("CDATA regex pattern is valid")
    });
    // Bing's channel does not use CDATA at all: skip the replace pass
    // (and its forced copy) when there is nothing to unwrap.
    if re.is_match(text) {
        re.replace_all(text, "$1").into_owned()
    } else {
        text.to_string()
    }
}

fn strip_html_tags(text: &str) -> String {
    get_tag_re().replace_all(text, "").to_string()
}

/// Decode common HTML named and numeric character references.
pub fn decode_html_entities(text: &str) -> String {
    static ENTITY_RE: OnceLock<Regex> = OnceLock::new();
    let re = ENTITY_RE.get_or_init(|| {
        Regex::new(r"&(?:#(\d+)|#x([0-9A-Fa-f]+)|([a-zA-Z]+));").expect("HTML entity regex")
    });

    re.replace_all(text, |caps: &regex::Captures| {
        if let Some(dec) = caps.get(1) {
            return dec
                .as_str()
                .parse::<u32>()
                .ok()
                .and_then(std::char::from_u32)
                .unwrap_or('\u{FFFD}')
                .to_string();
        }
        if let Some(hex) = caps.get(2) {
            return u32::from_str_radix(hex.as_str(), 16)
                .ok()
                .and_then(std::char::from_u32)
                .unwrap_or('\u{FFFD}')
                .to_string();
        }
        let named = caps.get(3).map(|m| m.as_str());
        match named {
            Some("amp") => "&",
            Some("lt") => "<",
            Some("gt") => ">",
            Some("quot") => "\"",
            Some("apos") => "'",
            Some("nbsp") => " ",
            Some("copy") => "\u{00A9}",
            Some("reg") => "\u{00AE}",
            Some("mdash") => "\u{2014}",
            Some("ndash") => "\u{2013}",
            Some("lsquo") => "\u{2018}",
            Some("rsquo") => "\u{2019}",
            Some("ldquo") => "\u{201C}",
            Some("rdquo") => "\u{201D}",
            Some("hellip") => "\u{2026}",
            _ => return caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string(),
        }
        .to_string()
    })
    .to_string()
}

/// One ASCII hex digit, case-insensitive.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a URL component. `+` becomes space (query-string
/// convention). Hex digits are validated on bytes, so a malformed escape
/// (`%X` before a multibyte char, `%` at the end) passes through instead
/// of slicing the input on a non-char boundary.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                    out.push(hi << 4 | lo);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
            }
            b'+' => out.push(b' '),
            _ => out.push(bytes[i]),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn extract_query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for part in query.split('&') {
        let mut iter = part.splitn(2, '=');
        let name = iter.next().unwrap_or("");
        if name == key {
            return iter.next().map(str::to_string);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression guard: Bing /ck/a redirect hrefs are HTML-entity-encoded
    // (`&amp;`). normalize_bing_url must decode entities before extracting the
    // `u=` base64 payload, otherwise the real URL is never recovered and the
    // result remains a Bing tracking URL instead of the cited source.
    #[test]
    fn bing_ckurl_with_html_entities_decodes_real_url() {
        let href = "https://www.bing.com/ck/a?!&amp;&amp;p=abc&amp;u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw&amp;ntb=1";
        assert_eq!(normalize_bing_url(href), "https://rust-lang.org/");
    }

    #[test]
    fn parses_bing_results_and_decodes_redirect_url() {
        let html = r#"
            <ol>
              <li class="b_algo">
                <h2><a href="https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9wYXRoP3E9MQ">Example &amp; Result</a></h2>
                <div class="b_caption"><p>A <strong>useful</strong> snippet.</p></div>
              </li>
            </ol>
        "#;

        let results = parse_bing_results(html, 5);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Example & Result");
        assert_eq!(results[0].url, "https://example.com/path?q=1");
        assert_eq!(results[0].snippet.as_deref(), Some("A useful snippet."));
    }

    #[test]
    fn parses_duckduckgo_results() {
        let html = r#"
            <a class="result__a" href="https://example.com/rust">Rust &amp; async</a>
            <a class="result__snippet">A <b>useful</b> snippet.</a>
            <a class="result__a" href="//docs.rs/tokio">Tokio</a>
            <div class="result__snippet">Runtime docs</div>
        "#;
        let results = parse_duckduckgo_results(html, 5);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Rust & async");
        assert_eq!(results[0].url, "https://example.com/rust");
        assert_eq!(results[0].snippet.as_deref(), Some("A useful snippet."));
        assert_eq!(results[1].url, "https://docs.rs/tokio");
    }

    #[test]
    fn known_spam_filter_is_domain_specific() {
        assert!(is_known_spam_url("https://astralia.forumgratuit.org/page1"));
        assert!(!is_known_spam_url("https://forumgratuit.org.example/a"));
        assert!(!is_known_spam_url("https://docs.example.com/a"));
    }

    #[test]
    fn legitimate_same_domain_results_are_preserved() {
        let html = r#"
            <a class="result__a" href="https://docs.example.com/a">A</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://docs.example.com/b">B</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://docs.example.com/c">C</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://docs.example.com/d">D</a>
            <a class="result__snippet">s</a>
        "#;
        assert_eq!(parse_duckduckgo_results(html, 10).len(), 4);
    }

    #[test]
    fn public_suffix_and_private_suffix_hosts_are_not_misgrouped() {
        let html = r#"
            <a class="result__a" href="https://alpha.example.co.uk/a">A</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://beta.example.co.uk/b">B</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://alice.github.io/c">C</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://bob.github.io/d">D</a>
            <a class="result__snippet">s</a>
        "#;
        assert_eq!(parse_duckduckgo_results(html, 10).len(), 4);
    }

    #[test]
    fn max_results_three_keeps_legitimate_same_domain_results() {
        let html = r#"
            <a class="result__a" href="https://docs.example.com/a">A</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://docs.example.com/b">B</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://docs.example.com/c">C</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://docs.example.com/d">D</a>
            <a class="result__snippet">s</a>
        "#;
        assert_eq!(parse_duckduckgo_results(html, 3).len(), 3);
    }

    #[test]
    fn parse_duckduckgo_filters_known_spam_domain() {
        // Shared path used by web_run and web_search: known spam → empty.
        let html = r#"
            <a class="result__a" href="https://astralia.forumgratuit.org/a">A</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://russia.forumgratuit.org/b">B</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://other.forumgratuit.org/c">C</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://hello.forumgratuit.org/d">D</a>
            <a class="result__snippet">s</a>
            <a class="result__a" href="https://world.forumgratuit.org/e">E</a>
            <a class="result__snippet">s</a>
        "#;
        assert!(parse_duckduckgo_results(html, 10).is_empty());
    }

    #[test]
    fn parse_bing_filters_known_spam_domain() {
        let html = r#"
            <ol>
              <li class="b_algo">
                <h2><a href="https://astralia.forumgratuit.org/a">A</a></h2>
                <div class="b_caption"><p>s</p></div>
              </li>
              <li class="b_algo">
                <h2><a href="https://russia.forumgratuit.org/b">B</a></h2>
                <div class="b_caption"><p>s</p></div>
              </li>
              <li class="b_algo">
                <h2><a href="https://other.forumgratuit.org/c">C</a></h2>
                <div class="b_caption"><p>s</p></div>
              </li>
              <li class="b_algo">
                <h2><a href="https://hello.forumgratuit.org/d">D</a></h2>
                <div class="b_caption"><p>s</p></div>
              </li>
              <li class="b_algo">
                <h2><a href="https://world.forumgratuit.org/e">E</a></h2>
                <div class="b_caption"><p>s</p></div>
              </li>
            </ol>
        "#;
        assert!(parse_bing_results(html, 10).is_empty());
    }

    #[test]
    fn decode_html_entities_handles_named_entities() {
        assert_eq!(decode_html_entities("&amp;"), "&");
        assert_eq!(decode_html_entities("&lt;"), "<");
        assert_eq!(decode_html_entities("&gt;"), ">");
        assert_eq!(decode_html_entities("&quot;"), "\"");
        assert_eq!(decode_html_entities("&apos;"), "'");
        assert_eq!(decode_html_entities("&nbsp;"), " ");
        assert_eq!(decode_html_entities("&copy;"), "\u{00A9}");
        assert_eq!(decode_html_entities("&mdash;"), "\u{2014}");
    }

    #[test]
    fn decode_html_entities_handles_decimal_numeric_references() {
        assert_eq!(decode_html_entities("&#65;"), "A");
        assert_eq!(decode_html_entities("&#60;"), "<");
        assert_eq!(decode_html_entities("&#8211;"), "\u{2013}");
    }

    #[test]
    fn decode_html_entities_handles_hex_numeric_references() {
        assert_eq!(decode_html_entities("&#x41;"), "A");
        assert_eq!(decode_html_entities("&#x3C;"), "<");
        assert_eq!(decode_html_entities("&#x2014;"), "\u{2014}");
    }

    #[test]
    fn decode_html_entities_passthrough_unknown() {
        assert_eq!(decode_html_entities("&unknown;"), "&unknown;");
    }

    #[test]
    fn decode_html_entities_mixed_content() {
        let input = "Hello &amp; welcome to &quot;Rust&apos;s world&quot; &mdash; enjoy!";
        let expected = "Hello & welcome to \"Rust's world\" \u{2014} enjoy!";
        assert_eq!(decode_html_entities(input), expected);
    }

    #[test]
    fn percent_decode_handles_utf8_multibyte_sequences() {
        // Percent-encoded CJK: %E4%B8%AA%E4%BA%BA = 个人 (each glyph is 3 UTF-8 bytes).
        assert_eq!(percent_decode("Hello %E4%B8%AA%E4%BA%BA"), "Hello 个人");
        assert_eq!(percent_decode("%E7%B4%A0%E6%9D%90"), "素材");
        // Percent-encoded UTF-8 inside a URL path (DuckDuckGo `uddg=` redirect shape).
        assert_eq!(
            percent_decode("https://example.com/%E9%A1%B5%E9%9D%A2"),
            "https://example.com/页面"
        );
        // Raw UTF-8 in the input passes through unchanged.
        assert_eq!(percent_decode("查询 keyword"), "查询 keyword");
        // Query-string convention: `+` becomes space; `%20` becomes space.
        assert_eq!(percent_decode("foo+bar%20baz"), "foo bar baz");
    }

    #[test]
    fn percent_decode_passes_malformed_escapes_through() {
        // A one-hex-digit escape before a multibyte char: the old
        // slice-based decode cut into the middle of 三 and panicked on the
        // non-char boundary. Byte-wise validation passes it through.
        assert_eq!(percent_decode("%a三"), "%a三");
        // Truncated escapes at the end of the input stay literal.
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%E"), "%E");
        // Uppercase hex still decodes.
        assert_eq!(percent_decode("%C3%A9"), "é");
    }

    #[test]
    fn is_duckduckgo_challenge_detects_interstitial() {
        assert!(is_duckduckgo_challenge(
            "Unfortunately, bots use DuckDuckGo too."
        ));
        assert!(is_duckduckgo_challenge(
            r#"<div class="anomaly-modal">challenge</div>"#
        ));
        assert!(!is_duckduckgo_challenge(
            r#"<a class="result__a" href="https://example.com">ok</a>"#
        ));
    }

    // Trimmed from a real `https://www.bing.com/search?...&format=rss`
    // response captured 2026-12-03 (mainland egress, ensearch=1): fixed
    // RSS 2.0 channel, direct item links, escaped-markup descriptions.
    const BING_RSS_FIXTURE: &str = r#"<?xml version="1.0" encoding="utf-8" ?><rss version="2.0"><channel><title>Bing: 三体 刘慈欣</title><link>http://www.bing.com:80/search?q=%e4%b8%89%e4%bd%93</link><description>Search results</description><item><title>三体（刘慈欣创作的系列小说）_百度百科</title><link>https://baike.baidu.com/item/%E4%B8%89%E4%BD%93/5739303</link><description>《三体》是刘慈欣创作的系列长篇科幻小说，由《三体》《三体2：黑暗森林》《三体3：死神永生》三部组成。</description><pubDate>Wed, 02 Dec 2026 03:12:00 GMT</pubDate></item><item><title>三体全集（全三册） - 刘慈欣 - 微信读书</title><link>https://weread.qq.com/web/reader/ce032b305a9bc1ce0b0dd2a</link><description>每个人的书架上都该有套《三体》！</description><pubDate>Tue, 01 Dec 2026 19:41:00 GMT</pubDate></item></channel></rss>"#;

    #[test]
    fn parses_bing_rss_items_with_entities_and_direct_links() {
        let results = parse_bing_rss_results(BING_RSS_FIXTURE, 10);

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "三体（刘慈欣创作的系列小说）_百度百科");
        assert_eq!(
            results[0].url,
            "https://baike.baidu.com/item/%E4%B8%89%E4%BD%93/5739303"
        );
        assert_eq!(
            results[1].url,
            "https://weread.qq.com/web/reader/ce032b305a9bc1ce0b0dd2a"
        );
        assert!(
            results[0]
                .snippet
                .as_deref()
                .expect("description survives")
                .contains("刘慈欣创作的系列长篇科幻小说")
        );

        // Synthetic entity cases: `&amp;` in the title, and an escaped
        // `&lt;b&gt;` markup inside the description that must be decoded
        // before the tags are stripped, leaving no tags behind.
        let synthetic = r#"<rss version="2.0"><channel><item><title>Rust &amp; async</title><link>https://example.com/rust</link><description>&lt;b&gt;Bold&lt;/b&gt; &amp; useful</description></item></channel></rss>"#;
        let parsed = parse_bing_rss_results(synthetic, 10);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Rust & async");
        assert_eq!(parsed[0].snippet.as_deref(), Some("Bold & useful"));
        assert!(!parsed[0].snippet.as_ref().expect("snippet").contains('<'));
    }

    #[test]
    fn parses_bing_rss_truncates_and_filters_spam() {
        let body = format!(
            r#"<rss version="2.0"><channel>{}</channel></rss>"#,
            [
                "<item><title>Keep one</title><link>https://a.example.com/1</link><description>s</description></item>",
                "<item><title>Spam drop</title><link>https://astralia.forumgratuit.org/spam</link><description>s</description></item>",
                "<item><title>Keep two</title><link>https://b.example.com/2</link><description>s</description></item>",
                "<item><title>Dropped by truncation</title><link>https://c.example.com/3</link><description>s</description></item>",
            ]
            .join("")
        );
        let results = parse_bing_rss_results(&body, 2);

        assert_eq!(results.len(), 2, "max_results truncates after filtering");
        assert_eq!(results[0].title, "Keep one");
        assert_eq!(results[1].title, "Keep two");
        assert!(
            results
                .iter()
                .all(|result| !result.url.contains("forumgratuit")),
            "known spam domain must be filtered"
        );

        // An item without a parseable title is skipped, not emitted empty.
        let no_title = r#"<rss version="2.0"><channel><item><link>https://d.example.com/4</link></item></channel></rss>"#;
        assert!(parse_bing_rss_results(no_title, 10).is_empty());
    }

    #[test]
    fn bing_rss_links_unwrap_ck_redirects() {
        // The RSS channel normally ships direct links, but intermediary or
        // legacy responses can still carry the HTML channel's `/ck/a` click
        // tracking; normalize_bing_url must unwrap both shapes.
        let body = r#"<rss version="2.0"><channel><item><title>Wrapped</title><link>https://www.bing.com/ck/a?!&amp;&amp;p=abc&amp;u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw&amp;ntb=1</link><description>s</description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://rust-lang.org/");
    }

    #[test]
    fn bing_rss_self_closing_link_is_skipped_not_swallowed() {
        // A self-closing `<link/>` carries no URL. Under the old
        // `<link[^>]*>` opener it matched as an opening tag and swallowed
        // everything up to the next real `</link>`, corrupting both items.
        // Now the link-less item is skipped and the following item survives.
        let body = r#"<rss version="2.0"><channel><item><title>No link here</title><link/>https://junk.example.com/leftover</item><item><title>Good item</title><link>https://good.example.com/page</link><description>d</description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Good item");
        assert_eq!(results[0].url, "https://good.example.com/page");
    }

    #[test]
    fn bing_rss_link_attribute_variant_parses_and_empty_link_is_skipped() {
        // Intermediary channels can decorate `<link>` with attributes.
        let attributed = r#"<rss version="2.0"><channel><item><title>Attributed</title><link type="text/html">https://example.com/attr</link><description>d</description></item></channel></rss>"#;
        let results = parse_bing_rss_results(attributed, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://example.com/attr");

        // An empty `<link></link>` yields no URL: the item is skipped.
        let empty_link = r#"<rss version="2.0"><channel><item><title>Empty link</title><link></link><description>d</description></item></channel></rss>"#;
        assert!(parse_bing_rss_results(empty_link, 10).is_empty());
    }

    #[test]
    fn bing_rss_whitespace_only_link_is_skipped() {
        // A whitespace-only link decodes to a non-empty but blank URL: the
        // guard must trim before treating the link as present.
        let body = r#"<rss><channel><item><title>T</title><link>   </link><description>d</description></item></channel></rss>"#;
        assert!(parse_bing_rss_results(body, 10).is_empty());
    }

    #[test]
    fn bing_rss_padded_link_is_stored_trimmed() {
        // A link with surrounding whitespace is present (and kept), but it
        // must be stored without its padding, not cited verbatim.
        let body = r#"<rss><channel><item><title>T</title><link> https://example.com/padded </link><description>d</description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://example.com/padded");
    }

    #[test]
    fn bing_rss_item_with_attributes_parses() {
        // RDF-flavored feeds can decorate the item element itself; the
        // attributes must not hide the item.
        let body = r#"<rss version="2.0"><channel><item rdf:about="https://example.com/about"><title>Attributed item</title><link>https://example.com/about</link><description>d</description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Attributed item");
        assert_eq!(results[0].url, "https://example.com/about");
    }

    #[test]
    fn bing_rss_empty_title_item_is_skipped() {
        // An empty `<title></title>` is not a parseable result.
        let body = r#"<rss version="2.0"><channel><item><title></title><link>https://example.com/empty</link><description>d</description></item><item><title>Real item</title><link>https://example.com/real</link><description>d</description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Real item");
    }

    #[test]
    fn bing_rss_blank_description_yields_no_snippet() {
        let body = r#"<rss version="2.0"><channel><item><title>Empty desc</title><link>https://example.com/a</link><description></description></item><item><title>Blank desc</title><link>https://example.com/b</link><description>   </description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].snippet, None);
        assert_eq!(results[1].snippet, None);
    }

    #[test]
    fn bing_rss_cdata_wrappers_are_unwrapped() {
        // Intermediary channels can wrap titles/descriptions in CDATA; the
        // inner text must surface verbatim (raw markup stripped, not kept
        // as literal `<![CDATA[` debris).
        let body = r#"<rss version="2.0"><channel><item><title><![CDATA[三体全集（全三册）]]></title><link>https://weread.qq.com/web/reader/abc</link><description><![CDATA[每个人的<b>书架</b>上都该有套《三体》]]></description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "三体全集（全三册）");
        assert_eq!(
            results[0].snippet.as_deref(),
            Some("每个人的书架上都该有套《三体》")
        );
    }

    #[test]
    fn bing_rss_tolerates_attributes_on_title_and_description() {
        // `<title type="html">` and `<description type="html">` are legal
        // RSS; an unmatched title would drop the whole item, so the
        // attribute tolerance the `<item>`/`<link>` patterns already have
        // must extend to the text elements.
        let body = r#"<rss version="2.0"><channel><item><title type="html">三体</title><link>https://example.com/a</link><description type="html">&lt;b&gt;科幻&lt;/b&gt;小说</description></item></channel></rss>"#;
        let results = parse_bing_rss_results(body, 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "三体");
        assert_eq!(results[0].snippet.as_deref(), Some("科幻小说"));
    }

    #[test]
    fn bing_rss_max_results_zero_yields_empty() {
        assert!(parse_bing_rss_results(BING_RSS_FIXTURE, 0).is_empty());
    }

    #[test]
    fn looks_like_bing_rss_rejects_html() {
        assert!(looks_like_bing_rss(BING_RSS_FIXTURE));
        // Prologue trimmed by an intermediary: `<item>` + `<link>` alone.
        assert!(looks_like_bing_rss(
            r#"<channel><item><title>t</title><link>https://example.com/a</link></item></channel>"#
        ));
        // HTML SERPs carry `<link>` (stylesheets) but never `<item>`.
        assert!(!looks_like_bing_rss(
            r#"<html><head><link rel="stylesheet" href="/s.css"></head><body><li class="b_algo"><h2><a href="https://example.com">R</a></h2></li></body></html>"#
        ));
        assert!(!looks_like_bing_rss("<html></html>"));
        assert!(!looks_like_bing_rss(""));
    }

    #[test]
    fn is_bing_challenge_matches_only_interstitial_markers() {
        assert!(is_bing_challenge(
            r#"<html><body>Please verify: enter the <b>captcha</b> to continue.</body></html>"#,
            "三体 刘慈欣"
        ));
        assert!(is_bing_challenge(
            "<html><body>Verify you are human</body></html>",
            "三体 刘慈欣"
        ));
        assert!(is_bing_challenge(
            "<html><body>检测到异常流量，请完成人机验证</body></html>",
            "三体 刘慈欣"
        ));
        assert!(is_bing_challenge(
            "<html><body>请完成验证后继续搜索</body></html>",
            "三体 刘慈欣"
        ));
        assert!(is_bing_challenge(
            "<html><body>We detected some unusual traffic from your network</body></html>",
            "rust async"
        ));
        assert!(is_bing_challenge(
            "<html><body>请输入图片中的验证码以继续</body></html>",
            "rust async"
        ));
        // Benign pages: an empty result page and a normal SERP that merely
        // loads known challenge-page script assets.
        assert!(!is_bing_challenge(
            "<html><body></body></html>",
            "三体 刘慈欣"
        ));
        assert!(!is_bing_challenge(
            r#"<html><head><script src="/PowChallengeSolver.js"></script><script src="/sj_cook.js"></script></head><body><li class="b_algo"><h2><a href="https://example.com">Result</a></h2></li></body></html>"#,
            "三体 刘慈欣"
        ));
    }

    #[test]
    fn is_bing_challenge_ignores_query_echo_containing_marker_words() {
        // A query that itself contains a marker word, echoed back on a
        // genuine zero-result page, must not read as a challenge.
        let zero_result_echo =
            "<html><body>Bing: 验证码 平台 没有找到与您的搜索匹配的结果</body></html>";
        assert!(!is_bing_challenge(zero_result_echo, "验证码 平台"));
        // Repetitions of the echo (title + footer) are removed as well.
        let echoed_twice = "<html><head><title>验证码 平台 - 搜索</title></head><body>验证码 平台 未找到结果</body></html>";
        assert!(!is_bing_challenge(echoed_twice, "验证码 平台"));
        // The URL echo is percent-encoded with terms joined by `+`; the
        // marker word inside that form must not flag a challenge either.
        let url_echo = r#"<html><body>没有找到与您的搜索匹配的结果</body><a href="/search?q=captcha+verification+test">换一组结果</a></html>"#;
        assert!(!is_bing_challenge(url_echo, "captcha verification test"));
        // Same for the HTML-escaped attribute echo.
        let escaped_echo =
            r#"<html><body>没有找到结果</body><div data-q="captcha &amp; bots"></div></html>"#;
        assert!(!is_bing_challenge(escaped_echo, "captcha & bots"));
        // Bing's edge serves LOWERCASE hex in echoed URLs; the canonical
        // encoder emits uppercase, and both spellings must scrub.
        let lowercase_url_echo = r#"<html><body>没有找到结果</body><a href="/search?q=%e9%aa%8c%e8%af%81%e7%a0%81+%e5%b9%b3%e5%8f%b0">换一组结果</a></html>"#;
        assert!(!is_bing_challenge(lowercase_url_echo, "验证码 平台"));
        // The whole-query `%20`-joined form, lowercase spelling included.
        let percent20_echo = r#"<html><body>没有找到结果</body><a href="/search?q=%e9%aa%8c%e8%af%81%e7%a0%81%20%e5%b9%b3%e5%8f%b0">换一组结果</a></html>"#;
        assert!(!is_bing_challenge(percent20_echo, "验证码 平台"));
        // Quote and apostrophe entity echoes in attributes.
        let quoted_echo = r#"<html><body>没有找到结果</body><div data-q="captcha &quot;bots&quot;"></div></html>"#;
        assert!(!is_bing_challenge(quoted_echo, "captcha \"bots\""));
        let apostrophe_echo =
            "<html><body>没有找到结果</body><div data-q='captcha &#39; bots'></div></html>";
        assert!(!is_bing_challenge(apostrophe_echo, "captcha ' bots"));
        // Blank queries cannot be stripped, so the body is matched as-is —
        // and this echo does contain the marker word, so it detects.
        assert!(is_bing_challenge(zero_result_echo, "  "));
        // A marker independent of the query echo still detects the challenge.
        assert!(is_bing_challenge(
            "<html><body>Bing: 验证码 平台 — unusual traffic detected, enter the captcha</body></html>",
            "验证码 平台"
        ));
    }

    #[test]
    fn is_bing_challenge_ignores_percent20_joined_echo() {
        // The whole-query `%20`-joined URL form is a deterministic echo of
        // its own, and this pins the verdict direction the CJK-form asserts
        // in the sibling echo test only document: with an ASCII marker
        // query, dropping the `%20` form leaves the literal marker behind
        // and flips this to a false challenge.
        let echo = r#"<html><body>没有找到与您的搜索匹配的结果</body><a href="/search?q=captcha%20verification%20test">换一组结果</a></html>"#;
        assert!(!is_bing_challenge(echo, "captcha verification test"));
    }

    #[test]
    fn is_bing_challenge_ignores_lowercase_percent_encoded_echo() {
        // Same verdict-direction pinning for the lowercase hex spelling,
        // mixed-script flavor: the marker word rides after the encoded Han
        // token, so without the lowercase spelling the marker survives and
        // the echo reads as a challenge.
        let echo = r#"<html><body>没有找到与您的搜索匹配的结果</body><a href="/search?q=%e9%aa%8c%e8%af%81%e7%a0%81captcha">换一组结果</a></html>"#;
        assert!(!is_bing_challenge(echo, "验证码captcha"));
    }
}
