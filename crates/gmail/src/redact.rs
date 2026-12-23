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
                format!("{key}={value}")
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
        _ => {}
    }
}

/// Wraps a subscriber and replaces the values of fields whose names look
/// like token material (see [`is_sensitive_key`]) with [`REDACTED`].
///
/// Events without sensitive field names pass through untouched. Values nested
/// inside non-sensitive fields (e.g. a JSON body logged under `body`) are not
/// visible to the filter; redact those at the emission site with
/// [`redact_json`] / [`redact_form`].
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
        self.inner.new_span(span)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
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
        if !fields
            .iter()
            .any(|candidate| is_sensitive_key(candidate.name()))
        {
            self.inner.event(event);
            return;
        }
        let redacted = field::display(REDACTED);
        let mut collector = FieldCollector::default();
        event.record(&mut collector);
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
