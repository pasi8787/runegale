use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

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
    let Some(message) = MessageParser::new().parse(raw) else {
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
// a literal line break; unfold every value per RFC 5322 §2.2.3 so folds
// collapse to a single space.
fn unfold(value: &str) -> String {
    if !value.contains(['\r', '\n']) {
        return value.to_owned();
    }
    let mut unfolded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find(['\r', '\n']) {
        let (line, tail) = rest.split_at(at);
        unfolded.push_str(line.trim_end_matches([' ', '\t']));
        unfolded.push(' ');
        rest = tail.trim_start_matches([' ', '\t', '\r', '\n']);
    }
    unfolded.push_str(rest);
    unfolded.trim().to_owned()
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
        // the base64 alphabet; anything else means the body was truncated.
        if padding > 0 || !matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/') {
            return false;
        }
        length += 1;
    }
    (length + padding) % 4 == 0
}

fn part_text(part: &MessagePart) -> String {
    charset::decode(part_charset(part).as_deref(), &part.decoded())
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
        body: part.decoded().into_owned(),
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
