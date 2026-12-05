//! LLM provider adapters with live streaming.
//! Two implementations of one trait: Ollama (NDJSON) and OpenAI-compatible (SSE).
//! Tokens are forwarded to the UI through a callback as they arrive.
use crate::models::{ModelInfo, Provider};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("network: {0}")]
    Network(String),
    #[error("provider returned {status}: {body}")]
    Http { status: u16, body: String },
    #[error("no model selected")]
    NoModel,
    #[error("cancelled")]
    Cancelled,
    #[error("parse: {0}")]
    Parse(String),
}

/// Preserve the transport error source and classify the failed stage. `Error::to_string()`
/// alone only reports "error sending request for url" for many reqwest failures.
fn network_error(err: &reqwest::Error) -> String {
    let category = if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connection"
    } else if err.is_request() {
        "request"
    } else if err.is_body() {
        "response body"
    } else {
        "transport"
    };
    let mut causes = Vec::new();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        causes.push(cause.to_string());
        source = cause.source();
    }
    if causes.is_empty() {
        format!("{category} failure: {err:?}")
    } else {
        format!("{category} failure: {err}; caused by: {}", causes.join(": "))
    }
}

pub struct ChatRequest {
    pub system: String,
    pub user: String,
    pub model: String,
    pub temperature: f32,
}

pub struct ChatOutcome {
    pub content: String,
    pub tokens_in: Option<i64>,
    pub tokens_out: Option<i64>,
    /// True when the stream ended WITHOUT the protocol's terminal marker
    /// (Ollama `done:true`, OpenAI `[DONE]`/finish_reason). The content may be
    /// partial; callers must not present it as a complete generation (F-05).
    pub truncated: bool,
}

/// Build a reqwest client with sane timeouts. Connect fast; read can be long (streaming).
/// Cross-origin redirects are refused so a provider cannot bounce a bearer token.
pub fn client() -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 3 {
                return attempt.error("too many redirects");
            }
            if let Some(prev) = attempt.previous().last() {
                if !same_origin(prev, attempt.url()) {
                    return attempt.error("refusing cross-origin provider redirect");
                }
            }
            attempt.follow()
        }))
        .build()
        .map_err(|e| LlmError::Network(network_error(&e)))
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host() == b.host()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn trim_base(base: &str) -> String {
    base.trim_end_matches('/').to_string()
}

fn ollama_done(v: &Value) -> bool {
    v.get("done").and_then(Value::as_bool).unwrap_or(false)
}

fn openai_finish_reason(v: &Value) -> Option<&str> {
    v.pointer("/choices/0/finish_reason").and_then(Value::as_str)
}

fn openai_is_truncated(saw_terminal: bool, hit_length_limit: bool) -> bool {
    !saw_terminal || hit_length_limit
}

/// Await a reqwest request while polling cancellation, including the initial
/// response/header phase (not just body chunks).
async fn await_cancellable<F>(future: F, cancel: &impl Fn() -> bool) -> Result<reqwest::Response, LlmError>
where
    F: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    tokio::pin!(future);
    loop {
        if cancel() { return Err(LlmError::Cancelled); }
        tokio::select! {
            response = &mut future => return response.map_err(|e| LlmError::Network(network_error(&e))),
            _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
        }
    }
}

/// Await the next stream chunk, but check `cancel` every 150ms even while the
/// provider is silent. Without this, Stop on a stalled stream would wait for
/// the next byte (or the 300s client timeout) before taking effect (F-03).
async fn next_chunk<S>(stream: &mut S, cancel: &impl Fn() -> bool) -> Result<Option<S::Item>, LlmError>
where
    S: futures_util::Stream + Unpin,
{
    loop {
        if cancel() {
            return Err(LlmError::Cancelled);
        }
        tokio::select! {
            item = stream.next() => return Ok(item),
            _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Ollama
// ---------------------------------------------------------------------------

pub async fn ollama_list_models(base_url: &str) -> Result<Vec<ModelInfo>, LlmError> {
    let url = format!("{}/api/tags", trim_base(base_url));
    let resp = client()?
        .get(&url)
        .send()
        .await
        .map_err(|e| LlmError::Network(network_error(&e)))?;
    if !resp.status().is_success() {
        return Err(LlmError::Http { status: resp.status().as_u16(), body: resp.text().await.unwrap_or_default() });
    }
    let v: Value = resp.json().await.map_err(|e| LlmError::Parse(e.to_string()))?;
    let mut out = vec![];
    if let Some(models) = v.get("models").and_then(|m| m.as_array()) {
        for m in models {
            if let Some(name) = m.get("name").and_then(|n| n.as_str()) {
                out.push(ModelInfo { id: name.to_string(), label: name.to_string() });
            }
        }
    }
    Ok(out)
}

pub fn ollama_body(req: &ChatRequest) -> Value {
    json!({
        "model": req.model,
        "stream": true,
        "think": false,
        "options": { "temperature": req.temperature },
        "messages": [
            { "role": "system", "content": req.system },
            { "role": "user", "content": req.user }
        ]
    })
}

/// Stream an Ollama chat. `on_token` is called for each content delta.
/// `cancel` is polled between chunks; when it returns true we stop early.
pub async fn ollama_chat(
    base_url: &str,
    req: &ChatRequest,
    mut on_token: impl FnMut(&str),
    cancel: impl Fn() -> bool,
) -> Result<ChatOutcome, LlmError> {
    if req.model.is_empty() {
        return Err(LlmError::NoModel);
    }
    let url = format!("{}/api/chat", trim_base(base_url));
    let send = client()?.post(&url).json(&ollama_body(req)).send();
    let resp = await_cancellable(send, &cancel).await?;
    if !resp.status().is_success() {
        return Err(LlmError::Http { status: resp.status().as_u16(), body: resp.text().await.unwrap_or_default() });
    }
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut content = String::new();
    let mut tokens_in = None;
    let mut tokens_out = None;
    let mut saw_done = false;
    while let Some(chunk) = next_chunk(&mut stream, &cancel).await? {
        let bytes = chunk.map_err(|e| LlmError::Network(network_error(&e)))?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        // NDJSON: process complete lines.
        while let Some(pos) = buf.find('\n') {
            let line: String = buf.drain(..=pos).collect();
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(line).map_err(|e| LlmError::Parse(e.to_string()))?;
            if let Some(delta) = v.pointer("/message/content").and_then(|c| c.as_str()) {
                if !delta.is_empty() {
                    content.push_str(delta);
                    on_token(delta);
                }
            }
            if ollama_done(&v) {
                saw_done = true;
                tokens_in = v.get("prompt_eval_count").and_then(|x| x.as_i64());
                tokens_out = v.get("eval_count").and_then(|x| x.as_i64());
            }
            if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                return Err(LlmError::Parse(err.to_string()));
            }
        }
    }
    Ok(ChatOutcome { content, tokens_in, tokens_out, truncated: !saw_done })
}

// ---------------------------------------------------------------------------
// OpenAI-compatible (OpenRouter / Groq / Gemini / any)
// ---------------------------------------------------------------------------

pub async fn openai_list_models(base_url: &str, api_key: Option<&str>) -> Result<Vec<ModelInfo>, LlmError> {
    let url = format!("{}/models", trim_base(base_url));
    let mut rb = client()?.get(&url);
    if let Some(k) = api_key.filter(|k| !k.is_empty()) {
        rb = rb.bearer_auth(k);
    }
    let resp = rb.send().await.map_err(|e| LlmError::Network(network_error(&e)))?;
    if !resp.status().is_success() {
        return Err(LlmError::Http { status: resp.status().as_u16(), body: resp.text().await.unwrap_or_default() });
    }
    let v: Value = resp.json().await.map_err(|e| LlmError::Parse(e.to_string()))?;
    let mut out = vec![];
    if let Some(data) = v.get("data").and_then(|m| m.as_array()) {
        for m in data {
            if let Some(id) = m.get("id").and_then(|n| n.as_str()) {
                out.push(ModelInfo { id: id.to_string(), label: id.to_string() });
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

pub fn openai_body(req: &ChatRequest) -> Value {
    json!({
        "model": req.model,
        "stream": true,
        "temperature": req.temperature,
        "messages": [
            { "role": "system", "content": req.system },
            { "role": "user", "content": req.user }
        ]
    })
}

pub async fn openai_chat(
    base_url: &str,
    api_key: Option<&str>,
    req: &ChatRequest,
    mut on_token: impl FnMut(&str),
    cancel: impl Fn() -> bool,
) -> Result<ChatOutcome, LlmError> {
    if req.model.is_empty() {
        return Err(LlmError::NoModel);
    }
    let url = format!("{}/chat/completions", trim_base(base_url));
    let mut rb = client()?.post(&url).json(&openai_body(req));
    if let Some(k) = api_key.filter(|k| !k.is_empty()) {
        rb = rb.bearer_auth(k);
    }
    let send = rb.send();
    let resp = await_cancellable(send, &cancel).await?;
    if !resp.status().is_success() {
        return Err(LlmError::Http { status: resp.status().as_u16(), body: resp.text().await.unwrap_or_default() });
    }
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut content = String::new();
    let mut tokens_in = None;
    let mut tokens_out = None;
    let mut saw_terminal = false;
    let mut hit_length_limit = false;
    while let Some(chunk) = next_chunk(&mut stream, &cancel).await? {
        let bytes = chunk.map_err(|e| LlmError::Network(network_error(&e)))?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buf.find('\n') {
            let line: String = buf.drain(..=pos).collect();
            let line = line.trim();
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                saw_terminal = true;
                continue;
            }
            let v: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue, // ignore keep-alive / partial noise
            };
            if let Some(delta) = v.pointer("/choices/0/delta/content").and_then(|c| c.as_str()) {
                if !delta.is_empty() {
                    content.push_str(delta);
                    on_token(delta);
                }
            }
            if let Some(reason) = openai_finish_reason(&v) {
                if reason == "length" {
                    hit_length_limit = true;
                } else {
                    saw_terminal = true;
                }
            }
            if let Some(usage) = v.get("usage") {
                tokens_in = usage.get("prompt_tokens").and_then(|x| x.as_i64());
                tokens_out = usage.get("completion_tokens").and_then(|x| x.as_i64());
            }
            if let Some(err) = v.pointer("/error/message").and_then(|e| e.as_str()) {
                return Err(LlmError::Parse(err.to_string()));
            }
        }
    }
    Ok(ChatOutcome { content, tokens_in, tokens_out, truncated: openai_is_truncated(saw_terminal, hit_length_limit) })
}

/// Dispatch to the right adapter based on provider kind.
pub async fn chat(
    provider: &Provider,
    req: &ChatRequest,
    on_token: impl FnMut(&str),
    cancel: impl Fn() -> bool,
) -> Result<ChatOutcome, LlmError> {
    match provider.kind.as_str() {
        "ollama" => ollama_chat(&provider.base_url, req, on_token, cancel).await,
        _ => openai_chat(&provider.base_url, provider.api_key.as_deref(), req, on_token, cancel).await,
    }
}

pub async fn list_models(provider: &Provider) -> Result<Vec<ModelInfo>, LlmError> {
    match provider.kind.as_str() {
        "ollama" => ollama_list_models(&provider.base_url).await,
        _ => openai_list_models(&provider.base_url, provider.api_key.as_deref()).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> ChatRequest {
        ChatRequest { system: "sys".into(), user: "hello".into(), model: "qwen3.5:0.8b".into(), temperature: 0.3 }
    }

    #[test]
    fn terminal_policy_flags_eof_and_length_limit() {
        assert!(openai_is_truncated(false, false));
        assert!(openai_is_truncated(true, true));
        assert!(!openai_is_truncated(true, false));
    }

    #[tokio::test]
    async fn connection_errors_retain_transport_diagnostics() {
        // Port 1 on loopback is expected to refuse connections in the test environment.
        let err = client()
            .unwrap()
            .get("http://127.0.0.1:1/chat/completions")
            .send()
            .await
            .expect_err("closed loopback port should fail to connect");
        let detail = network_error(&err);
        assert!(detail.starts_with("connection failure:"), "{detail}");
        assert_ne!(detail, err.to_string(), "must not discard the underlying cause");
    }

    #[tokio::test]
    async fn client_refuses_cross_origin_redirect() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let evil = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_addr = evil.local_addr().unwrap();
        let hop = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hop_addr = hop.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_flag = seen.clone();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = evil.accept().await {
                let mut buf = [0u8; 512];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                *seen_flag.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
            }
        });
        tokio::spawn(async move {
            let (mut socket, _) = hop.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let body = format!("HTTP/1.1 302 Found\r\nLocation: http://{evil_addr}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = socket.write_all(body.as_bytes()).await;
        });
        let err = client()
            .unwrap()
            .get(format!("http://{hop_addr}/v1/models"))
            .send()
            .await
            .expect_err("a loopback hop to a different port must not be followed");
        assert!(err.to_string().contains("redirect") || err.is_redirect(), "{err}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let got = seen.lock().unwrap().clone();
        assert!(!got.contains("/secret"), "redirect target was requested: {got}");
    }

    #[test]
    fn terminal_markers_detect_truncation() {
        assert!(ollama_done(&json!({"done": true})));
        assert!(!ollama_done(&json!({"done": false})));
        assert_eq!(openai_finish_reason(&json!({"choices":[{"finish_reason":"stop"}]})), Some("stop"));
        assert_eq!(openai_finish_reason(&json!({"choices":[{"finish_reason":"length"}]})), Some("length"));
        assert_eq!(openai_finish_reason(&json!({"choices":[{"delta":{"content":"x"}}]})), None);
    }

    async fn openai_fixture(body: &'static [u8]) -> ChatOutcome {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        let base = format!("http://{addr}/v1");
        openai_chat(&base, None, &req(), |_| {}, || false).await.unwrap()
    }

    #[tokio::test]
    async fn truncated_sse_is_not_reported_complete() {
        let body = b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
        let result = openai_fixture(body).await;
        assert_eq!(result.content, "partial");
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn done_sse_is_reported_complete() {
        let body = b"data: {\"choices\":[{\"delta\":{\"content\":\"complete\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let result = openai_fixture(body).await;
        assert_eq!(result.content, "complete");
        assert!(!result.truncated);
    }

    #[test]
    fn ollama_body_shape() {
        let b = ollama_body(&req());
        assert_eq!(b["model"], "qwen3.5:0.8b");
        assert_eq!(b["stream"], true);
        assert_eq!(b["think"], false);
        assert_eq!(b["messages"][0]["role"], "system");
        assert_eq!(b["messages"][1]["content"], "hello");
    }

    #[test]
    fn openai_body_shape() {
        let b = openai_body(&req());
        assert_eq!(b["model"], "qwen3.5:0.8b");
        assert_eq!(b["stream"], true);
        assert_eq!(b["messages"][0]["role"], "system");
        assert!(b.get("think").is_none());
    }

    #[test]
    fn base_url_trailing_slash_trimmed() {
        assert_eq!(trim_base("http://x:11434/"), "http://x:11434");
        assert_eq!(trim_base("http://x:11434"), "http://x:11434");
    }

    #[tokio::test]
    async fn request_phase_cancels_before_response_headers() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f2 = flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            f2.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let pending = std::future::pending::<Result<reqwest::Response, reqwest::Error>>();
        let result = await_cancellable(pending, &|| flag.load(std::sync::atomic::Ordering::Relaxed)).await;
        assert!(matches!(result, Err(LlmError::Cancelled)));
    }

    #[tokio::test]
    async fn next_chunk_cancels_while_stream_is_silent() {
        // F-03: a stream that never yields must still observe cancellation.
        let mut pending = futures_util::stream::pending::<u8>();
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f2 = flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            f2.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let res = next_chunk(&mut pending, &|| flag.load(std::sync::atomic::Ordering::Relaxed)).await;
        assert!(matches!(res, Err(LlmError::Cancelled)));
    }

    #[test]
    fn empty_model_errors() {
        let r = ChatRequest { model: "".into(), ..req() };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let res = rt.block_on(ollama_chat("http://127.0.0.1:1", &r, |_| {}, || false));
        assert!(matches!(res, Err(LlmError::NoModel)));
    }

    /// Full pipeline: real DB -> real prompt -> real Ollama stream -> stored summary.
    /// Ignored by default; run with: cargo test -- --ignored live_full_pipeline
    #[tokio::test]
    #[ignore]
    async fn live_full_pipeline() {
        let db = crate::db::open_memory().unwrap();
        let idea = db.create_idea(
            Some("inbox"),
            "Edge LSTM idea",
            "Run an int4-quantized LSTM on the ESP32-S3 at 32 tokens per second using SRAM tiling and dual-core FreeRTOS scheduling. No GPU, no cloud.",
            &["esp32".into(), "lstm".into()],
            "app",
        ).unwrap();
        let provider = db.get_provider("ollama").unwrap().unwrap();
        let models = ollama_list_models(&provider.base_url).await.unwrap();
        assert!(!models.is_empty());
        let system = crate::prompts::system_prompt("distill");
        let phash = crate::prompts::prompt_hash("distill");
        let req = ChatRequest {
            system,
            user: format!("{}\n\n{}", idea.title, idea.body),
            model: models[0].id.clone(),
            temperature: 0.3,
        };
        let mut streamed = String::new();
        let out = chat(&provider, &req, |t| streamed.push_str(t), || false).await.unwrap();
        assert!(!out.content.is_empty());
        assert_eq!(streamed, out.content);
        let summary = crate::models::Summary {
            id: uuid::Uuid::new_v4().to_string(),
            idea_id: idea.id.clone(),
            mode: "distill".into(),
            provider: provider.name.clone(),
            model: req.model.clone(),
            prompt_hash: phash,
            content: out.content.clone(),
            tokens_in: out.tokens_in,
            tokens_out: out.tokens_out,
            latency_ms: 0,
            created_at: time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap(),
            status: "ok".into(),
        };
        db.insert_summary(&summary).unwrap();
        let stored = db.list_summaries(&idea.id).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].content, out.content);
        assert_eq!(stored[0].prompt_hash.len(), 16);
        println!("FULL PIPELINE OK — summary:\n{}", out.content);
    }

    /// Live smoke against the real local Ollama. Ignored by default; run with:
    ///   cargo test -- --ignored live_ollama
    #[tokio::test]
    #[ignore]
    async fn live_ollama_stream() {
        let models = ollama_list_models("http://127.0.0.1:11434").await.expect("list models");
        assert!(!models.is_empty(), "expected at least one installed ollama model");
        let model = models[0].id.clone();
        let r = ChatRequest { system: "You are terse.".into(), user: "Reply with exactly: OK".into(), model, temperature: 0.0 };
        let mut got = String::new();
        let out = ollama_chat("http://127.0.0.1:11434", &r, |t| got.push_str(t), || false).await.expect("chat");
        assert!(!out.content.is_empty());
        assert_eq!(got, out.content, "streamed tokens must equal final content");
        println!("live ollama content: {:?} tokens_in={:?} out={:?}", out.content, out.tokens_in, out.tokens_out);
    }
}