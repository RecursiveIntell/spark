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
    /// Earlier turns of a conversation, oldest first, sent between the system
    /// prompt and `user`. Empty for single-shot requests.
    pub history: Vec<ChatTurn>,
    pub user: String,
    pub model: String,
    pub temperature: f32,
}

/// One earlier message in a multi-turn request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatTurn {
    /// "user" or "assistant". Anything else is rejected by `chat_messages`.
    pub role: &'static str,
    pub content: String,
}

/// The provider-neutral message list: system, earlier turns, then the new
/// user message. Both adapters serialize exactly this list.
pub fn chat_messages(req: &ChatRequest) -> Vec<Value> {
    let mut out = Vec::with_capacity(req.history.len() + 2);
    out.push(json!({ "role": "system", "content": req.system }));
    for t in &req.history {
        let role = if t.role == "assistant" { "assistant" } else { "user" };
        out.push(json!({ "role": role, "content": t.content }));
    }
    out.push(json!({ "role": "user", "content": req.user }));
    out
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

/// Build a reqwest client with sane timeouts. Connect fast. A long generation
/// may stream for many minutes, so time out only when the provider goes
/// silent, not on the total length of the response.
/// Cross-origin redirects are refused so a provider cannot bounce a bearer token.
pub fn client() -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(Duration::from_secs(180))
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
/// the next byte (or the 180s idle timeout) before taking effect (F-03).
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
                // SystemOne decision models cannot serve /api/chat, including
                // when they are the most recently pulled Ollama models.
                if name.split(':').next() == Some("tev1") { continue; }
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
        "messages": chat_messages(req)
    })
}

/// Network chunks are not UTF-8 frames. Hold an incomplete codepoint until the
/// next chunk instead of inserting U+FFFD at every split.
struct ByteBuf {
    text: String,
    pending: Vec<u8>,
}

impl ByteBuf {
    fn new() -> Self {
        Self { text: String::new(), pending: Vec::new() }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.pending.extend_from_slice(chunk);
        loop {
            if self.pending.is_empty() {
                return;
            }
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    self.text.push_str(text);
                    self.pending.clear();
                    return;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if valid > 0 {
                        let text = std::str::from_utf8(&self.pending[..valid]).unwrap_or("");
                        self.text.push_str(text);
                        self.pending.drain(..valid);
                    }
                    match err.error_len() {
                        None => return,
                        Some(len) => {
                            self.text.push('\u{FFFD}');
                            let drop_n = len.max(1).min(self.pending.len().max(1));
                            if drop_n > self.pending.len() {
                                self.pending.clear();
                                return;
                            }
                            self.pending.drain(..drop_n);
                        }
                    }
                }
            }
        }
    }

    fn drain_lines(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(pos) = self.text.find('\n') {
            let line: String = self.text.drain(..=pos).collect();
            let line = line.trim();
            if !line.is_empty() {
                lines.push(line.to_string());
            }
        }
        lines
    }

    /// Bytes left after the stream ends, including a final record with no newline.
    fn finish_line(&mut self) -> Option<String> {
        if !self.pending.is_empty() {
            self.text.push('\u{FFFD}');
            self.pending.clear();
        }
        let rest = std::mem::take(&mut self.text);
        let rest = rest.trim();
        if rest.is_empty() { None } else { Some(rest.to_string()) }
    }
}

struct OllamaAcc {
    content: String,
    tokens_in: Option<i64>,
    tokens_out: Option<i64>,
    saw_done: bool,
    incomplete_finish: bool,
}

fn apply_ollama_value(acc: &mut OllamaAcc, v: &Value, on_token: &mut impl FnMut(&str)) -> Result<(), LlmError> {
    if let Some(delta) = v.pointer("/message/content").and_then(|c| c.as_str()) {
        if !delta.is_empty() {
            acc.content.push_str(delta);
            on_token(delta);
        }
    }
    if ollama_done(v) {
        acc.saw_done = true;
        if v.get("done_reason").and_then(Value::as_str).is_some_and(|reason| reason != "stop") {
            acc.incomplete_finish = true;
        }
        acc.tokens_in = v.get("prompt_eval_count").and_then(|x| x.as_i64());
        acc.tokens_out = v.get("eval_count").and_then(|x| x.as_i64());
    }
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return Err(LlmError::Parse(err.to_string()));
    }
    Ok(())
}

fn apply_ollama_line(acc: &mut OllamaAcc, line: &str, on_token: &mut impl FnMut(&str)) -> Result<(), LlmError> {
    let v: Value = serde_json::from_str(line).map_err(|e| LlmError::Parse(e.to_string()))?;
    apply_ollama_value(acc, &v, on_token)
}

/// A trailing fragment that is not a full JSON value is an incomplete frame,
/// not a hard provider error. A complete object is applied, including `error`.
fn apply_trailing_ollama(acc: &mut OllamaAcc, line: &str, on_token: &mut impl FnMut(&str)) -> Result<(), LlmError> {
    match serde_json::from_str::<Value>(line) {
        Ok(v) => apply_ollama_value(acc, &v, on_token),
        Err(_) => Ok(()),
    }
}

fn mistral_temperature_retryable(status: u16, body: &str) -> bool {
    if status != 400 {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    value.get("code").and_then(Value::as_str) == Some("3051")
        && value.get("message").and_then(Value::as_str)
            == Some("temperature is controlled by reasoning_effort for this model; omit it or use 1.0.")
}

fn openai_content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

struct OpenAiAcc {
    content: String,
    tokens_in: Option<i64>,
    tokens_out: Option<i64>,
    saw_terminal: bool,
    hit_length_limit: bool,
}

fn apply_openai_line(acc: &mut OpenAiAcc, line: &str, on_token: &mut impl FnMut(&str)) -> Result<(), LlmError> {
    let Some(data) = line.trim().strip_prefix("data:") else { return Ok(()) };
    let data = data.trim();
    if data == "[DONE]" {
        acc.saw_terminal = true;
        return Ok(());
    }
    let Ok(v) = serde_json::from_str::<Value>(data) else {
        // A malformed data frame may have lost content; a later DONE must not
        // promote the result to complete.
        acc.hit_length_limit = true;
        return Ok(());
    };
    if let Some(delta) = v.pointer("/choices/0/delta/content").map(openai_content_text) {
        if !delta.is_empty() {
            acc.content.push_str(&delta);
            on_token(&delta);
        }
    }
    if let Some(reason) = openai_finish_reason(&v) {
        if reason == "stop" {
            acc.saw_terminal = true;
        } else {
            // length, filtering, tool requests and unknown termination reasons
            // are not a complete text answer for Spark.
            acc.hit_length_limit = true;
        }
    }
    if let Some(usage) = v.get("usage") {
        acc.tokens_in = usage.get("prompt_tokens").and_then(|x| x.as_i64());
        acc.tokens_out = usage.get("completion_tokens").and_then(|x| x.as_i64());
    }
    if let Some(err) = v.pointer("/error/message").and_then(|e| e.as_str()) {
        return Err(LlmError::Parse(err.to_string()));
    }
    Ok(())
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
    let mut raw = ByteBuf::new();
    let mut acc = OllamaAcc { content: String::new(), tokens_in: None, tokens_out: None, saw_done: false, incomplete_finish: false };
    while let Some(chunk) = next_chunk(&mut stream, &cancel).await? {
        let bytes = chunk.map_err(|e| LlmError::Network(network_error(&e)))?;
        raw.push(&bytes);
        for line in raw.drain_lines() {
            apply_ollama_line(&mut acc, &line, &mut on_token)?;
        }
    }
    if let Some(line) = raw.finish_line() {
        apply_trailing_ollama(&mut acc, &line, &mut on_token)?;
    }
    Ok(ChatOutcome {
        content: acc.content,
        tokens_in: acc.tokens_in,
        tokens_out: acc.tokens_out,
        truncated: !acc.saw_done || acc.incomplete_finish,
    })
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
        "messages": chat_messages(req)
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
    let http = client()?;
    let mut body = openai_body(req);
    let mut retried = false;
    let resp = loop {
        let mut rb = http.post(&url).json(&body);
        if let Some(k) = api_key.filter(|k| !k.is_empty()) {
            rb = rb.bearer_auth(k);
        }
        let resp = await_cancellable(rb.send(), &cancel).await?;
        if resp.status().is_success() {
            break resp;
        }
        let status = resp.status().as_u16();
        let response_body = resp.text().await.unwrap_or_default();
        if !retried && mistral_temperature_retryable(status, &response_body) {
            retried = true;
            body.as_object_mut().and_then(|object| object.remove("temperature"));
            continue;
        }
        return Err(LlmError::Http { status, body: response_body });
    };
    let mut stream = resp.bytes_stream();
    let mut raw = ByteBuf::new();
    let mut acc = OpenAiAcc {
        content: String::new(),
        tokens_in: None,
        tokens_out: None,
        saw_terminal: false,
        hit_length_limit: false,
    };
    while let Some(chunk) = next_chunk(&mut stream, &cancel).await? {
        let bytes = chunk.map_err(|e| LlmError::Network(network_error(&e)))?;
        raw.push(&bytes);
        for line in raw.drain_lines() {
            apply_openai_line(&mut acc, &line, &mut on_token)?;
        }
    }
    if let Some(line) = raw.finish_line() {
        // Same rule as a mid-stream line: ignore a partial SSE frame, surface
        // a complete provider error object.
        apply_openai_line(&mut acc, &line, &mut on_token)?;
    }
    Ok(ChatOutcome {
        content: acc.content,
        tokens_in: acc.tokens_in,
        tokens_out: acc.tokens_out,
        truncated: openai_is_truncated(acc.saw_terminal, acc.hit_length_limit),
    })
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
        ChatRequest { system: "sys".into(), history: Vec::new(), user: "hello".into(), model: "qwen3.5:0.8b".into(), temperature: 0.3 }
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
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hit = std::sync::Arc::new(AtomicBool::new(false));
        let evil = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_addr = evil.local_addr().unwrap();
        let hop = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hop_addr = hop.local_addr().unwrap();
        let hit_flag = hit.clone();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = evil.accept().await {
                hit_flag.store(true, Ordering::Relaxed);
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
            }
        });
        tokio::spawn(async move {
            let (mut socket, _) = hop.accept().await.unwrap();
            let mut buf = [0u8; 1024];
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
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(!hit.load(Ordering::Relaxed), "the redirect target must not be contacted");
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
        assert!((b["temperature"].as_f64().unwrap() - 0.3).abs() < 1e-6);
        assert_eq!(b["messages"][0]["role"], "system");
        assert!(b.get("think").is_none());
    }

    #[test]
    fn mistral_reasoning_temperature_rejection_is_exactly_scoped() {
        let body = r#"{"object":"error","message":"temperature is controlled by reasoning_effort for this model; omit it or use 1.0.","type":"invalid_request_invalid_args","param":null,"code":"3051","raw_status_code":400}"#;
        // Wished-for adapter contract: only this provider rejection is retryable.
        assert!(mistral_temperature_retryable(400, body));
        assert!(!mistral_temperature_retryable(401, body));
        assert!(!mistral_temperature_retryable(
            400,
            r#"{"code":"3051","message":"different error"}"#
        ));
        assert!(!mistral_temperature_retryable(400, "not json"));
    }

    #[tokio::test]
    async fn mistral_temperature_rejection_retries_once_without_temperature_and_streams_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let captured = bodies.clone();
        tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0, "client closed before sending complete headers");
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                while bytes.len() < header_end + content_length {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0, "client closed before sending complete body");
                    bytes.extend_from_slice(&buf[..n]);
                }
                let body: Value =
                    serde_json::from_slice(&bytes[header_end..header_end + content_length])
                        .unwrap();
                captured.lock().await.push(body);
                let (status, response_body) = if attempt == 0 {
                    ("400 Bad Request", r#"{"object":"error","message":"temperature is controlled by reasoning_effort for this model; omit it or use 1.0.","type":"invalid_request_invalid_args","param":null,"code":"3051","raw_status_code":400}"#.to_string())
                } else {
                    ("200 OK", concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"private reasoning\"}]}]},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\" still private\"}]},{\"type\":\"text\",\"text\":\"OK\"}]},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
                        "data: [DONE]\n\n"
                    ).to_string())
                };
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", response_body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });

        let mut request = req();
        request.model = "mistral-5-0-flash".into();
        let mut streamed = String::new();
        let out = openai_chat(
            &format!("http://{addr}/v1"),
            None,
            &request,
            |delta| streamed.push_str(delta),
            || false,
        )
        .await
        .unwrap();
        assert_eq!(out.content, "OK");
        assert_eq!(streamed, "OK");
        assert!(!out.content.contains("private reasoning"));
        assert!(!out.truncated);
        assert_eq!(out.tokens_in, Some(7));
        assert_eq!(out.tokens_out, Some(3));

        let bodies = bodies.lock().await;
        assert_eq!(bodies.len(), 2, "exactly one retry is allowed");
        assert!((bodies[0]["temperature"].as_f64().unwrap() - 0.3).abs() < 1e-6);
        assert!(
            bodies[1].get("temperature").is_none(),
            "retry must omit temperature: {}",
            bodies[1]
        );
        assert_eq!(bodies[0]["messages"], bodies[1]["messages"]);
        assert_eq!(bodies[0]["model"], bodies[1]["model"]);
    }

    async fn serve_http_sequence(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<tokio::sync::Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let captured = bodies.clone();
        let handle = tokio::spawn(async move {
            for (status, response_body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0, "client closed before sending complete headers");
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                while bytes.len() < header_end + content_length {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0, "client closed before sending complete body");
                    bytes.extend_from_slice(&buf[..n]);
                }
                let body: Value =
                    serde_json::from_slice(&bytes[header_end..header_end + content_length])
                        .unwrap();
                captured.lock().await.push(body);
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", response_body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        (addr, bodies, handle)
    }

    #[tokio::test]
    async fn unrelated_http_400_is_not_retried() {
        let body = r#"{"object":"error","message":"invalid model","type":"invalid_request_error","code":"other"}"#;
        let (addr, bodies, server) = serve_http_sequence(vec![("400 Bad Request", body)]).await;
        let err =
            match openai_chat(&format!("http://{addr}/v1"), None, &req(), |_| {}, || false).await {
                Ok(_) => panic!("unrelated HTTP 400 must not succeed"),
                Err(err) => err,
            };
        assert!(matches!(err, LlmError::Http { status: 400, .. }));
        assert_eq!(bodies.lock().await.len(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn mistral_temperature_rejection_is_retried_at_most_once() {
        let body = r#"{"object":"error","message":"temperature is controlled by reasoning_effort for this model; omit it or use 1.0.","type":"invalid_request_invalid_args","param":null,"code":"3051","raw_status_code":400}"#;
        let (addr, bodies, server) =
            serve_http_sequence(vec![("400 Bad Request", body), ("400 Bad Request", body)]).await;
        let err =
            match openai_chat(&format!("http://{addr}/v1"), None, &req(), |_| {}, || false).await {
                Ok(_) => panic!("repeated Mistral temperature rejection must not succeed"),
                Err(err) => err,
            };
        assert!(matches!(err, LlmError::Http { status: 400, .. }));
        let bodies = bodies.lock().await;
        assert_eq!(bodies.len(), 2);
        assert!((bodies[0]["temperature"].as_f64().unwrap() - 0.3).abs() < 1e-6);
        assert!(bodies[1].get("temperature").is_none());
        drop(bodies);
        server.await.unwrap();
    }

    #[test]
    fn mistral_structured_content_emits_answer_text_only() {
        let thinking =
            json!({"type":"thinking","thinking":[{"type":"text","text":"private reasoning"}]});
        let answer = json!({"type":"text","text":"OK"});
        let emitted = openai_content_text(&json!([thinking, answer]));
        assert_eq!(emitted, "OK");
    }

    #[test]
    fn base_url_trailing_slash_trimmed() {
        assert_eq!(trim_base("http://x:11434/"), "http://x:11434");
        assert_eq!(trim_base("http://x:11434"), "http://x:11434");
    }

    #[test]
    fn split_utf8_codepoint_is_not_replaced() {
        let mut buf = ByteBuf::new();
        let encoded = "你".as_bytes();
        assert_eq!(encoded.len(), 3);
        buf.push(&encoded[..1]);
        assert!(buf.text.is_empty(), "an incomplete codepoint must stay buffered, got {:?}", buf.text);
        assert!(!buf.text.contains('\u{FFFD}'));
        buf.push(&encoded[1..]);
        buf.push(b"\n");
        let lines = buf.drain_lines();
        assert_eq!(lines, vec!["你".to_string()]);
    }

    #[test]
    fn final_record_without_newline_is_retained() {
        let mut buf = ByteBuf::new();
        buf.push(br#"{"message":{"content":"tail"},"done":true}"#);
        assert!(buf.drain_lines().is_empty());
        assert_eq!(
            buf.finish_line().as_deref(),
            Some(r#"{"message":{"content":"tail"},"done":true}"#)
        );
    }

    async fn serve_exact(body: &'static [u8]) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn ollama_keeps_final_object_when_the_stream_has_no_newline() {
        let body = r#"{"message":{"content":"你"},"done":true,"prompt_eval_count":3,"eval_count":1}"#;
        let addr = serve_exact(body.as_bytes()).await;
        let out = ollama_chat(&format!("http://{addr}"), &req(), |_| {}, || false).await.unwrap();
        assert_eq!(out.content, "你");
        assert!(!out.truncated, "done:true on the final object is a complete generation");
        assert_eq!(out.tokens_in, Some(3));
        assert_eq!(out.tokens_out, Some(1));
    }

    #[tokio::test]
    async fn ollama_length_limit_is_not_complete_even_with_done() {
        let body = br#"{"message":{"content":"partial"},"done":true,"done_reason":"length"}"#;
        let addr = serve_exact(body).await;
        let out = ollama_chat(&format!("http://{addr}"), &req(), |_| {}, || false).await.unwrap();
        assert_eq!(out.content, "partial");
        assert!(out.truncated);
    }

    #[tokio::test]
    async fn openai_non_stop_finish_is_not_complete_even_with_done() {
        let body = b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"content_filter\"}]}\n\ndata: [DONE]\n\n";
        let out = openai_fixture(body).await;
        assert!(out.truncated);
    }

    #[tokio::test]
    async fn openai_malformed_frame_cannot_be_hidden_by_done() {
        let body = b"data: {broken}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"tail\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let out = openai_fixture(body).await;
        assert!(out.truncated);
    }

    #[tokio::test]
    async fn openai_keeps_final_sse_event_when_the_stream_has_no_newline() {
        let body = r#"data: {"choices":[{"delta":{"content":"你"},"finish_reason":"stop"}]}"#;
        let addr = serve_exact(body.as_bytes()).await;
        let out = openai_chat(&format!("http://{addr}/v1"), None, &req(), |_| {}, || false).await.unwrap();
        assert_eq!(out.content, "你");
        assert!(!out.truncated);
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
            history: Vec::new(),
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
            input_sha256: Some(crate::prompts::input_hash(&req.user)),
            source_revision: Some(idea.updated_at.clone()),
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
        let r = ChatRequest { system: "You are terse.".into(), history: Vec::new(), user: "Reply with exactly: OK".into(), model, temperature: 0.0 };
        let mut got = String::new();
        let out = ollama_chat("http://127.0.0.1:11434", &r, |t| got.push_str(t), || false).await.expect("chat");
        assert!(!out.content.is_empty());
        assert_eq!(got, out.content, "streamed tokens must equal final content");
        println!("live ollama content: {:?} tokens_in={:?} out={:?}", out.content, out.tokens_in, out.tokens_out);
    }
}
