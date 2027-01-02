use encoding_rs::Encoding;

/// Decode a text body, honoring the declared charset label when it resolves.
///
/// Falls back to a UTF-8 validity check, then best-effort legacy sniffing
/// (chardetng). Undecodable bytes become replacement characters; this never
/// fails.
pub fn decode(declared: Option<&str>, bytes: &[u8]) -> String {
    if let Some(label) = declared {
        if let Some(encoding) = Encoding::for_label(label.as_bytes()) {
            let (text, _, _) = encoding.decode(bytes);
            return text.into_owned();
        }
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Allow);
    detector.feed(bytes, true);
    let encoding = detector.guess(None, chardetng::Utf8Detection::Deny);
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

/// Decode RFC 2047 encoded words (`=?charset?B|Q?payload?=`) in a header
/// value. Plain text passes through unchanged; whitespace between adjacent
/// encoded words is removed per RFC 2047, including the CRLF+WSP line folding
/// of RFC 5322 §2.2.3. Encoded words inside a quoted string stay literal.
pub fn decode_rfc2047(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while pos < bytes.len() {
        match encoded_word_at(bytes, pos) {
            Some((end, charset, encoding, payload)) => {
                out.push_str(&decode_encoded_word(charset, encoding, payload));
                let probe = skip_folded_whitespace(bytes, end);
                pos = if encoded_word_at(bytes, probe).is_some() {
                    probe
                } else {
                    end
                };
            }
            None if bytes[pos] == b'"' => {
                // A quoted string is literal, so an encoded word inside it must
                // not be decoded; copy through the closing quote or the end.
                let mut end = pos + 1;
                while end < bytes.len() {
                    match bytes[end] {
                        b'\\' if end + 1 < bytes.len() => end += 2,
                        b'"' => {
                            end += 1;
                            break;
                        }
                        _ => end += 1,
                    }
                }
                out.push_str(&input[pos..end]);
                pos = end;
            }
            None => {
                let next = bytes[pos + 1..]
                    .iter()
                    .position(|&byte| byte == b'=' || byte == b'"')
                    .map_or(bytes.len(), |offset| pos + 1 + offset);
                out.push_str(&input[pos..next]);
                pos = next;
            }
        }
    }
    out
}

/// Skip a run of ordinary whitespace and folded line breaks (CRLF followed by
/// whitespace, RFC 5322 §2.2.3) so separators between adjacent encoded words
/// are found across header folding.
fn skip_folded_whitespace(bytes: &[u8], mut pos: usize) -> usize {
    loop {
        let start = pos;
        while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
            pos += 1;
        }
        if pos + 1 < bytes.len() && bytes[pos] == b'\r' && bytes[pos + 1] == b'\n' {
            let mut after = pos + 2;
            while after < bytes.len() && (bytes[after] == b' ' || bytes[after] == b'\t') {
                after += 1;
            }
            if after > pos + 2 {
                pos = after;
            }
        }
        if pos == start {
            return pos;
        }
    }
}

fn encoded_word_at(bytes: &[u8], pos: usize) -> Option<(usize, &str, char, &[u8])> {
    let rest = bytes.get(pos..)?.strip_prefix(b"=?")?;
    let charset_end = rest.iter().position(|&byte| byte == b'?')?;
    let charset = std::str::from_utf8(&rest[..charset_end]).ok()?;
    if charset.is_empty() {
        return None;
    }
    let rest = &rest[charset_end + 1..];
    let encoding = *rest.first()?;
    if !matches!(encoding, b'B' | b'b' | b'Q' | b'q') {
        return None;
    }
    let rest = rest[1..].strip_prefix(b"?")?;
    let payload_end = rest.iter().position(|&byte| byte == b'?')?;
    let payload = &rest[..payload_end];
    // Without a valid `?=` terminator, `end` would land mid-character in the
    // following non-ASCII text and panic on slicing; malformed words stay literal.
    if !rest[payload_end..].starts_with(b"?=") {
        return None;
    }
    let end = pos + 2 + charset_end + 1 + 1 + 1 + payload_end + 2;
    Some((end, charset, char::from(encoding), payload))
}

fn decode_encoded_word(charset: &str, encoding: char, payload: &[u8]) -> String {
    let bytes = match encoding {
        'B' | 'b' => base64_decode(payload),
        _ => rfc2047_quoted_printable_decode(payload),
    };
    decode(Some(charset), &bytes)
}

fn base64_decode(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() / 4 * 3 + 3);
    let mut accumulator: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in payload {
        let Some(value) = base64_value(byte) else {
            continue;
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    out
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn rfc2047_quoted_printable_decode(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut pos = 0;
    while pos < payload.len() {
        match payload[pos] {
            b'=' if pos + 2 < payload.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(payload[pos + 1]), hex_value(payload[pos + 2]))
                {
                    out.push((high << 4) | low);
                    pos += 3;
                } else {
                    out.push(b'=');
                    pos += 1;
                }
            }
            b'_' => {
                out.push(b' ');
                pos += 1;
            }
            byte => {
                out.push(byte);
                pos += 1;
            }
        }
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
