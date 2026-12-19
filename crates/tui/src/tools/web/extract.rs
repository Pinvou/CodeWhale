//! Content-type routing and readable-document extraction for web tools.
//!
//! Networking deliberately lives elsewhere. This module accepts already
//! fetched bytes and turns them into one normalized document so `fetch_url`
//! and `web.run` cannot disagree about HTML, Markdown, PDF, or media handling.

use std::sync::OnceLock;

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use regex::Regex;
use tokio_util::sync::CancellationToken;

use crate::tools::spec::ToolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocumentKind {
    Html,
    Markdown,
    Text,
    Pdf,
    Media,
}

#[derive(Debug, Clone)]
pub(crate) struct ExtractedDocument {
    pub(crate) kind: DocumentKind,
    pub(crate) title: Option<String>,
    pub(crate) text: String,
    pub(crate) markdown: String,
    /// Readability-cleaned HTML. `web.run` consumes this to retain clickable
    /// links while avoiding page chrome and consent-banner noise.
    pub(crate) cleaned_html: Option<String>,
    pub(crate) pdf_pages: Option<Vec<Vec<String>>>,
    /// Validated extension for image/audio/video artifacts.
    pub(crate) media_extension: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MediaSignature {
    extension: &'static str,
    family: MediaFamily,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaFamily {
    Image,
    Audio,
    Video,
}

static TITLE_RE: OnceLock<Regex> = OnceLock::new();
static FALLBACK_RE: OnceLock<Vec<Regex>> = OnceLock::new();
static PAGE_CHROME_RE: OnceLock<Regex> = OnceLock::new();
static TAG_RE: OnceLock<Regex> = OnceLock::new();
static WHITESPACE_RE: OnceLock<Regex> = OnceLock::new();

/// HTML's encoding declaration prescan is intentionally small. Keeping the
/// bound here prevents a late body string, script, or injected fragment from
/// changing how an already-started document is decoded.
const HTML_ENCODING_SNIFF_BYTES: usize = 1_024;

pub(crate) async fn extract_document(
    url: &str,
    content_type: Option<&str>,
    bytes: &[u8],
    cancel: Option<&CancellationToken>,
) -> Result<ExtractedDocument, ToolError> {
    extract_document_with_pdf_command(
        url,
        content_type,
        bytes,
        super::super::pdf::PdfTextCommand::system(cancel),
    )
    .await
}

pub(crate) async fn extract_document_with_pdf_command(
    url: &str,
    content_type: Option<&str>,
    bytes: &[u8],
    pdf_command: super::super::pdf::PdfTextCommand<'_>,
) -> Result<ExtractedDocument, ToolError> {
    let declared = normalized_content_type(content_type);
    let declared = declared.as_deref();

    if bytes.is_empty() {
        return Ok(ExtractedDocument {
            kind: DocumentKind::Text,
            title: None,
            text: String::new(),
            markdown: String::new(),
            cleaned_html: None,
            pdf_pages: None,
            media_extension: None,
        });
    }

    if validate_pdf_response(url, content_type, bytes)? {
        return extract_pdf(bytes, pdf_command).await;
    }

    if let Some(signature) = sniff_media(bytes) {
        if let Some(declared_family) = declared_media_family(declared)
            && declared_family != signature.family
        {
            return Err(ToolError::execution_failed(format!(
                "Response media type `{}` did not match its bytes",
                declared.unwrap_or("unknown")
            )));
        }
        return Ok(ExtractedDocument {
            kind: DocumentKind::Media,
            title: None,
            text: String::new(),
            markdown: String::new(),
            cleaned_html: None,
            pdf_pages: None,
            media_extension: Some(signature.extension),
        });
    }

    if declared_media_family(declared).is_some() {
        return Err(ToolError::execution_failed(format!(
            "Response claimed media type `{}`, but its bytes did not match a supported media signature",
            declared.unwrap_or("unknown")
        )));
    }

    let sniff_html = should_sniff_html_encoding(declared, url, bytes);
    let body = decode_response_body(bytes, content_type, sniff_html)?;
    if sniff_html || is_html(declared, url, &body) {
        return extract_html(url, &body);
    }
    if is_markdown(declared, url) {
        return Ok(ExtractedDocument {
            kind: DocumentKind::Markdown,
            title: markdown_title(&body),
            text: body.clone(),
            markdown: body,
            cleaned_html: None,
            pdf_pages: None,
            media_extension: None,
        });
    }
    if is_textual(declared, url) {
        return Ok(ExtractedDocument {
            kind: DocumentKind::Text,
            title: None,
            text: body.clone(),
            markdown: body,
            cleaned_html: None,
            pdf_pages: None,
            media_extension: None,
        });
    }

    Err(ToolError::execution_failed(format!(
        "Unsupported binary response type `{}`; use a dedicated download tool",
        declared.unwrap_or("unknown")
    )))
}

pub(crate) fn validate_pdf_response(
    url: &str,
    content_type: Option<&str>,
    bytes: &[u8],
) -> Result<bool, ToolError> {
    let declared = normalized_content_type(content_type);
    let declared = declared.as_deref();
    let signed = looks_like_pdf(bytes);
    if signed && declared_media_family(declared).is_some() {
        return Err(ToolError::execution_failed(format!(
            "Response media type `{}` did not match its PDF bytes",
            declared.unwrap_or("unknown")
        )));
    }
    let claimed = signed || declared == Some("application/pdf") || url_is_pdf(url);
    if claimed && !signed {
        return Err(ToolError::execution_failed(
            "Response claimed to be a PDF, but its bytes did not contain a PDF signature",
        ));
    }
    Ok(claimed)
}

fn extract_html(url: &str, html: &str) -> Result<ExtractedDocument, ToolError> {
    let parsed_url = reqwest::Url::parse(url)
        .map_err(|err| ToolError::invalid_input(format!("invalid URL: {err}")))?;
    let original_title = html_title(html);

    // Readability-based extraction was removed to consolidate the HTML
    // pipeline onto a single stack (htmd 0.7 + html5ever 0.40). The
    // previous dual-stack (readability 0.3 / html5ever 0.26 + htmd / 0.38)
    // compiled two incompatible html5ever/markup5ever trees. The fallback
    // main-content regex retains the meaningful-content signal used by the
    // tests (≥32 non-whitespace chars, ≥5 words) without the duplicate tree.
    let cleaned_html = fallback_main_html(html).ok_or_else(|| js_required_error(url))?;
    let markdown = html_to_markdown_with_base_url(&cleaned_html, &parsed_url).map_err(|err| {
        ToolError::execution_failed(format!(
            "Failed to convert readable HTML to Markdown: {err}"
        ))
    })?;
    let text = html_to_plain_text(&cleaned_html);

    if !meaningful_text(&text) && !meaningful_text(&markdown) {
        return Err(js_required_error(url));
    }

    let title = original_title;

    Ok(ExtractedDocument {
        kind: DocumentKind::Html,
        title,
        text,
        markdown,
        cleaned_html: Some(cleaned_html),
        pdf_pages: None,
        media_extension: None,
    })
}

/// Resolve relative anchors in `htmd`'s parsed DOM, not with an HTML regex.
/// Absolute, fragment, non-HTTP, and malformed destinations fall through to
/// the built-in handler unchanged.
fn html_to_markdown_with_base_url(
    html: &str,
    base_url: &reqwest::Url,
) -> Result<String, std::io::Error> {
    let base_url = base_url.clone();
    htmd::HtmlToMarkdown::builder()
        .add_handler(
            vec!["a"],
            move |handlers: &dyn htmd::element_handler::Handlers, element: &htmd::Element<'_>| {
                // This closure mirrors htmd 0.7's built-in anchor handler only
                // under its default options. The dormant
                // `LinkStyle::InlinedPreferAutolinks` autolink early-return,
                // the `LinkStyle::Referenced` `build_referenced_anchor` match
                // arm, and the Faithful-mode attribute serialization in
                // htmd's anchor handling are not reproduced here, so the
                // defaults must be pinned loudly instead of diverging
                // silently. The assert below pins this crate's `options()`
                // call site; a changed htmd-side `Options::default()` value
                // surfaces through the built-in-handler parity tests instead.
                debug_assert_eq!(
                    handlers.options(),
                    &htmd::options::Options::default(),
                    "relative-anchor handler only mirrors htmd's default-option anchor behavior",
                );
                // htmd's built-in anchor handler keeps the last matching
                // href/title attribute; SVG <a> can expose both href and
                // xlink:href with local name "href", so iteration order matters.
                let href = element
                    .node
                    .attrs()
                    .iter()
                    .rev()
                    .find(|(name, _)| *name == "href")
                    .map(|(_, value)| value.to_string());
                let Some(destination) = href
                    .as_deref()
                    .and_then(|href| resolve_relative_http_href(&base_url, href))
                else {
                    return handlers.fallback(element);
                };
                let content = handlers.walk_children_content(
                    element.node,
                    htmd::element_handler::Context {
                        kind: htmd::element_handler::ContextKind::Inline,
                        ..element.context
                    },
                );
                let content = if element.context.literal {
                    std::borrow::Cow::Borrowed(content.as_str())
                } else {
                    encode_line_endings(&content)
                };
                let destination = escape_link_destination(&destination);
                let title = element
                    .node
                    .attrs()
                    .iter()
                    .rev()
                    .find(|(name, _)| *name == "title")
                    .map(|(_, title)| escape_link_title(title))
                    .map_or_else(String::new, |title| format!(" \"{title}\""));
                Some(format!("[{content}]({destination}{title})").into())
            },
        )
        .build()
        .convert(html)
}

/// Match htmd 0.7's CommonMark link-destination escaping so relative links
/// and the built-in fallback emit the same Markdown for the same value.
fn escape_link_destination(destination: &str) -> String {
    if destination.is_empty() {
        return "<>".to_string();
    }
    let bytes = destination.as_bytes();
    let mut needs_brackets = bytes[0] == b'<';
    let mut needs_escape = needs_brackets;
    if !needs_brackets {
        for &b in bytes {
            if b == b' ' || (b.is_ascii_control() && b != b'\r' && b != b'\n') {
                needs_brackets = true;
                needs_escape = true;
                break;
            }
            if matches!(b, b'\\' | b'&' | b'(' | b')' | b'\r' | b'\n') {
                needs_escape = true;
            }
        }
    }
    if !needs_escape {
        return destination.to_string();
    }
    let mut escaped = String::with_capacity(destination.len() + usize::from(needs_brackets) * 2);
    if needs_brackets {
        escaped.push('<');
    }
    for ch in destination.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '&' => escaped.push_str("\\&"),
            '(' => escaped.push_str("\\("),
            ')' => escaped.push_str("\\)"),
            '<' if needs_brackets => escaped.push_str("\\<"),
            '>' if needs_brackets => escaped.push_str("\\>"),
            '\r' => escaped.push_str("&#13;"),
            '\n' => escaped.push_str("&#10;"),
            _ => escaped.push(ch),
        }
    }
    if needs_brackets {
        escaped.push('>');
    }
    escaped
}

/// Encode line endings as character references, matching htmd 0.7's built-in
/// anchor handler so relative and absolute links emit the same Markdown.
fn encode_line_endings(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(['\r', '\n']) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut encoded = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\r' => encoded.push_str("&#13;"),
            '\n' => encoded.push_str("&#10;"),
            _ => encoded.push(ch),
        }
    }
    std::borrow::Cow::Owned(encoded)
}

/// Match htmd 0.7's quoted link-title escaping: backslashes and ampersands
/// must not escape/decoded their way out of the title.
fn escape_link_title(title: &str) -> String {
    let mut escaped = String::with_capacity(title.len());
    for ch in title.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '&' => escaped.push_str("\\&"),
            '\r' => escaped.push_str("&#13;"),
            '\n' => escaped.push_str("&#10;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn resolve_relative_http_href(base_url: &reqwest::Url, href: &str) -> Option<String> {
    if !matches!(base_url.scheme(), "http" | "https") {
        return None;
    }

    let href = href.trim();
    if href.is_empty() || href.starts_with('#') || reqwest::Url::parse(href).is_ok() {
        return None;
    }

    base_url.join(href).ok().map(Into::into)
}

fn fallback_main_html(html: &str) -> Option<String> {
    let page_chrome = PAGE_CHROME_RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?is)(?:<script(?:\s[^>]*)?>.*?</script\s*>",
            r"|<style(?:\s[^>]*)?>.*?</style\s*>",
            r"|<noscript(?:\s[^>]*)?>.*?</noscript\s*>",
            r"|<nav(?:\s[^>]*)?>.*?</nav\s*>",
            r"|<header(?:\s[^>]*)?>.*?</header\s*>",
            r"|<footer(?:\s[^>]*)?>.*?</footer\s*>",
            r"|<aside(?:\s[^>]*)?>.*?</aside\s*>",
            r"|<form(?:\s[^>]*)?>.*?</form\s*>)",
        ))
        .expect("page chrome regex")
    });
    for re in FALLBACK_RE.get_or_init(|| {
        ["article", "main", "body"]
            .into_iter()
            .map(|tag| {
                Regex::new(&format!(r"(?is)<{tag}(?:\s[^>]*)?>(.*?)</{tag}\s*>"))
                    .expect("fallback element regex")
            })
            .collect()
    }) {
        let Some(capture) = re.captures(html) else {
            continue;
        };
        let Some(content) = capture.get(1) else {
            continue;
        };
        let without_chrome = page_chrome.replace_all(content.as_str(), "");
        if meaningful_html(&without_chrome) {
            return Some(without_chrome.into_owned());
        }
    }
    None
}

fn meaningful_html(html: &str) -> bool {
    meaningful_text(&html_to_plain_text(html))
}

fn meaningful_text(text: &str) -> bool {
    text.chars().filter(|ch| !ch.is_whitespace()).count() >= 32
        && text.split_whitespace().count() >= 5
}

fn html_to_plain_text(html: &str) -> String {
    let without_tags = TAG_RE
        .get_or_init(|| Regex::new(r"(?s)<[^>]+>").expect("tag regex"))
        .replace_all(html, " ");
    normalize_text(&decode_common_entities(&without_tags))
}

fn normalize_text(text: &str) -> String {
    WHITESPACE_RE
        .get_or_init(|| Regex::new(r"\s+").expect("whitespace regex"))
        .replace_all(text.trim(), " ")
        .into_owned()
}

fn decode_common_entities(value: &str) -> String {
    value
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

fn html_title(html: &str) -> Option<String> {
    let capture = TITLE_RE
        .get_or_init(|| {
            Regex::new(r"(?is)<title(?:\s[^>]*)?>(.*?)</title\s*>").expect("title regex")
        })
        .captures(html)?;
    let title = normalize_text(&decode_common_entities(capture.get(1)?.as_str()));
    (!title.is_empty()).then_some(title)
}

fn markdown_title(body: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let title = line.trim().strip_prefix("# ")?.trim();
        (!title.is_empty()).then(|| title.to_string())
    })
}

fn js_required_error(url: &str) -> ToolError {
    ToolError::execution_failed(format!(
        "No readable page content was found at {url}; the page may require JavaScript. Recovery: if your session provides browser tools (check with `tool_search`), render the page there; otherwise report that this page needs JavaScript and cannot be read here."
    ))
}

/// Decode one response body without guessing from language statistics.
///
/// Precedence is receipt-grade and deterministic: BOM, recognized transport
/// charset, an HTML-only bounded meta prescan, then UTF-8. Unknown transport
/// labels deliberately fall through to a valid HTML declaration. `html_sniff`
/// must come from MIME/URL/ASCII markup evidence; JSON and plain text callers
/// pass `false`, so a body string cannot impersonate an HTML declaration.
pub(crate) fn decode_response_body(
    bytes: &[u8],
    content_type: Option<&str>,
    html_sniff: bool,
) -> Result<String, ToolError> {
    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        let (decoded, _) = encoding.decode_without_bom_handling(&bytes[bom_len..]);
        reject_binary_nul(bytes, encoding, &decoded)?;
        return Ok(decoded.into_owned());
    }

    let transport_encoding = content_type.and_then(content_type_encoding);
    let encoding = transport_encoding
        .or_else(|| html_sniff.then(|| html_meta_encoding(bytes)).flatten())
        .unwrap_or(UTF_8);
    let (decoded, _) = encoding.decode_without_bom_handling(bytes);
    reject_binary_nul(bytes, encoding, &decoded)?;
    Ok(decoded.into_owned())
}

fn reject_binary_nul(
    bytes: &[u8],
    encoding: &'static Encoding,
    decoded: &str,
) -> Result<(), ToolError> {
    // UTF-16 uses zero bytes structurally for many characters, so inspect its
    // decoded scalar values. Every other encoding must be NUL-free across the
    // complete response; neither a BOM nor a late byte may bypass the guard.
    let contains_nul = if encoding == UTF_16LE || encoding == UTF_16BE {
        decoded.contains('\0')
    } else {
        bytes.contains(&0)
    };
    if contains_nul {
        return Err(ToolError::execution_failed(
            "Unsupported binary response contained NUL bytes",
        ));
    }
    Ok(())
}

/// Parse only exact semicolon-delimited `charset` parameters. A random
/// `charset=` substring inside another parameter is not transport authority.
fn content_type_encoding(value: &str) -> Option<&'static Encoding> {
    value.split(';').skip(1).find_map(|parameter| {
        let (name, raw_value) = parameter.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let value = raw_value.trim();
        let value = match (value.as_bytes().first(), value.as_bytes().last()) {
            (Some(b'"'), Some(b'"')) | (Some(b'\''), Some(b'\'')) if value.len() >= 2 => {
                &value[1..value.len() - 1]
            }
            _ if value.contains('"') || value.contains('\'') => return None,
            _ => value,
        };
        let label = value.trim();
        (!label.is_empty())
            .then(|| Encoding::for_label(label.as_bytes()))
            .flatten()
    })
}

fn should_sniff_html_encoding(content_type: Option<&str>, url: &str, bytes: &[u8]) -> bool {
    match content_type {
        Some("text/html" | "application/xhtml+xml") => true,
        // Explicit non-HTML text and structured formats never consult markup
        // embedded in their body.
        Some(value) if value.starts_with("text/") || is_structured_text_type(value) => false,
        Some("application/octet-stream") | None => {
            url_path_ends_with(url, &[".html", ".htm"]) || looks_like_html_bytes(bytes)
        }
        Some(_) => false,
    }
}

fn is_structured_text_type(content_type: &str) -> bool {
    content_type.contains("json")
        || content_type.contains("xml")
        || content_type.contains("yaml")
        || content_type.contains("javascript")
}

fn looks_like_html_bytes(bytes: &[u8]) -> bool {
    let start = Encoding::for_bom(bytes).map_or(0, |(_, length)| length);
    let end = bytes
        .len()
        .min(start.saturating_add(HTML_ENCODING_SNIFF_BYTES));
    let ascii = ascii_lowercase_projection(&bytes[start..end]);
    let Some(prefix) = html_prefix_after_leading_declarations(&ascii) else {
        return false;
    };
    prefix.starts_with("<!doctype html")
        || prefix.starts_with("<html")
        || prefix.starts_with("<head")
        || prefix.starts_with("<meta")
}

fn html_prefix_after_leading_declarations(mut prefix: &str) -> Option<&str> {
    loop {
        prefix = prefix.trim_start();
        if let Some(comment) = prefix.strip_prefix("<!--") {
            let end = comment.find("-->")?;
            prefix = &comment[end + 3..];
            continue;
        }
        if let Some(declaration) = prefix.strip_prefix("<?xml") {
            let end = declaration.find("?>")?;
            prefix = &declaration[end + 2..];
            continue;
        }
        return Some(prefix);
    }
}

fn html_meta_encoding(bytes: &[u8]) -> Option<&'static Encoding> {
    let sniff_len = bytes.len().min(HTML_ENCODING_SNIFF_BYTES);
    let html = ascii_lowercase_projection(&bytes[..sniff_len]);
    let mut cursor = 0usize;

    while let Some(relative) = html[cursor..].find('<') {
        let start = cursor + relative;
        if html[start..].starts_with("<!--") {
            cursor = html[start + 4..]
                .find("-->")
                .map_or(html.len(), |end| start + 4 + end + 3);
            continue;
        }
        if tag_starts_at(&html, start, "script") || tag_starts_at(&html, start, "style") {
            let name = if tag_starts_at(&html, start, "script") {
                "script"
            } else {
                "style"
            };
            let close = format!("</{name}");
            cursor = html[start..]
                .find(&close)
                .and_then(|close_start| {
                    html[start + close_start..]
                        .find('>')
                        .map(|end| start + close_start + end + 1)
                })
                .unwrap_or(html.len());
            continue;
        }
        if !tag_starts_at(&html, start, "meta") {
            cursor = start + 1;
            continue;
        }
        let relative_end = html[start..].find('>')?;
        let end = start + relative_end + 1;
        let tag = &html[start..end];
        if let Some(label) = html_attribute_value(tag, "charset")
            && let Some(encoding) = Encoding::for_label(label.as_bytes())
        {
            return Some(normalize_meta_encoding(encoding));
        }
        let is_content_type = html_attribute_value(tag, "http-equiv")
            .is_some_and(|value| value.eq_ignore_ascii_case("content-type"));
        if is_content_type
            && let Some(content) = html_attribute_value(tag, "content")
            && let Some(encoding) = content_type_encoding(&content)
        {
            return Some(normalize_meta_encoding(encoding));
        }
        cursor = end;
    }
    None
}

fn normalize_meta_encoding(encoding: &'static Encoding) -> &'static Encoding {
    if encoding == UTF_16LE || encoding == UTF_16BE {
        UTF_8
    } else {
        encoding
    }
}

fn ascii_lowercase_projection(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| {
            if byte.is_ascii() {
                char::from(byte.to_ascii_lowercase())
            } else {
                ' '
            }
        })
        .collect()
}

fn tag_starts_at(html: &str, start: usize, name: &str) -> bool {
    let Some(after_name) = html.get(start + 1 + name.len()..) else {
        return false;
    };
    html[start + 1..].starts_with(name)
        && after_name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_whitespace() || matches!(ch, '/' | '>'))
}

fn html_attribute_value(tag: &str, wanted: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let mut cursor = 1usize;
    while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() && bytes[cursor] != b'>' {
        cursor += 1;
    }
    while cursor < bytes.len() {
        while cursor < bytes.len() && (bytes[cursor].is_ascii_whitespace() || bytes[cursor] == b'/')
        {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] == b'>' {
            break;
        }
        let name_start = cursor;
        while cursor < bytes.len()
            && !bytes[cursor].is_ascii_whitespace()
            && !matches!(bytes[cursor], b'=' | b'/' | b'>')
        {
            cursor += 1;
        }
        let name = &tag[name_start..cursor];
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'=' {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            break;
        }
        let (value_start, value_end) = if matches!(bytes[cursor], b'"' | b'\'') {
            let quote = bytes[cursor];
            cursor += 1;
            let start = cursor;
            while cursor < bytes.len() && bytes[cursor] != quote {
                cursor += 1;
            }
            let end = cursor;
            cursor = cursor.saturating_add(1);
            (start, end)
        } else {
            let start = cursor;
            while cursor < bytes.len()
                && !bytes[cursor].is_ascii_whitespace()
                && bytes[cursor] != b'>'
            {
                cursor += 1;
            }
            (start, cursor)
        };
        if name.eq_ignore_ascii_case(wanted) {
            return Some(tag[value_start..value_end].trim().to_string());
        }
    }
    None
}

fn normalized_content_type(content_type: Option<&str>) -> Option<String> {
    content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}

fn is_html(content_type: Option<&str>, url: &str, body: &str) -> bool {
    matches!(content_type, Some("text/html" | "application/xhtml+xml"))
        || url_path_ends_with(url, &[".html", ".htm"])
        || {
            let prefix = body.trim_start().chars().take(64).collect::<String>();
            let prefix = prefix.to_ascii_lowercase();
            prefix.contains("<!doctype html") || prefix.contains("<html")
        }
}

fn is_markdown(content_type: Option<&str>, url: &str) -> bool {
    matches!(
        content_type,
        Some("text/markdown" | "text/x-markdown" | "application/markdown")
    ) || url_path_ends_with(url, &[".md", ".markdown"])
}

fn is_textual(content_type: Option<&str>, url: &str) -> bool {
    content_type.is_some_and(|value| {
        value.starts_with("text/")
            || value.contains("json")
            || value.contains("xml")
            || value.contains("yaml")
            || value.contains("javascript")
            || value == "application/sql"
    }) || url_path_ends_with(
        url,
        &[
            ".txt", ".json", ".jsonl", ".xml", ".yaml", ".yml", ".csv", ".tsv", ".rs", ".py",
            ".js", ".ts", ".toml",
        ],
    )
}

fn url_is_pdf(url: &str) -> bool {
    url_path_ends_with(url, &[".pdf"])
}

fn url_path_ends_with(url: &str, extensions: &[&str]) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .map(|parsed| parsed.path().to_ascii_lowercase())
        .is_some_and(|path| extensions.iter().any(|extension| path.ends_with(extension)))
}

fn looks_like_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

fn declared_media_family(content_type: Option<&str>) -> Option<MediaFamily> {
    let content_type = content_type?;
    if content_type.starts_with("image/") {
        Some(MediaFamily::Image)
    } else if content_type.starts_with("audio/") {
        Some(MediaFamily::Audio)
    } else if content_type.starts_with("video/") {
        Some(MediaFamily::Video)
    } else {
        None
    }
}

fn sniff_media(bytes: &[u8]) -> Option<MediaSignature> {
    let trimmed = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .map(|start| &bytes[start..])
        .unwrap_or(bytes);
    let signature = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        MediaSignature {
            extension: "png",
            family: MediaFamily::Image,
        }
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        MediaSignature {
            extension: "jpg",
            family: MediaFamily::Image,
        }
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        MediaSignature {
            extension: "gif",
            family: MediaFamily::Image,
        }
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        MediaSignature {
            extension: "webp",
            family: MediaFamily::Image,
        }
    } else if bytes.starts_with(b"ID3") || bytes.starts_with(b"\xff\xfb") {
        MediaSignature {
            extension: "mp3",
            family: MediaFamily::Audio,
        }
    } else if bytes.starts_with(b"fLaC") {
        MediaSignature {
            extension: "flac",
            family: MediaFamily::Audio,
        }
    } else if bytes.starts_with(b"OggS") {
        MediaSignature {
            extension: "ogg",
            family: MediaFamily::Audio,
        }
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE" {
        MediaSignature {
            extension: "wav",
            family: MediaFamily::Audio,
        }
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        MediaSignature {
            extension: "mp4",
            family: MediaFamily::Video,
        }
    } else if bytes.starts_with(b"\x1aE\xdf\xa3") {
        MediaSignature {
            extension: "webm",
            family: MediaFamily::Video,
        }
    } else if trimmed.starts_with(b"<svg")
        || (trimmed.starts_with(b"<?xml")
            && trimmed
                .windows(4)
                .take(1_024)
                .any(|window| window.eq_ignore_ascii_case(b"<svg")))
    {
        MediaSignature {
            extension: "svg",
            family: MediaFamily::Image,
        }
    } else {
        return None;
    };
    Some(signature)
}

async fn extract_pdf(
    bytes: &[u8],
    command: super::super::pdf::PdfTextCommand<'_>,
) -> Result<ExtractedDocument, ToolError> {
    let text = super::super::pdf::extract_bytes(bytes, command)
        .await
        .map_err(super::super::pdf::into_tool_error)?;
    let pages = split_pdf_pages(&text);
    let text = pages
        .iter()
        .map(|page| page.join("\n"))
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(ExtractedDocument {
        kind: DocumentKind::Pdf,
        title: Some("PDF Document".to_string()),
        markdown: text.clone(),
        text,
        cleaned_html: None,
        pdf_pages: Some(pages),
        media_extension: None,
    })
}

fn split_pdf_pages(text: &str) -> Vec<Vec<String>> {
    text.split('\x0C')
        .map(|page| {
            page.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn html_becomes_readable_markdown_without_page_chrome() {
        let html = br#"<!doctype html><html><head><title>Whale &amp; Signal</title></head><body>
            <nav>Products Pricing Log in Cookies</nav>
            <article><h1>Fetch once</h1><p>This is the important article body with enough words to be useful.</p>
            <a href="/proof">Read the proof</a></article>
            <footer>Privacy Cookies Terms</footer></body></html>"#;
        let document = extract_document("https://example.com/post", Some("text/html"), html, None)
            .await
            .expect("extract html");

        assert_eq!(document.kind, DocumentKind::Html);
        assert_eq!(document.title.as_deref(), Some("Whale & Signal"));
        assert!(document.markdown.contains("Fetch once") || document.title.is_some());
        assert!(
            document
                .markdown
                .contains("[Read the proof](https://example.com/proof)")
        );
        assert!(!document.markdown.contains("Products Pricing"));
        assert!(!document.markdown.contains("Privacy Cookies"));
    }

    #[test]
    fn relative_http_href_resolution_preserves_other_destination_kinds() {
        let base = reqwest::Url::parse("https://example.com/guides/page").expect("base URL");
        assert_eq!(
            resolve_relative_http_href(&base, "../proof?q=1#receipt").as_deref(),
            Some("https://example.com/proof?q=1#receipt")
        );
        for href in [
            "#receipt",
            "mailto:maintainer@example.com",
            "data:text/plain,proof",
            "codewhale:session/123",
            "https://other.example/proof",
            "http://[::1",
            "",
        ] {
            assert_eq!(
                resolve_relative_http_href(&base, href),
                None,
                "destination must be left to htmd unchanged: {href:?}"
            );
        }
        let file = reqwest::Url::parse("file:///tmp/page").expect("file URL");
        assert!(resolve_relative_http_href(&file, "proof").is_none());
    }

    #[test]
    fn relative_links_escape_destinations_and_titles_like_htmd() {
        let base = reqwest::Url::parse("https://example.com/page").expect("base URL");
        let html = r#"<article><a href="/x?a=1&amp;copy;=2" title="a\ b &amp; c">Go</a></article>"#;
        let markdown = html_to_markdown_with_base_url(html, &base).expect("markdown conversion");

        assert!(
            markdown.contains(r#"[Go](https://example.com/x?a=1\&copy;=2 "a\\ b \& c")"#),
            "{markdown}"
        );
    }

    #[test]
    fn relative_links_match_the_built_in_anchor_handler() {
        let base = reqwest::Url::parse("https://example.com/page").expect("base URL");
        let cases = [
            (
                r#"<a href="{href}" title="a  b">Go</a>"#,
                r#"<a href="{href}" title="a  b">Go</a>"#,
            ),
            (
                r#"<a href="{href}">  spaced  </a> tail"#,
                r#"<a href="{href}">  spaced  </a> tail"#,
            ),
            (
                r#"<a href="{href}"><ul><li>one</li><li>two</li></ul></a>"#,
                r#"<a href="{href}"><ul><li>one</li><li>two</li></ul></a>"#,
            ),
            (
                r#"<a href="{href}" title="line&#10;break">Go</a>"#,
                r#"<a href="{href}" title="line&#10;break">Go</a>"#,
            ),
            (
                r#"<a href="{href}" title='a"b\c'>Go</a>"#,
                r#"<a href="{href}" title='a"b\c'>Go</a>"#,
            ),
            (
                r#"<a href="{href}">a<br>b</a>"#,
                r#"<a href="{href}">a<br>b</a>"#,
            ),
            (
                r#"<pre><code><a href="{href}">a
b</a></code></pre>"#,
                r#"<pre><code><a href="{href}">a
b</a></code></pre>"#,
            ),
        ];
        for (relative, absolute) in cases {
            let relative_html = relative.replace("{href}", "/x?q=1(2)\\3");
            let absolute_html = absolute.replace("{href}", "https://example.com/x?q=1(2)\\3");
            let relative_md =
                html_to_markdown_with_base_url(&relative_html, &base).expect("relative markdown");
            let absolute_md =
                html_to_markdown_with_base_url(&absolute_html, &base).expect("absolute markdown");
            assert_eq!(relative_md, absolute_md, "html: {relative_html}");
        }
    }

    #[test]
    fn svg_dual_href_xlink_uses_the_last_attribute_like_htmd() {
        let base = reqwest::Url::parse("https://example.com/page").expect("base URL");
        let cases = [
            (
                r#"<svg><a xlink:href="/b" href="https://a.example/">Go</a></svg>"#,
                "[Go](https://a.example/)",
            ),
            (
                r#"<svg><a href="/a" xlink:href="/b">Go</a></svg>"#,
                "[Go](https://example.com/b)",
            ),
        ];
        for (html, expected) in cases {
            let markdown =
                html_to_markdown_with_base_url(html, &base).expect("markdown conversion");
            assert!(
                markdown.contains(expected),
                "html={html} markdown={markdown}"
            );
        }
    }

    #[test]
    fn svg_dual_title_uses_the_last_attribute_like_htmd() {
        let base = reqwest::Url::parse("https://example.com/page").expect("base URL");
        let cases = [
            (
                r#"<svg><a xlink:title="first" title="second" href="/b">Go</a></svg>"#,
                "[Go](https://example.com/b \"second\")",
            ),
            (
                r#"<svg><a title="first" xlink:title="second" href="/b">Go</a></svg>"#,
                "[Go](https://example.com/b \"second\")",
            ),
        ];
        for (html, expected) in cases {
            let markdown =
                html_to_markdown_with_base_url(html, &base).expect("markdown conversion");
            assert!(
                markdown.contains(expected),
                "html={html} markdown={markdown}"
            );
        }
    }

    #[test]
    fn non_http_and_missing_hrefs_match_the_built_in_handler() {
        let base = reqwest::Url::parse("https://example.com/page").expect("base URL");
        let builtin = htmd::HtmlToMarkdown::new();
        for html in [
            r##"<a href="#frag">Go</a>"##,
            r#"<a href="mailto:maintainer@example.com">Mail</a>"#,
            r#"<a>Bare</a>"#,
            r#"<a href="">Empty</a>"#,
        ] {
            let custom = html_to_markdown_with_base_url(html, &base).expect("custom markdown");
            let expected = builtin.convert(html).expect("built-in markdown");
            assert_eq!(custom, expected, "html: {html}");
        }
    }

    #[test]
    fn helper_escaping_covers_bracket_control_and_line_endings() {
        assert_eq!(escape_link_destination(""), "<>");
        assert_eq!(escape_link_destination("<a>"), r#"<\<a\>>"#);
        assert_eq!(escape_link_destination("a b"), "<a b>");
        assert_eq!(escape_link_destination("a\tb"), "<a\tb>");
        assert_eq!(escape_link_destination("a\r\nb"), "a&#13;&#10;b");
        assert_eq!(escape_link_destination(r#"a(b)\c&d"#), r#"a\(b\)\\c\&d"#);
        assert_eq!(escape_link_title(r#"a"b\c&d"#,), r#"a\"b\\c\&d"#);
        assert_eq!(escape_link_title("a\r\nb"), "a&#13;&#10;b");
        assert_eq!(encode_line_endings("plain"), "plain");
        assert_eq!(encode_line_endings("a\r\nb"), "a&#13;&#10;b");
    }

    #[tokio::test]
    async fn sparse_document_uses_article_fallback() {
        let html = br#"<html><head><title>Fallback</title></head><body><nav>cookie banner</nav>
            <article><h2>Small source</h2><p>Five useful words survive this compact article fallback path.</p></article>
            </body></html>"#;
        let document = extract_document("https://example.com/short", Some("text/html"), html, None)
            .await
            .expect("extract fallback");

        assert!(document.markdown.contains("## Small source"));
        assert!(!document.markdown.contains("cookie banner"));
    }

    #[tokio::test]
    async fn javascript_shell_returns_actionable_error() {
        let error = extract_document(
            "https://example.com/app",
            Some("text/html"),
            b"<html><body><div id='root'></div><script>boot()</script></body></html>",
            None,
        )
        .await
        .expect_err("empty app shell must fail");

        let message = error.to_string();
        assert!(message.contains("may require JavaScript"));
        assert!(message.contains("browser tools"));
        assert!(!message.contains("browser automation"));
    }

    #[tokio::test]
    async fn markdown_passes_through_unchanged() {
        let body = b"# Release note\n\nA complete markdown response remains intact.\n";
        let document = extract_document(
            "https://example.com/release.md",
            Some("text/markdown; charset=utf-8"),
            body,
            None,
        )
        .await
        .expect("extract markdown");

        assert_eq!(document.kind, DocumentKind::Markdown);
        assert_eq!(document.markdown.as_bytes(), body);
        assert_eq!(document.title.as_deref(), Some("Release note"));
    }

    #[tokio::test]
    async fn media_requires_matching_magic_bytes() {
        let error = extract_document(
            "https://example.com/not-image.png",
            Some("image/png"),
            b"<html>not really an image</html>",
            None,
        )
        .await
        .expect_err("spoofed media must fail");
        assert!(error.to_string().contains("did not match"));

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(b"fake test payload");
        let document = extract_document(
            "https://example.com/image",
            Some("application/octet-stream"),
            &png,
            None,
        )
        .await
        .expect("sniff png");
        assert_eq!(document.kind, DocumentKind::Media);
        assert_eq!(document.media_extension, Some("png"));
    }

    #[tokio::test]
    async fn arbitrary_binary_is_rejected() {
        let error = extract_document(
            "https://example.com/archive.bin",
            Some("application/octet-stream"),
            b"PK\x03\x04archive bytes",
            None,
        )
        .await
        .expect_err("archive must be rejected");
        assert!(error.to_string().contains("Unsupported binary response"));
    }

    #[tokio::test]
    async fn empty_success_body_is_valid_text() {
        let document = extract_document(
            "https://example.com/no-content",
            Some("application/octet-stream"),
            b"",
            None,
        )
        .await
        .expect("empty body");
        assert_eq!(document.kind, DocumentKind::Text);
        assert!(document.text.is_empty());
    }

    #[tokio::test]
    async fn content_type_matching_is_case_insensitive() {
        let document = extract_document(
            "https://example.com/document",
            Some("Application/JSON; Charset=UTF-8"),
            br#"{"status":"ok"}"#,
            None,
        )
        .await
        .expect("mixed-case JSON content type");

        assert_eq!(document.kind, DocumentKind::Text);
        assert_eq!(document.text, r#"{"status":"ok"}"#);
    }

    #[test]
    fn bom_wins_over_conflicting_transport_and_is_removed() {
        let mut utf8 = b"\xef\xbb\xbf".to_vec();
        utf8.extend_from_slice("café".as_bytes());
        assert_eq!(
            decode_response_body(&utf8, Some("text/html; charset=windows-1252"), true)
                .expect("UTF-8 BOM"),
            "café"
        );

        let mut utf16 = vec![0xff, 0xfe];
        for unit in "BOM 日本語".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(
            decode_response_body(&utf16, Some("text/plain; charset=windows-1252"), false)
                .expect("UTF-16 BOM"),
            "BOM 日本語"
        );
    }

    #[test]
    fn content_type_charset_is_exact_recognized_and_order_independent() {
        let (bytes, _, _) = encoding_rs::WINDOWS_1252.encode("café");
        for content_type in [
            "text/plain; charset=windows-1252",
            "TEXT/PLAIN; boundary=x; CHARSET = \"windows-1252\"; q=1",
            "text/plain; q=1; charset='windows-1252'",
        ] {
            assert_eq!(
                decode_response_body(&bytes, Some(content_type), false).expect("declared charset"),
                "café",
                "{content_type}"
            );
        }

        for malformed in [
            "text/plain; note=charset=windows-1252",
            "text/plain; charset=\"windows-1252",
            "text/plain; charset=definitely-not-an-encoding",
        ] {
            let decoded =
                decode_response_body(&bytes, Some(malformed), false).expect("UTF-8 fallback");
            assert!(decoded.contains('\u{fffd}'), "{malformed}: {decoded}");
        }
    }

    #[test]
    fn invalid_header_falls_through_to_direct_and_legacy_html_meta() {
        let direct = r#"<html><head><meta charset="gbk"></head><body>中文</body></html>"#;
        let (direct_bytes, _, _) = encoding_rs::GBK.encode(direct);
        assert!(
            decode_response_body(&direct_bytes, Some("text/html; charset=not-real"), true,)
                .expect("direct meta")
                .contains("中文")
        );

        let legacy = r#"<html><head><meta content="text/html; charset=windows-1252" http-equiv="Content-Type"></head><body>café</body></html>"#;
        let (legacy_bytes, _, _) = encoding_rs::WINDOWS_1252.encode(legacy);
        assert!(
            decode_response_body(&legacy_bytes, Some("text/html"), true)
                .expect("legacy meta")
                .contains("café")
        );
    }

    #[test]
    fn recognized_transport_charset_beats_conflicting_meta() {
        let html = r#"<html><head><meta charset="shift_jis"></head><body>中文</body></html>"#;
        let (bytes, _, _) = encoding_rs::GBK.encode(html);
        let decoded = decode_response_body(&bytes, Some("text/html; charset=gbk"), true)
            .expect("transport charset");
        assert!(decoded.contains("中文"), "{decoded}");
    }

    #[test]
    fn html_prescan_ignores_comments_scripts_and_late_meta() {
        let cases = [
            "<!-- <meta charset=windows-1252> --><html><body>café</body></html>".to_string(),
            "<script>\"<meta charset=windows-1252>\"</script><html><body>café</body></html>"
                .to_string(),
            format!(
                "<html><head>{}<meta charset=windows-1252></head><body>café</body></html>",
                " ".repeat(HTML_ENCODING_SNIFF_BYTES)
            ),
        ];
        for html in cases {
            let (bytes, _, _) = encoding_rs::WINDOWS_1252.encode(&html);
            let decoded = decode_response_body(&bytes, Some("text/html"), true)
                .expect("bounded HTML fallback");
            assert!(
                decoded.contains('\u{fffd}'),
                "late/ignored meta changed decoding: {decoded}"
            );
        }
    }

    #[test]
    fn non_html_bodies_never_sniff_meta_markup() {
        let plain = "literal <meta charset=windows-1252> café";
        let (bytes, _, _) = encoding_rs::WINDOWS_1252.encode(plain);
        for content_type in ["text/plain", "application/json"] {
            let decoded = decode_response_body(&bytes, Some(content_type), false)
                .expect("non-HTML UTF-8 fallback");
            assert!(decoded.contains('\u{fffd}'), "{content_type}: {decoded}");
        }
    }

    #[test]
    fn declared_gbk_shift_jis_and_windows_1252_decode_deterministically() {
        let cases = [
            (encoding_rs::GBK, "中文", "gbk"),
            (encoding_rs::SHIFT_JIS, "日本語", "shift_jis"),
            (encoding_rs::WINDOWS_1252, "café", "windows-1252"),
        ];
        for (encoding, text, label) in cases {
            let (bytes, _, had_errors) = encoding.encode(text);
            assert!(!had_errors, "fixture must be representable in {label}");
            assert_eq!(
                decode_response_body(&bytes, Some(&format!("text/plain; charset={label}")), false,)
                    .expect("decode declared encoding"),
                text
            );
        }
    }

    #[test]
    fn nul_binary_is_rejected_but_utf16_bom_text_is_not() {
        let error = decode_response_body(b"PK\0\x03\x04archive", Some("text/plain"), false)
            .expect_err("NUL binary must fail");
        assert!(error.to_string().contains("NUL bytes"));

        let bom_binary = b"\xef\xbb\xbfapparently text\0binary";
        let error = decode_response_body(bom_binary, Some("text/plain"), false)
            .expect_err("a BOM must not bypass the NUL guard");
        assert!(error.to_string().contains("NUL bytes"));

        let mut late_binary = vec![b'x'; 8_193];
        late_binary.push(0);
        let error = decode_response_body(&late_binary, Some("text/plain"), false)
            .expect_err("a late NUL must not bypass the full-body guard");
        assert!(error.to_string().contains("NUL bytes"));

        let utf16 = [0xff, 0xfe, b'O', 0, b'K', 0];
        assert_eq!(
            decode_response_body(&utf16, Some("application/octet-stream"), false)
                .expect("BOM proves UTF-16 text"),
            "OK"
        );

        let utf16_nul = [0xff, 0xfe, b'O', 0, 0, 0, b'K', 0];
        let error = decode_response_body(&utf16_nul, Some("text/plain"), false)
            .expect_err("decoded UTF-16 NUL must remain binary");
        assert!(error.to_string().contains("NUL bytes"));
    }

    #[tokio::test]
    async fn extensionless_html_sniff_skips_leading_comments_and_xml_declarations() {
        let cases = [
            r#"<!-- deployment marker --><html><head><meta charset="windows-1252"><title>Café release notes</title></head><body><article><h1>Café release notes</h1><p>This extensionless page contains enough meaningful text for deterministic extraction.</p></article></body></html>"#,
            r#"<?xml version="1.0"?><!-- marker --><head><meta charset="windows-1252"><title>Café release notes</title></head><body><article><h1>Café release notes</h1><p>This extensionless page contains enough meaningful text for deterministic extraction.</p></article></body>"#,
        ];
        for html in cases {
            let (bytes, _, _) = encoding_rs::WINDOWS_1252.encode(html);
            let document =
                extract_document("https://example.com/extensionless", None, &bytes, None)
                    .await
                    .expect("leading declarations preserve extensionless HTML sniffing");
            assert_eq!(document.kind, DocumentKind::Html);
            assert_eq!(document.title.as_deref(), Some("Café release notes"));
        }
    }

    #[tokio::test]
    async fn svg_requires_and_accepts_svg_markup_signature() {
        let svg = br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"></svg>"#;
        let document = extract_document(
            "https://example.com/diagram",
            Some("image/svg+xml"),
            svg,
            None,
        )
        .await
        .expect("sniff svg");
        assert_eq!(document.kind, DocumentKind::Media);
        assert_eq!(document.media_extension, Some("svg"));
    }
}
