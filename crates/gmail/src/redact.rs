use std::fmt;

use tracing::field::{self, DisplayValue, Field, Value, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};

pub const REDACTED: &str = "[REDACTED]";

const SENSITIVE_KEY_FRAGMENTS: [&str; 9] = [
    "authorization",
    "token",
    "secret",
    "password",
    "credential",
    "api_key",
    "apikey",
    "verifier",
    "cookie",
];

const SENSITIVE_KEY_EXACT: [&str; 1] = ["code"];

pub fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SENSITIVE_KEY_FRAGMENTS
        .iter()
        .any(|fragment| key.contains(fragment))
        || SENSITIVE_KEY_EXACT.contains(&key.as_str())
}

pub fn redact_header(name: &str, value: &str) -> String {
    if is_sensitive_key(name) {
        REDACTED.to_owned()
    } else {
        value.to_owned()
    }
}

/// Replaces secret-looking key=value pairs (`code`, `access_token`, …) with
/// [`REDACTED`] wherever they appear in a string value, so secrets embedded
/// under non-sensitive field names (e.g. `url="https://…/callback?code=…"`)
/// or in free-text error descriptions ("Token revoked: access_token=…
/// expired") do not reach logs.
///
/// Pairs are recognised in query strings, fragments, and prose alike;
/// surrounding text and delimiters are preserved, pairs with non-sensitive
/// keys survive, and scrubbing is idempotent.
pub fn scrub_query_secrets(value: &str) -> String {
    if !value.contains('=') {
        return value.to_owned();
    }
    let mut scrubbed = String::with_capacity(value.len());
    let mut copied = 0;
    let mut search_from = 0;
    while let Some(found) = value[search_from..].find('=') {
        let equals = search_from + found;
        search_from = equals + 1;
        let key_start = value[..equals]
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_key_char(*c))
            .last()
            .map_or(equals, |(index, _)| index);
        if !is_sensitive_key(&value[key_start..equals]) {
            continue;
        }
        let value_end = value[search_from..]
            .char_indices()
            .find(|(_, c)| is_value_terminator(*c))
            .map_or(value.len(), |(offset, _)| search_from + offset);
        scrubbed.push_str(&value[copied..equals]);
        scrubbed.push('=');
        scrubbed.push_str(REDACTED);
        copied = value_end;
        // '=' is not a value terminator, so the loop must not re-examine
        // equals signs inside the consumed value: they belong to this pair.
        search_from = value_end;
    }
    scrubbed.push_str(&value[copied..]);
    scrubbed
}

/// Characters a key may contain. Delimiters like `?`, `&`, `#`, whitespace,
/// and quotes end the key, so `…cb?code=x` yields the key `code` rather
/// than the whole URL prefix.
fn is_key_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '%' | '~')
}

/// Characters that end a value. `[` and `]` are deliberately absent so the
/// `[REDACTED]` marker itself re-scrubs to itself (idempotence).
fn is_value_terminator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '&' | '#' | '?' | '"' | '\'' | ',' | ';' | '(' | ')')
}

fn needs_scrubbing(value: &str) -> bool {
    scrub_query_secrets(value) != value
}

pub fn headers_for_log(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            let name = name.as_str().to_owned();
            let value = value
                .to_str()
                .map(|value| redact_header(name.as_str(), value))
                .unwrap_or_else(|_| REDACTED.to_owned());
            (name, value)
        })
        .collect()
}

pub fn redact_form(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(key, value)| {
            if is_sensitive_key(key) {
                format!("{key}={REDACTED}")
            } else {
                format!("{key}={}", scrub_query_secrets(value))
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

pub fn redact_json(json: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(mut value) => {
            redact_json_value(&mut value);
            serde_json::to_string(&value).unwrap_or_else(|_| REDACTED.to_owned())
        }
        Err(_) => REDACTED.to_owned(),
    }
}

fn redact_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *child = serde_json::Value::String(REDACTED.to_owned());
                } else {
                    redact_json_value(child);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        serde_json::Value::String(value) => *value = scrub_query_secrets(value),
        _ => {}
    }
}

/// Wraps a subscriber and redacts token material from everything it forwards.
///
/// Field values whose names look like secrets (see [`is_sensitive_key`])
/// become [`REDACTED`] in events and spans, and secret query parameters
/// embedded in non-sensitive string values (e.g. `url="…?code=…"`) are
/// scrubbed by [`scrub_query_secrets`].
///
/// Span field values are scrubbed when the span is rebuilt, and span field
/// updates are dropped when they carry a sensitive field *or* a value whose
/// text needs scrubbing: a `Record` can only be rebuilt against a `'static`
/// field set, which tracing-core does not expose for existing spans. Drops
/// discard the whole update, so a single sensitive field loses sibling
/// fields too. `record_follows_from` carries no values, so it passes
/// through. Values nested inside non-sensitive structured fields (e.g. a JSON
/// body logged under `body`) are not visible to the filter; redact those at
/// the emission site with [`redact_json`] / [`redact_form`].
pub struct RedactingSubscriber<S> {
    inner: S,
}

impl<S> RedactingSubscriber<S> {
    pub fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S: Subscriber> Subscriber for RedactingSubscriber<S> {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.inner.enabled(metadata)
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let mut collector = FieldCollector::default();
        span.record(&mut collector);
        let redacts = collector
            .fields
            .iter()
            .any(|(_, name, _)| is_sensitive_key(name));
        let scrubs = collector.fields.iter().any(|(_, _, value)| {
            match value {
                Collected::Str(value) | Collected::Debug(value) => needs_scrubbing(value),
                _ => false,
            }
        });
        if !redacts && !scrubs {
            return self.inner.new_span(span);
        }
        for (_, _, value) in &mut collector.fields {
            match value {
                Collected::Str(value) | Collected::Debug(value) => {
                    *value = scrub_query_secrets(value)
                }
                _ => {}
            }
        }
        let redacted = field::display(REDACTED);
        let emitted: Vec<DisplayValue<&Collected>> = collector
            .fields
            .iter()
            .map(|(_, _, value)| field::display(value))
            .collect();
        let mut values: Vec<Option<&dyn Value>> = vec![None; span.fields().len()];
        for ((index, name, _), emitted_value) in collector.fields.iter().zip(&emitted) {
            let replacement: &dyn Value = if is_sensitive_key(name) {
                &redacted
            } else {
                emitted_value
            };
            values[*index] = Some(replacement);
        }
        let value_set = span.fields().value_set_all(&values);
        let rebuilt = if span.is_root() {
            Attributes::new_root(span.metadata(), &value_set)
        } else if let Some(parent) = span.parent() {
            Attributes::child_of(parent.clone(), span.metadata(), &value_set)
        } else {
            Attributes::new(span.metadata(), &value_set)
        };
        self.inner.new_span(&rebuilt)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        let mut collector = FieldCollector::default();
        values.record(&mut collector);
        let leaks = collector.fields.iter().any(|(_, name, value)| {
            is_sensitive_key(name)
                || match value {
                    Collected::Str(value) | Collected::Debug(value) => needs_scrubbing(value),
                    _ => false,
                }
        });
        if leaks {
            return;
        }
        self.inner.record(span, values)
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.inner.record_follows_from(span, follows)
    }

    fn event(&self, event: &Event<'_>) {
        if !self.inner.enabled(event.metadata()) {
            return;
        }
        let fields = event.metadata().fields();
        if fields.is_empty() {
            self.inner.event(event);
            return;
        }
        let mut collector = FieldCollector::default();
        event.record(&mut collector);
        for (_, _, collected) in &mut collector.fields {
            match collected {
                Collected::Str(value) | Collected::Debug(value) => {
                    *value = scrub_query_secrets(value)
                }
                _ => {}
            }
        }
        let redacted = field::display(REDACTED);
        let emitted: Vec<DisplayValue<&Collected>> = collector
            .fields
            .iter()
            .map(|(_, _, value)| field::display(value))
            .collect();
        let mut values: Vec<Option<&dyn Value>> = vec![None; fields.len()];
        for ((index, name, _), emitted_value) in collector.fields.iter().zip(&emitted) {
            let replacement: &dyn Value = if is_sensitive_key(name) {
                &redacted
            } else {
                emitted_value
            };
            values[*index] = Some(replacement);
        }
        let value_set = fields.value_set_all(&values);
        self.inner.event(&Event::new(event.metadata(), &value_set));
    }

    fn enter(&self, span: &Id) {
        self.inner.enter(span)
    }

    fn exit(&self, span: &Id) {
        self.inner.exit(span)
    }

    fn try_close(&self, id: Id) -> bool {
        self.inner.try_close(id)
    }
}

#[derive(Default)]
struct FieldCollector {
    fields: Vec<(usize, &'static str, Collected)>,
}

impl FieldCollector {
    fn push(&mut self, field: &Field, value: Collected) {
        self.fields.push((field.index(), field.name(), value));
    }
}

impl Visit for FieldCollector {
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push(field, Collected::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push(field, Collected::I64(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push(field, Collected::U64(value));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.push(field, Collected::I128(value));
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.push(field, Collected::U128(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.push(field, Collected::F64(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, Collected::Str(value.to_owned()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.push(field, Collected::Debug(format!("{value:?}")));
    }
}

enum Collected {
    Bool(bool),
    I64(i64),
    U64(u64),
    I128(i128),
    U128(u128),
    F64(f64),
    Str(String),
    Debug(String),
}

impl fmt::Display for Collected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(value) => write!(formatter, "{value}"),
            Self::I64(value) => write!(formatter, "{value}"),
            Self::U64(value) => write!(formatter, "{value}"),
            Self::I128(value) => write!(formatter, "{value}"),
            Self::U128(value) => write!(formatter, "{value}"),
            Self::F64(value) => write!(formatter, "{value}"),
            Self::Str(value) => formatter.write_str(value),
            Self::Debug(value) => formatter.write_str(value),
        }
    }
}
