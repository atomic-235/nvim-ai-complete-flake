//! nvim-ai-complete — completion daemon for Neovim (stdio NDJSON).
//!
//! Protocol (one JSON object per line):
//!   in : {"op":"hello","proto":1}
//!        {"op":"complete","id":N,"before":..,"after":..,"filetype":..,"line_prefix":..,"node":..,"deadline_ms":..}
//!        {"op":"cancel","id":N}
//!   out: {"id":N,"ev":"partial","idx":0,"text":"..."}   (full-text snapshots)
//!        {"id":N,"ev":"done","reason":"ok|none|timeout|cancelled|error","items":[...],"error":null}
//!
//! One long-lived process owns a warm HTTP pool. Output is constrained by a
//! strict JSON schema; prose is rejected by a local lexical pass; candidates
//! are normalised and deduplicated. A second model is hedged in when the first
//! produces nothing within HEDGE_MS. No validation retries: the next keystroke
//! is the retry.

use std::collections::HashSet;
use std::env;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const PROTO: u64 = 1;
const HEDGE_MS: u64 = 450;
const COALESCE_MS: u64 = 30;
const DEFAULT_DEADLINE_MS: u64 = 2500;
const MAX_ITEMS: usize = 2;
const MAX_LINES: usize = 8;
const MAX_CHARS: usize = 400;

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

struct Cfg {
    endpoint: String,
    key: String,
    model: String,
    hedge_model: Option<String>,
    venice: bool,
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
        .read_timeout(Duration::from_millis(DEFAULT_DEADLINE_MS))
        .user_agent(concat!("nvim-ai-complete/", env!("CARGO_PKG_VERSION")));
    for var in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Some(proxy) = env_nonempty(var) {
            builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|e| e.to_string())?);
            break;
        }
    }
    builder.build().map_err(|e| e.to_string())
}

/// Pull the first `items[i]` string out of a partially received JSON body.
fn first_item(buf: &str) -> Option<String> {
    let key = buf.find("\"items\"")?;
    let arr = buf[key..].find('[')? + key;
    let start = buf[arr..].find('"')? + arr + 1;
    let mut out = String::new();
    let mut chars = buf[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if hex.len() < 4 {
                        return None;
                    }
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

fn normalize(item: &str, line_prefix: &str, after: &str) -> Option<String> {
    let mut text = item.replace("\r\n", "\n");
    text = text
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    text = text.trim_end().to_string();

    // Strip an echo of the already-typed prefix (>=3 chars).
    let trimmed_prefix = line_prefix.trim_end();
    if trimmed_prefix.len() >= 3 {
        for len in (3..=trimmed_prefix.len()).rev() {
            if text.starts_with(&trimmed_prefix[trimmed_prefix.len() - len..]) {
                text = text[len..].to_string();
                break;
            }
        }
    }

    // Strip a suffix that repeats text already following the cursor.
    let after_head: String = after.chars().take(80).collect();
    for len in (2..=text.len().min(after_head.len())).rev() {
        if text.ends_with(&after_head[..len]) {
            text.truncate(text.len() - len);
            break;
        }
    }

    let text = text.trim_start_matches('\n').to_string();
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

async fn run_model(
    cfg: Arc<Cfg>,
    http: reqwest::Client,
    ctx: Arc<ContextOwned>,
    model: String,
    id: u64,
    tx: mpsc::UnboundedSender<Partial>,
    cancelled: Arc<AtomicBool>,
) -> Result<Vec<String>, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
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

    while let Some(event) = events.next().await {
        if cancelled.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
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
                    let _ = tx.send(Partial {
                        id,
                        ev: "partial",
                        idx: 0,
                        text: item,
                    });
                }
            }
        }
    }

    let parsed: Value =
        serde_json::from_str(&json_text).map_err(|e| format!("invalid json ({e})"))?;
    let raw = parsed
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    Ok(raw
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|item| {
            let text = normalize(item, &ctx.line_prefix, &ctx.after)?;
            if looks_like_prose(&text, &ctx.node, &ctx.filetype) {
                return None;
            }
            Some(text)
        })
        .collect())
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let cfg = Arc::new(Cfg {
        endpoint: endpoint().unwrap_or_default(),
        key: env_nonempty("OPENAI_API_KEY").unwrap_or_default(),
        model: model(),
        hedge_model: hedge_model(),
        venice: endpoint().map(|e| e.contains("venice")).unwrap_or(false),
    });
    let http = match http() {
        Ok(http) => http,
        Err(err) => {
            eprintln!("nvim-ai-complete: {err}");
            std::process::exit(1);
        }
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<Partial>();
    let writer = Arc::new(std::sync::Mutex::new(std::io::stdout()));

    let writer_handle = {
        let writer = writer.clone();
        tokio::spawn(async move {
            while let Some(partial) = rx.recv().await {
                if let Ok(line) = serde_json::to_string(&partial) {
                    let mut guard = writer.lock().unwrap();
                    let _ = writeln!(guard, "{line}");
                    let _ = guard.flush();
                }
            }
        })
    };

    let cancelled = Arc::new(AtomicBool::new(false));
    let mut worker: Option<tokio::task::JoinHandle<()>> = None;

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<InMsg>(&line) else {
            continue;
        };
        match msg.op.as_str() {
            "hello" => {
                let hello = json!({"op":"hello","proto":PROTO,"version":env!("CARGO_PKG_VERSION")});
                let mut guard = writer.lock().unwrap();
                let _ = writeln!(guard, "{hello}");
                let _ = guard.flush();
            }
            "cancel" => {
                cancelled.store(true, Ordering::Relaxed);
                if let Some(worker) = worker.take() {
                    worker.abort();
                }
            }
            "complete" => {
                cancelled.store(false, Ordering::Relaxed);
                if let Some(worker) = worker.take() {
                    worker.abort();
                }

                let id = msg.id;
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
                let cancelled = cancelled.clone();
                let writer = writer.clone();

                worker = Some(tokio::spawn(async move {
                    let mut primary = tokio::spawn(run_model(
                        cfg.clone(),
                        http.clone(),
                        ctx.clone(),
                        cfg.model.clone(),
                        id,
                        tx.clone(),
                        cancelled.clone(),
                    ));

                    let hedge_model = cfg.hedge_model.clone();
                    let mut hedge = tokio::spawn({
                        let cfg = cfg.clone();
                        let http = http.clone();
                        let ctx = ctx.clone();
                        let tx = tx.clone();
                        let cancelled = cancelled.clone();
                        async move {
                            match hedge_model {
                                Some(model) => {
                                    sleep(Duration::from_millis(HEDGE_MS)).await;
                                    run_model(cfg, http, ctx, model, id, tx, cancelled).await
                                }
                                None => std::future::pending::<Result<Vec<String>, String>>().await,
                            }
                        }
                    });

                    let raced = timeout(deadline, async {
                        tokio::select! {
                            r = &mut primary => r,
                            r = &mut hedge => r,
                        }
                    })
                    .await;

                    primary.abort();
                    hedge.abort();

                    let mut items = match raced {
                        Ok(Ok(Ok(items))) => items,
                        Ok(Ok(Err(_))) => Vec::new(),
                        Ok(Err(_)) => Vec::new(),
                        Err(_) => Vec::new(),
                    };

                    let mut seen = HashSet::new();
                    items.retain(|item| seen.insert(item.clone()));
                    items.truncate(MAX_ITEMS);

                    let done = Done {
                        id,
                        ev: "done",
                        reason: if items.is_empty() { "none" } else { "ok" },
                        items,
                        error: None,
                    };
                    if let Ok(line) = serde_json::to_string(&done) {
                        if let Ok(mut guard) = writer.lock() {
                            let _ = writeln!(guard, "{line}");
                            let _ = guard.flush();
                        }
                    }
                }));
            }
            _ => {}
        }
    }

    // stdin EOF: let an in-flight request finish within its deadline so the
    // last completion is not lost when the writer closes the pipe.
    if let Some(worker) = worker.take() {
        let _ = timeout(Duration::from_millis(DEFAULT_DEADLINE_MS + 500), worker).await;
    }
    writer_handle.abort();
    Ok(())
}
