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
const COALESCE_MS: u64 = 30;
const DEFAULT_DEADLINE_MS: u64 = 4000;
const DEFAULT_TTFT_MS: u64 = 1500;
const MIN_TTFT_MS: u64 = 200;
const MAX_HEDGE_MS: u64 = 3000;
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
    #[serde(default)]
    ttft_ms: Option<u64>,
    #[serde(default)]
    samples: Option<usize>,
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
    ttft_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    calibration: Option<Calibration>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Calibration {
    samples: usize,
    ttft_p50: u64,
    ttft_p90: u64,
}

/// Nearest-rank percentile; 0 for an empty slice.
fn percentile(values: &[u64], pct: u32) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut v = values.to_vec();
    v.sort_unstable();
    let n = v.len();
    let rank = ((pct as usize * n) + 99) / 100;
    v[rank.clamp(1, n) - 1]
}

fn calibration_from(samples: &[u64]) -> Option<Calibration> {
    if samples.is_empty() {
        return None;
    }
    Some(Calibration {
        samples: samples.len(),
        ttft_p50: percentile(samples, 50),
        ttft_p90: percentile(samples, 90),
    })
}

/// Typical time-to-first-token used for hedging: explicit request parameter,
/// then the calibrated median, then the env default. The p90 is reported
/// separately: it drives the client's total budget, not the hedge point.
fn effective_ttft(calibration: Option<&Calibration>, param: Option<u64>) -> u64 {
    let raw = param
        .or_else(|| calibration.map(|c| c.ttft_p50))
        .or_else(|| env_nonempty("NVIM_AI_COMPLETE_TTFT_MS").and_then(|v| v.parse().ok()))
        .unwrap_or(DEFAULT_TTFT_MS);
    raw.clamp(MIN_TTFT_MS, MAX_HEDGE_MS)
}

/// Start the fallback model once the primary has had its expected TTFT.
fn hedge_delay(ttft: u64) -> u64 {
    ttft.clamp(MIN_TTFT_MS, MAX_HEDGE_MS)
}

fn calibration_path() -> Option<std::path::PathBuf> {
    let base = match env_nonempty("XDG_STATE_HOME") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::path::PathBuf::from(env_nonempty("HOME")?).join(".local/state"),
    };
    Some(base.join("nvim-ai-complete").join("calibration.json"))
}

fn load_calibration() -> Option<Calibration> {
    let text = std::fs::read_to_string(calibration_path()?).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_calibration(cal: &Calibration) {
    let Some(path) = calibration_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(cal) {
        let _ = std::fs::write(path, text);
    }
}

#[derive(Serialize)]
struct CalibrationProgress {
    id: u64,
    ev: &'static str,
    sample: usize,
    samples: usize,
    ttft_ms: Option<u64>,
    error: Option<String>,
}

enum Out {
    Partial(Partial),
    Calibration(CalibrationProgress),
    Done(Done),
}

struct Cfg {
    endpoint: String,
    key: String,
    model: String,
    hedge_model: Option<String>,
    venice: bool,
    config_error: Option<String>,
    calibration: Option<Calibration>,
    ttft_ms: u64,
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
    ttft: Arc<AtomicU64>,
    out: mpsc::UnboundedSender<Out>,
) -> Result<Vec<String>, String> {
    let started = Instant::now();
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
        if !content.is_empty() {
            let _ = ttft.compare_exchange(
                0,
                started.elapsed().as_millis() as u64,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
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

/// Minimal request used only to measure time-to-first-token. Drops the stream
/// as soon as any content arrives, so a calibration sample costs a few tokens.
async fn probe_ttft(
    cfg: Arc<Cfg>,
    http: reqwest::Client,
    ctx: Arc<ContextOwned>,
) -> Result<u64, String> {
    let started = Instant::now();
    let body = body(&cfg, &ctx.as_ctx(), &cfg.model);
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
    let deadline = tokio::time::Instant::now() + Duration::from_millis(READ_TIMEOUT_MS);
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        let next = match timeout(remain, events.next()).await {
            Ok(Some(event)) => event,
            Ok(None) => return Err("stream ended before the first token".to_string()),
            Err(_) => return Err("no first token before the read timeout".to_string()),
        };
        let event = next.map_err(|e| format!("stream failed: {e}"))?;
        if event.data.trim().is_empty() || event.data.trim() == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            continue;
        };
        if let Some(content) = value
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(Value::as_str)
        {
            if !content.is_empty() {
                return Ok(started.elapsed().as_millis() as u64);
            }
        }
    }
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
                    Out::Calibration(c) => serde_json::to_value(c),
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
    let calibration = load_calibration();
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
        ttft_ms: effective_ttft(calibration.as_ref(), None),
        calibration,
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
                    "ttft_ms": cfg.ttft_ms,
                    "calibration": cfg.calibration,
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
                            ttft_ms: None,
                            calibration: None,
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
                        ttft_ms: None,
                        calibration: None,
                    };
                    let _ = tx.send(Out::Done(done));
                    continue;
                }

                let deadline = Duration::from_millis(msg.deadline_ms.max(500));
                // Expected TTFT: request parameter, else the persisted
                // calibration, else the env default. It sets when the fallback
                // model starts, so the hedge tracks real upstream latency.
                let hedge_after = hedge_delay(effective_ttft(cfg.calibration.as_ref(), msg.ttft_ms));
                let ttft: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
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
                        let ttft = ttft.clone();
                        let tx = tx.clone();
                        let model = cfg.model.clone();
                        async move { run_model(cfg, http, ctx, model, id, 1, winner, last, ttft, tx).await }
                    });

                    if let Some(hedge_model) = cfg.hedge_model.clone() {
                        set.spawn({
                            let cfg = cfg.clone();
                            let http = http.clone();
                            let ctx = ctx.clone();
                            let winner = winner.clone();
                            let last = last.clone();
                            let ttft = ttft.clone();
                            let tx = tx.clone();
                            async move {
                                sleep(Duration::from_millis(hedge_after)).await;
                                run_model(cfg, http, ctx, hedge_model, id, 2, winner, last, ttft, tx)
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
                    let measured = ttft.load(Ordering::SeqCst);
                    let done = Done {
                        id,
                        ev: "done",
                        reason,
                        items,
                        error: if reason == "error" { last_error } else { None },
                        ttft_ms: (measured > 0).then_some(measured),
                        calibration: None,
                    };
                    let _ = tx.send(Out::Done(done));
                }));
            }
            "calibrate" => {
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
                        ttft_ms: None,
                        calibration: None,
                    };
                    let _ = tx.send(Out::Done(done));
                    continue;
                }
                let samples = msg.samples.unwrap_or(5).clamp(1, 10);
                let cfg = cfg.clone();
                let http = http.clone();
                let tx = tx.clone();
                worker = Some(tokio::spawn(async move {
                    let probe_ctx = Arc::new(ContextOwned {
                        before: "fn add(a: i32, b: i32) -> i32 {\n    ".to_string(),
                        after: "\n}".to_string(),
                        filetype: "rust".to_string(),
                        line_prefix: "    ".to_string(),
                        node: "block".to_string(),
                    });
                    let mut ttfts = Vec::new();
                    let mut last_err = None;
                    for i in 0..samples {
                        let (ttft_ms, error) =
                            match probe_ttft(cfg.clone(), http.clone(), probe_ctx.clone()).await {
                                Ok(ms) => {
                                    ttfts.push(ms);
                                    (Some(ms), None)
                                }
                                Err(err) => {
                                    last_err = Some(err.clone());
                                    (None, Some(err))
                                }
                            };
                        let _ = tx.send(Out::Calibration(CalibrationProgress {
                            id,
                            ev: "calibration",
                            sample: i + 1,
                            samples,
                            ttft_ms,
                            error,
                        }));
                    }
                    let done = if let Some(cal) = calibration_from(&ttfts) {
                        save_calibration(&cal);
                        Done {
                            id,
                            ev: "done",
                            reason: "ok",
                            items: Vec::new(),
                            error: None,
                            ttft_ms: Some(cal.ttft_p50),
                            calibration: Some(cal),
                        }
                    } else {
                        Done {
                            id,
                            ev: "done",
                            reason: "error",
                            items: Vec::new(),
                            error: last_err.or_else(|| Some("calibration produced no samples".to_string())),
                            ttft_ms: None,
                            calibration: None,
                        }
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

    // TTFT calibration: percentile, sample summary, parameter precedence.
    #[test]
    fn percentile_nearest_rank() {
        assert_eq!(percentile(&[], 50), 0);
        assert_eq!(percentile(&[100], 50), 100);
        assert_eq!(percentile(&[100, 200], 50), 100);
        assert_eq!(percentile(&[100, 200], 90), 200);
        assert_eq!(percentile(&[1, 2, 3, 4, 5], 90), 5);
        assert_eq!(percentile(&[5, 4, 3, 2, 1], 50), 3);
    }

    #[test]
    fn calibration_summarises_samples() {
        let cal = calibration_from(&[100, 200, 300]).unwrap();
        assert_eq!(cal.samples, 3);
        assert_eq!(cal.ttft_p50, 200);
        assert_eq!(cal.ttft_p90, 300);
        assert_eq!(calibration_from(&[]), None);
    }

    #[test]
    fn ttft_param_beats_calibration() {
        let cal = Calibration { samples: 5, ttft_p50: 800, ttft_p90: 1600 };
        assert_eq!(effective_ttft(Some(&cal), Some(900)), 900);
    }

    #[test]
    fn ttft_uses_calibration_p50_for_hedging() {
        let cal = Calibration { samples: 5, ttft_p50: 800, ttft_p90: 1600 };
        assert_eq!(effective_ttft(Some(&cal), None), 800);
    }

    #[test]
    fn ttft_default_and_clamp() {
        assert_eq!(effective_ttft(None, None), DEFAULT_TTFT_MS);
        assert_eq!(effective_ttft(None, Some(1)), MIN_TTFT_MS);
        assert_eq!(effective_ttft(None, Some(99999)), MAX_HEDGE_MS);
    }

    #[test]
    fn hedge_tracks_ttft() {
        assert_eq!(hedge_delay(1200), 1200);
        assert_eq!(hedge_delay(1), MIN_TTFT_MS);
        assert_eq!(hedge_delay(99999), MAX_HEDGE_MS);
    }

    #[test]
    fn calibration_roundtrips_json() {
        let cal = Calibration { samples: 5, ttft_p50: 800, ttft_p90: 1600 };
        let text = serde_json::to_string(&cal).unwrap();
        assert_eq!(serde_json::from_str::<Calibration>(&text).unwrap(), cal);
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
