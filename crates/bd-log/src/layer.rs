//! `tracing_subscriber::Layer` emitting flat AI-friendly JSONL + compact human `.log`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Id, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use crate::redact::sanitize_text;
use crate::writer::WriterHandle;

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Context keys propagated from parent spans down to child events.
const SPAN_INHERIT_KEYS: &[&str] = &[
    "op",
    "op_id",
    "parent_op_id",
    "profile",
    "domain",
    "drive_id",
    "mount_id",
    "list_id",
    "item_id",
    "parent_id",
    "path",
];

/// Keys promoted to the top-level JSONL envelope so AI agents can filter without descending.
const PROMOTED_KEYS: &[&str] = &[
    "op",
    "op_id",
    "parent_op_id",
    "profile",
    "domain",
    "drive_id",
    "mount_id",
    "list_id",
    "item_id",
    "parent_id",
    "duration_ms",
    "outcome",
    "err_kind",
    "err_code",
    "os_err",
    "hresult",
    "http_status",
    "graph_code",
    "request_id",
    "sp_request_guid",
    "sqlite_code",
    "sqlite_ext_code",
];

#[derive(Default)]
struct SpanFields {
    pairs: Vec<(String, Value)>,
}

impl SpanFields {
    fn upsert(&mut self, key: String, val: Value) {
        if let Some((_, existing)) = self.pairs.iter_mut().find(|(k, _)| k == &key) {
            *existing = val;
        } else {
            self.pairs.push((key, val));
        }
    }
}

struct JsonVisitor {
    message: Option<String>,
    fields: BTreeMap<String, Value>,
}

impl JsonVisitor {
    fn new() -> Self {
        Self {
            message: None,
            fields: BTreeMap::new(),
        }
    }

    fn record_val(&mut self, field: &Field, val: Value) {
        if field.name() == "message" {
            let text = match val {
                Value::String(s) => s,
                other => other.to_string(),
            };
            self.message = Some(sanitize_text(&text));
        } else {
            self.fields.insert(field.name().to_owned(), val);
        }
    }
}

impl Visit for JsonVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(num) = serde_json::Number::from_f64(value) {
            self.record_val(field, Value::Number(num));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_val(field, Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_val(field, Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_val(field, Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_val(field, Value::String(sanitize_text(value)));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.record_val(field, Value::String(sanitize_text(&value.to_string())));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let raw = format!("{value:?}");
        self.record_val(field, Value::String(sanitize_text(&raw)));
    }
}

pub(crate) struct BdLogLayer {
    writer: WriterHandle,
    process: String,
    pid: u32,
}

impl BdLogLayer {
    pub(crate) fn new(writer: WriterHandle, process: String) -> Self {
        Self {
            writer,
            process,
            pid: std::process::id(),
        }
    }
}

impl<S> Layer<S> for BdLogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut visitor = JsonVisitor::new();
        attrs.record(&mut visitor);
        let mut data = SpanFields::default();
        for (k, v) in visitor.fields {
            if SPAN_INHERIT_KEYS.contains(&k.as_str()) {
                data.upsert(k, v);
            }
        }
        if !data.pairs.is_empty() {
            span.extensions_mut().insert(data);
        }
    }

    fn on_record(&self, id: &Id, values: &tracing::span::Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut visitor = JsonVisitor::new();
        values.record(&mut visitor);
        let mut exts = span.extensions_mut();
        let data = exts.get_mut::<SpanFields>();
        match data {
            Some(existing) => {
                for (k, v) in visitor.fields {
                    if SPAN_INHERIT_KEYS.contains(&k.as_str()) {
                        existing.upsert(k, v);
                    }
                }
            }
            None => {
                let mut fresh = SpanFields::default();
                for (k, v) in visitor.fields {
                    if SPAN_INHERIT_KEYS.contains(&k.as_str()) {
                        fresh.upsert(k, v);
                    }
                }
                if !fresh.pairs.is_empty() {
                    exts.insert(fresh);
                }
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut merged: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if let Some(sf) = span.extensions().get::<SpanFields>() {
                    for (k, v) in &sf.pairs {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
        }

        let mut visitor = JsonVisitor::new();
        event.record(&mut visitor);
        for (k, v) in visitor.fields {
            merged.insert(k, v);
        }

        let meta = event.metadata();
        let lvl = level_label(meta.level());
        let msg = visitor.message.unwrap_or_default();
        let tid = current_thread_label();
        let (json_line, text_line) =
            format_dual_record(&self.process, self.pid, &tid, lvl, meta.target(), &msg, merged);
        self.writer.emit(json_line, text_line);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_external_record(
    writer: &WriterHandle,
    process: &str,
    level: u8,
    target: &str,
    domain: Option<&str>,
    op_id: Option<&str>,
    message: &str,
    fields_json: Option<&str>,
) {
    let lvl = match level {
        0 => "TRACE",
        1 => "DEBUG",
        2 => "INFO",
        3 => "WARN",
        _ => "ERROR",
    };
    let mut fields: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(raw) = fields_json.filter(|s| !s.trim().is_empty()) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
            for (k, v) in map {
                let clean = match v {
                    Value::String(s) => Value::String(sanitize_text(&s)),
                    other => other,
                };
                fields.insert(k, clean);
            }
        }
    }
    if let Some(d) = domain.filter(|s| !s.is_empty()) {
        fields.insert("domain".into(), Value::String(sanitize_text(d)));
    }
    if let Some(id) = op_id.filter(|s| !s.is_empty()) {
        fields.insert("op_id".into(), Value::String(sanitize_text(id)));
    }
    let tid = current_thread_label();
    let msg = sanitize_text(message);
    let (json_line, text_line) = format_dual_record(process, std::process::id(), &tid, lvl, target, &msg, fields);
    writer.emit(json_line, text_line);
}

pub(crate) fn format_dropped_warning(process: &str, dropped: u64) -> (String, String) {
    let mut fields = BTreeMap::new();
    fields.insert("dropped_log_events".into(), Value::Number(dropped.into()));
    format_dual_record(
        process,
        std::process::id(),
        "bd-log-writer",
        "WARN",
        "bd_log::writer",
        "diagnostic log queue saturated; dropped events",
        fields,
    )
}

fn format_dual_record(
    process: &str,
    pid: u32,
    tid: &str,
    lvl: &str,
    target: &str,
    msg: &str,
    mut merged: BTreeMap<String, Value>,
) -> (String, String) {
    let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;

    let mut obj = Map::with_capacity(14);
    obj.insert("ts".into(), Value::String(ts.clone()));
    obj.insert("seq".into(), Value::Number(seq.into()));
    obj.insert("lvl".into(), Value::String(lvl.to_owned()));
    obj.insert("os".into(), Value::String(os_tag().to_owned()));
    obj.insert("proc".into(), Value::String(process.to_owned()));
    obj.insert("pid".into(), Value::Number(pid.into()));
    obj.insert("tid".into(), Value::String(tid.to_owned()));
    obj.insert("target".into(), Value::String(target.to_owned()));

    let mut promoted_for_text: Vec<(&'static str, Value)> = Vec::new();
    for &pk in PROMOTED_KEYS {
        if let Some(val) = merged.remove(pk) {
            promoted_for_text.push((pk, val.clone()));
            obj.insert(pk.into(), val);
        }
    }
    if !msg.is_empty() {
        obj.insert("msg".into(), Value::String(msg.to_owned()));
    }
    let extra_for_text: Vec<(String, Value)> = merged.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if !merged.is_empty() {
        let extra_map: Map<String, Value> = merged.into_iter().collect();
        obj.insert("fields".into(), Value::Object(extra_map));
    }

    let json_line = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| {
        format!(r#"{{"ts":"{ts}","seq":{seq},"lvl":"{lvl}","proc":"{process}","msg":"<encode_err>"}}"#)
    });

    let mut text_line = String::with_capacity(160);
    let _ = write!(text_line, "{ts} {lvl:<5} [{process}:{pid}/{tid}] {target}");
    for (pk, pv) in &promoted_for_text {
        text_line.push(' ');
        text_line.push_str(pk);
        text_line.push('=');
        append_compact_value(&mut text_line, pv);
    }
    if !msg.is_empty() {
        text_line.push_str(" | ");
        text_line.push_str(msg);
    }
    if !extra_for_text.is_empty() {
        text_line.push_str(" |");
        for (ek, ev) in &extra_for_text {
            text_line.push(' ');
            text_line.push_str(ek);
            text_line.push('=');
            append_compact_value(&mut text_line, ev);
        }
    }

    (json_line, text_line)
}

fn append_compact_value(out: &mut String, val: &Value) {
    match val {
        Value::String(s) => {
            if s.contains(' ') || s.contains('|') || s.contains('"') || s.is_empty() {
                let _ = write!(out, "{s:?}");
            } else {
                out.push_str(s);
            }
        }
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Bool(b) => {
            let _ = write!(out, "{b}");
        }
        Value::Null => out.push_str("null"),
        other => {
            let _ = write!(out, "{other}");
        }
    }
}

fn level_label(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARN",
        Level::INFO => "INFO",
        Level::DEBUG => "DEBUG",
        Level::TRACE => "TRACE",
    }
}

fn os_tag() -> &'static str {
    if cfg!(windows) {
        "win"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

fn current_thread_label() -> String {
    let current = std::thread::current();
    match current.name() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => format!("{:?}", current.id()),
    }
}
