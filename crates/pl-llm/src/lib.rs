//! Talking to a local model over the **Responses API**, and getting JSON out of
//! it that is safe to act on.
//!
//! Three decisions worth their weight:
//!
//! 1. **The Responses API, not chat completions.** One request shape carries
//!    text *and* images *and* a JSON schema, and it is what llama.cpp, Ollama,
//!    LM Studio and vLLM all expose (or will). Chat completions would mean
//!    hand-rolling structured-output enforcement per server.
//! 2. **The client returns text, never a parsed answer.** [`Llm::complete`] is
//!    the whole trait. Schema enforcement, parsing, and what to do when a model
//!    disobeys belong to the caller, because "disobeyed" is information the
//!    diagnosis needs (`warnings`), not an exception to swallow.
//! 3. **N samples, and the disagreement is the answer's error bar.** A single
//!    greedy verdict from a VLM about a photograph is a coin flip wearing a lab
//!    coat. [`sample`] draws N independent verdicts; `pl_diagnose` aggregates
//!    them and reports agreement. One sample is allowed but is labelled
//!    unmeasured, never confident.

use pl_config::Llm as LlmConfig;
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;
use thiserror::Error;

/// Anything that stopped a model from answering.
#[derive(Debug, Error)]
pub enum Error {
    /// The server refused the connection or the TLS handshake.
    #[error("llm {url}: {reason}")]
    Unreachable {
        /// URL tried.
        url: String,
        /// Transport detail.
        reason: String,
    },
    /// A non-2xx answer. The body is included: with local servers it says
    /// something specific, like "model not loaded" or "json_schema unsupported".
    #[error("llm returned {status} for {url}: {body}")]
    Status {
        /// HTTP status.
        status: u16,
        /// URL tried.
        url: String,
        /// Trimmed body.
        body: String,
    },
    /// The request took longer than `llm.timeout_secs`.
    #[error(
        "llm {url} timed out after {secs}s (raise llm.timeout_secs if the model is large and cold)"
    )]
    Timeout {
        /// URL tried.
        url: String,
        /// The configured limit.
        secs: u64,
    },
    /// 200 OK with nothing readable in it.
    #[error("llm reply carried no text; top-level keys: {keys}")]
    NoText {
        /// The keys that *were* there, so the mismatch is obvious.
        keys: String,
    },
    /// The answer hit the token cap before it was finished.
    #[error("the answer was cut off at {cap} tokens, {thought} of them spent thinking; raise the longest answer in Settings")]
    CutOff {
        /// `max_output_tokens` as it was sent.
        cap: u32,
        /// Tokens the model spent on reasoning rather than the answer.
        thought: u64,
    },
    /// The reply was not valid JSON at all, or the server is speaking a
    /// different API than configured.
    #[error("llm reply was not usable JSON: {detail}")]
    NotJson {
        /// Start of the reply.
        detail: String,
    },
}

/// A model endpoint you can ask a question of.
///
/// Object-safe by design: `complete` takes a `&self` and owned JSON, so a
/// handler can hold `Box<dyn Llm>` and a test can hold a scripted double without
/// monomorphizing the whole web layer.
pub trait Llm: Send + Sync {
    /// POST a Responses-API request body and return the assistant's text.
    fn complete<'a>(
        &'a self,
        body: &'a Value,
    ) -> impl std::future::Future<Output = Result<String, Error>> + Send;

    /// Which model this is, for the report footer.
    fn model(&self) -> &str {
        "unknown"
    }
}

/// A borrow of a model is still a model, so a handler can own the client and a
/// test can pass one by reference.
impl<L: Llm + ?Sized> Llm for &L {
    async fn complete(&self, body: &Value) -> Result<String, Error> {
        (**self).complete(body).await
    }

    fn model(&self) -> &str {
        (**self).model()
    }
}

/// The real client.
#[derive(Clone)]
pub struct ResponsesApi {
    http: reqwest::Client,
    cfg: LlmConfig,
}

impl fmt::Debug for ResponsesApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the key, not even in a debug log someone pastes into an
        // issue.
        f.debug_struct("ResponsesApi")
            .field("url", &self.cfg.responses_url())
            .field("model", &self.cfg.model)
            .field("key", &self.cfg.api_key.as_ref().map(|_| "***"))
            .finish()
    }
}

impl ResponsesApi {
    /// Build a client for one configured endpoint.
    #[must_use]
    pub fn new(cfg: LlmConfig) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(cfg.timeout_secs))
                .build()
                .unwrap_or_default(),
            cfg,
        }
    }

    /// Build on a shared HTTP client, so a service that rebuilds its config on
    /// every settings save does not also rebuild the connection pool.
    ///
    /// The shared client's own timeout wins if it is shorter than
    /// `cfg.timeout_secs`, which is why the web service builds one with a
    /// generous timeout and lets per-request config stay advisory.
    #[must_use]
    pub fn with_client(cfg: LlmConfig, http: reqwest::Client) -> Self {
        Self { http, cfg }
    }

    /// The config in use, with the key redacted by the caller's judgement.
    #[must_use]
    pub fn config(&self) -> &LlmConfig {
        &self.cfg
    }
}

impl Llm for ResponsesApi {
    async fn complete(&self, body: &Value) -> Result<String, Error> {
        let url = self.cfg.responses_url();
        let mut req = self.http.post(&url).json(body);
        if let Some(key) = self.cfg.api_key.as_deref() {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                Error::Timeout {
                    url: url.clone(),
                    secs: self.cfg.timeout_secs,
                }
            } else {
                Error::Unreachable {
                    url: url.clone(),
                    reason: e.to_string(),
                }
            }
        })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| Error::Unreachable {
            url: url.clone(),
            reason: e.to_string(),
        })?;
        if !status.is_success() {
            return Err(Error::Status {
                status: status.as_u16(),
                url,
                body: trim(&text),
            });
        }
        let reply: Value = serde_json::from_str(&text).map_err(|e| Error::NotJson {
            detail: format!("{e}: {}", trim(&text)),
        })?;
        // A server that answers 200 with `{"error": ...}` in the body is common
        // enough with proxies in front of llama.cpp to be worth checking.
        // `"error": null` is the documented shape of a reply with no error.
        if let Some(err) = reply.get("error").filter(|e| !e.is_null()) {
            return Err(Error::Status {
                status: 200,
                url,
                body: trim(&err.to_string()),
            });
        }
        // An answer cut off at the token cap is half a JSON object at best, and
        // with a model that thinks first, nothing at all.
        if reply
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
            == Some("max_output_tokens")
        {
            let thought = reply
                .pointer("/usage/output_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            return Err(Error::CutOff {
                cap: self.cfg.max_output_tokens,
                thought,
            });
        }
        extract_text(&reply).ok_or_else(|| Error::NoText {
            keys: keys_of(&reply),
        })
    }

    fn model(&self) -> &str {
        &self.cfg.model
    }
}

/// What a scripted model does on one call.
#[derive(Debug, Clone)]
pub enum Reply {
    /// Answer with this text.
    Text(String),
    /// Fail as if the server were unreachable, with this reason.
    Fail(String),
}

/// A model that replays canned answers, so the whole pipeline is testable
/// without a GPU. Requests are recorded for assertions.
#[derive(Debug, Default, Clone)]
pub struct Scripted {
    /// Replies to hand back, in order; the last one repeats.
    pub replies: Vec<Reply>,
    /// Bodies actually sent.
    pub sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    /// What [`Llm::model`] reports.
    pub model: String,
}

impl Scripted {
    /// A script that answers `texts` in order.
    #[must_use]
    pub fn answering<I, S>(texts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            replies: texts.into_iter().map(|t| Reply::Text(t.into())).collect(),
            sent: std::sync::Arc::default(),
            model: "scripted".into(),
        }
    }

    /// A script whose `index`th call fails, leaving the others to answer.
    #[must_use]
    pub fn failing_at(index: usize, reason: &str) -> Self {
        let mut replies = vec![Reply::Text("{}".into()); index + 1];
        replies[index] = Reply::Fail(reason.into());
        Self {
            replies,
            ..Default::default()
        }
    }

    /// The bodies sent so far, oldest first.
    #[must_use]
    pub fn requests(&self) -> Vec<Value> {
        let guard = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clone()
    }
}

impl Llm for Scripted {
    async fn complete(&self, body: &Value) -> Result<String, Error> {
        let idx = {
            let mut guard = self
                .sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push(body.clone());
            guard.len() - 1
        };
        match self.replies.get(idx).or_else(|| self.replies.last()) {
            Some(Reply::Text(t)) => Ok(t.clone()),
            Some(Reply::Fail(r)) => Err(Error::Unreachable {
                url: "scripted://fail".into(),
                reason: r.clone(),
            }),
            None => Err(Error::NoText {
                keys: "scripted is out of replies".into(),
            }),
        }
    }

    fn model(&self) -> &str {
        &self.model
    }
}

/// Draw `n` independent verdicts. Failures are returned, not swallowed: a
/// diagnosis built on 2 of 3 samples must say so, or the agreement number is a
/// lie about a different quantity.
pub async fn sample<C: Llm + ?Sized>(
    client: &C,
    body: &Value,
    n: usize,
) -> Vec<Result<String, Error>> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n.max(1) {
        out.push(client.complete(body).await);
    }
    out
}

/// Build a Responses-API request body.
///
/// `instructions` is the system prompt; `input` is one user turn of text plus
/// images. `schema` is only sent when `json_schema` is on — several local
/// servers reject an unknown `text.format` outright, which is why it is a
/// switch and not an assumption.
#[must_use]
pub fn request(
    cfg: &LlmConfig,
    instructions: &str,
    user_text: &str,
    images: &[(String, String)],
    schema: Option<&Value>,
) -> Value {
    let mut content = vec![json!({"type": "input_text", "text": user_text})];
    if cfg.send_images {
        for (media_type, b64) in images {
            content.push(json!({
                "type": "input_image",
                // The Responses API takes the URL as a string; chat
                // completions wants a nested object. This is the former.
                "image_url": format!("data:{media_type};base64,{b64}"),
                "detail": "high",
            }));
        }
    }
    let mut body = json!({
        "model": cfg.model,
        "instructions": instructions,
        "input": [{"role": "user", "content": content}],
        "temperature": cfg.temperature,
        "max_output_tokens": cfg.max_output_tokens,
        // Do not persist the exchange on the provider: these are photographs of
        // a workshop and a list of a user's files.
        "store": false,
        "stream": false,
    });
    if let Some(schema) = schema.filter(|_| cfg.json_schema) {
        body["text"] = json!({
            "format": {
                "type": "json_schema",
                "name": "diagnosis",
                "strict": true,
                "schema": schema,
            }
        });
    }
    body
}

/// Ask an arbitrary endpoint which models it offers, without a saved client.
///
/// This is what the settings page's "test connection" button calls: it has a base
/// URL and maybe a key, and it needs an answer *before* anything is persisted.
/// `/v1/models` is used rather than a completion because it is free, instant, and
/// distinguishes "wrong host" from "host is up but does not have that model" —
/// the failure that otherwise costs a whole diagnosis to discover.
pub async fn probe(base_url: &str, api_key: Option<&str>) -> Result<Vec<String>, Error> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| Error::Unreachable {
            url: base_url.to_string(),
            reason: e.to_string(),
        })?;
    probe_with(&client, base_url, api_key).await
}

/// [`probe`] with a shared client.
pub async fn probe_with(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<String>, Error> {
    let cfg = LlmConfig {
        base_url: base_url.to_string(),
        model: String::new(),
        api_key: None,
        api_key_env: None,
        temperature: 0.0,
        samples: 1,
        max_output_tokens: 1,
        timeout_secs: 15,
        json_schema: true,
        send_images: true,
        notes: None,
    };
    let url = cfg.models_url();
    let mut req = client.get(&url);
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.map_err(|e| Error::Unreachable {
        url: url.clone(),
        reason: e.to_string(),
    })?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| Error::Unreachable {
        url: url.clone(),
        reason: e.to_string(),
    })?;
    if !status.is_success() {
        return Err(Error::Status {
            status: status.as_u16(),
            url,
            body: trim(&body),
        });
    }
    let parsed: Value = serde_json::from_str(&body).map_err(|e| Error::NotJson {
        detail: format!("{e}: {}", trim(&body)),
    })?;
    let mut ids: Vec<String> = parsed
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| parsed.get("models").and_then(Value::as_array))
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    m.get("id")
                        .and_then(Value::as_str)
                        .or_else(|| m.as_str())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// Whether `model` is offered by an endpoint that answered.
#[must_use]
pub fn offers(models: &[String], model: &str) -> bool {
    let want = model.trim();
    models.iter().any(|m| {
        m == want
            // Ollama tags (`qwen2.5-vl:7b`) and llama.cpp basenames
            // (`qwen2.5-vl-7b-instruct-q4`) refer to the same thing.
            || m.trim_end_matches(":latest") == want
            || m.replace(':', "-") == want.replace(':', "-")
            || want.split(':').next().is_some_and(|base| m.starts_with(base))
    })
}

/// Pull the assistant's text out of a Responses-API reply.
///
/// Written defensively because the shape varies by server: `output_text` is the
/// documented shortcut, `output[].content[].output_text` is the general form,
/// and servers that were really chat-completions underneath put it in
/// `choices[].message.content`. Taking the first non-empty of those is worth
/// more than holding the line on a spec nobody implements identically.
#[must_use]
pub fn extract_text(reply: &Value) -> Option<String> {
    if let Some(s) = reply.get("output_text").and_then(Value::as_str) {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let mut parts = Vec::new();
    if let Some(items) = reply.get("output").and_then(Value::as_array) {
        for item in items {
            match item.get("content") {
                Some(Value::Array(blocks)) => {
                    for b in blocks {
                        for key in ["output_text", "text"] {
                            if let Some(s) = b.get(key).and_then(Value::as_str) {
                                if !s.trim().is_empty() {
                                    parts.push(s.trim().to_string());
                                }
                            }
                        }
                    }
                }
                // Some servers emit a plain string content.
                Some(Value::String(s)) if !s.trim().is_empty() => parts.push(s.trim().to_string()),
                _ => {}
            }
        }
    }
    if !parts.is_empty() {
        return Some(parts.join("\n"));
    }
    // Chat-completions shapes, last, so a real Responses reply always wins.
    if let Some(s) = reply
        .pointer("/choices/0/message/content")
        .or_else(|| reply.pointer("/choices/0/text"))
        .and_then(Value::as_str)
    {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(s) = reply.get("response").and_then(Value::as_str) {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    None
}

/// Top-level keys, for a "what did I actually get" error message.
fn keys_of(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut ks: Vec<&String> = map.keys().collect();
            ks.sort_unstable();
            ks.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        }
        Value::Array(_) => "<array>".to_string(),
        _ => "<not an object>".to_string(),
    }
}

/// Parse JSON out of whatever a model returned.
///
/// Handles the three things local models do: wrap in a ``` fence, prefix with
/// "Sure, here you go:", and append a closing commentary. The rule is to take
/// the first *balanced* `{...}` — a regex cannot do it, and taking
/// first-`{`-to-last-`}` breaks the moment a model emits two objects.
pub fn parse_json(text: &str) -> Result<Value, Error> {
    let stripped = strip_fences(text);
    if let Ok(v) = serde_json::from_str::<Value>(stripped.trim()) {
        return Ok(v);
    }
    let bytes = stripped.as_bytes();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'{' | b'[' if !in_string => {
                if start.is_none() && b == &b'{' {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' | b']' if !in_string => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(s) = start {
                        if let Ok(v) = serde_json::from_str::<Value>(&stripped[s..=i]) {
                            return Ok(v);
                        }
                        start = None;
                    }
                }
            }
            _ => {}
        }
    }
    Err(Error::NotJson {
        detail: trim(stripped),
    })
}

/// Remove markdown code fences and the surrounding chatter they hide in.
fn strip_fences(text: &str) -> &str {
    let t = text.trim();
    let Some(open) = t.find("```") else {
        return t;
    };
    let after = &t[open + 3..];
    // Skip the language tag line, if any.
    let body = match after.find('\n') {
        Some(nl) => &after[nl + 1..],
        None => after,
    };
    match body.rfind("```") {
        Some(end) => body[..end].trim(),
        None => body.trim(),
    }
}

fn trim(body: &str) -> String {
    let flat: String = body.chars().take(400).collect();
    flat.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> LlmConfig {
        LlmConfig {
            base_url: "http://10.0.0.9:8000/v1".into(),
            model: "qwen2.5-vl".into(),
            api_key: Some("sk-test".into()),
            api_key_env: None,
            temperature: 0.6,
            samples: 3,
            max_output_tokens: 2000,
            timeout_secs: 180,
            json_schema: true,
            send_images: true,
            notes: None,
        }
    }

    #[test]
    fn the_request_body_is_the_responses_shape() {
        let body = request(
            &cfg(),
            "You are a print debugger.",
            "here are the numbers",
            &[("image/jpeg".into(), "AAEC".into())],
            Some(&json!({"type": "object"})),
        );
        assert_eq!(body["model"], "qwen2.5-vl");
        assert_eq!(body["instructions"], "You are a print debugger.");
        assert_eq!(body["store"], false, "photos must not be retained");
        assert_eq!(body["stream"], false);
        assert_eq!(body["max_output_tokens"], 2000);
        assert_eq!(body["text"]["format"]["type"], "json_schema");
        let content = body["input"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "text then image");
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(
            content[1]["image_url"], "data:image/jpeg;base64,AAEC",
            "a string URL, not chat completions' nested object"
        );
    }

    #[test]
    fn images_and_schema_are_both_switchable() {
        let mut c = cfg();
        c.send_images = false;
        let body = request(&c, "i", "t", &[("image/png".into(), "AAA".into())], None);
        assert_eq!(body["input"][0]["content"].as_array().unwrap().len(), 1);
        assert!(body.get("text").is_none());

        c.send_images = true;
        let body = request(&c, "i", "t", &[], Some(&json!({"type": "object"})));
        assert_eq!(
            body["text"]["format"]["type"], "json_schema",
            "turning images off must not turn structured output off too"
        );
        let mut d = cfg();
        d.json_schema = false;
        let body = request(&d, "i", "t", &[], Some(&json!({"type": "object"})));
        assert!(
            body.get("text").is_none(),
            "a server that rejects json_schema must still be reachable"
        );
    }

    #[test]
    fn every_shape_of_reply_is_understood() {
        let cases = [
            (json!({"output_text": "  hello  "}), "hello"),
            (
                json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "a"}, {"type": "output_text", "text": "b"}]}]}),
                "a\nb",
            ),
            (json!({"output": [{"content": "plain"}]}), "plain"),
            (
                json!({"choices": [{"message": {"content": "{\"x\":1}"}}]}),
                "{\"x\":1}",
            ),
            (json!({"response": "legacy"}), "legacy"),
        ];
        for (reply, want) in cases {
            assert_eq!(extract_text(&reply).as_deref(), Some(want), "{reply}");
        }
        assert!(extract_text(&json!({"output": []})).is_none());
        assert!(extract_text(&json!({"result": "nope"})).is_none());
        assert!(extract_text(&json!({"output_text": "   "})).is_none());
    }

    #[test]
    fn a_useless_reply_says_what_was_there_instead() {
        let err = extract_text(&json!({"foo": 1, "bar": 2})).err_or(Error::NoText {
            keys: keys_of(&json!({"foo": 1, "bar": 2})),
        });
        assert_eq!(
            err.unwrap_err().to_string(),
            "llm reply carried no text; top-level keys: bar, foo"
        );
    }

    #[test]
    fn json_survives_prose_and_fences() {
        let want = json!({"changes": [{"key": "flow", "value": 1.02}]});
        for text in [
            want.to_string(),
            format!("```json\n{}\n```", want),
            format!("```\n{}\n```\nHope that helps!", want),
            format!("Sure! Here you go:\n{}\nLet me know.", want),
            format!("prefix {} suffix", want),
        ] {
            assert_eq!(parse_json(&text).unwrap(), want, "text: {text}");
        }
    }

    #[test]
    fn braces_inside_strings_do_not_end_the_object() {
        let text = r#"{"note": "the {curly} braces are fine", "n": 2} trailing"#;
        let v = parse_json(text).unwrap();
        assert_eq!(v["note"], "the {curly} braces are fine");
        assert_eq!(v["n"], 2);
    }

    #[test]
    fn escaped_quotes_do_not_close_the_string() {
        let text = r#"{"s": "a \" } brace", "k": 1}"#;
        let v = parse_json(text).unwrap();
        assert_eq!(v["s"], "a \" } brace");
    }

    #[test]
    fn two_objects_mean_the_first_one_is_the_answer() {
        // A model that emits its scratch object then the real one must not be
        // parsed as the concatenation, which is not valid JSON.
        let v = parse_json(r#"{"a":1} {"b":2}"#).unwrap();
        assert_eq!(v["a"], 1);
    }

    #[test]
    fn a_non_json_reply_is_reported_with_its_head() {
        let err = parse_json("I cannot help with that.").unwrap_err();
        assert!(err.to_string().contains("I cannot help"), "{err}");
    }

    #[tokio::test]
    async fn the_scripted_model_records_what_it_was_asked() {
        let m = Scripted::answering(["one", "two"]);
        let replies = sample(&m, &json!({"n": 1}), 3).await;
        assert_eq!(
            replies
                .iter()
                .filter_map(|r| r.as_deref().ok())
                .collect::<Vec<_>>(),
            vec!["one", "two", "two"],
            "the last reply repeats rather than failing the run"
        );
        assert_eq!(m.requests().len(), 3);
        assert_eq!(m.requests()[0]["n"], 1);
    }

    #[tokio::test]
    async fn a_failing_sample_is_visible_not_swallowed() {
        let m = Scripted {
            replies: vec![Reply::Text("{}".into()), Reply::Fail("boom".into())],
            ..Default::default()
        };
        let replies = sample(&m, &json!({}), 2).await;
        assert!(replies[0].is_ok());
        assert!(
            replies[1].is_err(),
            "2 of 2 samples is not 2 of 2 successes"
        );
    }

    #[tokio::test]
    async fn an_unreachable_server_produces_a_readable_error() {
        // Port 1 is never listening, and the failure must be a clean error, not
        // a panic or a hang.
        let mut c = cfg();
        c.base_url = "http://127.0.0.1:1/v1".into();
        c.timeout_secs = 5;
        let api = ResponsesApi::new(c);
        let err = api.complete(&json!({})).await.unwrap_err();
        assert!(matches!(err, Error::Unreachable { .. }), "{err}");
        assert!(err.to_string().contains("127.0.0.1:1"), "{err}");
    }

    #[test]
    fn model_matching_is_forgiving_but_not_gullible() {
        let models = vec![
            "qwen2.5-vl:7b".to_string(),
            "llama3.2-vision:11b".to_string(),
            "minicpm-latest".to_string(),
        ];
        assert!(offers(&models, "qwen2.5-vl:7b"));
        assert!(offers(&models, "  qwen2.5-vl:7b  "), "whitespace");
        assert!(
            offers(&models, "qwen2.5-vl"),
            "prefix counts: users omit the tag"
        );
        assert!(offers(&models, "llama3.2-vision"), "and so here");
        assert!(!offers(&models, "gpt-4o"), "but not anything at all");
        assert!(
            !offers(&[], "qwen2.5-vl:7b"),
            "an empty list offers nothing"
        );
    }

    #[tokio::test]
    async fn probing_a_dead_endpoint_says_so_rather_than_hanging() {
        let err = probe("http://127.0.0.1:1/v1", None).await.unwrap_err();
        assert!(matches!(err, Error::Unreachable { .. }), "{err}");
        assert!(err.to_string().contains("127.0.0.1:1"), "{err}");
    }

    #[test]
    fn the_debug_line_does_not_contain_the_key() {
        let api = ResponsesApi::new(cfg());
        let text = format!("{api:?}");
        assert!(!text.contains("sk-test"), "{text}");
        assert!(text.contains("***"), "{text}");
    }

    /// Small helper so the error-message test reads as one assertion.
    trait ErrOr<T> {
        fn err_or(self, e: Error) -> Result<T, Error>;
    }
    impl<T> ErrOr<T> for Option<T> {
        fn err_or(self, e: Error) -> Result<T, Error> {
            self.map(Ok).unwrap_or(Err(e))
        }
    }
}
