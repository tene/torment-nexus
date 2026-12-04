//! Gateway tests: real HTTP through both adapters against local fake servers,
//! budget refusal, retries, and the call log.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tn_llm::mock::MockBackend;
use tn_llm::*;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config(anthropic_url: &str, openai_url: &str) -> LlmConfig {
    // SAFETY: tests in this file set the same value; nothing reads it concurrently with a different one.
    unsafe { std::env::set_var("TN_TEST_ANTHROPIC_KEY", "test-key") };
    let cfg: LlmConfig = toml::from_str(&format!(
        r#"
        [backends.anthropic]
        type = "anthropic"
        base_url = "{anthropic_url}"
        api_key_env = "TN_TEST_ANTHROPIC_KEY"

        [backends.local]
        type = "openai_compatible"
        base_url = "{openai_url}/v1"

        [models.strong]
        backend = "anthropic"
        model = "claude-opus-5-5"
        price_per_mtok = {{ input = 4.0, output = 20.0 }}
        max_output_tokens = 1000
        fallbacks = "default"

        [models.local]
        backend = "local"
        model = "my-local-model"
        price_per_mtok = {{ input = 1.0, output = 2.0 }}
        max_output_tokens = 1000

        [roles]
        player = "strong"
        location = "local"

        [budget]
        daily_usd = 10.0
        monthly_usd = 300.0
        "#
    ))
    .unwrap();
    cfg.validate().unwrap();
    cfg
}

fn fast_retries(gw: &mut Gateway) {
    gw.set_retry_policy(RetryPolicy {
        max_retries: 2,
        base_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(20),
    });
}

#[tokio::test]
async fn anthropic_call_is_sent_logged_and_costed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2026-10-21"))
        .and(header("anthropic-beta", "server-side-fallback-2026-07-01"))
        .and(body_partial_json(
            json!({"model": "claude-opus-5-5", "fallbacks": "default"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "The tavern is warm."}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1000, "output_tokens": 500}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let sink = Arc::new(MemorySink::default());
    let gw = Gateway::from_config(&config(&server.uri(), "http://unused"), sink.clone())
        .await
        .unwrap();
    let out = gw
        .complete(
            &CallContext::role("player").actor("mara"),
            &CompletionRequest::new().user("Describe the tavern."),
        )
        .await
        .unwrap();

    assert_eq!(out.response.text(), "The tavern is warm.");
    let expected = 1000.0 * 4.0 / 1e6 + 500.0 * 20.0 / 1e6;
    assert!((out.cost_usd - expected).abs() < 1e-12);
    let calls = sink.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, out.id);
    assert_eq!(calls[0].context.actor.as_deref(), Some("mara"));
    assert_eq!(
        calls[0].request["messages"][0]["content"][0]["text"],
        "Describe the tavern."
    );
    assert!((gw.spent("global", Period::Daily).unwrap() - expected).abs() < 1e-12);
}

#[tokio::test]
async fn openai_compatible_tool_call_round_trip() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"model": "my-local-model"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "my-local-model",
            "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "say", "arguments": "{\"text\":\"Welcome!\"}"}}]}}],
            "usage": {"prompt_tokens": 50, "completion_tokens": 10}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let sink = Arc::new(MemorySink::default());
    let gw = Gateway::from_config(&config("http://unused", &server.uri()), sink.clone())
        .await
        .unwrap();
    let req = CompletionRequest::new().system("You voice the innkeeper.").user("A stranger enters.").tool(ToolDef {
        name: "say".into(),
        description: "Speak aloud".into(),
        input_schema: json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
    });
    let out = gw
        .complete(&CallContext::role("location"), &req)
        .await
        .unwrap();
    assert_eq!(out.response.stop_reason, StopReason::ToolUse);
    let (_, name, input) = out.response.tool_uses().next().unwrap();
    assert_eq!((name, input["text"].as_str()), ("say", Some("Welcome!")));
    assert_eq!(sink.calls.lock().unwrap()[0].backend, "local");
}

#[tokio::test]
async fn budget_refuses_before_sending() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 10}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let sink = Arc::new(MemorySink::default());
    let gw = Gateway::from_config(&config(&server.uri(), "http://unused"), sink.clone())
        .await
        .unwrap();
    // Worst case for one call is about $0.0201 (1000 output tokens at $20/M plus input).
    gw.add_cap(Cap {
        scope: "run:test".into(),
        period: Period::Total,
        usd: 0.0202,
    })
    .unwrap();
    let ctx = CallContext::role("player").run("test");
    let req = CompletionRequest::new().user("hi");

    gw.complete(&ctx, &req).await.unwrap();
    // Actual spend was tiny, but a second worst case would exceed the cap.
    let err = gw.complete(&ctx, &req).await.unwrap_err();
    assert!(
        matches!(err, LlmError::BudgetExceeded { ref scope, .. } if scope == "run:test"),
        "{err}"
    );
    assert_eq!(
        sink.calls.lock().unwrap().len(),
        1,
        "refused call never reaches the backend"
    );
}

#[tokio::test]
async fn retries_rate_limits_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
        .mount(&server)
        .await;

    let sink = Arc::new(MemorySink::default());
    let mut gw = Gateway::from_config(&config(&server.uri(), "http://unused"), sink.clone())
        .await
        .unwrap();
    fast_retries(&mut gw);
    gw.complete(
        &CallContext::role("player"),
        &CompletionRequest::new().user("hi"),
    )
    .await
    .unwrap();
    assert_eq!(sink.calls.lock().unwrap()[0].attempts, 2);
}

#[tokio::test]
async fn client_errors_are_logged_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
        .expect(1)
        .mount(&server)
        .await;
    let sink = Arc::new(MemorySink::default());
    let mut gw = Gateway::from_config(&config(&server.uri(), "http://unused"), sink.clone())
        .await
        .unwrap();
    fast_retries(&mut gw);
    let err = gw
        .complete(
            &CallContext::role("player"),
            &CompletionRequest::new().user("hi"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Http { status: 400, .. }));
    let calls = sink.calls.lock().unwrap();
    assert_eq!(calls[0].attempts, 1);
    assert!(calls[0].error.as_deref().unwrap().contains("bad request"));
    assert_eq!(calls[0].cost_usd, 0.0);
}

#[tokio::test]
async fn a_profile_timeout_gives_up_once_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({}))
                .set_delay(Duration::from_secs(3)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut cfg = config("http://unused", &server.uri());
    cfg.models.get_mut("local").unwrap().timeout_secs = Some(1);
    let sink = Arc::new(MemorySink::default());
    let mut gw = Gateway::from_config(&cfg, sink.clone()).await.unwrap();
    fast_retries(&mut gw);
    let err = gw
        .complete(
            &CallContext::role("location"),
            &CompletionRequest::new().user("hi"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Timeout { .. }), "{err}");
    assert!(err.to_string().contains("timeout_secs"));
    assert_eq!(sink.calls.lock().unwrap()[0].attempts, 1);
}

#[tokio::test]
async fn past_spend_counts_after_restart_and_profile_override() {
    let mut cfg = config("http://unused", "http://unused");
    cfg.budget.daily_usd = 0.04;
    let mock = Arc::new(MockBackend::new("anthropic"));
    mock.push_text("a", 1000, 1000);
    let sink = Arc::new(MemorySink::default());
    let backends: HashMap<String, Arc<dyn LlmBackend>> =
        HashMap::from([("anthropic".to_owned(), mock.clone() as _)]);
    let gw = Gateway::with_backends(&cfg, backends.clone(), sink.clone())
        .await
        .unwrap();
    gw.complete(
        &CallContext::role("player"),
        &CompletionRequest::new().user("x").max_tokens(100),
    )
    .await
    .unwrap();
    drop(gw);

    // A new gateway over the same log sees the $0.024 already spent today.
    let gw = Gateway::with_backends(&cfg, backends, sink.clone())
        .await
        .unwrap();
    let spent = gw.spent("global", Period::Daily).unwrap();
    assert!((spent - 0.024).abs() < 1e-9, "{spent}");
    let err = gw
        .complete(
            &CallContext::role("player"),
            &CompletionRequest::new().user("x"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::BudgetExceeded { .. }));

    // A profile override routes to a backend that is not configured here.
    let err = gw
        .complete(
            &CallContext::role("player"),
            &CompletionRequest::new()
                .user("x")
                .profile("local")
                .max_tokens(1),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, LlmError::UnknownBackend(ref b) if b == "local"),
        "{err}"
    );
}

#[tokio::test]
async fn backends_list_their_models() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [{"id": "qwen3:8b"}, {"id": "llama3.1"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", "test-key"))
        .and(query_param("after_id", "claude-b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "claude-c"}], "has_more": false, "last_id": "claude-c"
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", "test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "claude-b"}, {"id": "claude-a"}], "has_more": true, "last_id": "claude-b"
        })))
        .with_priority(2)
        .mount(&server)
        .await;
    let cfg = config(&server.uri(), &server.uri());
    let local = tn_llm::list_models("local", &cfg.backends["local"])
        .await
        .unwrap();
    assert_eq!(local, ["llama3.1", "qwen3:8b"]);
    let anthropic = tn_llm::list_models("anthropic", &cfg.backends["anthropic"])
        .await
        .unwrap();
    assert_eq!(anthropic, ["claude-a", "claude-b", "claude-c"]);
}
