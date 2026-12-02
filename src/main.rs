//! nvim-ai-complete — completion daemon for Neovim (stdio NDJSON).
//!
//! Protocol:
//!   in : {"op":"hello","proto":1}
//!        {"op":"complete","id":N,"before":..,"after":..,"filetype":..,"line_prefix":..,"node":..,"deadline_ms":..}
//!        {"op":"cancel","id":N}
//!   out: {"id":N,"ev":"partial","idx":0,"text":"..."}      (normalised snapshots)
//!        {"id":N,"ev":"done","reason":"ok|none|timeout|error|cancelled","items":[...],"error":..}
//!
//! Design: one long-lived process with a warm pool; strict JSON schema output;
//! lexical anti-prose; normalise/dedup; hedge to a fallback model on slow first
//! content or primary failure; deadlines on first content and total stream;
//! no validation retries (the next keystroke is the retry).

use std::collections::HashSet;
use std::env;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

const PROTO: u64 = 1;
const HEDGE_MS: u64 = 450;
const COALESCE_MS: u64 = 30;
const DEFAULT_DEADLINE_MS: u64 = 2500;
const MAX_ITEMS: usize = 2;
const MAX_LINES: usize = 8;
const MAX_CHARS: usize = 400;
const READ_TIMEOUT_MS: u64 = 10_000;

#[derive(Deserialize)]
struct InMsg {
    op: String,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    before: String,
    #[serde(default)]
    after: String,
    #[serde(default)]
    filetype: String,
    #[serde(default)]
    line_prefix: String,
    #[serde(default)]
    node: String,
    #[serde(default = "default_deadline")]
    deadline_ms: u64,
}

fn default_deadline() -> u64 {
    DEFAULT_DEADLINE_MS
}

#[derive(Serialize)]
struct Partial {
    id: u64,
    ev: &'static str,
    idx: usize,
    text: String,
}

#[derive(Serialize)]
struct Done {
    id: u64,
    ev: &'static str,
    reason: &'static str,
    items: Vec<String>,
    error: Option<String>,
}

enum Out {
    Partial(Partial),
    Done(Done),
}

struct Cfg {
    endpoint: String,
    key: String,
    model: String,
    hedge_model: Option<String>,
    venice: bool,
    config_error: Option<String>,
}

struct Ctx<'a> {
    before: &'a str,
    after: &'a str,
    filetype: &'a str,
    line_prefix: &'a str,
    node: &'a str,
}

struct ContextOwned {
    before: String,
    after: String,
    filetype: String,
    line_prefix: String,
    node: String,
}

impl ContextOwned {
    fn as_ctx(&self) -> Ctx<'_> {
        Ctx {
            before: &self.before,
            after: &self.after,
            filetype: &self.filetype,
            line_prefix: &self.line_prefix,
            node: &self.node,
        }
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn endpoint() -> Result<String, String> {
    let base = env_nonempty("OPENAI_BASE_URL").ok_or("OPENAI_BASE_URL is not set")?;
    let base = base.trim_end_matches('/');
    Ok(if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    })
}

fn strip_provider(raw: &str) -> String {
    raw.rsplit('/').next().unwrap_or(raw).to_string()
}

fn model() -> String {
    strip_provider(
        &env_nonempty("NVIM_AI_COMPLETE_MODEL")
            .or_else(|| env_nonempty("AI_MODEL_FAST"))
            .unwrap_or_else(|| "default".to_string()),
    )
}

fn hedge_model() -> Option<String> {
    env_nonempty("NVIM_AI_COMPLETE_FALLBACK_MODEL").map(|m| strip_provider(&m))
}

const SYSTEM: &str = r#"You are an AI code completion engine. Continue the code at <cursorPosition>.
Return a JSON object {"items": [string]}. Each item is raw code to insert at
<cursorPosition>; return an empty array when nothing useful should be inserted.
Never put explanations, markdown fences, or comments about the code in an item."#;

fn schema() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "completion",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": { "items": { "type": "array", "items": { "type": "string" } } },
                "required": ["items"],
                "additionalProperties": false
            }
        }
    })
}

fn body(cfg: &Cfg, ctx: &Ctx, model: &str) -> Value {
    let mut body = json!({
        "model": model,
        "stream": true,
        "max_tokens": 96,
        "temperature": 0.2,
        "response_format": schema(),
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": format!(
                "# language: {}\n# cursor node: {}\n# current line: {}\n<contextBeforeCursor>\n{}<cursorPosition>\n<contextAfterCursor>\n{}",
                ctx.filetype, ctx.node, ctx.line_prefix, ctx.before, ctx.after
            )}
        ]
    });
    if cfg.venice {
        body["reasoning"] = json!({"enabled": false});
        body["venice_parameters"] = json!({"include_venice_system_prompt": false});
    }
    body
}

fn http() -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .read_timeout(Duration::from_millis(READ_TIMEOUT_MS))
        .user_agent(concat!("nvim-ai-complete/", env!("CARGO_PKG_VERSION")));
    for var in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Some(proxy) = env_nonempty(var) {
            builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|e| e.to_string())?);
            break;
        }
    }
    builder.build().map_err(|e| e.to_string())
}

/// First `items[0]` string from a partial JSON body. Returns what has been
/// decoded so far when the string is still open (that is what makes ghost text
/// stream); only a trailing lone backslash or incomplete \u escape yields
/// `None` until more bytes arrive.
fn first_item(buf: &str) -> Option<String> {
    let key = buf.find("\"items\"")?;
    let arr = buf[key..].find('[')? + key;
    let start = buf[arr..].find('"')? + arr + 1;
    let mut out = String::new();
    let mut iter = buf[start..].char_indices();
    while let Some((_, c)) = iter.next() {
        match c {
            '"' => return Some(out),
            '\\' => match iter.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, 'r')) => out.push('\r'),
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                Some((_, '/')) => out.push('/'),
                Some((_, 'b')) => out.push('\u{8}'),
                Some((_, 'f')) => out.push('\u{c}'),
                Some((_, 'u')) => {
                    let hex: String = iter.by_ref().take(4).map(|(_, c)| c).collect();
                    if hex.len() < 4 {
                        return Some(out);
                    }
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                    }
                }
                Some((_, other)) => out.push(other),
                None => return Some(out),
            },
            other => out.push(other),
        }
    }
    Some(out)
}

fn char_boundary_floor(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn normalize(item: &str, line_prefix: &str, after: &str) -> Option<String> {
    let mut text = item.replace("\r\n", "\n");
    text = text
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    text = text.trim_end().to_string();

    // Strip an echo of the already-typed prefix: only the whole trimmed prefix
    // (or its last identifier token) counts, never an arbitrary suffix.
    let prefix = line_prefix.trim_end();
    if !prefix.is_empty() {
        let last_token = prefix
            .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        if text.starts_with(prefix) {
            text = text[prefix.len()..].to_string();
        } else if last_token.len() >= 3 && text.starts_with(last_token) {
            text = text[last_token.len()..].to_string();
        }
    }

    // Strip a suffix that repeats text already following the cursor. Single
    // characters only when they are closers (autopairs already inserted them).
    let after_head: String = after.chars().take(80).collect();
    let max = text.len().min(after_head.len());
    for len in (1..=max).rev() {
        if !text.is_char_boundary(text.len() - len) || !after_head.is_char_boundary(len) {
            continue;
        }
        if text.ends_with(&after_head[..len]) {
            let closer = len == 1
                && matches!(
                    after_head.chars().next(),
                    Some(')') | Some(']') | Some('}') | Some('"') | Some('\'')
                );
            if len >= 2 || closer {
                text.truncate(text.len() - len);
                break;
            }
        }
    }

    // Leading newlines are meaningful when the line would otherwise be empty
    // and the following text starts on a new line.
    if prefix.trim().is_empty() && after.starts_with('\n') {
        text = text.trim_start_matches('\n').to_string();
    }

    if text.trim().is_empty()
        || text.lines().count() > MAX_LINES
        || text.chars().count() > MAX_CHARS
    {
        return None;
    }
    Some(text)
}

fn looks_like_prose(text: &str, node: &str, filetype: &str) -> bool {
    let node = node.to_lowercase();
    if node.contains("comment") || node.contains("string") {
        return false;
    }
    if matches!(filetype, "markdown" | "text" | "gitcommit" | "rst" | "tex") {
        return false;
    }
    if text.contains("```") {
        return true;
    }
    let first = text.trim_start();
    for opener in [
        "The ", "This ", "Here", "Sure", "I ", "I'm", "Looking", "Based on", "Note", "You ",
    ] {
        if first.starts_with(opener) {
            return true;
        }
    }
    let words: Vec<&str> = first.split_whitespace().take(4).collect();
    if words.len() >= 3 {
        let stop = [
            "the", "a", "an", "is", "are", "to", "of", "and", "it", "you", "we", "this",
        ];
        let hits = words
            .iter()
            .filter(|w| stop.contains(&w.to_lowercase().as_str()))
            .count();
        if hits as f64 / words.len() as f64 > 0.25 {
            return true;
        }
    }
    false
}

fn validate_items(raw: &[String], ctx: &Ctx) -> Vec<String> {
    raw.iter()
        .filter_map(|item| {
            let text = normalize(item, ctx.line_prefix, ctx.after)?;
            if looks_like_prose(&text, ctx.node, ctx.filetype) {
                return None;
            }
            Some(text)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn run_model(
    cfg: Arc<Cfg>,
    http: reqwest::Client,
    ctx: Arc<ContextOwned>,
    model: String,
    id: u64,
    source: u8,
    winner: Arc<AtomicU8>,
    last: Arc<Mutex<Option<String>>>,
    out: mpsc::UnboundedSender<Out>,
) -> Result<Vec<String>, String> {
    let body = body(&cfg, &ctx.as_ctx(), &model);
    let response = http
        .post(&cfg.endpoint)
        .bearer_auth(&cfg.key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(format!(
            "HTTP {status}: {}",
            text.chars().take(160).collect::<String>()
        ));
    }

    let mut events = response.bytes_stream().eventsource();
    let mut json_text = String::new();
    let mut last_emit: Option<Instant> = None;
    let mut emitted = String::new();
    let ctx_slice = ctx.as_ctx();

    while let Some(event) = events.next().await {
        let event = event.map_err(|e| format!("stream failed: {e}"))?;
        if event.data.trim().is_empty() || event.data.trim() == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            continue;
        };
        let Some(content) = value
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        json_text.push_str(content);

        if let Some(item) = first_item(&json_text) {
            if item != emitted {
                let due = last_emit
                    .map(|t| t.elapsed().as_millis() as u64 >= COALESCE_MS)
                    .unwrap_or(true);
                if due {
                    emitted = item.clone();
                    last_emit = Some(Instant::now());
                    if let Some(text) = normalize(&item, ctx_slice.line_prefix, ctx_slice.after) {
                        if !looks_like_prose(&text, ctx_slice.node, ctx_slice.filetype) {
                            if let Ok(mut guard) = last.lock() {
                                *guard = Some(text.clone());
                            }
                            // Only the first model to produce content streams
                            // partials; the other keeps running for its result.
                            let first = winner.compare_exchange(0, source, Ordering::SeqCst, Ordering::SeqCst);
                            if first.is_ok() || winner.load(Ordering::SeqCst) == source {
                                let _ = out.send(Out::Partial(Partial {
                                    id,
                                    ev: "partial",
                                    idx: 0,
                                    text,
                                }));
                            }
                        }
                    }
                }
            }
        }
    }
    let _ = &ctx_slice;

    let parsed: Value =
        serde_json::from_str(&json_text).map_err(|e| format!("invalid json ({e})"))?;
    let raw: Vec<String> = parsed
        .get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(validate_items(&raw, &ctx_slice))
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    let writer = Arc::new(Mutex::new(std::io::stdout()));
    let writer_handle = {
        let writer = writer.clone();
        tokio::spawn(async move {
            while let Some(out) = rx.recv().await {
                let value = match out {
                    Out::Partial(p) => serde_json::to_value(p),
                    Out::Done(d) => serde_json::to_value(d),
                };
                if let Ok(value) = value {
                    if let Ok(mut guard) = writer.lock() {
                        let _ = writeln!(guard, "{value}");
                        let _ = guard.flush();
                    }
                }
            }
        })
    };

    let endpoint_result = endpoint();
    let cfg = Arc::new(Cfg {
        endpoint: endpoint_result.clone().unwrap_or_default(),
        key: env_nonempty("OPENAI_API_KEY").unwrap_or_default(),
        model: model(),
        hedge_model: hedge_model(),
        venice: endpoint_result
            .as_ref()
            .map(|e| e.contains("venice"))
            .unwrap_or(false),
        config_error: endpoint_result.err(),
    });
    let http = match http() {
        Ok(http) => http,
        Err(err) => {
            eprintln!("nvim-ai-complete: {err}");
            std::process::exit(1);
        }
    };

    let current_id = Arc::new(AtomicU64::new(0));
    let mut worker: Option<tokio::task::JoinHandle<()>> = None;

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut line = Vec::new();

    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => continue, // malformed bytes: skip, never die
        }
        let Ok(msg) = serde_json::from_slice::<InMsg>(&line) else {
            continue;
        };
        match msg.op.as_str() {
            "hello" => {
                let hello = json!({
                    "op": "hello", "proto": PROTO,
                    "version": env!("CARGO_PKG_VERSION"),
                    "error": cfg.config_error,
                });
                if let Ok(mut guard) = writer.lock() {
                    let _ = writeln!(guard, "{hello}");
                    let _ = guard.flush();
                }
            }
            "cancel" => {
                if msg.id == 0 || msg.id == current_id.load(Ordering::SeqCst) {
                    if let Some(worker) = worker.take() {
                        worker.abort();
                    }
                    // The aborted worker cannot answer, so finish the protocol
                    // here. The client ignores it when it already reset state.
                    if msg.id != 0 {
                        let done = Done {
                            id: msg.id,
                            ev: "done",
                            reason: "cancelled",
                            items: Vec::new(),
                            error: None,
                        };
                        let _ = tx.send(Out::Done(done));
                    }
                }
            }
            "complete" => {
                if let Some(worker) = worker.take() {
                    worker.abort();
                }
                let id = msg.id;
                current_id.store(id, Ordering::SeqCst);
                if let Some(err) = &cfg.config_error {
                    let done = Done {
                        id,
                        ev: "done",
                        reason: "error",
                        items: Vec::new(),
                        error: Some(err.clone()),
                    };
                    let _ = tx.send(Out::Done(done));
                    continue;
                }

                let deadline = Duration::from_millis(msg.deadline_ms.max(500));
                let ctx = Arc::new(ContextOwned {
                    before: msg.before,
                    after: msg.after,
                    filetype: msg.filetype,
                    line_prefix: msg.line_prefix,
                    node: msg.node,
                });
                let cfg = cfg.clone();
                let http = http.clone();
                let tx = tx.clone();
                let last: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

                worker = Some(tokio::spawn(async move {
                    let winner = Arc::new(AtomicU8::new(0));
                    let mut set = JoinSet::new();

                    set.spawn({
                        let cfg = cfg.clone();
                        let http = http.clone();
                        let ctx = ctx.clone();
                        let winner = winner.clone();
                        let last = last.clone();
                        let tx = tx.clone();
                        let model = cfg.model.clone();
                        async move { run_model(cfg, http, ctx, model, id, 1, winner, last, tx).await }
                    });

                    if let Some(hedge_model) = cfg.hedge_model.clone() {
                        set.spawn({
                            let cfg = cfg.clone();
                            let http = http.clone();
                            let ctx = ctx.clone();
                            let winner = winner.clone();
                            let last = last.clone();
                            let tx = tx.clone();
                            async move {
                                sleep(Duration::from_millis(HEDGE_MS)).await;
                                run_model(cfg, http, ctx, hedge_model, id, 2, winner, last, tx)
                                    .await
                            }
                        });
                    }

                    let deadline_at = Instant::now() + deadline;
                    let mut timed_out = false;
                    let mut items: Vec<String> = Vec::new();
                    let mut last_error: Option<String> = None;

                    loop {
                        let remaining = deadline_at.saturating_duration_since(Instant::now());
                        match timeout(remaining, set.join_next()).await {
                            Ok(Some(Ok(Ok(found)))) if !found.is_empty() => {
                                items = found;
                                break;
                            }
                            // Keep the reason a failed model failed, so the
                            // client can tell an outage from "nothing useful".
                            Ok(Some(Ok(Err(err)))) => last_error = Some(err),
                            Ok(Some(_)) => continue,
                            Ok(None) => break,
                            Err(_) => {
                                timed_out = true;
                                break;
                            }
                        }
                    }
                    set.shutdown().await;

                    let reason = if !items.is_empty() {
                        "ok"
                    } else if let Ok(guard) = last.lock() {
                        if let Some(text) = guard.clone() {
                            items = vec![text];
                            "ok"
                        } else if timed_out {
                            "timeout"
                        } else if last_error.is_some() {
                            "error"
                        } else {
                            "none"
                        }
                    } else {
                        "none"
                    };

                    let mut seen = HashSet::new();
                    items.retain(|item| seen.insert(item.clone()));
                    items.truncate(MAX_ITEMS);
                    let done = Done {
                        id,
                        ev: "done",
                        reason,
                        items,
                        error: if reason == "error" { last_error } else { None },
                    };
                    let _ = tx.send(Out::Done(done));
                }));
            }
            _ => {}
        }
    }

    if let Some(worker) = worker.take() {
        let _ = timeout(Duration::from_millis(DEFAULT_DEADLINE_MS + 500), worker).await;
    }
    // Close the channel and let the writer drain: aborting it here would drop
    // a final `done` (e.g. the one for a cancel) when stdin closes.
    drop(tx);
    let _ = writer_handle.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // first_item: incremental decoding of items[0] from a partial JSON body.
    #[test]
    fn open_string_streams() {
        assert_eq!(first_item(r#"{"items":["ret"#), Some("ret".to_string()));
    }

    #[test]
    fn closed_string_returns_item() {
        assert_eq!(first_item(r#"{"items":["a\nb"]}"#), Some("a\nb".to_string()));
    }

    #[test]
    fn escapes_decode() {
        assert_eq!(first_item(r#"{"items":["x\"y\\z"]}"#), Some("x\"y\\z".to_string()));
    }

    #[test]
    fn incomplete_unicode_waits() {
        assert_eq!(first_item(r#"{"items":["\u00"#), Some("".to_string()));
    }

    #[test]
    fn lone_trailing_backslash_waits() {
        assert_eq!(first_item(r#"{"items":["ab\"#), Some("ab".to_string()));
    }

    #[test]
    fn empty_array_has_no_item() {
        assert_eq!(first_item(r#"{"items":[]}"#), None);
    }

    // normalize: strip prefix echo, strip overlapping suffix, trim, bound size.
    #[test]
    fn strips_full_prefix_echo() {
        assert_eq!(normalize("let x = 1", "let x = ", ""), Some(" 1".to_string()));
    }

    #[test]
    fn strips_last_identifier_token_echo() {
        assert_eq!(normalize("name()", "    self.nam", ""), Some("e()".to_string()));
    }

    #[test]
    fn short_token_is_not_echo() {
        assert_eq!(normalize("name()", "    self.na", ""), Some("name()".to_string()));
    }

    #[test]
    fn strips_single_closer_suffix() {
        assert_eq!(normalize("foo()", "", ")\n}"), Some("foo(".to_string()));
    }

    #[test]
    fn keeps_single_non_closer_suffix() {
        assert_eq!(normalize("fox", "", "x"), Some("fox".to_string()));
    }

    #[test]
    fn trims_trailing_blank_lines() {
        assert_eq!(normalize("a\nb\n\n", "", ""), Some("a\nb".to_string()));
    }

    #[test]
    fn empty_is_rejected() {
        assert_eq!(normalize("   ", "", ""), None);
    }

    #[test]
    fn too_many_lines_rejected() {
        let item = (1..=9).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        assert_eq!(normalize(&item, "", ""), None);
    }

    #[test]
    fn too_long_rejected() {
        assert_eq!(normalize(&"x".repeat(401), "", ""), None);
    }

    #[test]
    fn leading_newlines_trimmed_on_empty_line() {
        assert_eq!(normalize("\n\nfoo", "", "\nbar"), Some("foo".to_string()));
    }

    // looks_like_prose: reject prose, exempt comments/strings and prose files.
    #[test]
    fn prose_opener_rejected() {
        assert!(looks_like_prose("The function returns the value", "block", "rust"));
    }

    #[test]
    fn code_accepted() {
        assert!(!looks_like_prose("return x + 1", "block", "rust"));
    }

    #[test]
    fn fences_rejected() {
        assert!(looks_like_prose("```\nfoo\n```", "block", "rust"));
    }

    #[test]
    fn comment_node_exempt() {
        assert!(!looks_like_prose("The value is computed", "comment", "rust"));
    }

    #[test]
    fn prose_filetype_exempt() {
        assert!(!looks_like_prose("The value is computed", "block", "markdown"));
    }

    #[test]
    fn validate_filters_prose() {
        let ctx = Ctx { before: "", after: "", filetype: "lua", line_prefix: "  ", node: "block" };
        let raw = vec!["return a + b".to_string(), "The explanation".to_string()];
        assert_eq!(validate_items(&raw, &ctx), vec!["return a + b".to_string()]);
    }
}
