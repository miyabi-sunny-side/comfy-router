pub mod config;
pub mod route;
pub mod router;

use crate::router::{ProxyReply, RouterState};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as UrlPath, Query, State},
    http::{HeaderMap, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tower_http::trace::TraceLayer;

const UPLOAD_LIMIT_BYTES: usize = 512 * 1024 * 1024;

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

#[derive(Deserialize)]
struct HistoryQuery {
    max_items: Option<usize>,
}

#[derive(Deserialize)]
struct FreeQuery {
    backend: Option<String>,
}

impl IntoResponse for ProxyReply {
    fn into_response(self) -> Response {
        match self.content_type {
            Some(ct) => (self.status, [(header::CONTENT_TYPE, ct)], self.body).into_response(),
            None => (self.status, self.body).into_response(),
        }
    }
}

pub fn app(state: Arc<RouterState>) -> Router {
    let comfy_routes = Router::new()
        .route("/prompt", post(handle_prompt))
        .route(
            "/history",
            get(handle_history_all).post(handle_history_post),
        )
        .route("/history/{id}", get(handle_history_by_id))
        .route("/queue", get(handle_queue_all).post(handle_queue_post))
        .route("/interrupt", post(handle_interrupt))
        .route("/view", get(handle_view))
        .route("/object_info", get(handle_object_info_all))
        .route("/object_info/{node}", get(handle_object_info_node))
        .route("/refmods/library", get(handle_refmods_library))
        .route("/system_stats", get(handle_system_stats))
        .route("/free", post(handle_free))
        .route(
            "/upload/image",
            post(handle_upload_image).layer(DefaultBodyLimit::max(UPLOAD_LIMIT_BYTES)),
        )
        .route(
            "/upload/mask",
            post(handle_upload_mask).layer(DefaultBodyLimit::max(UPLOAD_LIMIT_BYTES)),
        );

    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/health", get(api_health))
        .route("/api/router/status", get(api_router_status))
        .route("/internal/logs/raw", get(handle_raw_logs))
        .merge(comfy_routes.clone())
        .nest("/api", comfy_routes)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok\n"
}

async fn api_health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

async fn api_router_status(State(state): State<Arc<RouterState>>) -> Response {
    Json(state.router_status().await).into_response()
}

async fn handle_prompt(
    State(state): State<Arc<RouterState>>,
    Json(payload): Json<Value>,
) -> Response {
    state.submit_prompt(payload).await.into_response()
}

async fn handle_upload_image(
    State(state): State<Arc<RouterState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    state
        .upload("/upload/image", ct, body.to_vec())
        .await
        .into_response()
}

async fn handle_upload_mask(
    State(state): State<Arc<RouterState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    state
        .upload("/upload/mask", ct, body.to_vec())
        .await
        .into_response()
}

async fn handle_history_by_id(
    State(state): State<Arc<RouterState>>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    state.history_by_id(&id).await.into_response()
}

async fn handle_history_all(
    State(state): State<Arc<RouterState>>,
    uri: Uri,
    Query(query): Query<HistoryQuery>,
) -> Response {
    state
        .history_all(uri.query(), query.max_items)
        .await
        .into_response()
}

async fn handle_history_post(
    State(state): State<Arc<RouterState>>,
    Json(payload): Json<Value>,
) -> Response {
    state.mutate_history(payload).await.into_response()
}

async fn handle_queue_all(State(state): State<Arc<RouterState>>) -> Response {
    state.queue_all().await.into_response()
}

async fn handle_queue_post(
    State(state): State<Arc<RouterState>>,
    Json(payload): Json<Value>,
) -> Response {
    state.mutate_queue(payload).await.into_response()
}

async fn handle_interrupt(State(state): State<Arc<RouterState>>, body: Bytes) -> Response {
    let parsed = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<Value>(&body).ok()
    };
    state.interrupt(parsed).await.into_response()
}

async fn handle_view(State(state): State<Arc<RouterState>>, uri: Uri) -> Response {
    state.view(uri.query()).await.into_response()
}

async fn handle_system_stats(State(state): State<Arc<RouterState>>) -> Response {
    state.system_stats().await.into_response()
}

async fn handle_free(
    State(state): State<Arc<RouterState>>,
    Query(query): Query<FreeQuery>,
    body: Bytes,
) -> Response {
    let payload = serde_json::from_slice::<Value>(&body)
        .unwrap_or_else(|_| serde_json::json!({"unload_models": true, "free_memory": true}));
    state
        .free(query.backend.as_deref(), payload)
        .await
        .into_response()
}

async fn handle_raw_logs(State(state): State<Arc<RouterState>>) -> Response {
    state.raw_logs().await.into_response()
}

async fn handle_object_info_all(State(state): State<Arc<RouterState>>) -> Response {
    state.object_info(None).await.into_response()
}

async fn handle_object_info_node(
    State(state): State<Arc<RouterState>>,
    UrlPath(node): UrlPath<String>,
) -> Response {
    state.object_info(Some(&node)).await.into_response()
}

async fn handle_refmods_library(State(state): State<Arc<RouterState>>) -> Response {
    state.refmods_library().await.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
        routing::post as rpost,
    };
    use serde_json::json;
    use std::{
        sync::{
            Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockBackend {
        name: String,
        prompts: StdMutex<Vec<String>>,
        running: StdMutex<Vec<String>>,
        history: StdMutex<serde_json::Map<String, Value>>,
        uploads: AtomicUsize,
        frees: AtomicUsize,
        interrupts: AtomicUsize,
        files: StdMutex<std::collections::HashMap<String, Vec<u8>>>,
    }

    #[allow(clippy::too_many_lines)]
    async fn spawn_mock(name: &str) -> (u16, Arc<MockBackend>, tokio::task::JoinHandle<()>) {
        let mock = Arc::new(MockBackend {
            name: name.into(),
            ..MockBackend::default()
        });
        let m = mock.clone();
        let router = Router::new()
            .route(
                "/prompt",
                rpost({
                    let m = m.clone();
                    move |Json(body): Json<Value>| {
                        let m = m.clone();
                        async move {
                            let id = body["prompt_id"]
                                .as_str()
                                .unwrap_or("gen")
                                .to_owned();
                            m.prompts.lock().expect("lock").push(id.clone());
                            m.history.lock().expect("lock").insert(
                                id.clone(),
                                json!({
                                    "prompt": [1, id, {}, {}, []],
                                    "status": {"completed": true, "status_str": "success", "messages": [["execution_success", {"timestamp": 1000}]]},
                                    "outputs": {"92": {"images": [{"filename": format!("{}.mp4", m.name), "subfolder": "tmp", "type": "output"}]}}
                                }),
                            );
                            Json(json!({"prompt_id": id, "number": 1, "node_errors": {}}))
                        }
                    }
                }),
            )
            .route(
                "/queue",
                get({
                    let m = m.clone();
                    move || {
                        let m = m.clone();
                        async move {
                            let running: Vec<Value> = m
                                .running
                                .lock()
                                .expect("lock")
                                .iter()
                                .enumerate()
                                .map(|(i, id)| json!([i, id, {}, {}, []]))
                                .collect();
                            Json(json!({"queue_running": running, "queue_pending": []}))
                        }
                    }
                })
                .post(|| async { StatusCode::OK }),
            )
            .route(
                "/history/{id}",
                get({
                    let m = m.clone();
                    move |UrlPath(id): UrlPath<String>| {
                        let m = m.clone();
                        async move {
                            let hist = m.history.lock().expect("lock");
                            let mut out = serde_json::Map::new();
                            if let Some(entry) = hist.get(&id) {
                                out.insert(id, entry.clone());
                            }
                            Json(Value::Object(out))
                        }
                    }
                }),
            )
            .route(
                "/history",
                get({
                    let m = m.clone();
                    move || {
                        let m = m.clone();
                        async move { Json(Value::Object(m.history.lock().expect("lock").clone())) }
                    }
                })
                .post(|| async { StatusCode::OK }),
            )
            .route(
                "/upload/image",
                rpost({
                    let m = m.clone();
                    move || {
                        let m = m.clone();
                        async move {
                            m.uploads.fetch_add(1, Ordering::SeqCst);
                            Json(json!({"name": "clip.mp4", "subfolder": "", "type": "input"}))
                        }
                    }
                }),
            )
            .route(
                "/free",
                rpost({
                    let m = m.clone();
                    move || {
                        let m = m.clone();
                        async move {
                            m.frees.fetch_add(1, Ordering::SeqCst);
                            StatusCode::OK
                        }
                    }
                }),
            )
            .route(
                "/interrupt",
                rpost({
                    let m = m.clone();
                    move || {
                        let m = m.clone();
                        async move {
                            m.interrupts.fetch_add(1, Ordering::SeqCst);
                            StatusCode::OK
                        }
                    }
                }),
            )
            .route(
                "/view",
                get({
                    let m = m.clone();
                    move |uri: Uri| {
                        let m = m.clone();
                        async move {
                            let query = uri.query().unwrap_or("");
                            let filename = query
                                .split('&')
                                .find_map(|pair| pair.strip_prefix("filename="))
                                .unwrap_or("");
                            if let Some(bytes) = m.files.lock().expect("lock").get(filename) {
                                return (
                                    StatusCode::OK,
                                    [(header::CONTENT_TYPE, "video/mp4")],
                                    bytes.clone(),
                                )
                                    .into_response();
                            }
                            StatusCode::NOT_FOUND.into_response()
                        }
                    }
                }),
            )
            .route(
                "/object_info/{node}",
                get(|UrlPath(node): UrlPath<String>| async move {
                    Json(json!({ node: { "input": { "required": {} } } }))
                }),
            )
            .route(
                "/refmods/library",
                get(|| async move {
                    Json(json!([{ "name": "hero", "kind": "bundle", "tokens": 1024 }]))
                }),
            )
            .route(
                "/system_stats",
                get({
                    let m = m.clone();
                    move || {
                        let m = m.clone();
                        async move {
                            Json(json!({
                                "system": {"ram_free": 32_000_000_000_u64, "ram_total": 64_000_000_000_u64, "comfyui_version": "0.45.4"},
                                "devices": [{"name": format!("cuda:0 {}", m.name), "vram_free": 12_000_000_000_u64, "vram_total": 16_000_000_000_u64}]
                            }))
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (port, mock, handle)
    }

    async fn call(router: &Router, req: Request<Body>) -> (StatusCode, Vec<u8>) {
        let resp = router.clone().oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec();
        (status, bytes)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn routes_prompts_isolates_interrupts_swaps_models_and_frees_gpu1() {
        let (p0, m0, h0) = spawn_mock("gpu0").await;
        let (p1, m1, h1) = spawn_mock("gpu1").await;
        m1.files
            .lock()
            .expect("lock")
            .insert("upscaled.mp4".into(), b"MP4DATA".to_vec());

        let cfg = config::parse(&format!(
            r"
backends:
  - id: gpu0
    url: http://127.0.0.1:{p0}
    manage_models: true
    free_after_job: false
    receive_uploads: true
  - id: gpu1
    url: http://127.0.0.1:{p1}
    manage_models: false
    free_after_job: true
    receive_uploads: false
routes:
  - name: sr-2x
    class_types: [UpscaleModelLoader]
    backend: gpu1
default_backend: gpu0
"
        ))
        .expect("config");

        let router = app(Arc::new(RouterState::new(cfg)));

        // Upload only hits receive_uploads: true backend (gpu0)
        let (st, _) = call(
            &router,
            Request::builder()
                .method("POST")
                .uri("/upload/image")
                .header("content-type", "multipart/form-data; boundary=abc")
                .body(Body::from("dummy"))
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "upload ok");
        assert_eq!(m0.uploads.load(Ordering::SeqCst), 1, "gpu0 got upload");
        assert_eq!(m1.uploads.load(Ordering::SeqCst), 0, "gpu1 skipped upload");

        // Submit video prompt -> gpu0
        let video_body = json!({
            "prompt_id": "vid-1",
            "prompt": {"1": {"class_type": "UNETLoader", "inputs": {"unet_name": "h3.safetensors"}}}
        });
        let (st, _) = call(
            &router,
            Request::builder()
                .method("POST")
                .uri("/prompt")
                .header("content-type", "application/json")
                .body(Body::from(video_body.to_string()))
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "video prompt accepted");
        assert_eq!(
            *m0.prompts.lock().expect("lock"),
            vec!["vid-1"],
            "routed to gpu0"
        );

        // Submit upscale prompt -> gpu1
        let up_body = json!({
            "prompt_id": "up-1",
            "prompt": {"3": {"class_type": "UpscaleModelLoader", "inputs": {"model_name": "2x_ModernSpanimationV2.pth"}}}
        });
        let (st, _) = call(
            &router,
            Request::builder()
                .method("POST")
                .uri("/prompt")
                .header("content-type", "application/json")
                .body(Body::from(up_body.to_string()))
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "upscale prompt accepted");
        assert_eq!(
            *m1.prompts.lock().expect("lock"),
            vec!["up-1"],
            "routed to gpu1"
        );

        // Targeted interrupt only hits gpu1
        let (st, _) = call(
            &router,
            Request::builder()
                .method("POST")
                .uri("/interrupt")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"prompt_id":"up-1"}"#))
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "interrupt ok");
        assert_eq!(m0.interrupts.load(Ordering::SeqCst), 0, "gpu0 untouched");
        assert_eq!(m1.interrupts.load(Ordering::SeqCst), 1, "gpu1 interrupted");

        // History by id finds up-1 on gpu1
        let (st, bytes) = call(
            &router,
            Request::builder()
                .uri("/history/up-1")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "history ok");
        let hist: Value = serde_json::from_slice(&bytes).expect("json");
        assert!(hist.get("up-1").is_some(), "up-1 found in history");

        // GET /view finds file on gpu1 seamlessly
        let (st, bytes) = call(
            &router,
            Request::builder()
                .uri("/view?filename=upscaled.mp4&type=output")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "view found file on gpu1");
        assert_eq!(bytes, b"MP4DATA", "exact file bytes streamed");

        // Switching model on gpu0 triggers /free ONLY on gpu0
        let still_body = json!({
            "prompt_id": "still-1",
            "prompt": {"1": {"class_type": "UNETLoader", "inputs": {"unet_name": "qwen.safetensors"}}}
        });
        let (st, _) = call(
            &router,
            Request::builder()
                .method("POST")
                .uri("/prompt")
                .header("content-type", "application/json")
                .body(Body::from(still_body.to_string()))
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "still prompt accepted");
        assert!(
            m0.frees.load(Ordering::SeqCst) >= 1,
            "gpu0 freed on model swap"
        );

        // Wait briefly for gpu1's free_after_job watcher to trigger
        tokio::time::sleep(Duration::from_millis(650)).await;
        assert!(
            m1.frees.load(Ordering::SeqCst) >= 1,
            "gpu1 auto-freed after job"
        );

        // Merged system_stats lists both GPUs
        let (st, bytes) = call(
            &router,
            Request::builder()
                .uri("/system_stats")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "system_stats ok");
        let stats: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            stats["devices"].as_array().expect("devs").len(),
            2,
            "2 devices merged"
        );

        // Router status endpoint works for home-dock
        let (st, bytes) = call(
            &router,
            Request::builder()
                .uri("/api/router/status")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "router status ok");
        let router_info: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            router_info["backends"].as_array().expect("backends").len(),
            2,
            "2 backends reported"
        );

        // Object info proxies to default backend (needed for RefMod / custom node discovery)
        let (st, bytes) = call(
            &router,
            Request::builder()
                .uri("/object_info/MiniMaxH3RefModsLoader")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "object_info ok");
        let obj: Value = serde_json::from_slice(&bytes).expect("json");
        assert!(obj.get("MiniMaxH3RefModsLoader").is_some());

        let (st, bytes) = call(
            &router,
            Request::builder()
                .uri("/refmods/library")
                .body(Body::empty())
                .expect("req"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "refmods library ok");
        let lib: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(lib[0]["name"], "hero", "refmods library proxied");

        h0.abort();
        h1.abort();
    }

    #[tokio::test]
    async fn secondary_backend_runs_in_parallel_while_primary_is_slow() {
        let slow_router = Router::new().route(
            "/prompt",
            rpost(|Json(body): Json<Value>| async move {
                tokio::time::sleep(Duration::from_millis(450)).await;
                let id = body["prompt_id"].as_str().unwrap_or("s").to_owned();
                Json(json!({"prompt_id": id, "number": 1}))
            }),
        );
        let l0 = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let p0 = l0.local_addr().expect("addr").port();
        let h0 = tokio::spawn(async move {
            let _ = axum::serve(l0, slow_router).await;
        });

        let (p1, _m1, h1) = spawn_mock("gpu1").await;
        let cfg = config::parse(&format!(
            r"
backends:
  - id: gpu0
    url: http://127.0.0.1:{p0}
    manage_models: false
  - id: gpu1
    url: http://127.0.0.1:{p1}
    manage_models: false
routes:
  - name: sr-2x
    class_types: [UpscaleModelLoader]
    backend: gpu1
default_backend: gpu0
"
        ))
        .expect("config");

        let router = app(Arc::new(RouterState::new(cfg)));
        let r0 = router.clone();
        let slow_fut = tokio::spawn(async move {
            call(
                &r0,
                Request::builder()
                    .method("POST")
                    .uri("/prompt")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"prompt_id": "slow", "prompt": {"1": {"class_type": "UNETLoader", "inputs": {}}}}).to_string(),
                    ))
                    .expect("req"),
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        let t0 = Instant::now();
        let (st, _) = call(
            &router,
            Request::builder()
                .method("POST")
                .uri("/prompt")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"prompt_id": "fast", "prompt": {"3": {"class_type": "UpscaleModelLoader", "inputs": {}}}}).to_string(),
                ))
                .expect("req"),
        )
        .await;
        let elapsed = t0.elapsed();
        assert_eq!(st, StatusCode::OK, "gpu1 succeeded");
        assert!(
            elapsed < Duration::from_millis(250),
            "gpu1 was blocked by slow gpu0: took {elapsed:?}"
        );

        let (st0, _) = slow_fut.await.expect("join");
        assert_eq!(st0, StatusCode::OK, "gpu0 also completed");
        h0.abort();
        h1.abort();
    }
}
