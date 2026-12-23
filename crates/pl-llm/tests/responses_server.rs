//! The Responses API client against a real socket.
//!
//! The unit tests assert on the request body this crate builds; this file proves
//! a server can actually read it — that the path is joined onto a `…/v1` base,
//! that the bearer token arrives, that `store:false` is sent, and that the
//! client survives the reply shapes real servers produce (including the wrong
//! ones).

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Json, Router};
use pl_config::Llm as LlmConfig;
use pl_llm::{Llm as _, ResponsesApi};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Server {
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    /// Replies to play back in order; the last one repeats once the queue runs
    /// dry, which mirrors what `pl_llm::Scripted` does.
    replies: Arc<Mutex<std::collections::VecDeque<(StatusCode, Value)>>>,
}

impl Server {
    fn push_reply(&self, status: StatusCode, body: Value) {
        self.replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back((status, body));
    }

    fn requests(&self) -> Vec<(HeaderMap, Value)> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn next_reply(&self) -> (StatusCode, Value) {
        let mut q = self
            .replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (q.pop_front(), q.back().cloned()) {
            (Some(r), _) => r,
            (None, Some(last)) => last,
            (None, None) => (
                StatusCode::OK,
                json!({"output_text": "{\"summary\":\"ok\"}"}),
            ),
        }
    }
}

async fn responses(
    State(s): State<Server>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    s.seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((headers, body));
    let (status, reply) = s.next_reply();
    (status, Json(reply))
}

async fn models() -> Json<Value> {
    Json(json!({"object": "list", "data": [{"id": "qwen2.5-vl:7b"}]}))
}

/// Boot the mock on port 0 and hand back its base URL plus the recorder.
async fn spawn(server: Server) -> String {
    let app = Router::new()
        .route("/v1/responses", axum::routing::post(responses))
        .route("/v1/models", axum::routing::get(models))
        .with_state(server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

fn cfg(base: &str) -> LlmConfig {
    LlmConfig {
        base_url: base.into(),
        model: "qwen2.5-vl:7b".into(),
        api_key: Some("sk-abc123".into()),
        api_key_env: None,
        temperature: 0.6,
        samples: 2,
        max_output_tokens: 900,
        timeout_secs: 15,
        json_schema: true,
        send_images: true,
        notes: None,
    }
}

#[tokio::test]
async fn a_real_request_reaches_a_real_server() {
    let server = Server::default();
    let base = spawn(server.clone()).await;
    let api = ResponsesApi::new(cfg(&base));

    let body = pl_llm::request(
        &cfg(&base),
        "debug this print",
        "the numbers",
        &[("image/png".into(), "iVBORw0KGgo=".into())],
        Some(&pl_diagnose_shape()),
    );
    let text = api.complete(&body).await.expect("answered");
    assert_eq!(text, "{\"summary\":\"ok\"}");

    let seen = server.requests();
    assert_eq!(seen.len(), 1);
    let (headers, got) = &seen[0];
    assert_eq!(
        headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer sk-abc123"),
        "the key rides as a bearer token"
    );
    assert_eq!(got["model"], "qwen2.5-vl:7b");
    assert_eq!(got["instructions"], "debug this print");
    assert_eq!(got["store"], false);
    assert_eq!(got["max_output_tokens"], 900);
    assert_eq!(got["text"]["format"]["type"], "json_schema");
    let content = got["input"][0]["content"].as_array().unwrap();
    assert_eq!(
        content[1]["image_url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
}

#[tokio::test]
async fn a_server_that_rejects_the_schema_is_survivable() {
    let server = Server::default();
    server.push_reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"error": {"message": "response_format json_schema is not supported by this backend"}}),
    );
    let base = spawn(server.clone()).await;
    let api = ResponsesApi::new(cfg(&base));
    let err = api
        .complete(&pl_llm::request(
            &cfg(&base),
            "i",
            "t",
            &[],
            Some(&pl_diagnose_shape()),
        ))
        .await
        .expect_err("422 is not an answer");
    let text = err.to_string();
    assert!(text.contains("422"), "{text}");
    assert!(
        text.contains("json_schema"),
        "the body must be shown: {text}"
    );
    // The remedy is spelled in the docs; the error string says what happened.
    assert!(text.contains("/v1/responses"), "{text}");
}

#[tokio::test]
async fn a_reply_in_another_shape_is_still_read() {
    let server = Server::default();
    server.push_reply(
        StatusCode::OK,
        json!({"output": [{"type": "message", "role": "assistant", "content": [
            {"type": "output_text", "text": "{\"summary\":"},
            {"type": "output_text", "text": "\"from parts\"}"}
        ]}]}),
    );
    let base = spawn(server).await;
    let api = ResponsesApi::new(cfg(&base));
    let text = api.complete(&json!({})).await.unwrap();
    assert_eq!(text, "{\"summary\":\n\"from parts\"}");
    let parsed = pl_llm::parse_json(&text).unwrap();
    assert_eq!(
        parsed["summary"], "from parts",
        "a split reply still parses"
    );
}

#[tokio::test]
async fn a_200_that_is_an_error_in_disguise_is_reported() {
    let server = Server::default();
    server.push_reply(
        StatusCode::OK,
        json!({"error": {"message": "model not loaded"}}),
    );
    let base = spawn(server).await;
    let api = ResponsesApi::new(cfg(&base));
    let err = api.complete(&json!({})).await.unwrap_err();
    assert!(err.to_string().contains("model not loaded"), "{err}");
}

#[tokio::test]
async fn a_server_that_speaks_nothing_recognizable_says_which_keys_it_used() {
    let server = Server::default();
    server.push_reply(StatusCode::OK, json!({"generation": "oops", "details": {}}));
    let base = spawn(server).await;
    let api = ResponsesApi::new(cfg(&base));
    let err = api.complete(&json!({})).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("no text"), "{text}");
    assert!(
        text.contains("details, generation"),
        "named keys beat guessing: {text}"
    );
}

#[tokio::test]
async fn samples_are_sequential_and_each_one_is_counted() {
    let server = Server::default();
    for i in 0..3 {
        server.push_reply(
            StatusCode::OK,
            json!({"output_text": format!("{{\"n\": {i}}}")}),
        );
    }
    let base = spawn(server.clone()).await;
    let api = ResponsesApi::new(cfg(&base));
    let got = pl_llm::sample(&api, &json!({"model": "m"}), 3).await;
    let texts: Vec<String> = got.into_iter().filter_map(Result::ok).collect();
    assert_eq!(texts, vec!["{\"n\": 0}", "{\"n\": 1}", "{\"n\": 2}"]);
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn probe_lists_models_and_tells_you_if_yours_is_one_of_them() {
    let server = Server::default();
    let base = spawn(server).await;
    let models = pl_llm::probe(&base, Some("sk-abc123"))
        .await
        .expect("answers");
    assert_eq!(models, vec!["qwen2.5-vl:7b".to_string()]);
    assert!(pl_llm::offers(&models, "qwen2.5-vl:7b"));
    assert!(
        !pl_llm::offers(&models, "gpt-4o"),
        "a typo is caught here, not in a diagnosis"
    );
    // A base URL with no /v1 still reaches the same place.
    let bare = base.trim_end_matches("/v1").to_string();
    assert_eq!(pl_llm::probe(&bare, None).await.unwrap(), models);
}

#[tokio::test]
async fn the_models_endpoint_the_doctor_uses_answers() {
    let server = Server::default();
    let base = spawn(server).await;
    let client = reqwest::Client::new();
    let url = cfg(&base).models_url();
    assert!(url.ends_with("/v1/models"), "{url}");
    let got: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
    assert_eq!(got["data"][0]["id"], "qwen2.5-vl:7b");
}

/// The diagnosis schema, inlined so pl-llm's tests do not depend on
/// pl-diagnose (which depends on pl-llm).
fn pl_diagnose_shape() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary"],
        "properties": {"summary": {"type": "string"}}
    })
}

#[tokio::test]
async fn an_error_field_that_is_null_is_a_reply_with_no_error() {
    // The documented shape of a finished response, as LM Studio-like servers
    // and the one this was found on send it.
    let server = Server::default();
    server.push_reply(
        StatusCode::OK,
        json!({
            "status": "completed", "error": null, "incomplete_details": null,
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "{\"summary\":\"ok\"}"}]}],
        }),
    );
    let base = spawn(server.clone()).await;
    let api = ResponsesApi::new(cfg(&base));
    assert_eq!(
        api.complete(&json!({})).await.unwrap(),
        "{\"summary\":\"ok\"}"
    );
}

#[tokio::test]
async fn an_answer_cut_off_at_the_cap_says_so_and_names_the_way_out() {
    let server = Server::default();
    server.push_reply(
        StatusCode::OK,
        json!({
            "status": "incomplete", "error": null,
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type": "message", "content": [{"type": "output_text", "text": ""}]}],
            "usage": {"output_tokens": 900, "output_tokens_details": {"reasoning_tokens": 900}},
        }),
    );
    let base = spawn(server.clone()).await;
    let api = ResponsesApi::new(cfg(&base));
    let said = api.complete(&json!({})).await.unwrap_err().to_string();
    assert!(said.contains("cut off at 900 tokens"), "{said}");
    assert!(said.contains("900 of them spent thinking"), "{said}");
}
