use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use mail_parser::{MessageParser, MessagePart, PartKind};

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

/// Parse stored raw MIME bytes; input mail-parser rejects outright yields
/// [`ParseStatus::Failed`], never a panic. Note that mail-parser itself is
/// lenient: truncated multipart bodies and header-only messages parse as
/// [`ParseStatus::Parsed`].
pub fn parse_message(raw: &[u8]) -> ParsedMessage {
    let Some(message) = MessageParser::new().parse(raw) else {
        return ParsedMessage::failed();
    };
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
    let raw = match header.value().as_text() {
        Some(text) => text.to_owned(),
        // raw_value spans past the final line break; trim to match as_text.
        None => String::from_utf8_lossy(header.raw_value())
            .trim()
            .to_owned(),
    };
    charset::decode_rfc2047(&raw)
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
