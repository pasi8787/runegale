use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use base64::Engine as _;
use mail_parser::{Encoding, MessageParser, MessagePart, PartKind};

use crate::charset;

/// Whether a stored message could be parsed into a [`ParsedMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParseStatus {
    Parsed,
    Failed,
}

impl ParseStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ParseStatus::Parsed => "parsed",
            ParseStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPart {
    pub content_type: String,
    pub charset: Option<String>,
    pub content_id: Option<String>,
    pub file_name: Option<String>,
    pub body: Vec<u8>,
}

impl ParsedPart {
    pub fn text(&self) -> String {
        charset::decode(self.charset.as_deref(), &self.body)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub file_name: Option<String>,
    pub content_type: String,
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct ParsedMessage {
    pub headers: Vec<Header>,
    pub html: Option<String>,
    pub plain: Option<String>,
    pub parts: Vec<ParsedPart>,
    pub attachments: Vec<Attachment>,
    pub status: ParseStatus,
}

impl ParsedMessage {
    /// Resolve a `cid:` reference (with or without angle brackets) to an inline part.
    pub fn part_by_content_id(&self, content_id: &str) -> Option<&ParsedPart> {
        let content_id = content_id.trim_start_matches('<').trim_end_matches('>');
        self.parts
            .iter()
            .find(|part| part.content_id.as_deref() == Some(content_id))
    }

    fn failed() -> Self {
        Self {
            headers: Vec::new(),
            html: None,
            plain: None,
            parts: Vec::new(),
            attachments: Vec::new(),
            status: ParseStatus::Failed,
        }
    }
}

/// Parse stored raw MIME bytes; malformed or incomplete input yields
/// [`ParseStatus::Failed`], never a panic. mail-parser alone is lenient and
/// accepts several truncated or header-less forms, so completeness is checked
/// separately (see [`is_complete`]).
pub fn parse_message(raw: &[u8]) -> ParsedMessage {
    let Some(unfolded) = unfold_content_type_fields(raw) else {
        return ParsedMessage::failed();
    };
    let Some(message) = MessageParser::new().parse(&unfolded) else {
        return ParsedMessage::failed();
    };
    if !is_complete(&message) {
        return ParsedMessage::failed();
    }
    let root = message.root();
    let headers = root
        .headers()
        .into_iter()
        .map(|header| Header {
            name: header.raw_name().to_owned(),
            value: header_value(&header),
        })
        .collect();
    let html = root
        .html_body()
        .find(|part| matches!(part.kind(), PartKind::Html))
        .map(|part| part_text(&part));
    let plain = root
        .text_body()
        .find(|part| matches!(part.kind(), PartKind::Text))
        .map(|part| part_text(&part));
    let parts = root
        .parts()
        .filter(|part| is_body_part(part))
        .map(|part| parsed_part(&part))
        .collect();
    let attachments = root
        .attachments()
        .filter(|part| !part.is_inline())
        .map(|part| attachment(&part))
        .collect();
    ParsedMessage {
        headers,
        html,
        plain,
        parts,
        attachments,
        status: ParseStatus::Parsed,
    }
}

fn header_value(header: &mail_parser::Header) -> String {
    let text = match header.value().as_text() {
        Some(text) => text.to_owned(),
        None => String::from_utf8_lossy(header.raw_value()).into_owned(),
    };
    charset::decode_rfc2047(&unfold(&text))
}

// mail-parser unfolds `Text`-form values itself but keeps CRLF folds in
// values parsed as raw, as text lists (Message-ID), or as addresses, and a
// fold before an encoded word would otherwise survive RFC 2047 decoding as
// a literal line break; unfold every value per RFC 5322 §2.2.3.
fn unfold(value: &str) -> String {
    if !value.contains(['\r', '\n']) {
        return value.to_owned();
    }
    // Removing ASCII fold bytes cannot invalidate UTF-8. raw_value keeps the
    // whitespace after the colon and the field's own CRLF, so trim the ends
    // after unfolding; interior whitespace stays verbatim.
    String::from_utf8(unfold_line_folds(value.as_bytes()))
        .unwrap_or_else(|_| value.to_owned())
        .trim()
        .to_owned()
}

/// RFC 5322 §2.2.3 unfolding: drop each fold (CRLF, or a stray CR/LF) and
/// keep the continuation line's whitespace verbatim — collapsing to a single
/// space would corrupt `=?utf-8?Q?a?=\r\n =?utf-8?Q?b?=` into an invalid
/// encoded-word pair.
fn unfold_line_folds(value: &[u8]) -> Vec<u8> {
    let mut unfolded = Vec::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.iter().position(|&byte| byte == b'\r' || byte == b'\n') {
        unfolded.extend_from_slice(&rest[..at]);
        rest = &rest[at..];
        let fold = rest
            .iter()
            .take_while(|&&byte| byte == b'\r' || byte == b'\n')
            .count();
        rest = &rest[fold..];
    }
    unfolded.extend_from_slice(rest);
    unfolded
}

// mail-parser keeps CRLF folds inside a header field value and its
// Content-Type parser rejects a fold anywhere but at a parameter boundary,
// so a mid-token fold like `text/\r\n plain` fails to parse even though the
// RFC 5322 unfolded value is fine. Unfold Content-Type fields — root and
// every nested part — before parsing; values that remain unparseable after
// unfolding still fail closed in [`valid_content_type`]. Only header blocks
// are scanned: a block ends at a blank line or a boundary delimiter, so
// header-like text inside a body (e.g. a `Content-Type: fake` line in a
// text/plain body) is copied verbatim instead of being folded away.
// Returns `None` — the message fails closed — for the one shape mail-parser
// collapses without a flag: a header block ending directly at its declared
// boundary; see the check in the loop.
fn unfold_content_type_fields(raw: &[u8]) -> Option<Cow<'_, [u8]>> {
    let mut unfolded = Vec::with_capacity(raw.len());
    // Open multipart boundaries, innermost last: a part's header block only
    // starts after one of these delimiters, which is what keeps body text
    // from being mistaken for a header block.
    let mut open: Vec<Vec<u8>> = Vec::new();
    // Boundary declared by the Content-Type of the header block currently
    // being scanned; it opens a multipart body when the block ends at a
    // blank line.
    let mut declared: Option<Vec<u8>> = None;
    let mut in_header = true;
    let mut pos = 0;
    while pos < raw.len() {
        let line_end = line_end(raw, pos);
        let line = &raw[pos..line_end];
        // A header block ending directly at its declared boundary — no blank
        // line in between — is ambiguous: mail-parser skips the delimiter as
        // a malformed field and keeps the header block open, so the nested
        // structure collapses into the enclosing part (delimiters leak into
        // bodies, later parts' headers get absorbed) without flagging a
        // problem. Reject instead of parsing a guess. Keying off the declared
        // boundary rather than the open stack also catches the shape in the
        // root block, where no boundary is open yet.
        if let Some(boundary) = &declared {
            if boundary_delimiter(line, std::slice::from_ref(boundary)).is_some() {
                return None;
            }
        }
        if let Some((boundary, closing)) = boundary_delimiter(line, &open) {
            if closing {
                open.truncate(boundary);
                in_header = false;
            } else {
                in_header = true;
            }
            declared = None;
        } else if in_header {
            if is_blank_header_line(line) {
                in_header = false;
                if let Some(boundary) = declared.take() {
                    open.push(boundary);
                }
            } else if is_content_type_header(line) {
                let field_end = content_type_field_end(raw, line_end);
                // The field's final line terminator ends the header, it is not
                // a fold, so unfold only the bytes before it.
                let mut content_end = field_end;
                if content_end > pos && raw[content_end - 1] == b'\n' {
                    content_end -= 1;
                    if content_end > pos && raw[content_end - 1] == b'\r' {
                        content_end -= 1;
                    }
                }
                let field = unfold_line_folds(&raw[pos..content_end]);
                declared = content_type_boundary(&field);
                unfolded.extend_from_slice(&field);
                unfolded.extend_from_slice(&raw[content_end..field_end]);
                pos = field_end;
                continue;
            } else {
                let field_end = content_type_field_end(raw, line_end);
                unfolded.extend_from_slice(&raw[pos..field_end]);
                pos = field_end;
                continue;
            }
        }
        unfolded.extend_from_slice(line);
        pos = line_end;
    }
    if unfolded.as_slice() == raw {
        Some(Cow::Borrowed(raw))
    } else {
        Some(Cow::Owned(unfolded))
    }
}

/// Matches a boundary delimiter line against the open boundaries, innermost
/// first, mirroring mail-parser: `--` followed by an open boundary and then
/// `--` (close), a line ending, or whitespace padding (open).
fn boundary_delimiter(line: &[u8], open: &[Vec<u8>]) -> Option<(usize, bool)> {
    let after_dashes = line.strip_prefix(b"--")?;
    for (index, boundary) in open.iter().enumerate().rev() {
        let Some(rest) = after_dashes.strip_prefix(boundary.as_slice()) else {
            continue;
        };
        let closing = match rest {
            [] | [b'\n' | b'\r' | b' ' | b'\t', ..] => false,
            [b'-', b'-', ..] => true,
            _ => continue,
        };
        return Some((index, closing));
    }
    None
}

/// A header block ends at a blank line: a line whose bytes before the line
/// terminator are all whitespace, mirroring mail-parser's blank detection.
fn is_blank_header_line(line: &[u8]) -> bool {
    let content = line.strip_suffix(b"\n").unwrap_or(line);
    content
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\x0c'))
}

const BOUNDARY_PARAM: &[u8] = b"boundary=";

/// The boundary parameter of an unfolded Content-Type field. Quote-aware, so
/// a `boundary=`-looking substring inside a quoted parameter (e.g. a file
/// name) cannot pose as the boundary.
fn content_type_boundary(field: &[u8]) -> Option<Vec<u8>> {
    let value = field.splitn(2, |byte| *byte == b':').nth(1)?;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut at_parameter_start = true;
    let mut at = 0;
    while at < value.len() {
        if !in_quotes
            && !escaped
            && at_parameter_start
            && value[at..].len() >= BOUNDARY_PARAM.len()
            && value[at..at + BOUNDARY_PARAM.len()].eq_ignore_ascii_case(BOUNDARY_PARAM)
        {
            return boundary_value(&value[at + BOUNDARY_PARAM.len()..]);
        }
        let byte = value[at];
        if escaped {
            escaped = false;
        } else if in_quotes {
            match byte {
                b'\\' => escaped = true,
                b'"' => in_quotes = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_quotes = true,
                b';' => at_parameter_start = true,
                b' ' | b'\t' => {}
                _ => at_parameter_start = false,
            }
        }
        at += 1;
    }
    None
}

fn boundary_value(rest: &[u8]) -> Option<Vec<u8>> {
    if rest.first() == Some(&b'"') {
        let mut boundary = Vec::new();
        let mut escaped = false;
        for &byte in &rest[1..] {
            if escaped {
                boundary.push(byte);
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                return Some(boundary);
            } else {
                boundary.push(byte);
            }
        }
        None
    } else {
        let end = rest
            .iter()
            .position(|byte| *byte == b';')
            .unwrap_or(rest.len());
        let mut token = &rest[..end];
        while matches!(token.last(), Some(b' ') | Some(b'\t')) {
            token = &token[..token.len() - 1];
        }
        (!token.is_empty()).then_some(token.to_vec())
    }
}

fn line_end(raw: &[u8], from: usize) -> usize {
    raw[from..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(raw.len(), |at| from + at + 1)
}

fn is_content_type_header(line: &[u8]) -> bool {
    line.len() >= "Content-Type:".len() && line[..13].eq_ignore_ascii_case(b"Content-Type:")
}

/// End of a Content-Type field: its first line plus every WSP-continuation
/// line that follows it.
fn content_type_field_end(raw: &[u8], after_line: usize) -> usize {
    let mut field_end = after_line;
    while field_end < raw.len() {
        let next_end = line_end(raw, field_end);
        let next = &raw[field_end..next_end];
        if next
            .first()
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            field_end = next_end;
        } else {
            break;
        }
    }
    field_end
}

/// A stored message is complete only when mail-parser reports no structural
/// problems and every part's declared MIME is internally consistent. mail-parser
/// itself accepts several truncated or malformed forms without flagging them,
/// so this layers the checks it does not make.
fn is_complete(message: &mail_parser::Message<'_>) -> bool {
    // A stored message always carries its header block; a lone CRLF parses into
    // a header-less message that no flag marks.
    if message.root().headers().is_empty() {
        return false;
    }
    message
        .parts()
        .all(|part| !part.has_problems() && valid_content_type(&part) && valid_base64_body(&part))
}

fn valid_content_type(part: &MessagePart) -> bool {
    let Some(content_type) = part.content_type() else {
        // `content_type()` is None both when no Content-Type header is
        // present (the part defaults to text/plain) and when a present
        // header fails to parse without flagging a problem; only the
        // former is acceptable.
        return !part.headers().contains("content-type");
    };
    let Some(subtype) = content_type.subtype() else {
        return false;
    };
    if !is_token(content_type.ctype()) || !is_token(subtype) {
        return false;
    }
    // A multipart without a usable boundary cannot be split into parts.
    !content_type.ctype().eq_ignore_ascii_case("multipart")
        || content_type
            .attribute("boundary")
            .is_some_and(|boundary| !boundary.is_empty())
}

fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn valid_base64_body(part: &MessagePart) -> bool {
    if part.encoding() != Encoding::Base64 {
        return true;
    }
    let mut length = 0;
    let mut padding = 0;
    for &byte in part.raw_body() {
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        if byte == b'=' {
            padding += 1;
            if padding > 2 {
                return false;
            }
            continue;
        }
        // Padding must trail the payload, and every payload byte must be in
        // the base64 or URL-safe base64 alphabet (RFC 4648 §5); anything
        // else means the body was truncated.
        if padding > 0
            || !matches!(
                byte,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'-' | b'_'
            )
        {
            return false;
        }
        length += 1;
    }
    (length + padding) % 4 == 0
}

fn part_text(part: &MessagePart) -> String {
    charset::decode(part_charset(part).as_deref(), &decoded_body(part))
}

// Some senders encode bodies with the URL-safe base64 alphabet (`-`/`_`);
// mail-parser decodes only the standard alphabet and silently mis-decodes
// the rest, so map `-`/`_` back before decoding. [`valid_base64_body`]
// already accepted this body's alphabet and padding, so a decode error here
// can only mean a bug; falling back to an empty body keeps parsing panic-free.
fn decoded_body<'a>(part: &'a MessagePart<'a>) -> Cow<'a, [u8]> {
    if part.encoding() != Encoding::Base64 {
        return part.decoded();
    }
    let raw = part.raw_body();
    if !raw.contains(&b'-') && !raw.contains(&b'_') {
        return part.decoded();
    }
    let mapped: Vec<u8> = raw
        .iter()
        .filter(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .map(|&byte| match byte {
            b'-' => b'+',
            b'_' => b'/',
            other => other,
        })
        .collect();
    Cow::Owned(
        base64::engine::general_purpose::STANDARD
            .decode(&mapped)
            .unwrap_or_default(),
    )
}

fn part_charset(part: &MessagePart) -> Option<String> {
    part.content_type()
        .and_then(|content_type| content_type.attribute("charset"))
        .map(|charset| charset.to_string())
}

// mail-parser lists inline embeds among attachments; they belong in the
// body parts (cid: resolution), so keep inline parts and drop real ones.
fn is_body_part(part: &MessagePart) -> bool {
    matches!(
        part.kind(),
        PartKind::Text | PartKind::Html | PartKind::Binary | PartKind::InlineBinary
    ) && (!part.is_attachment() || part.is_inline())
}

fn parsed_part(part: &MessagePart) -> ParsedPart {
    ParsedPart {
        content_type: content_type_string(part),
        charset: part_charset(part),
        content_id: part.content_id().map(str::to_owned),
        file_name: part.attachment_name().map(str::to_owned),
        body: decoded_body(part).into_owned(),
    }
}

fn attachment(part: &MessagePart) -> Attachment {
    Attachment {
        file_name: part.attachment_name().map(str::to_owned),
        content_type: content_type_string(part),
        size: part.decoded_len(),
    }
}

fn content_type_string(part: &MessagePart) -> String {
    match part.content_type() {
        Some(content_type) => format!(
            "{}/{}",
            content_type.ctype(),
            content_type.subtype().unwrap_or("")
        ),
        None => "text/plain".to_owned(),
    }
}

const DEFAULT_CACHE_CAPACITY: usize = 128;

/// Bounded LRU cache of parse results keyed by raw message bytes.
#[derive(Debug)]
pub struct ParseCache {
    inner: Mutex<CacheInner>,
}

#[derive(Debug)]
struct CacheInner {
    entries: HashMap<Vec<u8>, Arc<ParsedMessage>>,
    order: VecDeque<Vec<u8>>,
    capacity: usize,
}

impl Default for ParseCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ParseCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                capacity: DEFAULT_CACHE_CAPACITY,
            }),
        }
    }

    pub fn get_or_parse(&self, raw: &[u8]) -> Arc<ParsedMessage> {
        {
            let mut inner = lock(&self.inner);
            let cached = inner.entries.get(raw).map(Arc::clone);
            if let Some(hit) = cached {
                if let Some(position) = inner.order.iter().position(|key| key.as_slice() == raw) {
                    inner.order.remove(position);
                }
                inner.order.push_back(raw.to_vec());
                return hit;
            }
        }
        let parsed = Arc::new(parse_message(raw));
        let mut inner = lock(&self.inner);
        if let Some(hit) = inner.entries.get(raw) {
            return Arc::clone(hit);
        }
        inner.entries.insert(raw.to_vec(), Arc::clone(&parsed));
        inner.order.push_back(raw.to_vec());
        while inner.entries.len() > inner.capacity {
            if let Some(oldest) = inner.order.pop_front() {
                inner.entries.remove(&oldest);
            }
        }
        parsed
    }
}

fn lock(mutex: &Mutex<CacheInner>) -> MutexGuard<'_, CacheInner> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
