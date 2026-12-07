//! Integration tests for `InlineCompletionBackend` — no llama.cpp required.
//!
//! A tiny hand-rolled HTTP/1.1 server (raw `tokio::net::TcpListener`) on an
//! ephemeral port stands in for `llama-server`, serving `/health` and `/infill`.
//! It records the last `/infill` body for parity assertions and supports a
//! configurable per-request delay to exercise single-flight abort and timeout.

// `ENV_LOCK` is deliberately held across `.await` to serialize the process-global
// `JADE_FIM_ENDPOINT` mutation with the `start()` that reads it.
#![allow(clippy::await_holding_lock)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jade_ai::presets::{FIM_MODEL, FIM_PIXIE_MODEL, FIM_SPRITE_MODEL};
use jade_ai::{AiModelId, AiState, InfillRequest, InlineCompletionBackend};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A configurable mock llama-server.
struct MockServer {
    endpoint: String,
    /// Last JSON body received on `/infill`.
    last_infill: Arc<Mutex<Option<Value>>>,
    /// Count of `/infill` requests actually received.
    infill_hits: Arc<AtomicU64>,
    /// The `model` field of each `/infill` request, in order.
    infill_models: Arc<Mutex<Vec<String>>>,
}

/// Per-endpoint behaviour knobs.
#[derive(Clone, Copy)]
struct MockConfig {
    /// Delay before responding to `/infill` (simulates generation latency).
    infill_delay: Duration,
    /// If false, `/health` returns 503 (server "loading").
    healthy: bool,
    /// The presets this server has, as a router does. `/infill` for any other
    /// `model` gets a 400. `None` accepts every model.
    known_models: Option<&'static [&'static str]>,
}

impl Default for MockConfig {
    fn default() -> Self {
        MockConfig {
            infill_delay: Duration::ZERO,
            healthy: true,
            known_models: None,
        }
    }
}

impl MockServer {
    async fn start(cfg: MockConfig) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://127.0.0.1:{}", addr.port());
        let last_infill = Arc::new(Mutex::new(None));
        let infill_hits = Arc::new(AtomicU64::new(0));
        let infill_models = Arc::new(Mutex::new(Vec::new()));

        let li = last_infill.clone();
        let hits = infill_hits.clone();
        let models = infill_models.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let li = li.clone();
                let hits = hits.clone();
                let models = models.clone();
                tokio::spawn(async move {
                    let _ = handle_conn(stream, cfg, li, hits, models).await;
                });
            }
        });

        MockServer {
            endpoint,
            last_infill,
            infill_hits,
            infill_models,
        }
    }
}

async fn handle_conn(
    mut stream: TcpStream,
    cfg: MockConfig,
    last_infill: Arc<Mutex<Option<Value>>>,
    infill_hits: Arc<AtomicU64>,
    infill_models: Arc<Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    // Read until end of headers, then the body per Content-Length.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = head.lines().next().unwrap_or("").to_string();
    let content_length = head
        .lines()
        .find_map(|l| {
            let l = l.to_ascii_lowercase();
            l.strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);

    // Read remaining body bytes.
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = &buf[header_end..(header_end + content_length).min(buf.len())];

    if request_line.starts_with("GET /health") {
        let resp = if cfg.healthy {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
        } else {
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n"
        };
        stream.write_all(resp.as_bytes()).await?;
    } else if request_line.starts_with("POST /infill") {
        infill_hits.fetch_add(1, Ordering::SeqCst);
        let mut model = String::new();
        if let Ok(json) = serde_json::from_slice::<Value>(body) {
            model = json["model"].as_str().unwrap_or_default().to_string();
            *last_infill.lock().unwrap() = Some(json);
        }
        infill_models.lock().unwrap().push(model.clone());
        if let Some(known) = cfg.known_models {
            if !known.contains(&model.as_str()) {
                // What llama-server's router does with a preset it lacks.
                let payload = r#"{"error":{"code":400,"message":"model not found"}}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                stream.write_all(resp.as_bytes()).await?;
                let _ = stream.flush().await;
                return Ok(());
            }
        }
        if !cfg.infill_delay.is_zero() {
            tokio::time::sleep(cfg.infill_delay).await;
        }
        let payload = r#"{"content":"completion"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            payload.len(),
            payload
        );
        stream.write_all(resp.as_bytes()).await?;
    } else {
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            .await?;
    }
    let _ = stream.flush().await;
    Ok(())
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Wait until the backend reaches `Ready` (or fail after a bound).
async fn wait_ready(backend: &InlineCompletionBackend) {
    for _ in 0..50 {
        if backend.status().state == AiState::Ready {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("backend did not become ready: {:?}", backend.status());
}

// Env mutation is process-global; serialize the tests that touch JADE_FIM_ENDPOINT.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Take `ENV_LOCK`, ignoring poison. One failing test used to poison the mutex
/// and every other env test then failed with `PoisonError` instead of its own
/// result, which hides the one real failure behind six invented ones.
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[tokio::test]
async fn resolves_env_endpoint_and_reports_ready() {
    let _guard = env_lock();
    let mock = MockServer::start(MockConfig::default()).await;

    std::env::set_var("JADE_FIM_ENDPOINT", &mock.endpoint);
    let backend = InlineCompletionBackend::new();

    // Status transitions: disabled -> starting -> ready.
    assert_eq!(backend.status().state, AiState::Disabled);
    backend.start().await;
    std::env::remove_var("JADE_FIM_ENDPOINT");

    assert_eq!(backend.status().state, AiState::Ready);
    let status = backend.status();
    assert_eq!(status.endpoint.as_deref(), Some(mock.endpoint.as_str()));
    assert!(status.detail.contains(&mock.endpoint));
}

#[tokio::test]
async fn infill_request_body_matches_ts_contract() {
    let _guard = env_lock();
    let mock = MockServer::start(MockConfig::default()).await;
    std::env::set_var("JADE_FIM_ENDPOINT", &mock.endpoint);
    let backend = InlineCompletionBackend::new();
    backend.start().await;
    std::env::remove_var("JADE_FIM_ENDPOINT");
    wait_ready(&backend).await;

    // Single-line request.
    let req = InfillRequest {
        prefix: "fn main() {".into(),
        suffix: "}".into(),
        filename: Some("main.rs".into()),
        single_line: true,
    };
    let out = backend.infill(&req).await;
    assert_eq!(out.unwrap().content, "completion");

    let body = mock.last_infill.lock().unwrap().clone().unwrap();
    assert_eq!(body["input_prefix"], "fn main() {");
    assert_eq!(body["input_suffix"], "}");
    assert_eq!(body["n_predict"], 64);
    assert_eq!(body["stop"], serde_json::json!(["\n"]));
    assert_eq!(body["top_k"], 40);
    assert_eq!(body["top_p"], 0.99);
    assert_eq!(body["temperature"], 0.1);
    assert_eq!(body["cache_prompt"], true);
    assert_eq!(body["t_max_predict_ms"], 1500);

    // Multi-line request: n_predict 96, and it stops at a blank line — the
    // client cuts there anyway, so generating past it only costs latency.
    let req2 = InfillRequest {
        prefix: "a".into(),
        suffix: "b".into(),
        filename: None,
        single_line: false,
    };
    backend.infill(&req2).await.unwrap();
    let body2 = mock.last_infill.lock().unwrap().clone().unwrap();
    assert_eq!(body2["n_predict"], 96);
    assert_eq!(body2["stop"], serde_json::json!(["\n\n"]));
}

#[tokio::test]
async fn single_flight_aborts_the_in_flight_request() {
    let _guard = env_lock();
    // First /infill is slow; a superseding call should abort it -> None.
    let mock = MockServer::start(MockConfig {
        infill_delay: Duration::from_millis(1500),
        ..MockConfig::default()
    })
    .await;
    std::env::set_var("JADE_FIM_ENDPOINT", &mock.endpoint);
    let backend = Arc::new(InlineCompletionBackend::new());
    backend.start().await;
    std::env::remove_var("JADE_FIM_ENDPOINT");
    wait_ready(&backend).await;

    let req = InfillRequest {
        prefix: "x".into(),
        suffix: "y".into(),
        filename: None,
        single_line: true,
    };

    let b1 = backend.clone();
    let r1 = req.clone();
    let first = tokio::spawn(async move { b1.infill(&r1).await });

    // Let the first request reach the server, then supersede it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = backend.infill(&req).await;

    let first = first.await.unwrap();
    assert!(first.is_none(), "superseded request should return None");
    assert_eq!(second.unwrap().content, "completion");
    // Both requests reached the server; the first was aborted client-side.
    assert_eq!(mock.infill_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn infill_times_out_to_none() {
    let _guard = env_lock();
    // Response arrives well after the (shortened) request timeout.
    let mock = MockServer::start(MockConfig {
        infill_delay: Duration::from_millis(800),
        ..MockConfig::default()
    })
    .await;
    std::env::set_var("JADE_FIM_ENDPOINT", &mock.endpoint);
    let backend = InlineCompletionBackend::with_request_timeout(Duration::from_millis(150));
    backend.start().await;
    std::env::remove_var("JADE_FIM_ENDPOINT");
    wait_ready(&backend).await;

    let req = InfillRequest {
        prefix: "x".into(),
        suffix: "y".into(),
        filename: None,
        single_line: true,
    };
    assert!(backend.infill(&req).await.is_none());
}

#[tokio::test]
async fn infill_returns_none_when_not_ready() {
    let backend = InlineCompletionBackend::new();
    let req = InfillRequest {
        prefix: "x".into(),
        suffix: "y".into(),
        filename: None,
        single_line: true,
    };
    // Never started -> disabled -> None.
    assert_eq!(backend.status().state, AiState::Disabled);
    assert!(backend.infill(&req).await.is_none());
}

#[tokio::test]
async fn stop_transitions_to_disabled_and_aborts() {
    let _guard = env_lock();
    // `stop` clears the PID file. Without this, that is the PID file of a
    // Jade that runs on this machine.
    let home = std::env::temp_dir().join(format!("jade-ai-stopenv-{}", std::process::id()));
    let _fake_home = FakeHome::new(&home);
    let mock = MockServer::start(MockConfig::default()).await;
    std::env::set_var("JADE_FIM_ENDPOINT", &mock.endpoint);
    let backend = InlineCompletionBackend::new();
    backend.start().await;
    std::env::remove_var("JADE_FIM_ENDPOINT");
    wait_ready(&backend).await;

    backend.stop().await;
    let status = backend.status();
    assert_eq!(status.state, AiState::Disabled);
    assert_eq!(status.detail, "Turned off");
    assert!(status.endpoint.is_none());
    // Not ready anymore -> infill is a no-op.
    let req = InfillRequest {
        prefix: "x".into(),
        suffix: "y".into(),
        filename: None,
        single_line: true,
    };
    assert!(backend.infill(&req).await.is_none());
}

#[tokio::test]
async fn start_is_idempotent() {
    let _guard = env_lock();
    let mock = MockServer::start(MockConfig::default()).await;
    std::env::set_var("JADE_FIM_ENDPOINT", &mock.endpoint);
    let backend = InlineCompletionBackend::new();
    backend.start().await;
    backend.start().await; // second call while ready is a no-op
    std::env::remove_var("JADE_FIM_ENDPOINT");
    assert_eq!(backend.status().state, AiState::Ready);
}

/// The sprite tier serves a GGUF off disk, and asks for a big batch because
/// llama-server derives the kept prefix from it
/// (`n_prefix_take = 3*(n_batch/4)`; the model trains on 1280).
#[test]
fn sprite_tier_serves_a_local_gguf() {
    let _guard = env_lock();
    std::env::set_var("JADE_SPRITE_MODEL", "/tmp/whatever/sprite.gguf");
    assert_eq!(
        AiModelId::Sprite.model_path(),
        std::path::PathBuf::from("/tmp/whatever/sprite.gguf"),
        "JADE_SPRITE_MODEL redirects the sprite tier"
    );
    std::env::remove_var("JADE_SPRITE_MODEL");

    assert_eq!(AiModelId::Sprite.batch(), 1792);
    assert_eq!(AiModelId::Sprite.label(), "sprite-100m");

    // ai.json stores the tier by name; `sprite` must round-trip.
    let json = serde_json::to_string(&AiModelId::Sprite).unwrap();
    assert_eq!(json, "\"sprite\"");
    assert_eq!(
        serde_json::from_str::<AiModelId>(&json).unwrap(),
        AiModelId::Sprite
    );

    // The model was called `ghost` until 2026-08-09. An ai.json written before
    // the rename must still load, or the tier silently drops to the default.
    assert_eq!(
        serde_json::from_str::<AiModelId>("\"ghost\"").unwrap(),
        AiModelId::Sprite,
        "the old name stays readable"
    );
}

/// The pixie tier serves its own GGUF at the batch of its training clamp
/// (prefix 1280 + suffix 448 tokens). `Auto` is the default, and answers as
/// sprite-100m, its model for every file that is not Python, to a caller
/// that needs one model.
#[test]
fn pixie_and_auto_tiers() {
    let _guard = env_lock();
    std::env::set_var("JADE_PIXIE_MODEL", "/tmp/whatever/pixie.gguf");
    assert_eq!(
        AiModelId::Pixie.model_path(),
        std::path::PathBuf::from("/tmp/whatever/pixie.gguf"),
        "JADE_PIXIE_MODEL redirects the pixie tier"
    );
    std::env::remove_var("JADE_PIXIE_MODEL");
    assert_eq!(AiModelId::Pixie.batch(), 1706);
    assert_eq!(AiModelId::Pixie.label(), "pixie-100m");

    assert_eq!(AiModelId::default(), AiModelId::Auto, "Auto is the default");
    assert_eq!(AiModelId::Auto.model_path(), AiModelId::Sprite.model_path());
    assert_eq!(AiModelId::Auto.batch(), AiModelId::Sprite.batch());
    assert_eq!(AiModelId::Auto.label(), "Auto");

    // ai.json stores the tier by name; both new names must round-trip.
    for (tier, name) in [(AiModelId::Pixie, "\"pixie\""), (AiModelId::Auto, "\"auto\"")] {
        let json = serde_json::to_string(&tier).unwrap();
        assert_eq!(json, name);
        assert_eq!(serde_json::from_str::<AiModelId>(&json).unwrap(), tier);
    }
}

/// The Qwen2.5-Coder tiers are gone. An `ai.json` that names one must still
/// load, as `Auto`: a name that does not parse would drop every saved AI
/// setting to the defaults. The old `"ghost"` name still loads as sprite.
#[test]
fn removed_tier_names_load_as_auto() {
    for old in ["fastest", "fast", "balanced", "best"] {
        assert_eq!(
            serde_json::from_str::<AiModelId>(&format!("\"{old}\"")).unwrap(),
            AiModelId::Auto,
            "{old}"
        );
    }
    assert_eq!(
        serde_json::from_str::<AiModelId>("\"ghost\"").unwrap(),
        AiModelId::Sprite
    );
    // An alias only reads: the next save writes the tier's own name.
    assert_eq!(serde_json::to_string(&AiModelId::Auto).unwrap(), "\"auto\"");
}

/// Point `JADE_SPRITE_MODEL` and `JADE_PIXIE_MODEL` into `dir`, so no result
/// depends on the files in `$HOME/models`. A file exists only when its flag
/// says so. Call with `env_lock` held; [`clear_ggufs`] undoes it.
fn point_ggufs(dir: &std::path::Path, sprite: bool, pixie: bool) {
    std::fs::create_dir_all(dir).unwrap();
    for (var, name, make) in [
        ("JADE_SPRITE_MODEL", "sprite.gguf", sprite),
        ("JADE_PIXIE_MODEL", "pixie.gguf", pixie),
    ] {
        let path = dir.join(name);
        if make {
            std::fs::write(&path, b"").unwrap();
        } else {
            let _ = std::fs::remove_file(&path);
        }
        std::env::set_var(var, &path);
    }
}

fn clear_ggufs(dir: &std::path::Path) {
    std::env::remove_var("JADE_SPRITE_MODEL");
    std::env::remove_var("JADE_PIXIE_MODEL");
    let _ = std::fs::remove_dir_all(dir);
}

/// A backend on `tier`, connected to `mock` through `JADE_FIM_ENDPOINT`.
/// The tier is set before `start`, as the app does with the saved tier.
async fn ready_backend(mock: &MockServer, tier: AiModelId) -> InlineCompletionBackend {
    std::env::set_var("JADE_FIM_ENDPOINT", &mock.endpoint);
    let backend = InlineCompletionBackend::new();
    backend.set_model(tier).await;
    backend.start().await;
    std::env::remove_var("JADE_FIM_ENDPOINT");
    wait_ready(&backend).await;
    backend
}

fn req_for(filename: Option<&str>) -> InfillRequest {
    InfillRequest {
        prefix: "x".into(),
        suffix: "y".into(),
        filename: filename.map(String::from),
        single_line: true,
    }
}

/// The `model` field that one request for `filename` sends.
async fn model_sent(
    backend: &InlineCompletionBackend,
    mock: &MockServer,
    filename: Option<&str>,
) -> String {
    backend.infill(&req_for(filename)).await.expect("the mock answers");
    let body = mock.last_infill.lock().unwrap().clone().unwrap();
    body["model"].as_str().unwrap().to_string()
}

/// `Auto` names the preset for the file type: pixie for Python, sprite for
/// every other file and for a request with no file name.
#[tokio::test]
async fn auto_routes_each_request_by_file_type() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-route-{}", std::process::id()));
    point_ggufs(&dir, true, true);
    let mock = MockServer::start(MockConfig::default()).await;
    let backend = ready_backend(&mock, AiModelId::Auto).await;

    for (file, want) in [
        (Some("/proj/train.py"), FIM_PIXIE_MODEL),
        (Some("stubs/torch.pyi"), FIM_PIXIE_MODEL),
        (Some("/proj/GUI.PYW"), FIM_PIXIE_MODEL),
        (Some("/proj/kernels/add.metal"), FIM_SPRITE_MODEL),
        (Some("foo.cpp"), FIM_SPRITE_MODEL),
        (Some("Foo.H"), FIM_SPRITE_MODEL),
        (Some("view.mm"), FIM_SPRITE_MODEL),
        (Some("foo.rs"), FIM_SPRITE_MODEL),
        (Some("main.go"), FIM_SPRITE_MODEL),
        (Some("/proj/Makefile"), FIM_SPRITE_MODEL),
        (Some("/proj.py/notes"), FIM_SPRITE_MODEL),
        (None, FIM_SPRITE_MODEL),
    ] {
        assert_eq!(model_sent(&backend, &mock, file).await, want, "{file:?}");
    }

    clear_ggufs(&dir);
}

/// `Auto` with one GGUF sends every file to that model. With neither, it
/// names `jade-fim`: the only server it can then be connected to is one from
/// a Jade before `Auto`, and that server has only `[jade-fim]`.
#[tokio::test]
async fn auto_routes_every_file_to_the_model_that_exists() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-oneggufs-{}", std::process::id()));
    point_ggufs(&dir, false, true);
    let mock = MockServer::start(MockConfig::default()).await;
    let backend = ready_backend(&mock, AiModelId::Auto).await;

    // The check runs for each request, so the files can change in between.
    for (sprite, pixie, want) in [
        (false, true, FIM_PIXIE_MODEL),
        (true, false, FIM_SPRITE_MODEL),
        (false, false, FIM_MODEL),
    ] {
        point_ggufs(&dir, sprite, pixie);
        for file in [Some("foo.py"), Some("foo.metal"), Some("foo.rs"), None] {
            assert_eq!(
                model_sent(&backend, &mock, file).await,
                want,
                "sprite={sprite} pixie={pixie} {file:?}"
            );
        }
    }

    clear_ggufs(&dir);
}

/// A tier chosen by name has one FIM preset, so it always names it, whatever
/// the file type and whatever is on disk. Switching the tier on a running
/// (here external) server changes the routing at once.
#[tokio::test]
async fn a_named_tier_always_sends_the_fim_preset() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-named-{}", std::process::id()));
    point_ggufs(&dir, true, true);
    let mock = MockServer::start(MockConfig::default()).await;
    let backend = ready_backend(&mock, AiModelId::Sprite).await;

    for tier in [AiModelId::Sprite, AiModelId::Pixie] {
        backend.set_model(tier).await;
        for file in ["foo.py", "foo.metal", "foo.cpp", "foo.rs"] {
            assert_eq!(
                model_sent(&backend, &mock, Some(file)).await,
                FIM_MODEL,
                "{tier:?} {file}"
            );
        }
    }
    backend.set_model(AiModelId::Auto).await;
    assert_eq!(
        model_sent(&backend, &mock, Some("foo.py")).await,
        FIM_PIXIE_MODEL,
        "set_model reaches the routing without a restart"
    );
    assert_eq!(model_sent(&backend, &mock, Some("foo.rs")).await, FIM_SPRITE_MODEL);

    clear_ggufs(&dir);
}

/// A server without the routed preset (an adopted server from a Jade before
/// `Auto`) refuses the request. The backend asks once more on `jade-fim`, and
/// only once: a server that refuses that too gives no suggestion, not a loop.
#[tokio::test]
async fn a_refused_route_is_retried_once_on_the_fim_preset() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-retry-{}", std::process::id()));
    point_ggufs(&dir, true, true);

    // An old preset file: only `jade-fim`.
    let old = MockServer::start(MockConfig {
        known_models: Some(&[FIM_MODEL]),
        ..MockConfig::default()
    })
    .await;
    let backend = ready_backend(&old, AiModelId::Auto).await;
    let out = backend.infill(&req_for(Some("train.py"))).await;
    assert_eq!(out.map(|r| r.content).as_deref(), Some("completion"));
    let out = backend.infill(&req_for(Some("main.cpp"))).await;
    assert_eq!(out.map(|r| r.content).as_deref(), Some("completion"));
    assert_eq!(
        *old.infill_models.lock().unwrap(),
        vec![FIM_PIXIE_MODEL, FIM_MODEL, FIM_SPRITE_MODEL, FIM_MODEL],
        "each refused route, then jade-fim"
    );

    // A server that refuses everything.
    let broken = MockServer::start(MockConfig {
        known_models: Some(&[]),
        ..MockConfig::default()
    })
    .await;
    let backend = ready_backend(&broken, AiModelId::Auto).await;
    assert!(backend.infill(&req_for(Some("train.py"))).await.is_none());
    assert_eq!(
        *broken.infill_models.lock().unwrap(),
        vec![FIM_PIXIE_MODEL, FIM_MODEL],
        "exactly one retry"
    );

    // A request that already named `jade-fim` (a tier chosen by name) is not
    // sent again.
    let broken = MockServer::start(MockConfig {
        known_models: Some(&[]),
        ..MockConfig::default()
    })
    .await;
    let backend = ready_backend(&broken, AiModelId::Sprite).await;
    assert!(backend.infill(&req_for(Some("main.rs"))).await.is_none());
    assert_eq!(*broken.infill_models.lock().unwrap(), vec![FIM_MODEL]);

    clear_ggufs(&dir);
}

/// `HOME` and `JADE_LLAMA_PIDFILE` moved into a temp dir while it lives, so a
/// managed spawn writes its preset file and its PID file there and never
/// touches the real `~/.config/jade` of a Jade that runs on this machine.
/// Create it with `env_lock` held. Dropping it puts both back, also after a
/// failed assert.
struct FakeHome {
    home: Option<std::ffi::OsString>,
}

impl FakeHome {
    fn new(dir: &std::path::Path) -> FakeHome {
        let home = std::env::var_os("HOME");
        std::fs::create_dir_all(dir).unwrap();
        std::env::set_var("HOME", dir);
        std::env::set_var("JADE_LLAMA_PIDFILE", dir.join("llama-server.pid"));
        FakeHome { home }
    }
}

impl Drop for FakeHome {
    fn drop(&mut self) {
        std::env::remove_var("JADE_LLAMA_PIDFILE");
        match self.home.take() {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }
}

/// A tier the user chose by name cannot start without its GGUF, and the
/// error names the variable that moves it. `Auto` cannot start without both,
/// and its error names both paths and both variables. Nothing is spawned.
#[tokio::test]
async fn a_missing_gguf_names_the_tiers_own_env_var() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-missing-{}", std::process::id()));
    point_ggufs(&dir, false, false);
    let fake_home = FakeHome::new(&dir.join("home"));
    for (tier, var, file) in [
        (AiModelId::Pixie, "JADE_PIXIE_MODEL", "pixie.gguf"),
        (AiModelId::Sprite, "JADE_SPRITE_MODEL", "sprite.gguf"),
    ] {
        let backend = InlineCompletionBackend::new();
        backend.set_model(tier).await;
        backend.spawn_managed_for_test("/nonexistent/llama-server").await;
        let status = backend.status();
        assert_eq!(status.state, AiState::Error, "{tier:?}");
        assert!(
            status.detail.starts_with(&format!("{} needs a GGUF at ", tier.label())),
            "{}",
            status.detail
        );
        assert!(status.detail.contains(file), "{}", status.detail);
        assert!(status.detail.contains(var), "{}", status.detail);
        assert_eq!(backend.managed_pid(), None, "nothing was spawned");
    }

    let backend = InlineCompletionBackend::new();
    backend.set_model(AiModelId::Auto).await;
    backend.spawn_managed_for_test("/nonexistent/llama-server").await;
    let status = backend.status();
    assert_eq!(status.state, AiState::Error);
    assert!(
        status.detail.starts_with("Auto needs a GGUF of pixie-100m or sprite-100m"),
        "{}",
        status.detail
    );
    for part in [
        dir.join("pixie.gguf").display().to_string(),
        dir.join("sprite.gguf").display().to_string(),
        "JADE_PIXIE_MODEL".to_string(),
        "JADE_SPRITE_MODEL".to_string(),
    ] {
        assert!(status.detail.contains(&part), "{part} not in {}", status.detail);
    }
    assert_eq!(backend.managed_pid(), None, "nothing was spawned");
    assert!(
        !dir.join("home/.config/jade/models.ini").exists(),
        "no preset file is written"
    );

    drop(fake_home);
    clear_ggufs(&dir);
}

/// A stand-in for llama-server that records its arguments, then runs until
/// something kills it.
fn arg_recording_server(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-llama-server");
    std::fs::write(
        &path,
        "#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/args\"\nexec sleep 300\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `Auto` starts with whichever GGUFs exist, sizes `--models-max` to the
/// presets in the file, and names those presets in its status.
#[tokio::test]
async fn auto_spawn_lists_the_presets_it_wrote() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-autospawn-{}", std::process::id()));
    let home = dir.join("home");
    let fake_home = FakeHome::new(&home);
    let bin = arg_recording_server(&dir);
    let args = dir.join("args");
    let preset = home.join(".config/jade/models.ini");

    for (sprite, pixie, max, names, sections) in [
        (true, false, "2", "sprite-100m", vec![FIM_SPRITE_MODEL, "jade-chat"]),
        (false, true, "2", "pixie-100m", vec![FIM_PIXIE_MODEL, "jade-chat"]),
        (
            true,
            true,
            "3",
            "pixie-100m, sprite-100m",
            vec![FIM_PIXIE_MODEL, FIM_SPRITE_MODEL, "jade-chat"],
        ),
    ] {
        point_ggufs(&dir.join("models"), sprite, pixie);
        let _ = std::fs::remove_file(&args);

        let backend = InlineCompletionBackend::new();
        backend.set_model(AiModelId::Auto).await;
        backend.spawn_managed_for_test(bin.to_str().unwrap()).await;

        let status = backend.status();
        assert_eq!(status.state, AiState::Starting, "{}", status.detail);
        assert!(
            status.detail.starts_with(&format!("Starting Auto ({names}) + ")),
            "{}",
            status.detail
        );

        let ini = std::fs::read_to_string(&preset).unwrap();
        let got: Vec<&str> = ini
            .lines()
            .filter_map(|l| l.strip_prefix('[').and_then(|l| l.strip_suffix(']')))
            .collect();
        assert_eq!(got, sections);

        let mut recorded = String::new();
        for _ in 0..200 {
            recorded = std::fs::read_to_string(&args).unwrap_or_default();
            if !recorded.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            recorded.contains(&format!("--models-max {max} ")),
            "args: {recorded}"
        );

        let pid = backend.managed_pid().expect("the spawn records a pid");
        assert!(backend.kill_managed_now());
        assert_dead(pid, "auto spawn");
    }
    drop(fake_home);
    clear_ggufs(&dir.join("models"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Quitting Jade must stop the managed server ────────────────────────────────
//
// The bug these cover: nothing killed llama-server when the app quit. The tokio
// `Child` carries `kill_on_drop`, but GPUI ends the process without dropping it,
// so the server survived its parent, held the GPU, and kept answering on the
// managed port. `kill_managed_now()` is the synchronous kill the quit and signal
// handlers call.

/// A stand-in for llama-server that runs until something kills it.
fn fake_server_script(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-llama-server");
    std::fs::write(&path, "#!/bin/sh\nexec sleep 300\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `ps` state for `pid`: `None` once it is gone, `Some("Z…")` while it is a
/// killed-but-unreaped zombie (we still hold the `Child`, so nothing has waited
/// on it yet). Either one proves the signal landed.
fn process_state(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps runs");
    let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if state.is_empty() {
        None
    } else {
        Some(state)
    }
}

fn assert_dead(pid: u32, what: &str) {
    for _ in 0..200 {
        match process_state(pid) {
            None => return,
            Some(s) if s.starts_with('Z') => return,
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    panic!("{what}: pid {pid} is still running ({:?})", process_state(pid));
}

#[tokio::test]
async fn kill_managed_now_stops_the_server_and_clears_the_pid_file() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-kill-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = fake_server_script(&dir);
    // The default tier, `Auto`, needs a GGUF to start, and the preset file and
    // the PID file go to the temp dir, not to the real `~/.config/jade`.
    point_ggufs(&dir, true, true);
    let fake_home = FakeHome::new(&dir);
    let pid_file = dir.join("llama-server.pid");

    let backend = InlineCompletionBackend::new();
    backend.spawn_managed_for_test(bin.to_str().unwrap()).await;

    let pid = backend.managed_pid().expect("the spawn records a pid");
    assert_eq!(
        std::fs::read_to_string(&pid_file).unwrap().trim(),
        pid.to_string(),
        "the pid file names the server, so the next run can adopt an orphan"
    );
    assert!(process_state(pid).is_some(), "the fake server is running");

    // The quit path: synchronous, no runtime, no lifecycle lock.
    assert!(backend.kill_managed_now(), "the signal goes out");
    assert_dead(pid, "kill_managed_now");

    assert!(!pid_file.exists(), "a killed server leaves no pid file behind");
    assert_eq!(backend.managed_pid(), None);
    assert!(
        !backend.kill_managed_now(),
        "a second call has nothing to kill"
    );

    drop(fake_home);
    clear_ggufs(&dir);
}

#[tokio::test]
async fn stop_kills_the_server_by_pid_as_well_as_by_handle() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("jade-ai-stop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = fake_server_script(&dir);
    point_ggufs(&dir, true, true);
    let fake_home = FakeHome::new(&dir);
    let pid_file = dir.join("llama-server.pid");

    let backend = InlineCompletionBackend::new();
    backend.spawn_managed_for_test(bin.to_str().unwrap()).await;
    let pid = backend.managed_pid().expect("the spawn records a pid");

    backend.stop().await;
    assert_dead(pid, "stop");
    assert_eq!(backend.status().state, AiState::Disabled);
    assert!(!pid_file.exists());

    drop(fake_home);
    clear_ggufs(&dir);
}
