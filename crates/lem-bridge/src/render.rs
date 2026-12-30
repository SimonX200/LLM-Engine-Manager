//! Bridge-side launch template parser + renderer — PLAN §11's ONE grammar (§4.3 `[launch]`).
//!
//! The grammar is exactly five forms, one grammar everywhere (today `launch.args` /
//! `launch.exe` / `launch.cwd` / `launch.env_file` / `launch.user`; later `write_file` templates
//! reuse the same parser):
//!
//! - `{{ cfg.<key> }}` — validated config value from `desired` or a schema entry `default`
//! - `{{ env.<key> }}` — process environment lookup
//! - `{{ value }}` — request templates only (§4.10); rejected in launch context as request-scoped
//! - `{{ req.<key> }}` — request templates only (§4.10); rejected in launch context (P2 has no
//!   request delivery — there is no request path to feed it, so it is parse-time illegal here)
//! - `{{ each <key> }}` — validated list; expands in order into MULTIPLE argv entries (only
//!   allowed as a standalone element of `launch.args`)
//!
//! Keys are `[a-zA-Z_][a-zA-Z0-9_.-]*` inside braces; whitespace inside braces is flexible
//! (`{{cfg.x}}` and `{{  cfg.x  }}` are both fine); `{{ each <key> }}` separates the keyword and
//! key by whitespace. Everything else is rejected AT PARSE TIME: loops, conditionals, filters,
//! arithmetic, function calls, nested braces, unknown namespaces (`{{ foo.bar }}`), dangling
//! `{{` and dangling `}}`, empty expressions.
//!
//! The parser is hand-rolled (a byte scanner, no regex engine, backtracking-free — §7 spirit) and
//! deliberately has NO interpreter features. Rendering takes the bundle's raw launch templates +
//! schema + desired values and produces `Rendered`; env values in `env_refs` stay AS WRITTEN
//! (`secret:<name>` / `env_file:<path>` references are preserved — resolution is T3/§4.4).

use lem_proto::Bundle;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

/// Where a template is being parsed (`LaunchText` = exe/cwd/env_file/user, `LaunchArg` = one
/// argv element that may be a standalone `each`, `Request` = §4.10 per-request templates).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateContext {
    LaunchText,
    LaunchArg,
    Request,
}

/// One parsed piece of a template. Literal chunks and expressions; no nesting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Literal(String),
    Cfg(String),
    Env(String),
    Value,
    Req(String),
    Each(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTemplate {
    pub segments: Vec<Segment>,
}

/// Structured render errors — every illegal form carries its own distinct `code()` string so
/// validation reports and future `BundleReject.reason` payloads (T8) name the exact failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    DanglingOpen { offset: usize },
    DanglingClose { offset: usize },
    NestedBraces { offset: usize },
    EmptyExpression { offset: usize },
    InvalidKey { key: String, offset: usize },
    UnknownNamespace { namespace: String, offset: usize },
    UnsupportedLoop { expr: String },
    UnsupportedConditional { expr: String },
    UnsupportedFilter { expr: String },
    UnsupportedArithmetic { expr: String },
    UnsupportedCall { expr: String },
    UnsupportedConstruct { expr: String },
    RequestScopedValue { offset: usize },
    RequestScopedReq { key: String, offset: usize },
    EachOnlyInArgs { offset: usize },
    EachNotStandalone { offset: usize },
    MissingKey { path: String },
    MissingEnv { name: String },
    /// §4.4/process-env hygiene (review M9): bridge-held secrets must not ride `{{ env.* }}`
    /// into argv/rendered state. Key-name heuristic; full declared-allowlist model is a P5 item.
    ForbiddenEnvKey { name: String },

    EachNotList { path: String, actual: &'static str },
    TypeMismatch {
        path: String,
        expected: &'static str,
        actual: &'static str,
    },
}

impl RenderError {
    /// Stable machine-readable error code (distinct per illegal form / render failure).
    pub fn code(&self) -> &'static str {
        match self {
            RenderError::DanglingOpen { .. } => "parse.dangling_open",
            RenderError::DanglingClose { .. } => "parse.dangling_close",
            RenderError::NestedBraces { .. } => "parse.nested_braces",
            RenderError::EmptyExpression { .. } => "parse.empty_expr",
            RenderError::InvalidKey { .. } => "parse.invalid_key",
            RenderError::UnknownNamespace { .. } => "parse.unknown_namespace",
            RenderError::UnsupportedLoop { .. } => "parse.loop",
            RenderError::UnsupportedConditional { .. } => "parse.conditional",
            RenderError::UnsupportedFilter { .. } => "parse.filter",
            RenderError::UnsupportedArithmetic { .. } => "parse.arithmetic",
            RenderError::UnsupportedCall { .. } => "parse.function_call",
            RenderError::UnsupportedConstruct { .. } => "parse.unsupported_construct",
            RenderError::RequestScopedValue { .. } => "launch.request_scoped_value",
            RenderError::RequestScopedReq { .. } => "launch.request_scoped_req",
            RenderError::EachOnlyInArgs { .. } => "launch.each_only_in_args",
            RenderError::EachNotStandalone { .. } => "launch.each_not_standalone",
            RenderError::MissingKey { .. } => "render.missing_key",
            RenderError::MissingEnv { .. } => "render.missing_env",
            RenderError::ForbiddenEnvKey { .. } => "render.env_key_forbidden",
            RenderError::EachNotList { .. } => "render.each_not_list",
            RenderError::TypeMismatch { .. } => "render.type_mismatch",
        }
    }

    /// Dotted lookup/field path for structured reporting (None for pure parse errors).
    pub fn path(&self) -> Option<String> {
        match self {
            RenderError::MissingKey { path } => Some(path.clone()),
            RenderError::MissingEnv { name } => Some(format!("env.{name}")),
            RenderError::EachNotList { path, .. } => Some(path.clone()),
            RenderError::TypeMismatch { path, .. } => Some(path.clone()),
            _ => None,
        }
    }
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderError::DanglingOpen { offset } => write!(
                f,
                "template parse error at byte {offset}: dangling opening braces (unterminated expression)"
            ),
            RenderError::DanglingClose { offset } => write!(
                f,
                "template parse error at byte {offset}: dangling closing braces with no expression"
            ),
            RenderError::NestedBraces { offset } => write!(
                f,
                "template parse error at byte {offset}: nested braces are not allowed in a template expression"
            ),
            RenderError::EmptyExpression { offset } => write!(
                f,
                "template parse error at byte {offset}: empty template expression"
            ),
            RenderError::InvalidKey { key, offset } => write!(
                f,
                "template parse error at byte {offset}: invalid key {key:?} (keys are [a-zA-Z_][a-zA-Z0-9_.-]*)"
            ),
            RenderError::UnknownNamespace { namespace, offset } => write!(
                f,
                "template parse error at byte {offset}: unknown template namespace {namespace:?} (only cfg., env., req. and value are declared)"
            ),
            RenderError::UnsupportedLoop { expr } => write!(
                f,
                "template parse error: loops are not supported (expression {expr:?})"
            ),
            RenderError::UnsupportedConditional { expr } => write!(
                f,
                "template parse error: conditionals are not supported (expression {expr:?})"
            ),
            RenderError::UnsupportedFilter { expr } => write!(
                f,
                "template parse error: filters are not supported (expression {expr:?})"
            ),
            RenderError::UnsupportedArithmetic { expr } => write!(
                f,
                "template parse error: arithmetic is not supported (expression {expr:?})"
            ),
            RenderError::UnsupportedCall { expr } => write!(
                f,
                "template parse error: function calls are not supported (expression {expr:?})"
            ),
            RenderError::UnsupportedConstruct { expr } => write!(
                f,
                "template parse error: expression {expr:?} is outside the §11 grammar (cfg.<key>, env.<key>, value, req.<key>, each <key>)"
            ),
            RenderError::RequestScopedValue { .. } => write!(
                f,
                "{{{{ value }}}} is request-scoped (§4.10) and cannot be used in launch templates"
            ),
            RenderError::RequestScopedReq { key, .. } => write!(
                f,
                "{{{{ req.{key} }}}} is request-scoped (§4.10); P2 has no request delivery so request templates cannot appear in launch context"
            ),
            RenderError::EachOnlyInArgs { .. } => write!(
                f,
                "each is only legal as a standalone launch.args element (list expansion to multiple argv entries)"
            ),
            RenderError::EachNotStandalone { .. } => write!(
                f,
                "each must be the entire launch.args element; embedding it in literal text cannot expand to argv entries"
            ),
            RenderError::MissingKey { path } => write!(
                f,
                "cfg lookup {path} is missing from desired and has no schema default"
            ),
            RenderError::MissingEnv { name } => write!(
                f,
                "env lookup env.{name} is missing from the process environment"
            ),
            RenderError::EachNotList { path, actual } => write!(
                f,
                "each lookup {path} requires a list value, got {actual}"
            ),
            RenderError::TypeMismatch { path, expected, actual } => write!(
                f,
                "{path} requires a {expected} value, got {actual}"
            ),
            RenderError::ForbiddenEnvKey { name } => write!(
                f,
                "env key {name} looks like a credential; {{ env.* }} must not carry secrets (§4.4)"
            ),
        }
    }
}

impl std::error::Error for RenderError {}

/// Hand-rolled key check: `[a-zA-Z_][a-zA-Z0-9_.-]*` (no regex, §7 spirit).
fn valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn is_loop_keyword(kw: &str) -> bool {
    matches!(kw, "for" | "while" | "loop" | "range" | "each")
}

fn is_conditional_keyword(kw: &str) -> bool {
    matches!(
        kw,
        "if" | "else" | "elif" | "elseif" | "endif" | "unless" | "end" | "switch" | "case" | "then"
    )
}

fn find_pair(bytes: &[u8], from: usize, a: u8, b: u8) -> Option<usize> {
    if from >= bytes.len() {
        return None;
    }
    let mut i = from;
    while i + 1 < bytes.len() {
        if bytes[i] == a && bytes[i + 1] == b {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn context_gate(seg: Segment, ctx: TemplateContext, offset: usize) -> Result<Segment, RenderError> {
    match (&seg, ctx) {
        (Segment::Value, TemplateContext::Request) => Ok(seg),
        (Segment::Value, _) => Err(RenderError::RequestScopedValue { offset }),
        (Segment::Req(_), TemplateContext::Request) => Ok(seg),
        (Segment::Req(key), _) => Err(RenderError::RequestScopedReq {
            key: key.clone(),
            offset,
        }),
        (Segment::Each(_), TemplateContext::LaunchArg) => Ok(seg),
        (Segment::Each(_), TemplateContext::LaunchText | TemplateContext::Request) => {
            Err(RenderError::EachOnlyInArgs { offset })
        }
        _ => Ok(seg),
    }
}

/// Parse an expression body (between braces, untrimmed). Rejects everything outside the grammar.
fn parse_expr(content: &str, ctx: TemplateContext, offset: usize) -> Result<Segment, RenderError> {
    let s = content.trim();
    if s.is_empty() {
        return Err(RenderError::EmptyExpression { offset });
    }
    // Nested braces (including stray braces inside an expression) are illegal.
    if s.contains('{') || s.contains('}') {
        return Err(RenderError::NestedBraces { offset });
    }
    // Calls / filters / arithmetic operators are rejected before key parsing. `-`, `.`, `_`
    // remain legal key characters; arithmetic requires operators or whitespace-separated tokens.
    if s.contains('(') || s.contains(')') {
        return Err(RenderError::UnsupportedCall { expr: s.to_string() });
    }
    if s.contains('|') {
        return Err(RenderError::UnsupportedFilter { expr: s.to_string() });
    }
    if s.contains('+') || s.contains('*') || s.contains('/') || s.contains('%') || s.contains('=')
        || s.contains('&') || s.contains('<') || s.contains('>')
    {
        return Err(RenderError::UnsupportedArithmetic { expr: s.to_string() });
    }

    let tokens: Vec<&str> = s.split_whitespace().collect();
    let first = tokens[0];

    // `each <key>` is the single structural construct (exactly two tokens).
    if first == "each" {
        if tokens.len() == 2 {
            let key = tokens[1];
            if !valid_key(key) {
                return Err(RenderError::InvalidKey {
                    key: key.to_string(),
                    offset,
                });
            }
            let seg = Segment::Each(key.to_string());
            return context_gate(seg, ctx, offset);
        }
        if tokens.len() == 1 {
            return Err(RenderError::InvalidKey {
                key: String::new(),
                offset,
            });
        }
        return Err(RenderError::UnsupportedConstruct { expr: s.to_string() });
    }

    // Block/loop/conditional helper syntax (#if, /if, for, if, ...) is never grammar.
    let prefixed = first.starts_with('#') || first.starts_with('/');
    let head_kw = first.trim_start_matches(['#', '/']);
    if prefixed {
        if is_loop_keyword(head_kw) {
            return Err(RenderError::UnsupportedLoop { expr: s.to_string() });
        }
        if is_conditional_keyword(head_kw) {
            return Err(RenderError::UnsupportedConditional { expr: s.to_string() });
        }
        return Err(RenderError::UnsupportedConstruct { expr: s.to_string() });
    }
    if is_loop_keyword(first) {
        return Err(RenderError::UnsupportedLoop { expr: s.to_string() });
    }
    if is_conditional_keyword(first) {
        return Err(RenderError::UnsupportedConditional { expr: s.to_string() });
    }
    if tokens.iter().any(|t| *t == "-" || *t == "!") {
        return Err(RenderError::UnsupportedArithmetic { expr: s.to_string() });
    }

    if tokens.len() == 1 {
        let t = tokens[0];
        if t == "value" {
            return context_gate(Segment::Value, ctx, offset);
        }
        if let Some((ns, key)) = t.split_once('.') {
            match ns {
                "cfg" => {
                    if !valid_key(key) {
                        return Err(RenderError::InvalidKey {
                            key: key.to_string(),
                            offset,
                        });
                    }
                    return Ok(Segment::Cfg(key.to_string()));
                }
                "env" => {
                    if !valid_key(key) {
                        return Err(RenderError::InvalidKey {
                            key: key.to_string(),
                            offset,
                        });
                    }
                    return Ok(Segment::Env(key.to_string()));
                }
                "req" => {
                    if !valid_key(key) {
                        return Err(RenderError::InvalidKey {
                            key: key.to_string(),
                            offset,
                        });
                    }
                    return context_gate(Segment::Req(key.to_string()), ctx, offset);
                }
                _ => {
                    return Err(RenderError::UnknownNamespace {
                        namespace: ns.to_string(),
                        offset,
                    })
                }
            }
        }
        // Bare tokens (a number literal, a bare identifier like `cfg`, `value`, `foo`) are not
        // a declared form: numeric literals are an unsupported construct, bare identifiers an
        // unknown namespace. `{{ each }}` handled above.
        if t.chars().all(|c| c.is_ascii_digit()) || t.contains('-') || t.contains('.') {
            return Err(RenderError::UnsupportedConstruct { expr: s.to_string() });
        }
        return Err(RenderError::UnknownNamespace {
            namespace: t.to_string(),
            offset,
        });
    }

    // Multi-token expressions that are not `each <key>` (e.g. `cfg.x foo`, ternary shapes).
    Err(RenderError::UnsupportedConstruct { expr: s.to_string() })
}

/// Parse one template under a context. Context-specific illegals (`{{ value }}`, `{{ req. }}`,
/// `each` placement) are rejected here — before any rendering happens.
pub fn parse_template(src: &str, ctx: TemplateContext) -> Result<ParsedTemplate, RenderError> {
    let bytes = src.as_bytes();
    let mut segments: Vec<Segment> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let next_open = find_pair(bytes, i, b'{', b'{');
        let next_close = find_pair(bytes, i, b'}', b'}');
        if let Some(close_at) = next_close {
            if next_open.map_or(true, |o| close_at < o) {
                return Err(RenderError::DanglingClose { offset: close_at });
            }
        }
        let Some(open_at) = next_open else {
            let tail = &src[i..];
            if !tail.is_empty() {
                segments.push(Segment::Literal(tail.to_string()));
            }
            break;
        };
        if open_at > i {
            segments.push(Segment::Literal(src[i..open_at].to_string()));
        }
        // Scan the expression body until the matching `}}`; any `{{` encountered first is nested.
        let mut nested_at: Option<usize> = None;
        let mut close_at: Option<usize> = None;
        let mut j = open_at + 2;
        while j + 1 < bytes.len() {
            if bytes[j] == b'{' && bytes[j + 1] == b'{' {
                nested_at = Some(j);
                break;
            }
            if bytes[j] == b'}' && bytes[j + 1] == b'}' {
                close_at = Some(j);
                break;
            }
            j += 1;
        }
        if let Some(n_at) = nested_at {
            return Err(RenderError::NestedBraces { offset: n_at });
        }
        let Some(close_at) = close_at else {
            return Err(RenderError::DanglingOpen { offset: open_at });
        };
        let body = &src[open_at + 2..close_at];
        let seg = parse_expr(body, ctx, open_at)?;
        segments.push(seg);
        i = close_at + 2;
    }

    // `each` may only be the entire argv template element, never embedded with literals or
    // combined with another expression.
    if ctx == TemplateContext::LaunchArg {
        if segments.iter().any(|s| matches!(s, Segment::Each(_)))
            && !(segments.len() == 1 && matches!(segments[0], Segment::Each(_)))
        {
            return Err(RenderError::EachNotStandalone { offset: 0 });
        }
    }
    Ok(ParsedTemplate { segments })
}

/// Parse-only legality check used by validate-before-apply (§4.4).
pub fn validate_template(src: &str, ctx: TemplateContext) -> Result<(), RenderError> {
    parse_template(src, ctx).map(|_| ())
}

/// Rendered launch data. `env_refs` values stay AS WRITTEN (secret:/env_file: references are
/// never resolved here — resolution is T3/§4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub exe: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env_refs: BTreeMap<String, String>,
    pub env_file: Option<String>,
}

/// Config lookup view: every `cfg.<key>` resolves from `desired` (direct/dotted key, or the
/// desired `args`/`env`/`request`/`config`/`values` maps) first, then a schema entry `default`
/// (matching entry `name` exactly, leading-`-` trimmed, or `_`/`-` normalized).
struct ConfigView<'a> {
    desired: &'a Value,
    schema: &'a Value,
}

fn schema_entries(schema: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if let Some(obj) = schema.as_object() {
        for sec in ["args", "params", "env", "request", "entries"] {
            if let Some(arr) = obj.get(sec).and_then(|a| a.as_array()) {
                out.extend(arr.iter());
            }
        }
    } else if let Some(arr) = schema.as_array() {
        out.extend(arr.iter());
    }
    out
}

fn names_match(name: &str, key: &str) -> bool {
    if name == key {
        return true;
    }
    let trimmed = name.trim_start_matches('-');
    if trimmed == key {
        return true;
    }
    let norm = |s: &str| s.replace('_', "-");
    norm(trimmed) == norm(key)
}

fn desired_direct(desired: &Value, key: &str) -> Option<Value> {
    let obj = desired.as_object()?;
    if let Some(v) = obj.get(key) {
        return Some(v.clone());
    }
    if key.contains('.') {
        let mut cur = desired;
        for part in key.split('.') {
            cur = cur.as_object()?.get(part)?;
        }
        return Some(cur.clone());
    }
    None
}

fn desired_sections(desired: &Value, key: &str) -> Option<Value> {
    let root = desired.as_object()?;
    for sec in ["args", "env", "request", "config", "values"] {
        let Some(section) = root.get(sec) else {
            continue;
        };
        if let Some(obj) = section.as_object() {
            if let Some(v) = obj.get(key) {
                return Some(v.clone());
            }
            if key.contains('.') {
                let mut cur = section;
                let mut ok = true;
                for part in key.split('.') {
                    match cur.as_object().and_then(|o| o.get(part)) {
                        Some(next) => cur = next,
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    return Some(cur.clone());
                }
            }
        }
        if let Some(arr) = section.as_array() {
            // A config section array can itself be a list value for `each`/`cfg`.
            if let Some(obj) = arr
                .iter()
                .find_map(|e| {
                    e.as_object()
                        .filter(|o| o.get("name").and_then(|n| n.as_str()) == Some(key))
                })
            {
                if let Some(v) = obj.get("value") {
                    return Some(v.clone());
                }
            }
        }
    }
    None
}

fn schema_default(schema: &Value, key: &str) -> Option<Value> {
    for entry in schema_entries(schema) {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(|n| n.as_str())
            .or_else(|| obj.get("key").and_then(|n| n.as_str()));
        if let Some(name) = name {
            if names_match(name, key) {
                if let Some(default) = obj.get("default") {
                    return Some(default.clone());
                }
            }
        }
    }
    None
}

impl<'a> ConfigView<'a> {
    fn lookup(&self, key: &str) -> Option<Value> {
        desired_direct(self.desired, key)
            .or_else(|| desired_sections(self.desired, key))
            .or_else(|| schema_default(self.schema, key))
    }
}

fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "string",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
        Value::Null => "null",
    }
}

fn scalar_string(v: &Value, path: &str) -> Result<String, RenderError> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Null => Ok(String::new()),
        Value::Array(_) => Err(RenderError::TypeMismatch {
            path: path.to_string(),
            expected: "scalar",
            actual: "list",
        }),
        Value::Object(_) => Err(RenderError::TypeMismatch {
            path: path.to_string(),
            expected: "scalar",
            actual: "object",
        }),
    }
}

fn lookup_scalar(view: &ConfigView, key: &str) -> Result<String, RenderError> {
    let path = format!("cfg.{key}");
    let Some(v) = view.lookup(key) else {
        return Err(RenderError::MissingKey { path });
    };
    scalar_string(&v, &path)
}

/// Heuristic gate (review M9): the bridge process env may hold its OWN credentials (server
/// token etc.); a definition template must not exfiltrate them into argv / rendered state.
/// Case-insensitive substring match on common secret markers — deliberately blunt; the
/// principled model (schema-declared env allowlist) is tracked for P5.
fn is_secretish_env_key(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    ["TOKEN", "SECRET", "KEY", "PASSWORD", "CREDENTIAL"].iter().any(|m| k.contains(m))
}

fn render_segment_into(
    seg: &Segment,
    view: &ConfigView,
    env_lookup: &impl Fn(&str) -> Option<String>,
    out: &mut String,
) -> Result<(), RenderError> {
    match seg {
        Segment::Literal(s) => out.push_str(s),
        Segment::Cfg(key) => out.push_str(&lookup_scalar(view, key)?),
        Segment::Env(key) => {
            if is_secretish_env_key(key) {
                return Err(RenderError::ForbiddenEnvKey { name: key.clone() });
            }
            let value = env_lookup(key).ok_or_else(|| RenderError::MissingEnv { name: key.clone() })?;
            out.push_str(&value);
        }
        Segment::Value => return Err(RenderError::RequestScopedValue { offset: 0 }),
        Segment::Req(key) => {
            return Err(RenderError::RequestScopedReq {
                key: key.clone(),
                offset: 0,
            })
        }
        Segment::Each(_) => return Err(RenderError::EachOnlyInArgs { offset: 0 }),
    }
    Ok(())
}

fn render_text(
    template: &str,
    view: &ConfigView,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Result<String, RenderError> {
    let parsed = parse_template(template, TemplateContext::LaunchText)?;
    let mut out = String::new();
    for seg in &parsed.segments {
        render_segment_into(seg, view, env_lookup, &mut out)?;
    }
    Ok(out)
}

fn render_args(
    templates: &[String],
    view: &ConfigView,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<String>, RenderError> {
    let mut out = Vec::new();
    for template in templates {
        let parsed = parse_template(template, TemplateContext::LaunchArg)?;
        // A standalone `each <key>` expands a validated list into multiple argv entries, in order.
        if parsed.segments.len() == 1 {
            if let Segment::Each(key) = &parsed.segments[0] {
                let path = format!("cfg.{key}");
                let Some(v) = view.lookup(key) else {
                    return Err(RenderError::MissingKey {
                        path: format!("each.{key}"),
                    });
                };
                let Some(arr) = v.as_array() else {
                    return Err(RenderError::EachNotList {
                        path,
                        actual: value_kind(&v),
                    });
                };
                for (idx, el) in arr.iter().enumerate() {
                    out.push(scalar_string(el, &format!("cfg.{key}[{idx}]"))?);
                }
                continue;
            }
        }
        let mut s = String::new();
        for seg in &parsed.segments {
            render_segment_into(seg, view, env_lookup, &mut s)?;
        }
        out.push(s);
    }
    Ok(out)
}

fn env_refs_from_desired(desired: &Value) -> Result<BTreeMap<String, String>, RenderError> {
    let mut refs = BTreeMap::new();
    let Some(env_obj) = desired.get("env").and_then(|e| e.as_object()) else {
        return Ok(refs);
    };
    for (key, val) in env_obj {
        match val {
            Value::String(s) => {
                refs.insert(key.clone(), s.clone());
            }
            Value::Bool(b) => {
                refs.insert(key.clone(), b.to_string());
            }
            Value::Number(n) => {
                refs.insert(key.clone(), n.to_string());
            }
            Value::Null => {
                refs.insert(key.clone(), String::new());
            }
            Value::Array(_) | Value::Object(_) => {
                return Err(RenderError::TypeMismatch {
                    path: format!("desired.env.{key}"),
                    expected: "scalar",
                    actual: value_kind(val),
                })
            }
        }
    }
    Ok(refs)
}

/// Render a bundle's launch templates with process-environment lookup for `{{ env.<key> }}`.
pub fn render_launch(b: &Bundle) -> Result<Rendered, RenderError> {
    render_launch_with_env(b, |key| std::env::var(key).ok())
}

/// Render with an injected env lookup (tests use a closure to stay deterministic; the real
/// bridge path uses `render_launch` = process environment).
pub fn render_launch_with_env<E>(b: &Bundle, env_lookup: E) -> Result<Rendered, RenderError>
where
    E: Fn(&str) -> Option<String>,
{
    let view = ConfigView {
        desired: &b.desired,
        schema: &b.schema,
    };
    let exe = render_text(&b.launch.exe, &view, &env_lookup)?;
    let args = render_args(&b.launch.args, &view, &env_lookup)?;
    let cwd = render_text(&b.launch.cwd, &view, &env_lookup)?;
    let env_file = match &b.launch.env_file {
        Some(t) => Some(render_text(t, &view, &env_lookup)?),
        None => None,
    };
    // `user` is not part of Rendered yet (T3/T7 resolves it); its template must still be legal
    // grammar (parse-only), so an illegal/request-scoped/call expression fails here rather than
    // being discovered at spawn.
    if let Some(u) = &b.launch.user {
        validate_template(u, TemplateContext::LaunchText)?;
    }
    let env_refs = env_refs_from_desired(&b.desired)?;
    Ok(Rendered {
        exe,
        args,
        cwd,
        env_refs,
        env_file,
    })
}
