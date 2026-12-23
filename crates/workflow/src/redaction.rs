//! Redaction for anything that can reach a log, a span, or a durable receipt.
//!
//! Two classes of content are stripped before text is allowed to leave the
//! process — either onto a provider's wire or into a journal:
//!
//! 1. **Absolute paths.** `/Users/hunter/src/app`, `/home/x/...`, `C:\Users\…`
//!    and `~/…` carry the operator's username, home directory, and machine
//!    layout. A journal travels further than the machine that wrote it.
//! 2. **Repo-relative paths.** `crates/tui/src/main.rs`, `./deploy.sh`,
//!    `../../secret/notes.md` — and their escaped spellings, `crates\/tui\/…`
//!    and `crates\\tui\\…`. An absolute path discloses the machine; a relative
//!    one discloses the private tree's shape, which is exactly as much as the
//!    reader of a routing summary at another provider needs to reconstruct it.
//!    The rule is deliberately conservative — see `looks_relative` — because
//!    the failure it must not trade for is mangling ordinary prose or a
//!    `provider/model` label.
//! 3. **Secret-shaped tokens.** Provider keys, bearer tokens, and
//!    `SOMETHING_KEY=value` assignments. These have no business in a routing
//!    summary and must never be persisted next to one.
//!
//! Secret runs embedded in assignments, headers, and CJK-adjacent tokens are
//! replaced in place: the surrounding assignment/path punctuation survives,
//! and the receipt merges the surviving shape's classification (see
//! `merge_embedded_path_kind`) so the disclosure stays honest about the
//! structure it kept.
//!
//! Redaction is *recorded*, not silent: [`Redaction::kinds`] names what was
//! removed so a receipt can disclose the fact without disclosing the content.

use std::collections::BTreeSet;

/// A redaction kind, as it appears on a disclosure. These are stable labels —
/// receipts persist them.
pub const REDACTION_ABSOLUTE_PATH: &str = "absolute_path";
pub const REDACTION_RELATIVE_PATH: &str = "relative_path";
pub const REDACTION_SECRET: &str = "secret";

/// Placeholder substituted for a removed absolute path.
const PATH_PLACEHOLDER: &str = "<path>";
/// Placeholder substituted for a removed secret-shaped token.
const SECRET_PLACEHOLDER: &str = "<redacted>";

/// Case-insensitive substrings that mark an identifier as secret-bearing.
const SECRET_NAME_MARKERS: &[&str] = &[
    "api_key",
    "apikey",
    "secret",
    "token",
    "password",
    "passwd",
    "credential",
    "authorization",
    "auth_token",
    "access_key",
    "private_key",
    "session_key",
];

/// Prefixes that are themselves a credential, whatever they are attached to.
///
/// Every entry here must be *unambiguously* a credential prefix. A prefix that
/// is also an ordinary English word — `bearer`, `asia` — belongs nowhere near
/// this list: it would redact prose and, worse, would report a `secret`
/// redaction kind on a receipt that removed nothing but a word. The AWS key ids
/// that motivated `asia`/`akia` are handled by
/// [`looks_like_aws_access_key`], which requires the full shape.
const SECRET_VALUE_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "ghp_",
    "gho_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xapp-",
];

/// HTTP authorization scheme keywords, in their canonical HTTP capitalization.
///
/// These are *never* the secret — the secret is the token that follows them.
/// Redacting the keyword and stopping there is the failure this list exists to
/// prevent: `Authorization: Bearer <token>` would keep the token and still
/// claim on the receipt that a secret had been removed.
///
/// The capitalization is stored, not normalized away, because it carries
/// evidence: `Bearer` is HTTP syntax and `bearer` is an English noun. See
/// [`is_canonical_auth_scheme`].
const AUTH_SCHEMES: &[&str] = &["Bearer", "Basic", "Digest", "Token"];

/// The one scheme keyword whose canonical capitalization is, by itself, enough
/// to treat the following token as a credential.
///
/// The asymmetry is deliberate and is the whole of the false-positive story.
/// `Basic`, `Digest`, and `Token` are ordinary capitalized English words —
/// "Basic auth is enabled", "Token holders vote", "Digest the results" — and
/// arming on them would redact the next word of perfectly ordinary prose. `Bearer`
/// capitalized is, in a technical corpus, the HTTP scheme essentially every
/// time. So `Bearer qqq` loses `qqq` even though a three-letter lowercase token
/// looks like nothing at all, while the other three need header context first.
///
/// The residual cost is stated plainly: `Bearer tokens are rotated weekly`
/// redacts `tokens`. That is a capitalized-`Bearer` sentence, which is header
/// syntax by shape; ordinary prose says "bearer", and lowercase never arms on
/// its own.
const SELF_EVIDENT_AUTH_SCHEME: &str = "Bearer";

/// AWS access-key-id prefixes. Matched case-sensitively and only against the
/// full 20-character shape, so the word `Asia` is prose and `ASIA…` is a key.
const AWS_KEY_ID_PREFIXES: &[&str] = &[
    "AKIA", "ASIA", "AGPA", "AIDA", "AROA", "ANPA", "ANVA", "ASCA", "ABIA", "ACCA",
];

/// Minimum length of an AWS access key id (`AKIA` + 16).
const AWS_KEY_ID_LEN: usize = 20;

/// Minimum length before a bare token is treated as a credential value.
const CREDENTIAL_VALUE_MIN_LEN: usize = 16;

/// The result of redacting one string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redaction {
    text: String,
    kinds: BTreeSet<String>,
}

impl Redaction {
    /// The redacted text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Consume the redaction, yielding the redacted text.
    #[must_use]
    pub fn into_text(self) -> String {
        self.text
    }

    /// Whether anything was removed.
    #[must_use]
    pub fn redacted(&self) -> bool {
        !self.kinds.is_empty()
    }

    /// Which classes of content were removed — never the content itself.
    #[must_use]
    pub fn kinds(&self) -> Vec<String> {
        self.kinds.iter().cloned().collect()
    }
}

/// How strongly the preceding tokens claim that the *next* token is a
/// credential.
///
/// A credential is routinely written as two or three tokens
/// (`Authorization: Bearer <token>`), so the decision cannot be made per token.
/// But the evidence for "a credential follows" is not uniform, and collapsing it
/// to a boolean is what produces either a leak or a mangled sentence:
///
/// - `Authorization: Bearer qqq` — the credential is `qqq`, three lowercase
///   letters, indistinguishable in shape from a word. Only the *context* says
///   it is a secret, and the context says so unambiguously.
/// - `authorization: bearer shares responsibility` — the same context markers,
///   lowercase, and the next token is an English verb. Redacting `shares` would
///   destroy a sentence and put a false `secret` kind on a receipt.
///
/// So the arming carries its own strength, and the shape test is applied only
/// where the context is weak enough to need it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CredentialArm {
    /// Nothing is expected; the next token is judged on its own.
    None,
    /// The next token is the credential only if it also *looks* like one.
    /// Lowercase scheme words and bare `Authorization:` land here.
    IfShaped,
    /// The next token is the credential whatever it looks like. Reached by
    /// canonical HTTP capitalization — `Authorization: Bearer …`, or a bare
    /// `Bearer` — where the syntax alone settles it.
    Certain,
}

impl CredentialArm {
    const fn is_armed(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// What one token resolved to, and whether it armed the *next* token.
struct TokenOutcome {
    /// `None` keeps the token verbatim.
    text: Option<String>,
    /// Whether — and how strongly — the following token carries the credential
    /// this one introduced. `Authorization:` and a bare `Bearer` reveal nothing
    /// themselves; the value after them is the whole secret.
    arm: CredentialArm,
}

impl TokenOutcome {
    const fn keep() -> Self {
        Self {
            text: None,
            arm: CredentialArm::None,
        }
    }

    const fn keep_and_arm(arm: CredentialArm) -> Self {
        Self { text: None, arm }
    }

    fn replace(text: String) -> Self {
        Self {
            text: Some(text),
            arm: CredentialArm::None,
        }
    }
}

/// Redact absolute paths and secret-shaped tokens from `input`.
///
/// Operates token-by-token over whitespace-delimited runs while preserving the
/// original separators, which is enough for the bounded text this crate
/// transmits and keeps the rule set auditable without a regex dependency.
///
/// One piece of state crosses token boundaries, and it has to: a credential is
/// routinely written as *two* tokens (`Authorization: Bearer <token>`), so a
/// purely per-token rule either leaks the value or redacts the English word
/// `bearer`. Carrying "the next token is the credential" forward — and *how
/// certainly*, see `CredentialArm` — is what lets this do neither.
#[must_use]
pub fn redact_for_disclosure(input: &str) -> Redaction {
    let mut kinds = BTreeSet::new();
    let pieces = split_whitespace_pieces(input);
    let mut out = String::with_capacity(input.len());
    let mut arm = CredentialArm::None;

    // next_visible[i] = the next non-whitespace piece after slot i (O(T) once,
    // instead of a tail rescan per token on this hot gate path).
    let mut next_visible: Vec<Option<&str>> = vec![None; pieces.len()];
    let mut upcoming: Option<&str> = None;
    for (index, &(piece, is_whitespace)) in pieces.iter().enumerate().rev() {
        next_visible[index] = upcoming;
        if !is_whitespace {
            upcoming = Some(piece);
        }
    }

    for (index, &(piece, is_whitespace)) in pieces.iter().enumerate() {
        if is_whitespace {
            out.push_str(piece);
            continue;
        }
        if arm.is_armed() {
            // `Authorization: Bearer <token>` — the scheme keyword is not the
            // secret, so it survives and the arming carries past it. A
            // canonically capitalized keyword also *upgrades* the arming: the
            // header name alone left the shape in doubt, and `Bearer` settles
            // it.
            if is_auth_scheme(piece) {
                if is_canonical_auth_scheme(piece) {
                    arm = CredentialArm::Certain;
                }
                out.push_str(piece);
                continue;
            }
            // Weak arming still defers to shape, so an `authorization:` that
            // introduces a sentence rather than a secret leaves the sentence
            // intact — and leaves the receipt honest about having removed
            // nothing.
            if arm == CredentialArm::Certain || looks_like_credential_value(piece) {
                kinds.insert(REDACTION_SECRET.to_string());
                out.push_str(SECRET_PLACEHOLDER);
                arm = CredentialArm::None;
                continue;
            }
            // Fall through: the token is judged on its own merits, and the
            // arming state is replaced wholesale by `redact_token` below.
        }

        let next = next_visible[index];
        let outcome = redact_token(piece, next, &mut kinds);
        arm = outcome.arm;
        match outcome.text {
            Some(text) => out.push_str(&text),
            None => out.push_str(piece),
        }
    }

    Redaction { text: out, kinds }
}

/// Split `input` into alternating non-whitespace tokens and whitespace runs,
/// preserving every separator byte so redaction can rebuild the input without
/// collapsing prose formatting. Treating every whitespace character as a token
/// boundary keeps header arming intact across newlines and tabs
/// (`Authorization:\nBearer <token>`) and lets assignments split cleanly.
fn split_whitespace_pieces(input: &str) -> Vec<(&str, bool)> {
    let mut pieces = Vec::new();
    let mut current: Option<(usize, bool)> = None;
    for (index, ch) in input.char_indices() {
        let is_whitespace = ch.is_whitespace();
        match current {
            None => current = Some((index, is_whitespace)),
            Some((start, was_whitespace)) if was_whitespace != is_whitespace => {
                pieces.push((&input[start..index], was_whitespace));
                current = Some((index, is_whitespace));
            }
            Some(_) => {}
        }
    }
    if let Some((start, was_whitespace)) = current {
        pieces.push((&input[start..], was_whitespace));
    }
    pieces
}

/// Redact one whitespace-delimited token, recording what was removed.
///
/// `next` is the following non-empty token, used only to decide whether a bare
/// authorization scheme keyword is introducing a credential or is just a word.
fn redact_token(token: &str, next: Option<&str>, kinds: &mut BTreeSet<String>) -> TokenOutcome {
    let splits = assignment_splits(token);
    // `NAME=value` / `NAME:value` — a secret-bearing name redacts its value and
    // keeps the name, which is the useful half. Separator candidates are ordered
    // by position so `token:ghp_…=1` splits on `:` rather than treating
    // `token:ghp_…` as a name and replacing only `1`.
    for (index, separator) in splits {
        let Some((name, separator, value)) = split_assignment(token, index, separator) else {
            continue;
        };
        let lowered = name.to_ascii_lowercase();
        let secret_name = SECRET_NAME_MARKERS
            .iter()
            .any(|marker| lowered.contains(marker));
        if !secret_name {
            continue;
        }
        // `Authorization:Bearer` carries no secret of its own; the
        // credential is the next token. Canonical capitalization on the
        // scheme makes that certain; `authorization:bearer` does not.
        if is_auth_scheme(value) {
            return TokenOutcome::keep_and_arm(if is_canonical_auth_scheme(value) {
                CredentialArm::Certain
            } else {
                CredentialArm::IfShaped
            });
        }
        // A bare `Authorization:` only introduces a credential when one
        // actually follows. `authorization: needed before merge` is a
        // sentence, and redacting `needed` would report a secret that was
        // never there. The arming stays weak here even when a scheme word
        // follows — the scheme token itself decides, on the next pass,
        // whether its capitalization upgrades it.
        if value.is_empty() {
            return if next
                .is_some_and(|next| is_auth_scheme(next) || looks_like_credential_value(next))
            {
                TokenOutcome::keep_and_arm(CredentialArm::IfShaped)
            } else {
                TokenOutcome::keep()
            };
        }
        // Preserve trailing structure around a secret-prefixed value
        // (`token:ghp_…=1` -> `token:<redacted>=1`); opaque values are replaced
        // wholesale as before.
        if let Some((redacted, first_run)) = redact_embedded_secret_subtokens(value, kinds) {
            // The redaction preserves surrounding structure, so a path-shaped
            // token still discloses the tree's shape after the secret run is
            // gone: merge the path classification into the receipt alongside
            // the secret kind (base stamped the path kind for the whole
            // token before the embedded scan existed). When the whole-token
            // classification fails because the secret run corrupted the
            // deciding segment (a tail secret leaves the last path segment
            // without its extension, an AWS head hides the first segment),
            // classify the surviving prefix and suffix projections instead —
            // that is the structure the output actually discloses.
            merge_embedded_path_kind(value, first_run, kinds);
            return TokenOutcome::replace(format!("{name}{separator}{redacted}"));
        }
        kinds.insert(REDACTION_SECRET.to_string());
        return TokenOutcome::replace(format!("{name}{separator}{SECRET_PLACEHOLDER}"));
    }

    // A bare `Bearer` in canonical HTTP capitalization introduces a credential
    // on its own — that is what makes `Bearer qqq` lose `qqq`, which no shape
    // test could ever do. Any other scheme keyword, and any other
    // capitalization, needs something credential-shaped to actually follow:
    // `bearer of bad news` and `Token holders vote` are prose. Backticked
    // prose such as `` `Bearer` tokens`` must not arm on its own.
    if unwrap_bare_auth_token(token) == SELF_EVIDENT_AUTH_SCHEME {
        return TokenOutcome::keep_and_arm(CredentialArm::Certain);
    }
    if is_auth_scheme(token) && next.is_some_and(looks_like_credential_value) {
        return TokenOutcome::keep_and_arm(CredentialArm::IfShaped);
    }

    if is_secret_shaped(unwrap_token(token)) {
        kinds.insert(REDACTION_SECRET.to_string());
        return TokenOutcome::replace(SECRET_PLACEHOLDER.to_string());
    }

    if let Some((redacted, first_run)) = redact_embedded_secret_subtokens(token, kinds) {
        merge_embedded_path_kind(token, first_run, kinds);
        return TokenOutcome::replace(redacted);
    }

    // A path assigned to a variable is still a path.
    for (index, separator) in splits {
        let Some((name, separator, value)) = split_assignment(token, index, separator) else {
            continue;
        };
        if let Some(kind) = classify_path(value) {
            kinds.insert(kind.to_string());
            return TokenOutcome::replace(format!("{name}{separator}{PATH_PLACEHOLDER}"));
        }
    }

    if let Some(kind) = classify_path(token) {
        kinds.insert(kind.to_string());
        return TokenOutcome::replace(PATH_PLACEHOLDER.to_string());
    }

    TokenOutcome::keep()
}

/// Positions of the first `=` and `:` in `token`, ordered so the separator that
/// appears earliest is considered first. Both are ASCII, so a byte index is a
/// char boundary and the value starts one byte later.
fn assignment_splits(token: &str) -> [(Option<usize>, char); 2] {
    let mut splits = [(token.find('='), '='), (token.find(':'), ':')];
    let swap = match (splits[0].0, splits[1].0) {
        (None, Some(_)) => true,
        (Some(first), Some(second)) => second < first,
        _ => false,
    };
    if swap {
        splits.swap(0, 1);
    }
    splits
}

fn split_assignment(
    token: &str,
    index: Option<usize>,
    separator: char,
) -> Option<(&str, char, &str)> {
    let index = index?;
    Some((
        &token[..index],
        separator,
        &token[index + separator.len_utf8()..],
    ))
}

/// Strip the punctuation a token picks up from surrounding prose, including
/// backticks used for inline code.
fn unwrap_token(token: &str) -> &str {
    trim_token_punctuation(token, true)
}

/// Strip prose wrapping punctuation but keep backticks significant.
///
/// A backticked scheme word is prose quoting, not HTTP syntax, unless header
/// context has already armed the next token. Used only for the standalone
/// [`SELF_EVIDENT_AUTH_SCHEME`] arming path; header arming still recognizes
/// `` `Bearer` `` via [`unwrap_token`].
fn unwrap_bare_auth_token(token: &str) -> &str {
    trim_token_punctuation(token, false)
}

fn trim_token_punctuation(token: &str, trim_backticks: bool) -> &str {
    token
        .trim_start_matches(|ch: char| {
            matches!(ch, '(' | '[' | '"' | '\'' | '<') || (trim_backticks && ch == '`')
        })
        .trim_end_matches(|ch: char| {
            matches!(
                ch,
                ',' | '.' | ';' | ':' | ')' | ']' | '"' | '\'' | '>' | '!' | '?'
            ) || (trim_backticks && ch == '`')
        })
}

fn is_embedded_secret_boundary(previous: Option<char>) -> bool {
    match previous {
        None => true,
        // Control characters (excluding the whitespace pieces the tokenizer
        // already split away) bound a run; ordinary non-ASCII characters do
        // too, so `令牌ghp_…` starts a run after the CJK prefix.
        Some(ch) if !ch.is_ascii() || ch.is_control() => true,
        Some(ch) => matches!(
            ch,
            '=' | ':'
                | ','
                | ';'
                | '{'
                | '}'
                | '['
                | ']'
                | '('
                | ')'
                | '"'
                | '\''
                | '`'
                | '<'
                | '>'
                | '|'
                | '&'
                | '?'
                | '#'
                | '!'
                | '/'
                | '\\'
                | '.'
                | '@'
        ),
    }
}

/// Whether `value` begins with a secret value prefix, ignoring ASCII case.
fn has_secret_value_prefix(value: &str) -> bool {
    SECRET_VALUE_PREFIXES.iter().any(|prefix| {
        value
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// Whether `value` begins with an AWS access-key-id prefix (case-sensitive, as
/// the prefixes are uppercase in real key ids).
fn has_aws_key_id_prefix(value: &str) -> bool {
    AWS_KEY_ID_PREFIXES
        .iter()
        .any(|prefix| value.starts_with(prefix))
}

/// Whether `value` is itself a secret-shaped token: a known credential prefix
/// or a full AWS access-key id.
fn is_secret_shaped(value: &str) -> bool {
    has_secret_value_prefix(value) || looks_like_aws_access_key(value)
}

/// Punctuation that may appear inside an opaque credential value.
fn is_credential_value_punctuation(ch: char) -> bool {
    matches!(ch, '-' | '_' | '.' | '=' | '+' | '/' | '~')
}

/// Characters that continue a secret body inside a larger token.
///
/// Delimiters that routinely separate a secret from surrounding structure
/// (`=`, `/`, `.`, plus quotes/brackets/`@`) are excluded so they and whatever
/// follows them survive the substitution: `key=sk-live-abc123=tail`,
/// `key=sk-live/path`, and `key=sk-live-abc.` keep their punctuation.
fn is_embedded_secret_char(ch: char) -> bool {
    if ch.is_ascii_alphanumeric() {
        return true;
    }
    if is_cjk_prose_punctuation(ch) {
        return false;
    }
    // Non-ASCII characters continue the run: an IME-typed full-width dash
    // or CJK suffix inside a credential (`key=sk-live－abc123`) is part of
    // the secret body, and stopping the run at it would leak the body
    // remainder into the disclosure text (the pre-scan assignment branch
    // redacted the whole value). Non-ASCII can never be one of the ASCII
    // structure delimiters (`=:/@.`), so nothing structural is swallowed;
    // trailing non-ASCII prose glued onto a secret is over-redacted, which
    // is the safe direction. Prose punctuation is the exception: full-width
    // clause separators end the run so a space-free CJK sentence keeps its
    // tail (`请看sk-map地图，还有导航和设置`), while the full-width hyphen
    // `－` (U+FF0D) keeps continuing through the body.
    !ch.is_ascii() || (is_credential_value_punctuation(ch) && !matches!(ch, '.' | '/' | '='))
}

/// CJK/fullwidth prose punctuation that terminates an embedded secret run.
///
/// These marks separate clauses in space-free CJK text; continuing a secret
/// run through them would swallow the rest of the sentence into
/// `<redacted>`. The full-width hyphen `－` (U+FF0D) is deliberately absent —
/// it is credential-body punctuation, not prose punctuation.
fn is_cjk_prose_punctuation(ch: char) -> bool {
    // CJK Symbols and Punctuation (U+3000–U+303F), plus the full-width and
    // curly prose marks: ， ： ； ！ ？ （ ） “ ” ‘ ’.
    ('\u{3000}'..='\u{303F}').contains(&ch)
        || matches!(
            ch,
            '\u{FF0C}'
                | '\u{FF1A}'
                | '\u{FF1B}'
                | '\u{FF01}'
                | '\u{FF1F}'
                | '\u{FF08}'
                | '\u{FF09}'
                | '\u{201C}'
                | '\u{201D}'
                | '\u{2018}'
                | '\u{2019}'
        )
}

/// Boundary characters that sit inside prose and URLs (`.` `@` `/` and the
/// Windows-separator `\`) produce secret-prefix runs for ordinary words:
/// `mail@sk-gmbh.de`, `https://example.com/sk-assets/app.js`, and
/// `memo\sk-gmbh\kontakt.txt` carry `sk-` bodies with no digits. A run
/// reached across one of those boundaries only counts as a credential
/// when its body carries a digit or is long enough to be a real key body.
/// Assignment/header/whitespace/CJK boundaries are precise contexts and keep
/// the original unconditional behavior.
fn is_prose_adjacent_short_run(boundary: Option<char>, run: &str) -> bool {
    if !matches!(boundary, Some('.' | '@' | '/' | '\\')) {
        return false;
    }
    let body = secret_run_body_after_prefix(run);
    !(body.bytes().any(|byte| byte.is_ascii_digit()) || body.chars().count() >= 12)
}

/// The part of a secret run after its recognized prefix (the whole run when
/// no prefix matches).
///
/// Prefix matching delegates to the same case rules as the scanners:
/// [`has_secret_value_prefix`] ignores ASCII case, while AWS key-id prefixes
/// are matched case-sensitively like [`has_aws_key_id_prefix`].
fn secret_run_body_after_prefix(run: &str) -> &str {
    for prefix in SECRET_VALUE_PREFIXES {
        if run
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return &run[prefix.len()..];
        }
    }
    for prefix in AWS_KEY_ID_PREFIXES {
        if let Some(body) = run.strip_prefix(prefix) {
            return body;
        }
    }
    run
}

/// End byte index of a secret run beginning at `start`, if one starts there.
///
/// AWS key ids are matched as a bounded uppercase/digit run so trailing
/// punctuation (`key=AKIA… .`, `key=ASIA…=`) does not make the shape test fail.
/// Other secrets run until the first non-secret character, preserving all
/// delimiter punctuation outside the secret.
fn embedded_secret_end(token: &str, start: usize) -> Option<usize> {
    let rest = &token[start..];
    if has_aws_key_id_prefix(rest) {
        let len = rest
            .bytes()
            .take_while(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            .count();
        return (len >= AWS_KEY_ID_LEN).then_some(start + len);
    }
    if has_secret_value_prefix(rest) {
        let len = rest
            .char_indices()
            .find(|(_, ch)| !is_embedded_secret_char(*ch))
            .map_or(rest.len(), |(index, _)| index);
        return (len > 0).then_some(start + len);
    }
    None
}

/// Cheap allocation-free prefilter: ordinary tokens cannot embed a secret
/// unless they contain a case-insensitive value prefix or an AWS key-id prefix.
fn might_contain_embedded_secret(token: &str) -> bool {
    token.as_bytes().iter().enumerate().any(|(index, &byte)| {
        let Some(rest) = token.get(index..) else {
            return false;
        };
        if byte == b'A' && has_aws_key_id_prefix(rest) {
            return true;
        }
        matches!(byte.to_ascii_lowercase(), b's' | b'g' | b'x') && has_secret_value_prefix(rest)
    })
}

/// Redact secret-prefixed or AWS-shaped substrings embedded in a larger token:
/// values assigned to `key=` / `openai_key=` / `key:` names, JSON-shaped
/// `"key":"sk-live"`, and secrets adjacent to CJK, whitespace, or punctuation
/// (`/`, `.`, `@`, quotes). Only runs that themselves start with a
/// [`SECRET_VALUE_PREFIXES`] entry or a full AWS key id are matched; opaque
/// non-prefixed assignments are handled by the `SECRET_NAME_MARKERS` rule.
/// Returns the redacted token plus the byte range of the FIRST replaced run
/// (for receipt classification of the surviving structure) only when
/// something matched; surrounding structure is preserved, including delimiter
/// punctuation after the secret.
fn redact_embedded_secret_subtokens(
    token: &str,
    kinds: &mut BTreeSet<String>,
) -> Option<(String, Option<(usize, usize)>)> {
    if !might_contain_embedded_secret(token) {
        return None;
    }
    let mut out: Option<String> = None;
    let mut first_run: Option<(usize, usize)> = None;
    let mut previous: Option<char> = None;
    // The end of a consumed secret run is itself a boundary: a second secret
    // glued straight after the first (`key=AKIA…sk-…`) has no delimiter or
    // non-ASCII character to authorize its start, and without this flag the
    // remainder would leak into the disclosure.
    let mut force_boundary = false;
    let mut index = 0usize;
    while index < token.len() {
        let ch = token[index..]
            .chars()
            .next()
            .expect("scan index always lands on a char boundary inside token");
        if (force_boundary || is_embedded_secret_boundary(previous))
            && let Some(end) = embedded_secret_end(token, index)
            && !is_prose_adjacent_short_run(previous, &token[index..end])
        {
            let buffer = out.get_or_insert_with(|| {
                let mut buffer = String::with_capacity(token.len());
                buffer.push_str(&token[..index]);
                buffer
            });
            buffer.push_str(SECRET_PLACEHOLDER);
            kinds.insert(REDACTION_SECRET.to_string());
            if first_run.is_none() {
                first_run = Some((index, end));
            }
            previous = token[index..end].chars().next_back();
            index = end;
            force_boundary = true;
            continue;
        }
        if let Some(buffer) = out.as_mut() {
            buffer.push(ch);
        }
        previous = Some(ch);
        index += ch.len_utf8();
        force_boundary = false;
    }
    out.map(|redacted| (redacted, first_run))
}

/// Merge the path classification of an embedded-secret redaction into the
/// receipt. The whole-token classification is the primary signal (the pinned
/// `path=sk-live/crates/tui/src/main.rs` shape); when the secret run corrupted
/// the segment that decides it, classify the surviving prefix and suffix
/// projections instead — that is the structure the redacted output actually
/// discloses (`key=crates/tui/src/lib.rs/sk-live-abc123` keeps
/// `crates/tui/src/lib.rs/`, `secret=AKIA…/etc/passwd` keeps `/etc/passwd`).
fn merge_embedded_path_kind(
    token: &str,
    first_run: Option<(usize, usize)>,
    kinds: &mut BTreeSet<String>,
) {
    if let Some(kind) = classify_path(token) {
        kinds.insert(kind.to_string());
        return;
    }
    let Some((start, end)) = first_run else {
        return;
    };
    let prefix = token[..start].trim_end_matches(['/', '\\']);
    // The suffix keeps its leading separators: `/etc/passwd` is an
    // absolute-shape disclosure and must classify as one. A projection only
    // counts when it still carries at least two components — a one-component
    // fragment such as `/path` (from `key=sk-live/path`) discloses no tree
    // shape, and stamping it would over-report the receipt.
    let suffix = &token[end..];
    for projection in [suffix, prefix] {
        if let Some(kind) = classify_path(projection)
            && projection_discloses_tree(projection)
        {
            kinds.insert(kind.to_string());
            return;
        }
    }
}

/// Whether a classified path projection still names enough of a tree to be
/// worth receipting: at least two non-empty separator components.
fn projection_discloses_tree(projection: &str) -> bool {
    projection
        .trim_matches(['/', '\\'])
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .count()
        >= 2
}

/// Whether a token is an HTTP authorization scheme keyword (and nothing else),
/// in any capitalization.
fn is_auth_scheme(token: &str) -> bool {
    let word = unwrap_token(token);
    !word.is_empty()
        && word.chars().all(|ch| ch.is_ascii_alphabetic())
        && AUTH_SCHEMES
            .iter()
            .any(|scheme| scheme.eq_ignore_ascii_case(word))
}

/// Whether a token is a scheme keyword spelled the way HTTP spells it —
/// `Bearer`, not `bearer` or `BEARER`.
///
/// This is the evidence that separates syntax from prose. It is a weak signal
/// read honestly: capitalization is *suggestive*, so it upgrades an arming that
/// header context already established, and stands alone only for
/// [`SELF_EVIDENT_AUTH_SCHEME`].
fn is_canonical_auth_scheme(token: &str) -> bool {
    AUTH_SCHEMES.contains(&unwrap_token(token))
}

/// Whether a token has the shape of an opaque credential value.
///
/// Deliberately conservative: long, punctuation-free-ish, and mixing letters
/// with digits. Ordinary words — however long — never qualify, which is what
/// keeps `bearer of responsibility` out of the redactor.
fn looks_like_credential_value(token: &str) -> bool {
    let value = unwrap_token(token);
    if value.chars().count() < CREDENTIAL_VALUE_MIN_LEN {
        return false;
    }
    let mut has_digit = false;
    let mut has_alpha = false;
    for ch in value.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if ch.is_ascii_alphabetic() {
            has_alpha = true;
        } else if !is_credential_value_punctuation(ch) {
            return false;
        }
    }
    has_digit && has_alpha
}

/// Whether a token is an AWS access key id.
///
/// Requires the exact uppercase prefix *and* the full length, so `Asia` and
/// `ASIA` (the continent, in prose or in a shouted heading) are left alone
/// while `ASIA` + 16 key characters is removed.
fn looks_like_aws_access_key(token: &str) -> bool {
    let value = unwrap_token(token);
    value.len() >= AWS_KEY_ID_LEN
        && has_aws_key_id_prefix(value)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

/// Whether a token is an absolute or home-relative filesystem path.
///
/// A lone `/` or `~` is punctuation, not a path; a Windows drive letter needs
/// its `:\` to count.
fn looks_absolute(token: &str) -> bool {
    let trimmed = token.trim_start_matches(['(', '[', '"', '\'']);
    if trimmed.len() < 2 {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix('/') {
        return rest.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_');
    }
    if trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        return true;
    }
    if trimmed.starts_with("\\\\") {
        return true;
    }
    let mut chars = trimmed.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(drive), Some(':'), Some('\\' | '/')) if drive.is_ascii_alphabetic()
    )
}

/// Which path kind a token is, if any — the single decision both the bare-token
/// and the `NAME=value` rules ask, so an assignment can never be classified
/// differently from the same value standing alone.
///
/// Escaped spellings are resolved first: a path that arrives inside a JSON
/// string is written `crates\/tui\/src\/main.rs` or `crates\\tui\\src\\main.rs`,
/// and reading only the literal characters would let either spelling through
/// while the receipt claimed nothing was removed.
///
/// A URL is not a filesystem path and is left to the URL-bearing-input guard
/// that already refuses such a task, so a token carrying a scheme is declined
/// here rather than silently reclassified.
fn classify_path(token: &str) -> Option<&'static str> {
    let raw = trim_path_punctuation(token);
    let unescaped = unescape_path(raw);
    let candidate = trim_path_punctuation(&unescaped);
    if candidate.contains("://") {
        return None;
    }
    // Both spellings are asked, because unescaping is lossy in one direction
    // that matters: a UNC share is *literally* `\\host\share`, and collapsing
    // its leading pair would demote a machine-identifying path to a relative
    // one.
    if looks_absolute(raw) || looks_absolute(candidate) {
        return Some(REDACTION_ABSOLUTE_PATH);
    }
    if looks_relative(candidate) {
        return Some(REDACTION_RELATIVE_PATH);
    }
    None
}

/// Strip the punctuation a path picks up from surrounding prose, including the
/// escaped quotes it picks up from a JSON string.
fn trim_path_punctuation(token: &str) -> &str {
    token
        .trim_start_matches(['(', '[', '{', '"', '\'', '<', '`'])
        .trim_end_matches([
            ',', ';', ':', '.', ')', ']', '}', '"', '\'', '>', '`', '!', '?',
        ])
}

/// Resolve `\/` and `\\` to the separator they escape, and drop escaped quotes.
///
/// Returns an owned string only because most tokens need no work; the borrowed
/// fast path is not worth a second code path in a function this small.
fn unescape_path(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            Some('/') => {
                out.push('/');
                chars.next();
            }
            Some('\\') => {
                out.push('\\');
                chars.next();
            }
            Some('"') | Some('\'') => {
                chars.next();
            }
            // A lone backslash is a separator in its own right (`C:\Users`).
            _ => out.push('\\'),
        }
    }
    out
}

/// Whether a token is a repo-relative filesystem path, judged conservatively.
///
/// Two signals, and nothing else, because the cost of a false positive here is
/// paid in the operator's own summary: a redacted word plus a `relative_path`
/// kind on a receipt that removed prose.
///
/// 1. **Explicit relative syntax** — `./x`, `../x`, and their backslash forms.
///    Nothing but a path is spelled that way.
/// 2. **A file extension on the last segment** of a multi-segment token: stem
///    plus 1–8 ASCII *alphabetic* characters. The alphabetic requirement is
///    what keeps `zai/glm-5.2` a model label rather than a file, and the
///    multi-segment requirement is what keeps every bare `provider/model` pair
///    — `deepseek/deepseek-v4-flash`, `anthropic/claude-opus-5` — intact.
///
/// The deliberate gap is an extension-less directory (`crates/tui/src`), which
/// stays. Catching it would need a rule that cannot tell a directory from
/// `read/write/execute`, and shredding prose to hide a directory name is the
/// worse trade.
fn looks_relative(candidate: &str) -> bool {
    if !candidate.contains(['/', '\\']) {
        return false;
    }
    let explicit_prefix = ["./", "../", ".\\", "..\\"]
        .iter()
        .any(|prefix| candidate.starts_with(prefix));
    if explicit_prefix {
        return true;
    }
    let trimmed = candidate.trim_end_matches(['/', '\\']);
    let segments: Vec<&str> = trimmed.split(['/', '\\']).collect();
    if segments.len() < 2 || segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    let last = segments[segments.len() - 1];
    let Some((stem, extension)) = last.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && (1..=8).contains(&extension.chars().count())
        && extension.chars().all(|ch| ch.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_paths_are_replaced_and_recorded() {
        let redaction = redact_for_disclosure("fix /Users/hunter/src/app/main.rs and ~/notes.md");

        assert!(!redaction.text().contains("/Users/"));
        assert!(!redaction.text().contains("~/"));
        assert!(redaction.text().contains(PATH_PLACEHOLDER));
        assert!(redaction.redacted());
        assert_eq!(redaction.kinds(), vec![REDACTION_ABSOLUTE_PATH.to_string()]);
    }

    #[test]
    fn windows_paths_and_unc_shares_count_as_absolute() {
        for token in ["C:\\Users\\hunter\\app", "\\\\share\\team\\notes"] {
            let redaction = redact_for_disclosure(token);
            assert!(redaction.redacted(), "{token} must be redacted");
            assert_eq!(redaction.text(), PATH_PLACEHOLDER);
        }
    }

    #[test]
    fn secret_shaped_tokens_and_assignments_are_replaced() {
        let redaction = redact_for_disclosure("use sk-live-abc123 and ZAI_API_KEY=zzz");

        assert!(!redaction.text().contains("sk-live-abc123"));
        assert!(!redaction.text().contains("zzz"));
        assert!(
            redaction.text().contains("ZAI_API_KEY=<redacted>"),
            "the name stays, the value goes: {}",
            redaction.text()
        );
        assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
    }

    #[test]
    fn wrapped_provider_tokens_are_replaced() {
        for token in [
            "\"sk-live-abc123\"",
            "'sk-live-abc123'",
            "`sk-live-abc123`",
            "(sk-live-abc123)",
        ] {
            let redaction = redact_for_disclosure(token);
            assert_eq!(redaction.text(), SECRET_PLACEHOLDER, "{token}");
            assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
        }
    }

    /// The credential in an `Authorization` header is a *separate token* from
    /// the header name and from the scheme keyword. Redacting only the keyword
    /// leaves the secret in the clear while the receipt claims a secret was
    /// removed — the exact failure this covers.
    #[test]
    fn a_multi_token_authorization_header_loses_its_credential() {
        let credentials = [
            ["sk", "-live-abc123def456"].concat(),
            ["eyJhbGciOiJIUzI1NiIsInR5cCI6IkpX", "VCJ9"].concat(),
            ["abcdef0123456789", "abcdef"].concat(),
        ];
        let headers = [
            format!("Authorization: Bearer {}", credentials[0]),
            format!("authorization: bearer {}", credentials[1]),
            format!("-H Authorization:Bearer {}", credentials[2]),
        ];
        for header in headers {
            let redaction = redact_for_disclosure(&header);
            let text = redaction.text();
            assert!(redaction.redacted(), "{header} must be redacted");
            assert!(
                text.contains(SECRET_PLACEHOLDER),
                "{header} must carry a placeholder: {text}"
            );
            for leaked in &credentials {
                assert!(!text.contains(leaked), "{leaked} leaked through: {text}");
            }
            assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
        }
    }

    /// A bare scheme keyword introduces a credential only when a
    /// credential-shaped token actually follows it.
    #[test]
    fn a_bare_bearer_token_is_removed_but_the_scheme_word_survives() {
        let redaction = redact_for_disclosure("send Bearer 9f8e7d6c5b4a3f2e1d0c9b8a and retry");
        let text = redaction.text();

        assert!(
            text.contains("Bearer"),
            "the scheme keyword is not a secret"
        );
        assert!(!text.contains("9f8e7d6c5b4a3f2e1d0c9b8a"), "{text}");
        assert!(text.ends_with("and retry"), "{text}");
    }

    /// Ordinary words that merely *look* like credential prefixes must survive,
    /// and must not report a `secret` redaction kind. `Asia`, `bearer`, and any
    /// identifier containing them are prose, not keys.
    #[test]
    fn ordinary_words_and_identifiers_are_not_mistaken_for_secrets() {
        for text in [
            "ship the Asia region rollout",
            "ASIA is a continent, not a key",
            "the bearer of this note may enter",
            "authorization: needed before merge",
            "rename bearer_token_header to auth_header_name",
            "aws_region defaults to us-east-1",
            "pk_display is a public identifier",
        ] {
            let redaction = redact_for_disclosure(text);
            assert!(!redaction.redacted(), "{text} must survive: {redaction:?}");
            assert_eq!(redaction.text(), text);
        }
    }

    /// The adversarial prose set. Every line here is ordinary English that the
    /// scheme/prefix rules could plausibly mistake for credential syntax, and
    /// every one of them must come back byte-identical with an empty `kinds`.
    ///
    /// A false positive is not a harmless over-redaction: it mangles the routing
    /// summary a human reads *and* writes `secret` onto a durable receipt that
    /// removed nothing, which makes the disclosure a lie in the safe direction.
    #[test]
    fn adversarial_prose_survives_the_credential_state_machine() {
        for text in [
            // The lowercase scheme word, in every position that could arm it.
            "bearer shares responsibility for the rollout",
            "the bearer of bad news is rarely thanked",
            "bearer",
            "each bearer token header is rewritten downstream",
            // Capitalized scheme words that are ordinary English. These are why
            // canonical capitalization arms only for `Bearer`.
            "Token holders vote on the proposal",
            "Basic auth is enabled for the staging endpoint",
            "Digest the results before the review",
            // Weak header context introducing a sentence, not a secret.
            "authorization: needed before merge",
            "authorization: bearer shares responsibility",
            // Identifiers and prefixes that resemble key material.
            "variables like aws_region and pk_display stay readable",
            "aws_ prefixed variables are documented in the runbook",
            // `pk_` is a *public* key prefix and carries nothing; it is
            // deliberately absent from SECRET_VALUE_PREFIXES. (`sk_` is not
            // listed here because it genuinely is a secret prefix and redacting
            // it is correct.)
            "pk_ and pub_ are conventions, not values",
            "asia and akia are four letter strings",
            "the variables were renamed in the same commit",
            // Long lowercase words are still words: shape alone must not fire.
            "internationalization is spelled with eighteen letters",
        ] {
            let redaction = redact_for_disclosure(text);
            assert!(
                !redaction.redacted(),
                "{text:?} is prose and must survive untouched: {redaction:?}"
            );
            assert_eq!(redaction.text(), text);
            assert!(
                redaction.kinds().is_empty(),
                "{text:?} must not claim a redaction it did not make"
            );
        }
    }

    /// The adversarial credential set. A real credential is often short,
    /// lowercase, punctuated, or otherwise shapeless — `Bearer qqq` is the
    /// canonical example, and no shape test could ever catch it. Context has to.
    #[test]
    fn adversarial_credentials_lose_the_whole_value() {
        for (text, leaked) in [
            // The short, shapeless credential. This is the leak the evidence
            // model exists to close.
            ("Bearer qqq", "qqq"),
            ("Authorization: Bearer qqq", "qqq"),
            ("authorization: Bearer qqq", "qqq"),
            // Punctuated and quoted header forms.
            ("Authorization: Bearer qqq.", "qqq"),
            ("-H \"Authorization: Bearer qqq\"", "qqq"),
            ("Authorization:Bearer qqq", "qqq"),
            // The scheme keyword may not absorb the redaction and leave the
            // value behind.
            ("send Bearer hunter2 now", "hunter2"),
            (
                "curl -H Authorization: Bearer sk-live-0000 -X POST",
                "sk-live-0000",
            ),
        ] {
            let redaction = redact_for_disclosure(text);
            let redacted_text = redaction.text();
            assert!(
                redaction.redacted(),
                "{text:?} carries a credential and must be redacted"
            );
            assert!(
                !redacted_text.split(' ').any(|token| token == leaked
                    || token.trim_end_matches(['.', ',', '"', '\'']) == leaked),
                "{leaked:?} leaked through {text:?}: {redacted_text}"
            );
            assert!(
                redacted_text.contains(SECRET_PLACEHOLDER),
                "{text:?} must carry a placeholder: {redacted_text}"
            );
            assert!(
                redaction.kinds().contains(&REDACTION_SECRET.to_string()),
                "{text:?} must disclose the secret kind"
            );
            // The scheme keyword is not the secret and must still be readable,
            // so a reader can tell *what* was removed.
            assert!(
                redacted_text.to_ascii_lowercase().contains("bearer"),
                "the scheme keyword must survive: {redacted_text}"
            );
        }
    }

    /// The one documented false positive of the capitalization rule, pinned so
    /// it stays deliberate rather than becoming a surprise. Capitalized `Bearer`
    /// followed by a word is treated as header syntax; ordinary prose spells it
    /// lowercase, which the test above covers.
    #[test]
    fn capitalized_bearer_arms_even_in_prose_and_that_is_the_known_cost() {
        let redaction = redact_for_disclosure("Bearer tokens are rotated weekly");
        assert_eq!(redaction.text(), "Bearer <redacted> are rotated weekly");

        // The lowercase spelling — what prose actually uses — is untouched.
        let prose = redact_for_disclosure("bearer tokens are rotated weekly");
        assert!(!prose.redacted());
    }

    /// The real AWS shape still goes, so dropping the bare `asia`/`akia`
    /// prefixes did not trade a false positive for a false negative.
    #[test]
    fn full_aws_access_key_ids_are_still_removed() {
        for key in [
            ["AKIA", "IOSFODNN7EXAMPLE"].concat(),
            ["ASIA", "IOSFODNN7EXAMPLE"].concat(),
        ] {
            let redaction = redact_for_disclosure(&format!("creds {key} rotated"));
            assert!(!redaction.text().contains(&key), "{}", redaction.text());
            assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
        }
    }

    #[test]
    fn ordinary_prose_is_left_alone() {
        let redaction = redact_for_disclosure("refactor the parser and add a regression test");
        assert!(!redaction.redacted());
        assert_eq!(
            redaction.text(),
            "refactor the parser and add a regression test"
        );
        assert!(redaction.kinds().is_empty());
    }

    /// A repo-relative path discloses the private tree's shape to whatever
    /// provider the routing summary reaches, and is persisted next to it. Every
    /// spelling one arrives in — bare, quoted, JSON-escaped with `\/` or `\\`,
    /// explicitly relative, assigned to a name, trailing prose punctuation —
    /// must lose the path *and* say so on the receipt.
    #[test]
    fn repo_relative_paths_are_redacted_in_every_spelling_and_disclosed() {
        for token in [
            "crates/tui/src/main.rs",
            "src/lib.rs",
            "web/lib/deploy-preflight.test.ts",
            ".github/workflows/web.yml",
            "crates\\tui\\src\\main.rs",
            "crates\\/tui\\/src\\/main.rs",
            "\\\"crates/tui/src/main.rs\\\"",
            "\"crates/tui/src/main.rs\"",
            "(crates/tui/src/main.rs)",
            "./deploy.sh",
            "../../secret/notes.md",
            "..\\secret\\notes.md",
        ] {
            let redaction = redact_for_disclosure(token);
            assert!(redaction.redacted(), "{token} must be redacted");
            assert!(
                !redaction.text().contains("main.rs")
                    && !redaction.text().contains("notes.md")
                    && !redaction.text().contains("deploy"),
                "{token} leaked: {}",
                redaction.text()
            );
            assert!(
                redaction
                    .kinds()
                    .contains(&REDACTION_RELATIVE_PATH.to_string()),
                "{token} must disclose the relative_path kind: {:?}",
                redaction.kinds()
            );
        }

        // In a sentence, and as a value: the name survives, the path does not.
        let sentence = redact_for_disclosure("patch crates/tui/src/main.rs, then path=src/lib.rs");
        assert_eq!(
            sentence.text(),
            "patch <path> then path=<path>",
            "prose keeps its shape around the placeholder"
        );
        assert_eq!(
            sentence.kinds(),
            vec![REDACTION_RELATIVE_PATH.to_string()],
            "one kind, honestly reported"
        );
    }

    /// The other half of the same rule: it must not shred ordinary prose,
    /// `provider/model` labels, or bare punctuation, because a false positive
    /// here costs the operator their own summary *and* puts a redaction kind on
    /// a receipt that removed nothing.
    #[test]
    fn prose_labels_and_bare_punctuation_are_not_paths() {
        for token in [
            // Provider/model labels — the exact shape a Fleet receipt carries.
            "deepseek/deepseek-v4-flash",
            "zai/glm-5.2",
            "anthropic/claude-opus-5",
            "workspace/glm-pair",
            // Prose that happens to carry separators.
            "a/b",
            "and/or",
            "read/write/execute",
            "TODO/FIXME",
            "provider/model/reasoning",
            // Bare punctuation and non-paths.
            "/",
            "~",
            "5:30",
            "v0.9.2",
            // A URL is not a filesystem path; the URL-bearing-input guard owns
            // it, and reclassifying it here would be a silent behavior change.
            "https://example.test/a/b.rs",
        ] {
            let redaction = redact_for_disclosure(token);
            assert!(!redaction.redacted(), "{token} must not be redacted");
            assert_eq!(redaction.text(), token, "{token} must survive verbatim");
        }
    }

    /// Assemble a fixture literal from fragments so the source text carries no
    /// contiguous `keyword=secret` capture and no complete AWS key id: gitleaks
    /// scans this file, and its aws-access-token / generic-api-key rules match
    /// exactly that shape (the pre-existing AWS fixtures below use the same
    /// fragment trick).
    fn fixture(parts: &[&str]) -> String {
        parts.concat()
    }

    #[test]
    fn embedded_secret_assignments_and_cjk_adjacent_tokens_are_redacted() {
        for (text, leaked) in [
            ("key=sk-live-abc123".to_string(), "sk-live-abc123"),
            ("openai_key=sk-proj-abc123".to_string(), "sk-proj-abc123"),
            (
                fixture(&["key:ghp_", "0123456789abcdef"]),
                "ghp_0123456789abcdef",
            ),
            ("{\"key\":\"sk-live-abc123\"}".to_string(), "sk-live-abc123"),
            (
                "令牌ghp_0123456789abcdef".to_string(),
                "ghp_0123456789abcdef",
            ),
            ("(key=sk-live-abc123)".to_string(), "sk-live-abc123"),
        ] {
            let redaction = redact_for_disclosure(&text);
            assert!(redaction.redacted(), "{text} must be redacted");
            assert!(!redaction.text().contains(leaked), "{text}: {redaction:?}");
            assert!(
                redaction.kinds().contains(&REDACTION_SECRET.to_string()),
                "{text}: {redaction:?}"
            );
        }
        // Ordinary prose with `key=` but a non-secret value stays readable.
        let prose = redact_for_disclosure("the key=value pair is documented");
        assert!(!prose.redacted(), "{prose:?}");
    }

    #[test]
    fn embedded_secret_redaction_preserves_surrounding_structure() {
        for (text, expected) in [
            (
                fixture(&["key=sk-", "live=adjacent"]),
                "key=<redacted>=adjacent",
            ),
            ("key=sk-live/path".to_string(), "key=<redacted>/path"),
            ("key=sk-live-abc.".to_string(), "key=<redacted>."),
            (
                fixture(&["key=", "AKIA", "IOSFODNN7EXAMPLE."]),
                "key=<redacted>.",
            ),
            (
                fixture(&["key=", "ASIA", "IOSFODNN7EXAMPLE/"]),
                "key=<redacted>/",
            ),
            (
                fixture(&["key=", "AKIA", "IOSFODNN7EXAMPLE="]),
                "key=<redacted>=",
            ),
            (fixture(&["key=/sk-", "live-abc123"]), "key=/<redacted>"),
            (
                fixture(&["https://example.test/sk-", "live-abc123"]),
                "https://example.test/<redacted>",
            ),
            (
                fixture(&["https://sk-live-abc123", "@example.test"]),
                "https://<redacted>@example.test",
            ),
        ] {
            let redaction = redact_for_disclosure(&text);
            assert_eq!(redaction.text(), expected, "{text}");
            assert_eq!(
                redaction.kinds(),
                vec![REDACTION_SECRET.to_string()],
                "{text}: kinds"
            );
        }
    }

    #[test]
    fn prose_adjacent_short_sk_runs_stay_untouched() {
        // `@`/`.`/`/` boundaries inside prose and URLs produced secret-prefix
        // runs for ordinary words (`sk-gmbh`, `sk-assets` carry no digits and
        // are too short to be key bodies). Assignment/header/whitespace
        // boundaries keep the unconditional behavior.
        for text in [
            "mail@sk-gmbh.de is a Sparkassen domain",
            "https://example.com/sk-assets/app.js loads fine",
            "see docs.example.sk-notes for details",
        ] {
            let redaction = redact_for_disclosure(text);
            assert_eq!(redaction.text(), text, "{text}");
            assert!(
                redaction.kinds().is_empty(),
                "{text}: {:?}",
                redaction.kinds()
            );
        }
        // Digit-bearing bodies at the same boundaries still redact.
        let redaction = redact_for_disclosure("see https://example.com/sk-live-abc123/x");
        assert_eq!(
            redaction.text(),
            "see https://example.com/<redacted>/x",
            "a digit-bearing body at a slash boundary is still a credential"
        );
    }

    #[test]
    fn embedded_secret_in_a_path_shaped_token_keeps_an_honest_receipt() {
        // The redaction preserves surrounding structure, so a path-shaped
        // token still discloses the tree's shape after the secret run is
        // gone; the receipt must carry the path classification alongside the
        // secret kind (the pre-scan behavior stamped the path kind for the
        // whole token).
        let redaction = redact_for_disclosure("path=sk-live/crates/tui/src/main.rs");
        assert_eq!(redaction.text(), "path=<redacted>/crates/tui/src/main.rs");
        assert_eq!(
            redaction.kinds(),
            vec![
                REDACTION_RELATIVE_PATH.to_string(),
                REDACTION_SECRET.to_string()
            ]
        );

        // An explicit-relative path whose only secret-shaped run is a short
        // prose word classifies as a path wholesale (no secret exists to
        // redact): the path loops own the token and stamp the relative kind.
        let redaction = redact_for_disclosure("see ./sk-notes/keys.md for the tree");
        assert_eq!(redaction.text(), "see <path> for the tree");
        assert_eq!(redaction.kinds(), vec![REDACTION_RELATIVE_PATH.to_string()]);
    }

    #[test]
    fn non_ascii_inside_a_secret_value_stays_inside_the_redaction() {
        // A full-width dash typed by a CJK IME is part of the secret body:
        // the pre-scan assignment branch redacted the whole value, and
        // stopping the run at the non-ASCII character leaked the body
        // remainder (`key=<redacted>－live-abc123`). The run now continues
        // through non-ASCII characters — they can never be one of the ASCII
        // structure delimiters, so nothing structural is swallowed.
        let redaction = redact_for_disclosure("key=sk-live\u{FF0D}abc123");
        assert_eq!(redaction.text(), "key=<redacted>");
        assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);

        // Trailing CJK prose glued onto a secret is over-redacted (safe
        // direction) rather than disclosed.
        let redaction = redact_for_disclosure("token=ghp_0123456789abcdef已完成");
        assert_eq!(redaction.text(), "token=<redacted>");
        assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
    }

    #[test]
    fn cjk_prose_punctuation_ends_a_run_and_preserves_the_sentence() {
        // Full-width punctuation inside space-free CJK prose is a clause
        // boundary, not secret body: the tail after `，` must survive.
        let redaction = redact_for_disclosure("请看sk-map地图，还有导航和设置");
        assert_eq!(redaction.text(), "请看<redacted>，还有导航和设置");
        assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);

        // Every listed CJK/full-width prose punctuation mark stops the run.
        for (text, expected) in [
            ("请看sk-map地图：还有导航", "请看<redacted>：还有导航"),
            ("请看sk-map地图；还有导航", "请看<redacted>；还有导航"),
            ("请看sk-map地图！还有导航", "请看<redacted>！还有导航"),
            ("请看sk-map地图？还有导航", "请看<redacted>？还有导航"),
            ("请看sk-map地图（还有导航）", "请看<redacted>（还有导航）"),
            ("请看sk-map地图“还有导航”", "请看<redacted>“还有导航”"),
            ("请看sk-map地图、还有导航", "请看<redacted>、还有导航"),
            ("请看sk-map地图。还有导航", "请看<redacted>。还有导航"),
        ] {
            let redaction = redact_for_disclosure(text);
            assert_eq!(redaction.text(), expected, "{text}");
            assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
        }

        // CJK ideographs glued to a secret still continue the run: this
        // over-redaction is the pinned intended behavior (safe direction).
        let redaction = redact_for_disclosure("部署到sk-test环境");
        assert_eq!(redaction.text(), "部署到<redacted>");

        // The full-width hyphen stays credential body punctuation even though
        // full-width prose marks now terminate runs.
        let redaction = redact_for_disclosure("key=sk-live\u{FF0D}abc123");
        assert_eq!(redaction.text(), "key=<redacted>");
    }

    #[test]
    fn zero_delimiter_double_secret_shape_is_fully_redacted() {
        // After the AWS run ends, the glued `sk-` run starts at the run's end
        // boundary and is redacted too — no residual secret prefix body leaks.
        let text = fixture(&["key=", "AKIA", "IOSFODNN7EXAMPLE", "sk-", "abc123"]);
        let redaction = redact_for_disclosure(&text);
        assert_eq!(redaction.text(), "key=<redacted><redacted>", "{text}");
        assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);

        // Normal adjacent tokens and delimiters are unaffected.
        for (text, expected) in [
            (
                fixture(&["key=sk-", "live=adjacent"]),
                "key=<redacted>=adjacent",
            ),
            (
                fixture(&["key=sk-", "live-abc123/next"]),
                "key=<redacted>/next",
            ),
            (
                "mail@sk-gmbh.de is a Sparkassen domain".to_string(),
                "mail@sk-gmbh.de is a Sparkassen domain",
            ),
        ] {
            let redaction = redact_for_disclosure(&text);
            assert_eq!(redaction.text(), expected, "{text}");
        }
    }

    #[test]
    fn receipt_reports_the_structure_surviving_a_tail_or_head_secret() {
        // Tail secret: the whole-token classification fails (the secret run
        // leaves the last path segment extension-less), but the surviving
        // prefix is exactly the tree shape the output discloses.
        let redaction =
            redact_for_disclosure(&fixture(&["key=crates/tui/src/lib.rs/", "sk-live-abc123"]));
        assert_eq!(redaction.text(), "key=crates/tui/src/lib.rs/<redacted>");
        assert_eq!(
            redaction.kinds(),
            vec![
                REDACTION_RELATIVE_PATH.to_string(),
                REDACTION_SECRET.to_string()
            ]
        );

        // Head secret: the AWS run corrupts the first segment, and the
        // surviving suffix is an absolute-shape disclosure.
        let redaction = redact_for_disclosure(&fixture(&[
            "secret=",
            "AKIAIOSFODNN7EXAMPLE",
            "/etc/passwd",
        ]));
        assert_eq!(redaction.text(), "secret=<redacted>/etc/passwd");
        assert_eq!(
            redaction.kinds(),
            vec![
                REDACTION_ABSOLUTE_PATH.to_string(),
                REDACTION_SECRET.to_string()
            ]
        );
    }

    #[test]
    fn backslash_boundary_short_sk_runs_stay_untouched() {
        // The Windows path separator sits in prose-adjacent territory like
        // `.` `@` `/`: `memo\sk-gmbh\kontakt.txt` is a relative path the path
        // loops own, not a credential (base classified it wholesale as a
        // relative path and admitted the note).
        let redaction = redact_for_disclosure("memo\\sk-gmbh\\kontakt.txt");
        assert_eq!(redaction.text(), "<path>");
        assert_eq!(redaction.kinds(), vec![REDACTION_RELATIVE_PATH.to_string()]);
    }

    #[test]
    fn embedded_secret_scan_treats_whitespace_and_path_punctuation_as_boundaries() {
        for (text, expected) in [
            ("key=\nsk-live-abc123", "key=\n<redacted>"),
            ("key=\tsk-live-abc123", "key=\t<redacted>"),
            (
                "Authorization:\nBearer 9f8e7d6c5b4a3f2e1d0c9b8a",
                "Authorization:\nBearer <redacted>",
            ),
        ] {
            let redaction = redact_for_disclosure(text);
            assert_eq!(redaction.text(), expected, "{text}");
            assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
        }
    }

    #[test]
    fn combined_separator_tokens_do_not_leak_the_secret() {
        for (text, expected) in [
            ("token:ghp_0123456789abcdef=1", "token:<redacted>=1"),
            ("api_key:sk-live-abc123=x", "api_key:<redacted>=x"),
        ] {
            let redaction = redact_for_disclosure(text);
            assert_eq!(redaction.text(), expected, "{text}");
            assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
        }
    }

    #[test]
    fn backticked_canonical_scheme_still_arms_in_header_context() {
        for (text, expected) in [
            (
                "Authorization: `Bearer` qqq",
                "Authorization: `Bearer` <redacted>",
            ),
            (
                "Authorization:`Bearer` qqq",
                "Authorization:`Bearer` <redacted>",
            ),
        ] {
            let redaction = redact_for_disclosure(text);
            assert_eq!(redaction.text(), expected, "{text}");
            assert_eq!(redaction.kinds(), vec![REDACTION_SECRET.to_string()]);
        }
    }

    #[test]
    fn backticked_bearer_word_is_prose_not_an_auth_scheme() {
        let redaction = redact_for_disclosure("`Bearer` tokens are rotated weekly");
        assert!(!redaction.redacted(), "{redaction:?}");
    }

    /// The documented gap, pinned so it stays a decision rather than a
    /// surprise: an extension-less directory survives, because no rule can
    /// separate it from `read/write/execute` without shredding prose.
    #[test]
    fn an_extension_less_directory_is_the_known_residual() {
        let redaction = redact_for_disclosure("look in crates/tui/src");
        assert!(!redaction.redacted());
    }
}
