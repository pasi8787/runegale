use std::sync::Arc;

use runegale_mailcore::mime::{ParseCache, ParseStatus};
use runegale_mailcore::{parse_message, ParsedMessage};

const ALTERNATIVE: &[u8] = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: Multi-part\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"ALTB\"\r\n\r\n--ALTB\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nplain text body\r\n--ALTB\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>html body</p>\r\n--ALTB--\r\n";

const RELATED: &[u8] = b"MIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=\"RELB\"; type=\"text/html\"\r\n\r\n--RELB\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<img src=\"cid:logo@example.com\" alt=\"logo\">\r\n--RELB\r\nContent-Type: image/png\r\nContent-ID: <logo@example.com>\r\nContent-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n--RELB--\r\n";

const MIXED: &[u8] = b"Subject: Attachment\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"MIXB\"\r\n\r\n--MIXB\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nsee attached report\r\n--MIXB\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"report.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--MIXB--\r\n";

const QUOTED_PRINTABLE: &[u8] = b"Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\npr=C3=A9f=C3=A9r=\r\nences\r\n";

const BASE64_BODY: &[u8] = b"Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\nSGVsbG8gYmFzZTY0IHdvcmxkIQ==\r\n";

const BASE64URL_BODY: &[u8] =
    b"Content-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n\r\n---_vt6tvu8=\r\n";

const PLAIN_ONLY: &[u8] = b"Subject: Plain only\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"PLNB\"\r\n\r\n--PLNB\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nonly plain\r\n--PLNB--\r\n";

const HTML_ONLY: &[u8] = b"Subject: HTML only\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"HTMB\"\r\n\r\n--HTMB\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>only html</p>\r\n--HTMB--\r\n";

const SHIFT_JIS_GREETING: [u8; 10] = [0x82, 0xB1, 0x82, 0xF1, 0x82, 0xC9, 0x82, 0xBF, 0x82, 0xCD];

const ISO_2022_JP_GREETING: [u8; 16] = [
    0x1B, 0x24, 0x42, 0x24, 0x33, 0x24, 0x73, 0x24, 0x4B, 0x24, 0x41, 0x24, 0x4F, 0x1B, 0x28, 0x42,
];

const SHIFT_JIS_PARAGRAPH: [u8; 115] = [
    0x82, 0xB1, 0x82, 0xF1, 0x82, 0xC9, 0x82, 0xBF, 0x82, 0xCD, 0x81, 0x41, 0x82, 0xB1, 0x82, 0xEA,
    0x82, 0xCD, 0x95, 0xB6, 0x8E, 0x9A, 0x89, 0xBB, 0x82, 0xAF, 0x83, 0x65, 0x83, 0x58, 0x83, 0x67,
    0x82, 0xC5, 0x82, 0xB7, 0x81, 0x42, 0x83, 0x56, 0x83, 0x74, 0x83, 0x67, 0x4A, 0x49, 0x53, 0x82,
    0xCC, 0x83, 0x54, 0x83, 0x93, 0x83, 0x76, 0x83, 0x8B, 0x83, 0x65, 0x83, 0x4C, 0x83, 0x58, 0x83,
    0x67, 0x82, 0xC5, 0x82, 0xB7, 0x81, 0x42, 0x83, 0x81, 0x81, 0x5B, 0x83, 0x8B, 0x96, 0x7B, 0x95,
    0xB6, 0x82, 0xCC, 0x83, 0x47, 0x83, 0x93, 0x83, 0x52, 0x81, 0x5B, 0x83, 0x66, 0x83, 0x42, 0x83,
    0x93, 0x83, 0x4F, 0x90, 0x84, 0x92, 0xE8, 0x82, 0xC9, 0x8E, 0x67, 0x82, 0xA2, 0x82, 0xDC, 0x82,
    0xB7, 0x81, 0x42,
];

fn header_value<'a>(message: &'a ParsedMessage, name: &str) -> &'a str {
    message
        .headers
        .iter()
        .find(|header| header.name == name)
        .map(|header| header.value.as_str())
        .unwrap_or("")
}

#[test]
fn multipart_alternative_prefers_html_with_plain_fallback() {
    let message = parse_message(ALTERNATIVE);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.html.as_deref(), Some("<p>html body</p>"));
    assert_eq!(message.plain.as_deref(), Some("plain text body"));
    assert_eq!(message.parts.len(), 2);
    assert!(message.attachments.is_empty());
    assert_eq!(header_value(&message, "Subject"), "Multi-part");
}

#[test]
fn multipart_alternative_without_the_other_alternative() {
    let plain_only = parse_message(PLAIN_ONLY);
    assert_eq!(plain_only.status, ParseStatus::Parsed);
    assert_eq!(plain_only.plain.as_deref(), Some("only plain"));
    assert_eq!(plain_only.html, None);

    let html_only = parse_message(HTML_ONLY);
    assert_eq!(html_only.status, ParseStatus::Parsed);
    assert_eq!(html_only.html.as_deref(), Some("<p>only html</p>"));
    assert_eq!(html_only.plain, None);
}

#[test]
fn multipart_related_resolves_cid_parts() {
    let message = parse_message(RELATED);
    assert_eq!(message.status, ParseStatus::Parsed);
    let html = message.html.as_deref().expect("html body");
    assert!(html.contains("cid:logo@example.com"));
    let part = message
        .part_by_content_id("logo@example.com")
        .expect("inline part referenced by cid");
    assert_eq!(part.content_type, "image/png");
    assert_eq!(
        part.body,
        vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']
    );
    assert!(message.attachments.is_empty());
}

#[test]
fn multipart_mixed_yields_attachment_metadata_only() {
    let message = parse_message(MIXED);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("see attached report"));
    assert!(message.html.is_none());
    assert_eq!(message.attachments.len(), 1);
    let attachment = &message.attachments[0];
    assert_eq!(attachment.file_name.as_deref(), Some("report.pdf"));
    assert_eq!(attachment.content_type, "application/pdf");
    assert_eq!(attachment.size, 9);
    assert_eq!(message.parts.len(), 1);
    assert!(!message
        .parts
        .iter()
        .any(|part| part.content_type == "application/pdf"));
}

#[test]
fn quoted_printable_body_decodes() {
    let message = parse_message(QUOTED_PRINTABLE);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("préférences\r\n"));
}

#[test]
fn base64_body_decodes() {
    let message = parse_message(BASE64_BODY);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("Hello base64 world!"));
}

#[test]
fn base64url_body_decodes() {
    // The URL-safe alphabet (RFC 4648 §5) maps back to the standard one
    // before decoding; mail-parser alone mis-decodes `-`/`_` bodies.
    let message = parse_message(BASE64URL_BODY);
    assert_eq!(message.status, ParseStatus::Parsed);
    let part = message.parts.first().expect("decoded part");
    assert_eq!(
        part.body,
        vec![0xfb, 0xef, 0xbf, 0xbe, 0xde, 0xad, 0xbe, 0xef]
    );
}

#[test]
fn base64_body_with_invalid_characters_still_fails() {
    // `!` belongs to neither alphabet, so the body stays rejected even at
    // an otherwise valid length.
    let raw = b"Content-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\nabcd!efgh\r\n";
    assert_eq!(parse_message(raw).status, ParseStatus::Failed);
}

#[test]
fn legacy_charset_header_decodes() {
    let mut shift_jis =
        b"Content-Type: text/plain; charset=Shift_JIS\r\nContent-Transfer-Encoding: 8bit\r\n\r\n"
            .to_vec();
    shift_jis.extend_from_slice(&SHIFT_JIS_GREETING);
    let message = parse_message(&shift_jis);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("こんにちは"));

    let mut iso_2022_jp =
        b"Content-Type: text/plain; charset=iso-2022-jp\r\nContent-Transfer-Encoding: 7bit\r\n\r\n"
            .to_vec();
    iso_2022_jp.extend_from_slice(&ISO_2022_JP_GREETING);
    let message = parse_message(&iso_2022_jp);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("こんにちは"));
}

#[test]
fn malformed_mime_marks_failed_without_panic() {
    let garbage = b"\x00\x01\x02\x03\xFF\xFE not a mime message at all";
    let message = parse_message(garbage);
    assert_eq!(message.status, ParseStatus::Failed);
    assert!(message.headers.is_empty());
    assert!(message.html.is_none());
    assert!(message.plain.is_none());
    assert!(message.parts.is_empty());
    assert!(message.attachments.is_empty());

    // A truncated multipart (no closing boundary) leaves mail-parser with the
    // UNTERMINATED flag; completeness detection turns that into `Failed`
    // instead of silently accepting the truncated body.
    let truncated = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"TRUNC\"\r\n\r\n--TRUNC\r\nContent-Type: text/plain\r\n\r\ntruncated body\r\n";
    let message = parse_message(truncated);
    assert_eq!(message.status, ParseStatus::Failed);
    assert!(message.parts.is_empty());

    let header_only = b"Subject: no body\r\nFrom: a@example.com\r\n\r\n";
    let message = parse_message(header_only);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some(""));
    assert_eq!(header_value(&message, "Subject"), "no body");
}

#[test]
fn incomplete_input_is_detected() {
    // mail-parser returns `Some` for many malformed inputs without raising any
    // error; completeness detection in `parse_message` turns these into
    // `Failed` so callers never treat truncated MIME as a valid parse.

    // A lone CRLF has no headers at all.
    assert_eq!(parse_message(b"\r\n").status, ParseStatus::Failed);
    // A header without the terminating blank line is truncated (NO_BLANK_LINE).
    assert_eq!(parse_message(b"Subject: hi").status, ParseStatus::Failed);
    // A header cut off mid-line likewise never reaches a body (NO_BLANK_LINE).
    assert_eq!(
        parse_message(b"Subject: hi\r\nX-Others: tru").status,
        ParseStatus::Failed
    );
    // A base64 body whose length is not a multiple of four is truncated.
    let truncated_base64 =
        b"Content-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\nSGVsbG8\r\n";
    assert_eq!(parse_message(truncated_base64).status, ParseStatus::Failed);
    // A malformed Content-Type (missing subtype / invalid token) is rejected.
    assert_eq!(
        parse_message(b"Content-Type: text/\r\n\r\nbody\r\n").status,
        ParseStatus::Failed
    );
    assert_eq!(
        parse_message(b"Content-Type: ==========\r\n\r\nbody\r\n").status,
        ParseStatus::Failed
    );
    // A multipart without a boundary parameter cannot be split into parts.
    assert_eq!(
        parse_message(b"Content-Type: multipart/mixed\r\n\r\nbody\r\n").status,
        ParseStatus::Failed
    );
}

#[test]
fn unparseable_content_type_fails() {
    // Regression (#68): mail-parser returns `None` from `content_type()`
    // both when no Content-Type header is present and when a present
    // header does not parse; only the former may default to text/plain.
    let cases: [&[u8]; 4] = [
        b"Content-Type: /plain\r\n\r\nbody\r\n",
        b"Content-Type: /\r\n\r\nbody\r\n",
        b"Content-Type: \r\n\r\nbody\r\n",
        b"Content-Type: ; charset=utf-8\r\n\r\nbody\r\n",
    ];
    for raw in cases {
        assert_eq!(parse_message(raw).status, ParseStatus::Failed, "{raw:?}");
    }
    // A nested part with an unparseable Content-Type fails as well.
    let nested =
        b"Content-Type: multipart/mixed; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: /plain\r\n\r\nx\r\n--B--\r\n";
    assert_eq!(parse_message(nested).status, ParseStatus::Failed);
    // No Content-Type header at all still parses as text/plain.
    let message = parse_message(b"Subject: no content type\r\n\r\nbody\r\n");
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("body\r\n"));
}

#[test]
fn folded_headers_unfold() {
    // RFC 5322 §2.2.3 folding: CRLF followed by whitespace continues the value.
    let raw = b"Subject: hel\r\n lo\r\nFrom: =?UTF-8?B?c8O8w59l?=\r\n <a@example.com>\r\n\r\nbody";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(header_value(&message, "Subject"), "hel lo");
    assert_eq!(header_value(&message, "From"), "süße <a@example.com>");
}

#[test]
fn folded_headers_unfold_across_value_forms() {
    // Regression (#68): mail-parser unfolds `Text`-form values like Subject
    // itself but keeps CRLF folds in values parsed as raw (X-Plain), as
    // addresses (X-Sender), or as text lists (Message-ID), which used to
    // surface verbatim in header values.
    let raw = b"X-Plain: first\r\n second\r\nX-Sender: first\r\n second\r\nMessage-ID: <first\r\n second>\r\nSubject: first\r\n second\r\n\r\nbody";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(header_value(&message, "X-Plain"), "first second");
    assert_eq!(header_value(&message, "X-Sender"), "first second");
    assert_eq!(header_value(&message, "Message-ID"), "first second");
    assert_eq!(header_value(&message, "Subject"), "first second");

    // A fold between adjacent encoded words is removed per RFC 2047 rather
    // than surviving decoding as a literal line break.
    let encoded = b"X-Encoded: =?UTF-8?Q?first?=\r\n =?UTF-8?Q?second?=\r\n\r\nbody";
    let message = parse_message(encoded);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(header_value(&message, "X-Encoded"), "firstsecond");

    // Unfolding keeps the continuation line's whitespace verbatim per
    // RFC 5322 §2.2.3 instead of collapsing to a single space.
    let spaced = b"X-Plain: first\r\n   second\r\n\r\nbody";
    let message = parse_message(spaced);
    assert_eq!(header_value(&message, "X-Plain"), "first   second");
}

#[test]
fn folded_content_type_unfolds_before_parsing() {
    // mail-parser keeps CRLF folds inside a field value and its Content-Type
    // parser rejects a fold anywhere but at a parameter boundary, so the
    // RFC 5322 unfolded value has to reach it; `text/\r\n plain` used to
    // fail the whole message.
    let mid_token =
        b"Content-Type: text/\r\n plain\r\nContent-Transfer-Encoding: 8bit\r\n\r\nbody\r\n";
    let message = parse_message(mid_token);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("body\r\n"));

    // A nested part's folded Content-Type fails the whole message the same
    // way, so unfolding covers nested header blocks too.
    let nested = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/\r\n plain\r\n\r\nx\r\n--B--\r\n";
    let message = parse_message(nested);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(message.plain.as_deref(), Some("x"));

    // Unfolding cannot rescue a value that is still unparseable.
    let garbage = b"Content-Type: ==========\r\n folded\r\n\r\nbody\r\n";
    assert_eq!(parse_message(garbage).status, ParseStatus::Failed);
}

#[test]
fn header_like_body_lines_survive_unfolding() {
    // Regression: unfolding used to scan the whole raw message, so a body line
    // that resembles a header (`Content-Type: fake` plus an indented
    // continuation) was folded into the preceding field and lost its CRLF.
    // Unfolding is now bounded to header blocks, so the body round-trips.
    let raw = b"Content-Type: text/plain; charset=utf-8\r\n\r\nline one\r\nContent-Type: fake\r\n indented\r\n";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(
        message.plain.as_deref(),
        Some("line one\r\nContent-Type: fake\r\n indented\r\n")
    );

    // The same must hold inside a part: the part's body keeps its header-like
    // line intact while the enclosing boundary still terminates the block.
    let nested = b"Content-Type: multipart/mixed; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nline one\r\nContent-Type: fake\r\n indented\r\n--B--\r\n";
    let message = parse_message(nested);
    assert_eq!(message.status, ParseStatus::Parsed);
    let part = message.parts.first().expect("one part");
    assert_eq!(part.text(), "line one\r\nContent-Type: fake\r\n indented");
}

#[test]
fn boundary_delimiter_without_blank_line_fails_closed() {
    // A header block that ends directly at its declared boundary — no blank
    // line in between — is ambiguous: mail-parser skips the delimiter as a
    // malformed field and keeps the header block open, collapsing the nested
    // structure without flagging a problem. Fail closed instead of parsing a
    // guess.
    let raw = b"Content-Type: multipart/mixed; boundary=\"OUTER\"\r\n\r\n--OUTER\r\nContent-Type: multipart/alternative; boundary=\"INNER\"\r\n--INNER\r\nContent-Type: text/plain\r\n\r\none\r\n--INNER\r\nContent-Type: text/\r\n html; charset=utf-8\r\n\r\n<html>body</html>\r\n--INNER--\r\n--OUTER--\r\n";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Failed);
    assert!(message.parts.is_empty());
    assert!(message.plain.is_none());
    assert!(message.html.is_none());
}

#[test]
fn nested_multipart_probe_shape_fails_closed() {
    // The full probe shape: the inner alternative part's header block ends at
    // `--INNER` with no blank line, and the plain part's body has no blank
    // line either, so `body one` gets absorbed into the header block and
    // `--INNER--` would leak into the html body. Both ambiguity directions —
    // delimiter leakage and header absorption — must fail closed instead of
    // parsing into a collapsed structure.
    let raw = b"Content-Type: multipart/mixed; boundary=\"OUTER\"\r\n\r\n--OUTER\r\nContent-Type: multipart/alternative; boundary=\"INNER\"\r\n--INNER\r\nContent-Type: text/plain\r\nbody one\r\n--INNER\r\nContent-Type: text/\r\n html\r\n\r\n<p>hi</p>\r\n--INNER--\r\n--OUTER--\r\n";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Failed);
    assert!(message.parts.is_empty());
    assert!(message.plain.is_none());
    assert!(message.html.is_none());
}

#[test]
fn root_boundary_delimiter_without_blank_line_fails_closed() {
    // The same ambiguous shape at the root: the root's own Content-Type
    // declares the boundary and the delimiter follows with no blank line.
    // The check keys off the declared boundary rather than the open stack,
    // so the root block is caught even though no boundary is open yet.
    let raw = b"Content-Type: multipart/mixed; boundary=\"OUTER\"\r\n--OUTER\r\nContent-Type: text/plain\r\n\r\nbody\r\n--OUTER--\r\n";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Failed);
    assert!(message.parts.is_empty());
    assert!(message.plain.is_none());
    assert!(message.html.is_none());
}

#[test]
fn rfc2047_handles_folded_separators_and_quoted_strings() {
    use runegale_mailcore::charset::decode_rfc2047;
    // Whitespace (including CRLF+WSP folding) between adjacent encoded words is
    // removed per RFC 2047.
    assert_eq!(
        decode_rfc2047("=?UTF-8?B?QQ==?=\r\n =?UTF-8?B?Qg==?="),
        "AB"
    );
    assert_eq!(decode_rfc2047("=?UTF-8?Q?a?=\r\n\t=?UTF-8?Q?b?="), "ab");
    // A quoted string is literal, so an encoded word inside it is not decoded.
    assert_eq!(
        decode_rfc2047("\"=?UTF-8?B?QQ==?=\""),
        "\"=?UTF-8?B?QQ==?=\""
    );
    // An encoded word outside a quoted string is still decoded.
    assert_eq!(
        decode_rfc2047("=?UTF-8?B?QQ==?= \"literal\""),
        "A \"literal\""
    );
}

#[test]
fn malformed_encoded_words_stay_literal_text() {
    use runegale_mailcore::charset::decode_rfc2047;
    // Regression (#68): a bad terminator after the payload `?` used to compute
    // `end` mid-character and panic (or silently mis-decode) on non-ASCII suffixes.
    for input in [
        "=?UTF-8?B?QQ==?é",
        "=?UTF-8?B?QQ==?Xé",
        "=?UTF-8?B?QQ==?世界",
        "=?UTF-8?B?QQ==",
        "=?UTF-8?B?QQ==?",
    ] {
        assert_eq!(decode_rfc2047(input), input);
    }

    let raw = "Subject: =?UTF-8?B?QQ==?é\r\n\r\nbody".as_bytes().to_vec();
    let message = parse_message(&raw);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(header_value(&message, "Subject"), "=?UTF-8?B?QQ==?é");
}

#[test]
fn address_headers_decode_rfc2047() {
    // Regression (#68): mail-parser returns no text for Address values, which
    // used to bypass RFC 2047 decoding and leak encoded words verbatim.
    let raw = b"From: =?UTF-8?B?c8O8w59l?= <a@example.com>\r\nTo: b@example.com\r\n\r\nbody";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(header_value(&message, "From"), "süße <a@example.com>");
    assert_eq!(header_value(&message, "To"), "b@example.com");
}

#[test]
fn encoded_word_headers_decode() {
    let raw = b"Subject: =?UTF-8?B?c8O8w59lIE1haWw=?=\r\nX-Greeting: =?UTF-8?B?QQ==?= =?UTF-8?B?Qg==?=\r\n\r\nbody";
    let message = parse_message(raw);
    assert_eq!(header_value(&message, "Subject"), "süße Mail");
    assert_eq!(header_value(&message, "X-Greeting"), "AB");
}

#[test]
fn q_encoded_word_headers_decode() {
    // The suite's other encoded-word coverage is B-encoded; Q-encoded words
    // (including `_`/`=20` spaces) must decode through the same path.
    let raw =
        b"Subject: =?UTF-8?Q?caf=C3=A9?=\r\nX-Greeting: =?UTF-8?Q?=C3=BCber=20=C3=A9?=\r\n\r\nbody";
    let message = parse_message(raw);
    assert_eq!(message.status, ParseStatus::Parsed);
    assert_eq!(header_value(&message, "Subject"), "café");
    assert_eq!(header_value(&message, "X-Greeting"), "über é");
}

#[test]
fn undetermined_charset_falls_back_to_sniffing() {
    let decoded = runegale_mailcore::charset::decode(None, &SHIFT_JIS_PARAGRAPH);
    assert_eq!(
        decoded,
        "こんにちは、これは文字化けテストです。シフトJISのサンプルテキストです。メール本文のエンコーディング推定に使います。"
    );
}

#[test]
fn parse_cache_reuses_parsed_results() {
    let cache = ParseCache::new();
    let first = cache.get_or_parse(QUOTED_PRINTABLE);
    let second = cache.get_or_parse(QUOTED_PRINTABLE);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.status, ParseStatus::Parsed);
    assert_eq!(first.plain.as_deref(), Some("préférences\r\n"));
    assert_eq!(
        cache.get_or_parse(b"not a message").status,
        ParseStatus::Failed
    );
}
