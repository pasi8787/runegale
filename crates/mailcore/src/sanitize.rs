//! Ammonia allowlist sanitization for remote HTML mail bodies (issue #67).
//!
//! [`sanitize`] implements layers 1 and 3 of the remote-content policy
//! (ADR-0004, spec §3.5/§3.6): active content (scripts, frames, forms, `on*`
//! handlers, `javascript:`-family URLs) is stripped, and every remote
//! `<img src>` is rewritten to a local placeholder at sanitize time, so a
//! hostile body makes zero network requests by construction when rendered in
//! the sandboxed `srcdoc` iframe (#69 adds the CSP layer).
//!
//! Behavior verified empirically against ammonia 4.x before finalizing:
//! - `style` attributes are kept, but every declaration is checked against
//!   [`STYLE_PROPERTIES`]; unlisted properties (`-moz-binding`, `behavior`,
//!   `position:fixed` without `position`, …) and `url()` values whose scheme
//!   is not in [`URL_SCHEMES`] are dropped. Remote `http(s)` `url()` inside
//!   styles is kept per the issue's acceptance criteria — the #69 CSP makes
//!   such fetches inert.
//! - Ammonia matches CSS property names case-sensitively, so uppercase
//!   property names (`COLOR:red`) are dropped. Safe direction; email CSS is
//!   machine-generated lowercase in practice.
//! - Output is html5ever-serialized: attribute values are fully escaped, but
//!   text nodes keep raw `"` and `'` characters — [`escape_text_quotes`]
//!   escapes both so the result can be embedded in any `srcdoc` attribute,
//!   whether double- or single-quoted.
//! - Sanitizing already-sanitized output degrades fail-closed: the
//!   placeholder's `data:` scheme is not whitelisted, so a second pass drops
//!   remote-image `src` attributes entirely. Not idempotent by design.

use ammonia::Builder;
use std::borrow::Cow;
use std::collections::HashSet;

/// One-pixel transparent GIF substituted for every remote `<img src>`.
///
/// Issue #70 replaces the placeholder with the fetched image's data URL when
/// the user opts into loading remote content.
pub const REMOTE_IMAGE_PLACEHOLDER: &str =
    "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

const GENERIC_ATTRIBUTES: &[&str] = &["lang", "title", "style"];

const URL_SCHEMES: &[&str] = &["http", "https", "mailto"];

/// Layout-only CSS properties allowed inside `style` attributes.
///
/// Chosen so no member can execute script or reach a non-http(s) URL: the
/// `url()`-capable members (`background`, `background-image`) are still
/// scheme-checked by ammonia, and unknown/IE functions (`expression()`) are
/// mangled into invalid, browser-ignored declarations.
const STYLE_PROPERTIES: &[&str] = &[
    "color",
    "background",
    "background-color",
    "background-image",
    "background-position",
    "background-repeat",
    "background-size",
    "font",
    "font-family",
    "font-size",
    "font-style",
    "font-variant",
    "font-weight",
    "line-height",
    "letter-spacing",
    "word-spacing",
    "text-align",
    "text-decoration",
    "text-transform",
    "text-indent",
    "text-overflow",
    "white-space",
    "word-break",
    "vertical-align",
    "direction",
    "list-style",
    "list-style-type",
    "list-style-position",
    "width",
    "height",
    "min-width",
    "max-width",
    "min-height",
    "max-height",
    "margin",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "border",
    "border-top",
    "border-right",
    "border-bottom",
    "border-left",
    "border-width",
    "border-style",
    "border-color",
    "border-top-width",
    "border-top-style",
    "border-top-color",
    "border-right-width",
    "border-right-style",
    "border-right-color",
    "border-bottom-width",
    "border-bottom-style",
    "border-bottom-color",
    "border-left-width",
    "border-left-style",
    "border-left-color",
    "border-collapse",
    "border-spacing",
    "border-radius",
    "display",
    "float",
    "clear",
    "overflow",
    "visibility",
    "box-sizing",
    "opacity",
    "position",
    "top",
    "right",
    "bottom",
    "left",
    "z-index",
    "table-layout",
    "empty-cells",
    "caption-side",
];

/// Sanitizes an untrusted HTML mail body into srcdoc-safe, inert HTML.
pub fn sanitize(html: &str) -> String {
    escape_text_quotes(&builder().clean(html).to_string())
}

fn builder() -> Builder<'static> {
    let mut b = Builder::new();
    b.generic_attributes(set(GENERIC_ATTRIBUTES))
        .url_schemes(set(URL_SCHEMES))
        .filter_style_properties(set(STYLE_PROPERTIES))
        .add_tag_attributes("table", ["width", "border", "cellpadding", "cellspacing"])
        .add_tag_attributes("td", ["width", "height", "valign", "bgcolor"])
        .add_tag_attributes("th", ["width", "height", "valign", "bgcolor"])
        .attribute_filter(|elem, attr, value| {
            if elem == "img" && attr == "src" && is_remote_url(value) {
                Some(Cow::Borrowed(REMOTE_IMAGE_PLACEHOLDER))
            } else {
                Some(Cow::Borrowed(value))
            }
        });
    b
}

fn set(items: &[&'static str]) -> HashSet<&'static str> {
    items.iter().copied().collect()
}

/// Whether an `<img src>` value resolves to a remote location in a browser.
///
/// Mirrors the WHATWG URL preprocessing that both ammonia's scheme check and
/// the browser image loader apply: ASCII tabs and newlines are removed
/// anywhere in the value, leading/trailing C0 controls and spaces are
/// trimmed, and backslashes count as forward slashes for special schemes.
/// Without this, `htt&#10;p://evil/x.png`, `" //evil/x.png"`, or
/// `http:\evil/x.png` survive ammonia (scheme parse succeeds after
/// preprocessing) yet still fetch remotely — verified by probe before each
/// rule was added.
fn is_remote_url(value: &str) -> bool {
    let mut stripped = String::with_capacity(value.len());
    for c in value.chars() {
        if !matches!(c, '\t' | '\n' | '\r') {
            stripped.push(c);
        }
    }
    let trimmed = stripped.trim_matches(|c: char| c <= '\u{20}');
    let normalized = trimmed.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("//")
}

/// Escapes raw `"` and `'` characters in text nodes so the output contains
/// neither.
///
/// html5ever escapes `"` inside attribute values but not in text, which
/// would break naive `srcdoc="…"` or `srcdoc='…'` embedding (#69). Sound for
/// sanitizer output: raw `<`/`>` only occur as tag delimiters and raw quotes
/// only in text.
fn escape_text_quotes(html: &str) -> String {
    let mut out = String::with_capacity(html.len() + 16);
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => {
                in_tag = true;
                out.push(c);
            }
            '>' if in_tag => {
                in_tag = false;
                out.push(c);
            }
            '"' if !in_tag => out.push_str("&quot;"),
            '\'' if !in_tag => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}
