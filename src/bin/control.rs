//! 控制代理：常驻 18084，只管查状态和启停重启主服务，主密钥鉴权。
use axum::{extract::State, http::{HeaderMap, StatusCode}, response::Json, routing::{get, post}, Router};
use serde::Deserialize;
use std::{process::Command, sync::Arc, time::Duration};
use tokio::sync::Mutex;

struct Ctl { token: Option<String>, rate: Mutex<Vec<std::time::Instant>> }

fn key_ok(ctl: &Ctl, headers: &HeaderMap) -> bool {
    let key = headers.get("x-yieyu-key").and_then(|v| v.to_str().ok());
    ctl.token.as_deref().is_none_or(|t| key == Some(t))
}
async fn limited(ctl: &Ctl) -> bool {
    let mut hits = ctl.rate.lock().await;
    hits.retain(|t| t.elapsed() < Duration::from_secs(60));
    hits.push(std::time::Instant::now());
    hits.len() > 30
}
fn svc(args: &[&str]) -> (bool, String) {
    match Command::new("systemctl").args(args).output() {
        Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Err(e) => (false, e.to_string()),
    }
}
fn state() -> (String, String) {
    let (_, active) = svc(&["is-active", "yieyu-music-rust-api"]);
    let (_, pid) = svc(&["show", "-p", "MainPID", "--value", "yieyu-music-rust-api"]);
    (active, pid)
}
fn deny() -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"ok":false,"error":{"code":"YIEYU_UNAUTHORIZED","message":"主密钥不对"}})))
}
async fn status(State(ctl): State<Arc<Ctl>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !key_ok(&ctl, &headers) { return deny(); }
    let (active, pid) = state();
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"state":if active=="active"{"running"}else{"stopped"},"pid":pid})))
}
#[derive(Deserialize, Default)]
struct Confirm { confirm: Option<bool> }
async fn start(State(ctl): State<Arc<Ctl>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !key_ok(&ctl, &headers) { return deny(); }
    if limited(&ctl).await { return (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"ok":false}))); }
    if state().0 == "active" {
        return (StatusCode::OK, Json(serde_json::json!({"ok":true,"state":"already_running"})));
    }
    let (ok, _) = svc(&["start", "yieyu-music-rust-api"]);
    (StatusCode::OK, Json(serde_json::json!({"ok":ok,"state":state().0})))
}
async fn stop(State(ctl): State<Arc<Ctl>>, headers: HeaderMap, Json(req): Json<Confirm>) -> (StatusCode, Json<serde_json::Value>) {
    if !key_ok(&ctl, &headers) { return deny(); }
    if req.confirm != Some(true) {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok":false,"error":{"code":"YIEYU_CONFIRM_REQUIRED","message":"关闭要确认"}})));
    }
    if limited(&ctl).await { return (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"ok":false}))); }
    let (ok, _) = svc(&["stop", "yieyu-music-rust-api"]);
    (StatusCode::OK, Json(serde_json::json!({"ok":ok,"state":state().0})))
}
async fn restart(State(ctl): State<Arc<Ctl>>, headers: HeaderMap, Json(req): Json<Confirm>) -> (StatusCode, Json<serde_json::Value>) {
    if !key_ok(&ctl, &headers) { return deny(); }
    if req.confirm != Some(true) {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok":false,"error":{"code":"YIEYU_CONFIRM_REQUIRED","message":"重启要确认"}})));
    }
    if limited(&ctl).await { return (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"ok":false}))); }
    let (ok, _) = svc(&["restart", "yieyu-music-rust-api"]);
    let mut healthy = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(r) = reqwest::get("http://127.0.0.1:18083/yieyu/v1/health").await {
            if r.status().is_success() { healthy = true; break; }
        }
    }
    (StatusCode::OK, Json(serde_json::json!({"ok":ok && healthy,"state":state().0,"healthy":healthy})))
}
#[tokio::main]
async fn main() {
    let ctl = Arc::new(Ctl {
        token: std::env::var("PUBLIC_TOKEN").ok().filter(|s| !s.is_empty()),
        rate: Mutex::new(Vec::new()),
    });
    let router = Router::new()
        .route("/yieyu/v1/control/status", get(status))
        .route("/yieyu/v1/control/start", post(start))
        .route("/yieyu/v1/control/stop", post(stop))
        .route("/yieyu/v1/control/restart", post(restart))
        .with_state(ctl);
    let addr = std::env::var("CONTROL_ADDR").unwrap_or_else(|_| "0.0.0.0:18084".into());
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    eprintln!("yieyu control agent listening {addr}");
    axum::serve(listener, router).await.expect("serve");
}
