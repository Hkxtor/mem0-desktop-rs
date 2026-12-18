//! The decision backend, against a local mock of Google's `decisions` API.
//!
//! One input plus typed questions, one answer each. A test that only checked the parsed
//! categories would pass with the polarity inverted, so these tests assert the outgoing
//! request (path, auth header, field names, no unknown fields) and read the real answer
//! shape back.

// The gate below is a std mutex held across await on purpose: it only serializes tests that
// share the process-wide key-pool registry.
#![allow(clippy::await_holding_lock)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Mock {
    answers: Arc<Mutex<Value>>,
    /// Keys that answer 429 instead of the scripted answer (pool rotation tests).
    limited: Arc<Mutex<Vec<String>>>,
    seen: Arc<Mutex<Vec<Value>>>,
    goog_key: Arc<Mutex<Vec<Option<String>>>>,
    authorization: Arc<Mutex<Vec<Option<String>>>>,
    status: Arc<Mutex<u16>>,
    error_body: Arc<Mutex<Option<Value>>>,
}

async fn handler(
    State(mock): State<Mock>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    mock.seen.lock().unwrap().push(body);
    let key = headers
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    mock.goog_key.lock().unwrap().push(key.clone());
    if let Some(key) = &key {
        if mock.limited.lock().unwrap().iter().any(|k| k == key) {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error": {"message": "quota exceeded"}})),
            );
        }
    }
    mock.authorization.lock().unwrap().push(
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
    );
    let status = StatusCode::from_u16(*mock.status.lock().unwrap()).unwrap();
    if let Some(err) = mock.error_body.lock().unwrap().clone() {
        return (status, Json(err));
    }
    let answers = mock.answers.lock().unwrap().clone();
    (status, Json(json!({ "answers": answers })))
}

/// Stand a mock in for `generativelanguage.googleapis.com`. Returns the *base* URL, so the
/// client has to append `/v1beta/decisions` itself — the mock only answers that path.
async fn start(answers: Value, status: u16, error_body: Option<Value>) -> (Mock, String) {
    let mock = Mock {
        answers: Arc::new(Mutex::new(answers)),
        status: Arc::new(Mutex::new(status)),
        error_body: Arc::new(Mutex::new(error_body)),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1beta/decisions", post(handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (mock, format!("http://{addr}"))
}

/// The key-pool registry is process-wide, so tests that configure the app must not interleave:
/// one test's single key would otherwise be the next test's pool. The guard lives as long as the
/// app does, which is the test body.
struct App {
    _dir: tempfile::TempDir,
    _gate: std::sync::MutexGuard<'static, ()>,
    router: Router,
}

fn gate() -> std::sync::MutexGuard<'static, ()> {
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn app() -> App {
    unsafe { std::env::set_var("AUTH_DISABLED", "true") };
    let dir = tempfile::tempdir().unwrap();
    mem0_desktop_rs::pooled::reset();
    let router = mem0_desktop_rs::app_for_test(dir.path().to_path_buf());
    App {
        _dir: dir,
        _gate: gate(),
        router,
    }
}

/// Poll until a memory carries a category, or the deadline passes.
///
/// Classification runs in a background worker (`crate::classify_queue`), so the add answers with
/// `categories: []` and both the tag and the decision request land a moment later.
async fn wait_for_tags(app: &Router, id: &str) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last = Value::Null;
    while std::time::Instant::now() < deadline {
        let (_, one) = call(app, "GET", &format!("/memories/{id}"), None).await;
        if one["categories"]
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            return one;
        }
        last = one;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    last
}

/// Poll until the background worker has made `n` decision requests.
async fn wait_for_decisions(mock: &Mock, n: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if mock.seen.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let builder = Request::builder().method(method).uri(uri);
    let request = match body {
        Some(json) => builder
            .header("content-type", "application/json")
            .body(Body::from(json.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(request).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn gemini_config(base_url: &str) -> Value {
    json!({
        "version": "v1.1",
        "llm": {"provider": "mock", "config": {}},
        "embedder": {"provider": "mock", "config": {"embedding_dims": 10}},
        "vector_store": {"provider": "sqlite-vec", "config": {"collection_name": "mem0", "embedding_model_dims": 10}},
        "systemone": {
            "provider": "systemone",
            "config": {"vendor": "gemini", "api_key": "AIza-test-key", "base_url": base_url},
        },
    })
}

/// NVIDIA's systemone API: same answers shape, but `/v1/systemone`, a `state` field and
/// `Authorization: Bearer`. The mock only answers that path, so a wrong path is a 404.
fn nvidia_config(base_url: &str) -> Value {
    json!({
        "version": "v1.1",
        "llm": {"provider": "mock", "config": {}},
        "embedder": {"provider": "mock", "config": {"embedding_dims": 10}},
        "vector_store": {"provider": "sqlite-vec", "config": {"collection_name": "mem0", "embedding_model_dims": 10}},
        "systemone": {
            "provider": "systemone",
            "config": {"vendor": "nvidia", "api_key": "nvapi-test-key", "base_url": base_url},
        },
    })
}

/// Like [`start`], but for NVIDIA's path: the mock is mounted at `/v1/systemone` only.
async fn start_nvidia(answers: Value) -> (Mock, String) {
    let mock = Mock {
        answers: Arc::new(Mutex::new(answers)),
        status: Arc::new(Mutex::new(200)),
        error_body: Arc::new(Mutex::new(None)),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/systemone", post(handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (mock, format!("http://{addr}"))
}

/// NVIDIA's path, Bearer auth, `state` field and default model, end to end.
#[tokio::test]
async fn nvidia_vendor_sends_state_and_bearer_and_tags_the_category() {
    let (mock, base) = start_nvidia(json!({
        "technology": {"type": "noul", "noul": 0.83},
        "food": {"type": "noul", "noul": 0.76},
        "travel": {"type": "noul", "noul": 0.04},
    }))
    .await;

    let a = app();
    let (status, body) = call(&a.router, "POST", "/configure", Some(nvidia_config(&base))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, added) = call(
        &a.router,
        "POST",
        "/memories",
        Some(json!({
            "messages": [{"role": "user", "content": "I cooked ramen while debugging Rust"}],
            "user_id": "u", "infer": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let id = added["results"][0]["id"].as_str().unwrap().to_string();
    let tagged = wait_for_tags(&a.router, &id).await;
    assert_eq!(tagged["categories"], json!(["food", "technology"]), "{tagged}");
    wait_for_decisions(&mock, 1).await;

    let seen = mock.seen.lock().unwrap().clone();
    let sent = &seen[0];
    assert_eq!(sent["state"], json!("I cooked ramen while debugging Rust"), "{sent}");
    assert!(sent.get("input").is_none(), "NVIDIA's field is state: {sent}");
    assert_eq!(sent["model"], json!("nvidia/nemotron-3.5-decision-8b"), "{sent}");
    assert_eq!(
        sent["questions"].as_object().map(|q| q.len()),
        Some(mem0_desktop_rs::categories::PRESET_CATEGORIES.len())
    );
    assert_eq!(sent["questions"]["food"]["type"], json!("noul"));
    assert_eq!(
        sent.as_object().map(|b| b.len()),
        Some(3),
        "only model/state/questions: {sent}"
    );

    // The key travels as a Bearer token, not in Google's header.
    assert_eq!(
        mock.authorization.lock().unwrap()[0],
        Some("Bearer nvapi-test-key".to_string())
    );
    assert_eq!(
        mock.goog_key.lock().unwrap()[0],
        None,
        "NVIDIA rejects x-goog-api-key: the key must be a bearer token"
    );

    // `/systemone/test` reports NVIDIA's default model.
    let (status, tested) = call(&a.router, "POST", "/systemone/test", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], json!(true), "{tested}");
    assert_eq!(tested["model"], json!("nvidia/nemotron-3.5-decision-8b"), "{tested}");
    assert_eq!(tested["raw"]["food"]["noul"], json!(0.76), "{tested}");
}

/// A high `noul` means the category applies. Inverting this comparison still stores,
/// still exports, and still looks like an answer — so it is asserted directly.
#[tokio::test]
async fn a_high_noul_tags_the_category() {
    let (mock, base) = start(
        json!({
            "technology": {"type": "noul", "noul": 0.83, "confidence": 0.9},
            "food": {"type": "noul", "noul": 0.76, "confidence": 0.9},
            "travel": {"type": "noul", "noul": 0.04, "confidence": 0.99},
        }),
        200,
        None,
    )
    .await;

    let a = app();
    let (status, body) = call(&a.router, "POST", "/configure", Some(gemini_config(&base))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, added) = call(
        &a.router,
        "POST",
        "/memories",
        Some(json!({
            "messages": [{"role": "user", "content": "I cooked ramen while debugging Rust"}],
            "user_id": "u", "infer": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    // The add is answered before classification; the tags arrive on the row afterwards.
    assert_eq!(added["results"][0]["categories"], json!([]), "{added}");
    let id = added["results"][0]["id"].as_str().unwrap().to_string();
    let tagged = wait_for_tags(&a.router, &id).await;
    assert_eq!(
        tagged["categories"],
        json!(["food", "technology"]),
        "{tagged}"
    );
    wait_for_decisions(&mock, 1).await;

    // The wire: the RPC path, the auth header, the field name, and nothing extra.
    let seen = mock.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let sent = &seen[0];
    assert_eq!(
        sent["input"],
        json!("I cooked ramen while debugging Rust"),
        "{sent}"
    );
    assert_eq!(sent["model"], json!("gemini-decision-1"), "{sent}");
    assert!(
        sent.get("state").is_none(),
        "`state` is not a field of this API: {sent}"
    );
    assert!(
        sent.get("think_mode").is_none(),
        "the API 400s on unknown fields: {sent}"
    );
    assert_eq!(
        sent["questions"].as_object().map(|q| q.len()),
        Some(mem0_desktop_rs::categories::PRESET_CATEGORIES.len())
    );
    assert_eq!(sent["questions"]["food"]["type"], json!("noul"));

    // The key travels in Google's header, not as a bearer token.
    assert_eq!(
        mock.goog_key.lock().unwrap()[0],
        Some("AIza-test-key".to_string())
    );
    assert_eq!(
        mock.authorization.lock().unwrap()[0],
        None,
        "the API keys on x-goog-api-key, not a bearer token"
    );

    // `/systemone/test` reports the effective model, not the empty field the operator left
    // blank — "model: """ reads as broken when it is a working default.
    let (status, tested) = call(&a.router, "POST", "/systemone/test", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], json!(true), "{tested}");
    assert_eq!(tested["model"], json!("gemini-decision-1"), "{tested}");
    assert_eq!(
        tested["raw"]["food"]["noul"],
        json!(0.76),
        "the raw probabilities are what makes a threshold diagnosable: {tested}"
    );
}

/// A provider error has to reach the operator as the provider's sentence, not as a blob of
/// JSON: `/systemone/test` is where a misconfigured model gets diagnosed.
#[tokio::test]
async fn googles_error_message_is_what_the_operator_sees() {
    let (_mock, base) = start(
        json!({}),
        404,
        Some(json!({
            "error": {
                "code": 404,
                "message": "Requested model not found. See https://ai.google.dev/gemini-api/docs/models",
                "status": "NOT_FOUND"
            }
        })),
    )
    .await;

    let a = app();
    let (status, body) = call(&a.router, "POST", "/configure", Some(gemini_config(&base))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, tested) = call(&a.router, "POST", "/systemone/test", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], json!(false), "{tested}");
    let error = tested["error"].as_str().unwrap_or_default();
    assert!(error.contains("Requested model not found"), "{tested}");
    assert!(
        error.contains("404"),
        "the status has to be visible: {tested}"
    );
    assert!(
        !error.contains("\"status\""),
        "the raw envelope is noise: {tested}"
    );
}

/// A classification failure must not fail the add: the memory is stored untagged and the
/// reason is recorded where the UI can show it.
#[tokio::test]
async fn a_rejected_key_still_stores_the_memory_untagged() {
    let (mock, base) = start(
        json!({}),
        400,
        Some(json!({
            "error": {
                "code": 400,
                "message": "API key not valid. Please pass a valid API key.",
                "status": "INVALID_ARGUMENT"
            }
        })),
    )
    .await;

    let a = app();
    let (status, body) = call(&a.router, "POST", "/configure", Some(gemini_config(&base))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, added) = call(
        &a.router,
        "POST",
        "/memories",
        Some(json!({
            "messages": [{"role": "user", "content": "I love ramen"}],
            "user_id": "u", "infer": false
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an untagged memory is still a success: {added}"
    );
    assert_eq!(added["results"][0]["categories"], json!([]), "{added}");

    // And the failure is visible rather than swallowed — recorded by the worker, after the add.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut counts = Value::Null;
    while std::time::Instant::now() < deadline {
        let (_, seen) = call(&a.router, "GET", "/systemone/counts", None).await;
        counts = seen;
        if counts["last_error"].is_string() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let last_error = counts["last_error"].as_str().unwrap_or_default();
    assert!(last_error.contains("API key not valid"), "{counts}");
    assert_eq!(
        mock.seen.lock().unwrap().len(),
        1,
        "one attempt, no retry loop"
    );
}

/// A config on disk that names an unknown vendor, saved again from the dashboard exactly
/// as the form would send it (the pre-filled endpoint echoed back). The config is rejected
/// with an explanation rather than silently reinterpreted as Gemini: its endpoint and key
/// belong to a service this build does not speak.
#[tokio::test]
async fn a_stored_config_with_an_unknown_vendor_is_rejected() {
    let _gate = gate();
    let (mock, base) = start(json!({"food": {"type": "noul", "noul": 0.9}}), 200, None).await;

    let dir = tempfile::tempdir().unwrap();
    let legacy = json!({
        "version": "v1.1",
        "llm": {"provider": "mock", "config": {}},
        "embedder": {"provider": "mock", "config": {"embedding_dims": 10}},
        "vector_store": {
            "provider": "sqlite-vec",
            "config": {"collection_name": "mem0", "embedding_model_dims": 10}
        },
        "systemone": {
            "provider": "systemone",
            "config": {
                "vendor": "startlux",
                "base_url": "https://api.someone-else.example/v1/systemone",
                "model": "startlux-decision-27b-autothink",
                "api_key": "legacy-key",
                "think_mode": "auto",
                "noul_threshold": 0.5
            }
        }
    });
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_vec_pretty(&legacy).unwrap(),
    )
    .unwrap();
    let router = mem0_desktop_rs::app_for_test(dir.path().to_path_buf());

    // The form sends the pre-filled endpoint back, unchanged. That echo is not a decision.
    let mut save = legacy.clone();
    save["systemone"]["config"]["api_key"] = json!("AIza-new-key");
    (save["systemone"]["config"]["base_url"], _) = (json!(base), ());
    let (status, body) = call(&router, "POST", "/configure", Some(save)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let detail = body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("startlux"), "{body}");
    assert!(detail.contains("nvidia"), "{body}");
    // The rejected update must not have rewritten the stored config or called the mock.
    assert_eq!(mock.seen.lock().unwrap().len(), 0);
}

/// The stored endpoint echoed back with no replacement: the migration drops it and the
/// client falls back to Google instead of posting to the removed service.
#[tokio::test]
async fn an_echoed_legacy_endpoint_is_dropped_rather_than_reused() {
    let _gate = gate();
    let dir = tempfile::tempdir().unwrap();
    let legacy = json!({
        "version": "v1.1",
        "llm": {"provider": "mock", "config": {}},
        "embedder": {"provider": "mock", "config": {"embedding_dims": 10}},
        "vector_store": {
            "provider": "sqlite-vec",
            "config": {"collection_name": "mem0", "embedding_model_dims": 10}
        },
        "systemone": {
            "provider": "systemone",
            "config": {
                "base_url": "https://api.someone-else.example/v1/systemone",
                "api_key": "legacy-key"
            }
        }
    });
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_vec_pretty(&legacy).unwrap(),
    )
    .unwrap();
    let router = mem0_desktop_rs::app_for_test(dir.path().to_path_buf());

    let mut save = legacy.clone();
    save["systemone"]["config"]["noul_threshold"] = json!(0.6);
    let (status, body) = call(&router, "POST", "/configure", Some(save)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let stored: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("config.json")).unwrap()).unwrap();
    let conf = &stored["systemone"]["config"];
    assert!(conf.get("base_url").is_none(), "{conf}");
    assert_eq!(conf["noul_threshold"], json!(0.6));

    // The Test button then reports Google's answer, with the default endpoint in the error.
    let (_, tested) = call(&router, "POST", "/systemone/test", Some(json!({}))).await;
    assert_eq!(tested["model"], json!("gemini-decision-1"), "{tested}");
    let error = tested["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("generativelanguage.googleapis.com"),
        "the default endpoint must be visible: {tested}"
    );
}

/// The decision endpoint is the third place a key pool has to work, and the one with the most
/// custom wire shape (`x-goog-api-key`, not a bearer): a rotation implemented only for chat
/// completions would leave classification failing on the first exhausted key.
#[tokio::test]
async fn a_decision_pool_rotates_past_a_rate_limited_key() {
    let (mock, base) = start(
        json!({"food": {"type": "noul", "noul": 0.9, "confidence": 0.95}}),
        200,
        None,
    )
    .await;
    // The first key is out of quota; the mock answers 429 for it and 200 for the rest.
    mock.limited
        .lock()
        .unwrap()
        .push("AIza-limited".to_string());

    let a = app();
    let router = a.router.clone();
    let cfg = json!({
        "version": "v1.1",
        "llm": {"provider": "mock", "config": {}},
        "embedder": {"provider": "mock", "config": {"embedding_dims": 10}},
        "vector_store": {
            "provider": "sqlite-vec",
            "config": {"collection_name": "mem0", "embedding_model_dims": 10},
        },
        "systemone": {
            "provider": "systemone",
            "config": {"api_keys": ["AIza-limited", "AIza-good"], "base_url": base},
        },
    });
    let (status, body) = call(&router, "POST", "/configure", Some(cfg)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, classified) = call(
        &router,
        "POST",
        "/systemone/classify",
        Some(json!({"text": "I cooked ramen"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{classified}");
    assert_eq!(classified["categories"], json!(["food"]), "{classified}");

    // Both keys were tried, in order, on the header this API actually uses.
    let keys: Vec<String> = mock
        .goog_key
        .lock()
        .unwrap()
        .iter()
        .flatten()
        .cloned()
        .collect();
    assert_eq!(
        keys.join(","),
        "AIza-limited,AIza-good",
        "the pool must rotate on x-goog-api-key"
    );
    // And the parked key is visible without naming it.
    let (_, state) = call(&router, "GET", "/keys/status", None).await;
    assert_eq!(state["systemone"]["keys"], json!(2), "{state}");
    assert_eq!(state["systemone"]["cooling"], json!(1), "{state}");
    assert!(!state.to_string().contains("AIza-"), "{state}");
}
