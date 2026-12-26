/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// http.rs — HTTP/WebSocket API SiaDeskService.
//
// Клиенту (SiaDeskClientAvlNew):
//   POST /api/auth/login            — вход, выдаёт токен сессии (роль admin/view)
//   GET  /api/health                — живой ли сервер
//   GET  /api/info                  — геометрия экрана
//   GET  /api/screen.jpg?key=…      — один кадр JPEG
//   GET  /api/screen.png?key=…      — один кадр PNG
//   WS   /tiles?key=…               — тайловый поток (только изменившиеся плитки)
//   WS   /ws?key=…                  — ввод: мышь, клавиатура
//
// Настройке (SiaDeskServer) — только с самого ПК (127.0.0.1):
//   GET/POST /api/config, GET /api/status, GET /api/log
//   POST /api/manage/service {action}, POST /api/manage/shutdown
//   POST /api/auth/register, POST /api/auth/reset

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{body::{Body, Bytes}, Json, Router};
use futures_util::stream;

use crate::auth;
use crate::capture;
use crate::clipboard::{self, ClipStore};
use crate::codec::{ChromaMode, TileGridEncoder};
use crate::config::{log_line_path, Config};
use crate::demo;
use crate::files;

/// Состояние сервера: настройки, пути, сессии.
pub struct AppState {
    pub cfg: RwLock<Config>,
    pub config_path: std::path::PathBuf,
    pub log_path: std::path::PathBuf,
    pub started: Instant,
    /// Папка EXE — там лежит credentials.bin (регистрация владельца).
    pub exe_dir: std::path::PathBuf,
    /// Активные сессии: токен → срок и роль.
    pub sessions: Arc<Mutex<HashMap<String, Session>>>,
    /// Хранилище пакетов буфера обмена.
    pub clip: Option<Arc<ClipStore>>,
    /// Этап 1: единственный активный лёгкий JSON-паспорт.
    pub passports: Arc<crate::passport::PassportStore>,
    /// Этап 2: сессии передачи реальных байтов по вставленному JSON-паспорту.
    pub stage2: Arc<crate::stage2::Stage2Store>,
    /// Кто представился службе: роль → (номер узла, имя ПК, время).
    /// По этим записям в паспорт копирования подставляется номер получателя.
    pub nodes: Mutex<HashMap<String, (String, String, u64)>>,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub exp: u64,
    pub role: String,
    pub login: String,
    /// DeviceId, с которого выполнен вход; пусто — старый режим без ключа.
    pub device: String,
}

pub fn token_valid(sessions: &Mutex<HashMap<String, Session>>, token: &str) -> bool {
    token_role(sessions, token).is_some()
}

pub fn token_role(sessions: &Mutex<HashMap<String, Session>>, token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    let now = now_secs();
    let mut m = match sessions.lock() {
        Ok(m) => m,
        Err(_) => return None,
    };
    match m.get(token) {
        Some(s) if s.exp > now => Some(s.role.clone()),
        Some(_) => {
            m.remove(token);
            None
        }
        None => None,
    }
}

// ------------------------------ активные подключения ------------------------------

/// Прямые подключения к этому ПК (/tiles — экран, /ws — ввод).
static CONTROL_CONNS: AtomicUsize = AtomicUsize::new(0);

/// RAII-счётчик соединения: +1 при создании, -1 при закрытии (Drop).
pub struct ConnGuard;

impl ConnGuard {
    pub fn control() -> Self {
        CONTROL_CONNS.fetch_add(1, AtomicOrdering::SeqCst);
        ConnGuard
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        CONTROL_CONNS.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

pub fn conn_count() -> usize {
    CONTROL_CONNS.load(AtomicOrdering::SeqCst)
}

// ------------------------------ параметры кадра ------------------------------

#[derive(Clone)]
pub struct StreamParams {
    pub mode: String,
    pub quality: u8,
    pub fps: u32,
    pub scale: f32,
    /// Область экрана (x,y,w,h) — «серверное приближение».
    pub crop: Option<(i32, i32, i32, i32)>,
}

impl AppState {
    pub fn stream_params(&self, q: &HashMap<String, String>) -> StreamParams {
        let cfg = self.cfg.read().unwrap();
        let mode_raw = q.get("mode").cloned().unwrap_or_else(|| cfg.mode.clone());
        let mode = if mode_raw == "primary" { "primary" } else { "high" }.to_string();
        let quality = q
            .get("quality")
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(cfg.quality)
            .clamp(1, 100);
        let fps = q
            .get("fps")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(cfg.fps)
            .clamp(1, 30);
        let scale = q
            .get("scale")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(cfg.scale)
            .clamp(0.1, 1.0);
        let g = |k: &str| q.get(k).and_then(|v| v.parse::<i32>().ok());
        let mon = q
            .get("mon")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        let crop = if mon > 0 {
            capture::crop_for_monitor(&mode, mon)
        } else {
            match (g("x"), g("y"), g("w"), g("h")) {
                (Some(x), Some(y), Some(w), Some(h)) if w > 0 && h > 0 => Some((x, y, w, h)),
                _ => None,
            }
        };
        StreamParams { mode, quality, fps, scale, crop }
    }

    fn cfg_clone(&self) -> Config {
        self.cfg.read().unwrap().clone()
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn issue_session(st: &AppState, role: &str, login: &str, device: &str) -> String {
    let token = auth::new_token();
    let exp = now_secs() + 15 * 60;
    if let Ok(mut m) = st.sessions.lock() {
        m.insert(token.clone(), Session { exp, role: role.to_string(), login: login.to_string(), device: device.to_string() });
    }
    token
}

fn session_valid(st: &AppState, token: &str) -> bool {
    token_valid(&st.sessions, token)
}

/// Доступ к экрану/потоку: только с действующим токеном и зарегистрированным сервером.
fn authorized(st: &AppState, q: &HashMap<String, String>) -> bool {
    if !auth::is_registered(&st.exe_dir) {
        return false;
    }
    match q.get("key") {
        Some(k) => session_valid(st, k),
        None => false,
    }
}

/// Настройки и служебные команды — только с самого ПК.
fn is_local(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Ключ устройства можно пропустить только при явно включённом доверии и
/// только для: loopback; подсети, реально назначенной интерфейсу этого ПК;
/// либо адреса/CIDR, который администратор вручную добавил в
/// extra_trusted_ips. Произвольные частные сети (10/8, 172.16/12 и т.п.)
/// сами по себе не доверяются.
fn lan_trusted(st: &AppState, addr: &SocketAddr) -> bool {
    let cfg = match st.cfg.read() { Ok(c) => c, Err(_) => return false };
    if !cfg.trust_local_network { return false; }
    crate::networks::is_local_address(addr)
        || crate::networks::allowed_by_extra_rules(addr.ip(), &cfg.extra_trusted_ips)
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(root_info))
        .route("/api/health", get(api_health))
        .route("/api/info", get(api_info))
        .route("/api/monitors", get(api_monitors))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/open", post(auth_open))
        .route("/api/auth/register", post(auth_register))
        .route("/api/auth/reset", post(auth_reset))
        .route("/api/auth/clients", get(clients_list))
        .route("/api/auth/clients/save", post(client_save))
        .route("/api/auth/clients/delete", post(client_delete))
        .route("/api/devices", get(devices_list).post(device_create))
        .route("/api/devices/revoke", post(device_revoke))
        .route("/api/screen.jpg", get(screen_jpg))
        .route("/api/screen.png", get(screen_png))
        .route("/stream.mjpg", get(stream_mjpg))
        .route("/api/config", get(api_config_get).post(api_config_post))
        .route("/api/status", get(api_status))
        .route("/api/log", get(api_log))
        .route("/api/manage/service", post(api_manage_service))
        .route("/api/manage/shutdown", post(api_manage_shutdown))
        // Буфер обмена: файлы, папки, текст, картинка.
        .route("/api/clipboard/prepare", post(clipboard::prepare))
        .route("/api/clipboard/server-offer", post(clipboard::server_offer))
        .route("/api/clipboard/chunk", post(clipboard::chunk))
        .route("/api/clipboard/state", post(clipboard::set_state))
        .route("/api/clipboard/pending", get(clipboard::pending))
        .route("/api/clipboard/res", get(clipboard::res))
        .route("/api/clipboard/done", post(clipboard::done))
        .route("/api/clipboard/request", post(clipboard::request))
        .route("/api/clipboard/requests", get(clipboard::requests))
        .route("/api/clipboard/request/done", post(clipboard::request_done))
        // Этап 1: один активный лёгкий JSON-паспорт (без байтов файлов).
        .route("/api/passport/publish", post(crate::passport::publish))
        .route("/api/passport/current", get(crate::passport::current))
        // Этап 2: реальные данные по паспорту — только после вставки JSON в цель.
        .route("/api/stage2/request", post(crate::stage2::request))
        .route("/api/stage2/requests", get(crate::stage2::requests))
        .route("/api/stage2/chunk", post(crate::stage2::chunk))
        .route("/api/stage2/done", post(crate::stage2::done))
        .route("/api/stage2/status", get(crate::stage2::status))
        .route("/api/stage2/res", get(crate::stage2::res))
        // Кто есть кто: обе программы представляются службе своим номером узла.
        .route("/api/node/announce", post(node_announce))
        .route("/api/demo/on", post(demo_on))
        .route("/api/demo/off", post(demo_off))
        .route("/api/demo/status", get(demo_status))
        .route("/api/demo/frame.png", get(demo_png))
        .route("/api/files/list", get(files::list))
        .route("/api/files/get", get(files::get))
        .route("/api/files/put", post(files::put))
        .route("/api/files/mkdir", post(files::mkdir))
        .route("/tiles", get(tiles_ws))
        .route("/ws", get(ws_input))
        // Диагностика DPI: какие размеры экрана видит служба и куда реально ставится курсор.
        .route("/api/dpi", get(api_dpi))
        // Мобильный клиент: страница, стили и скрипт вшиты в exe (static/m).
        .route("/m", get(page_m))
        .route("/m/", get(page_m))
        .route("/m/m.css", get(page_m_css))
        .route("/m/m.js", get(page_m_js))
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any),
        )
        .with_state(state)
}

async fn root_info(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "service": "SiaDeskService",
        "instance_id": crate::instance::instance_id(),
        "version": env!("CARGO_PKG_VERSION"),
        "pc": pc_name(),
        "node": node_id(&st),
        "uptime_sec": st.started.elapsed().as_secs(),
    }))
}

/// Номер этого узла: «unix-время-случайные байты». Нужен обеим сторонам,
/// чтобы в пакете копирования было видно, кто именно отправитель.
fn node_id(st: &AppState) -> String {
    st.cfg
        .read()
        .map(|c| c.book_number.clone())
        .unwrap_or_default()
}

// ------------------------------ мобильный клиент ------------------------------
// Страница живёт внутри службы: телефон открывает http://<адрес>:48803/m,
// тот же адрес годится для обычного браузера на ПК. Файлы вшиты в exe.

async fn page_m() -> Response {
    page("text/html; charset=utf-8", include_str!("../static/m/index.html"))
}

async fn page_m_css() -> Response {
    page("text/css; charset=utf-8", include_str!("../static/m/m.css"))
}

async fn page_m_js() -> Response {
    page("application/javascript; charset=utf-8", include_str!("../static/m/m.js"))
}

fn page(content_type: &'static str, body: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
        ],
        body,
    )
        .into_response()
}

async fn api_health(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "service": "SiaDeskService",
        "instance_id": crate::instance::instance_id(),
        "uptime_sec": st.started.elapsed().as_secs(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

// ------------------------------ узлы ------------------------------

#[derive(serde::Deserialize)]
pub struct NodeBody {
    pub role: String,
    pub node: String,
    #[serde(default)]
    pub pc: String,
}

/// Программа представляется службе: «я клиент/сервер, мой номер такой-то».
/// Нужно для паспорта копирования — чтобы у получателя был его номер, а не пусто.
async fn node_announce(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    Json(b): Json<NodeBody>,
) -> Response {
    if !crate::clipboard::allowed(&st, &addr, &q) {
        return (StatusCode::UNAUTHORIZED, "нужен вход").into_response();
    }

    let role = b.role.trim().to_lowercase();
    let node = b.node.trim().to_string();

    if role.is_empty() || node.is_empty() || node.len() > 64 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "плохая роль или номер узла"})),
        )
            .into_response();
    }

    if let Ok(mut nodes) = st.nodes.lock() {
        let changed = nodes.get(&role).map(|v| v.0 != node).unwrap_or(true);
        nodes.insert(role.clone(), (node.clone(), b.pc.clone(), now_secs()));

        if changed {
            let who = if b.pc.trim().is_empty() {
                node.clone()
            } else {
                format!("«{}» ({node})", b.pc.trim())
            };

            log_line_path(&st.log_path, &format!("узел: {role} {who}"));
        }
    }

    Json(serde_json::json!({"ok": true, "role": role, "node": node})).into_response()
}

async fn api_info(State(st): State<Arc<AppState>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let p = st.stream_params(&q);
    let mode = p.mode.clone();
    let info = tokio::task::spawn_blocking(move || capture::info(&mode))
        .await
        .ok();

    match info {
        Some(i) => Json(serde_json::json!({
            "ok": true,
            "width": i.width,
            "height": i.height,
            "dpi": i.dpi,
            "scale": i.scale,
            "mode": i.mode,
            "virtual_screen": i.virtual_screen,
            "pc": pc_name(),
            "node": node_id(&st),
            "version": env!("CARGO_PKG_VERSION"),
        }))
        .into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, "экран недоступен").into_response(),
    }
}

async fn api_monitors(State(_st): State<Arc<AppState>>, Query(_q): Query<HashMap<String, String>>) -> Response {
    Json(crate::monitor::json()).into_response()
}

/// Диагностика DPI: сколько служба видит пикселей и куда её слушается курсор.
/// Нужна, чтобы не гадать, почему клик уезжает при масштабе экрана 125%.
/// Только с ключом сессии: процедура двигает настоящий курсор (и возвращает его).
async fn api_dpi(State(st): State<Arc<AppState>>, Query(q): Query<HashMap<String, String>>) -> Response {
    if !authorized(&st, &q) {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    }
    use windows_sys::Win32::UI::HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SetCursorPos, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
        SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    let probe = tokio::task::spawn_blocking(move || unsafe {
        let mut p = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut p);
        let saved = (p.x, p.y);

        let plain = serde_json::json!({
            "screen_w": GetSystemMetrics(SM_CXSCREEN),
            "screen_h": GetSystemMetrics(SM_CYSCREEN),
            "virt_x": GetSystemMetrics(SM_XVIRTUALSCREEN),
            "virt_y": GetSystemMetrics(SM_YVIRTUALSCREEN),
            "virt_w": GetSystemMetrics(SM_CXVIRTUALSCREEN),
            "virt_h": GetSystemMetrics(SM_CYVIRTUALSCREEN),
        });

        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let aware = serde_json::json!({
            "screen_w": GetSystemMetrics(SM_CXSCREEN),
            "screen_h": GetSystemMetrics(SM_CYSCREEN),
            "virt_w": GetSystemMetrics(SM_CXVIRTUALSCREEN),
            "virt_h": GetSystemMetrics(SM_CYVIRTUALSCREEN),
        });

        // Куда служба может поставить курсор: 1200,700 — точка в физических пикселях.
        let _ = SetCursorPos(1200, 700);
        let mut a = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut a);
        let landed = (a.x, a.y);

        let _ = SetCursorPos(saved.0, saved.1);

        serde_json::json!({
            "ok": true,
            "plain": plain,
            "aware": aware,
            "asked": [1200, 700],
            "landed": [landed.0, landed.1],
            "saved_cursor": [saved.0, saved.1],
        })
    })
    .await;

    match probe {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ------------------------------ вход ------------------------------

#[derive(serde::Deserialize)]
struct AuthBody {
    login: String,
    password: String,
    #[serde(default)]
    mode: String,
    /// Версия клиента, который входит: пишем её в журнал.
    #[serde(default)]
    client: String,
    /// Ключ доверенного устройства. Нужен, если на сервере уже есть устройства.
    #[serde(default)]
    device_key: String,
}

#[derive(serde::Deserialize)]
struct DeviceBody {
    name: String,
}

#[derive(serde::Deserialize)]
struct DeviceRevokeBody {
    id: String,
}

/// Список доверенных устройств — только с самого сервера.
async fn devices_list(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    let cfg = st.cfg_clone();
    let trust_lan = cfg.trust_local_network;
    Json(serde_json::json!({
        "ok": true,
        "devices": auth::list_devices(&st.exe_dir),
        // Для локального пульта: при доверенной LAN ключ при входе с этого ПК не нужен.
        "required": !trust_lan,
        "trust_local_network": trust_lan,
        "local_networks": crate::networks::local_networks_cidr(),
        "extra_trusted_ips": cfg.extra_trusted_ips
    }))
    .into_response()
}

/// Создать ключ устройства. Ключ возвращается ОДИН раз; на сервере хранится хеш.
async fn device_create(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(b): Json<DeviceBody>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    match auth::create_device(&st.exe_dir, &b.name) {
        Ok((device, key)) => Json(serde_json::json!({
            "ok": true,
            "device": device,
            "key": key,
            "notice": "Ключ показывается один раз — сохраните его на устройстве"
        }))
        .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e})))
            .into_response(),
    }
}

/// Отозвать устройство. Все сессии этого DeviceId сразу гасятся.
async fn device_revoke(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(b): Json<DeviceRevokeBody>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    match auth::revoke_device(&st.exe_dir, &b.id) {
        Ok(_) => {
            if let Ok(mut m) = st.sessions.lock() {
                m.retain(|_, s| s.device != b.id);
            }
            log_line_path(&st.log_path, &format!("устройство отозвано: {}", b.id));
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e})))
            .into_response(),
    }
}

async fn auth_login(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(b): Json<AuthBody>,
) -> Response {
    match auth::verify_from(&st.exe_dir, &b.login, &b.password, addr.ip()) {
        Ok(Some(user)) => {
            // Доверенная локальная сеть: при включённом чекбоксе и только с
            // loopback/частного IPv4-адреса достаточно логина и пароля.
            // Снаружи и при выключенном доверии ключ устройства обязателен всегда.
            let trusted_lan = lan_trusted(&st, &addr);
            let device = if trusted_lan {
                None
            } else {
                match auth::verify_device(&st.exe_dir, &b.device_key) {
                    Ok(Some(d)) => Some(d),
                    _ => {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(serde_json::json!({
                                "ok": false,
                                "error": "Неверный логин, пароль или ключ устройства"
                            })),
                        )
                            .into_response();
                    }
                }
            };
            let device_id = device.as_ref().map(|d| d.id.clone()).unwrap_or_default();
            let device_name = device.as_ref().map(|d| d.name.clone()).unwrap_or_default();
            // Режимы book/view могут только ПОНИЗИТЬ права до просмотра.
            let role = if b.mode.eq_ignore_ascii_case("book") || b.mode.eq_ignore_ascii_case("view") {
                auth::ROLE_VIEW.to_string()
            } else {
                user.role.clone()
            };
            let token = issue_session(&st, &role, &user.login, &device_id);
            // Версия клиента видна в журнале: сразу понятно, кто именно вошёл.
            let who = if b.client.trim().is_empty() {
                "версия клиента не указана".to_string()
            } else {
                format!("клиент {}", b.client.trim())
            };
            let who = if device_name.is_empty() {
                if trusted_lan { format!("{who}, доверенная локальная сеть (без ключа устройства)") } else { who }
            } else {
                format!("{who}, устройство «{device_name}»")
            };

            log_line_path(&st.log_path, &format!("вход: {} (роль {role}) — {who}", user.login));
            Json(serde_json::json!({
                "ok": true,
                "token": token,
                "role": role,
                "login": user.login,
                "device": device_name,
                "expires_in": 900
            }))
            .into_response()
        }
        Ok(None) => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "ok": false,
                "error": "Неверный логин или пароль (или пользователь выключен)"
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

/// Прежний открытый доступ полностью отключён: без логина, пароля и ключа
/// устройства токен не выдаётся никогда, даже если open_access осталось true
/// в старом config.json. Маршрут сохранён только как явный отказ 403.
#[derive(serde::Deserialize, Default)]
struct OpenBody {
    #[serde(default)]
    mode: String,
}

#[derive(serde::Deserialize, Default)]
struct OpenQuery {
    #[serde(default)]
    access: String,
}

async fn auth_open(
    State(_st): State<Arc<AppState>>,
    Query(_q): Query<OpenQuery>,
    _body: Option<Json<OpenBody>>,
) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "ok": false,
            "error": "Вход только по логину, паролю и ключу устройства"
        })),
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct RegisterBody {
    login: String,
    password: String,
    #[serde(default)]
    password2: String,
    #[serde(default)]
    change: bool,
}

/// Первая настройка владельца или смена логина/пароля — только с этого ПК.
async fn auth_register(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(b): Json<RegisterBody>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    if !b.password2.is_empty() && b.password != b.password2 {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": "Пароли не совпадают"})))
            .into_response();
    }
    match auth::register(&st.exe_dir, &b.login, &b.password, b.change) {
        Ok(_) => {
            log_line_path(&st.log_path, "владелец настроен (локально)");
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "ok": false, "error": e })))
            .into_response(),
    }
}

async fn auth_reset(State(st): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    match auth::reset(&st.exe_dir) {
        Ok(_) => {
            log_line_path(&st.log_path, "регистрация сброшена (локально)");
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "ok": false, "error": e })))
            .into_response(),
    }
}

// ------------------------------ дополнительные клиенты ------------------------------

#[derive(serde::Deserialize)]
struct ClientSaveBody {
    #[serde(default)]
    original_login: String,
    login: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    allowed_ip: String,
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(serde::Deserialize)]
struct ClientDeleteBody {
    login: String,
}

/// Таблица дополнительных клиентов — только с самого сервера (локальный пульт).
async fn clients_list(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    Json(serde_json::json!({
        "ok": true,
        "owner_login": auth::stored_login(&st.exe_dir),
        "clients": auth::list_clients(&st.exe_dir)
    }))
    .into_response()
}

async fn client_save(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(b): Json<ClientSaveBody>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    match auth::save_client(
        &st.exe_dir,
        &b.original_login,
        &b.login,
        &b.password,
        &b.allowed_ip,
        b.enabled,
    ) {
        Ok(_) => {
            log_line_path(
                &st.log_path,
                &format!("клиенты доступа: сохранён логин «{}»", b.login.trim()),
            );
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

async fn client_delete(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(b): Json<ClientDeleteBody>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }
    match auth::delete_client(&st.exe_dir, &b.login) {
        Ok(_) => {
            log_line_path(
                &st.log_path,
                &format!("клиенты доступа: удалён логин «{}»", b.login.trim()),
            );
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

// ------------------------------ демо ------------------------------

/// Включить демо: кадры рисует сама служба (demo.rs), реальный экран не снимается.
/// Только с самого ПК — снаружи демо не включают.
async fn demo_on(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }

    demo::set_enabled(true);
    log_line_path(&st.log_path, "демо: включено — кадры рисует служба (шарики, часы, тумблер)");

    Json(serde_json::json!({"ok": true, "demo": true})).into_response()
}

/// Выключить демо: поток снова снимает настоящий экран.
async fn demo_off(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }

    demo::set_enabled(false);
    log_line_path(&st.log_path, "демо: выключено — поток снова с настоящего экрана");

    Json(serde_json::json!({"ok": true, "demo": false})).into_response()
}

/// Состояние демо: включено ли сейчас.
async fn demo_status(State(st): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }

    Json(serde_json::json!({"ok": true, "demo": demo::enabled()})).into_response()
}

/// Один кадр демо в PNG — чтобы настройка могла показать, что служба отдаёт.
/// Это ровно тот кадр, который уходит клиенту в потоке.
async fn demo_png(State(_st): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "только с самого сервера"})))
            .into_response();
    }

    let res = tokio::task::spawn_blocking(|| {
        let (rgb, w, h) = demo::render_rgb();
        capture::encode_png(&rgb, w, h)
    })
    .await;

    match res {
        Ok(Ok(bytes)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ------------------------------ кадры ------------------------------

async fn screen_jpg(State(st): State<Arc<AppState>>, Query(q): Query<HashMap<String, String>>) -> Response {
    if !authorized(&st, &q) {
        return (StatusCode::UNAUTHORIZED, "access key required").into_response();
    }
    let p = st.stream_params(&q);
    let res = tokio::task::spawn_blocking(move || {
        capture::grab_jpeg_ex_crop(&p.mode, p.quality, p.scale, p.crop)
    })
    .await;

    match res {
        Ok(Ok(bytes)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn stream_mjpg(State(st): State<Arc<AppState>>, Query(q): Query<HashMap<String, String>>) -> Response {
    if !authorized(&st, &q) {
        return (StatusCode::UNAUTHORIZED, "access key required").into_response();
    }
    let p = st.stream_params(&q);
    let fps = p.fps.max(1) as u64;
    let body = Body::from_stream(stream::unfold(p, move |p| async move {
        loop {
            tokio::time::sleep(Duration::from_millis(1000 / fps)).await;
            let pp = p.clone();
            let res = tokio::task::spawn_blocking(move || {
                capture::grab_jpeg_ex_crop(&pp.mode, pp.quality, pp.scale, pp.crop)
            })
            .await;
            if let Ok(Ok(bytes)) = res {
                let mut frame = Vec::with_capacity(bytes.len() + 96);
                frame.extend_from_slice(b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ");
                frame.extend_from_slice(bytes.len().to_string().as_bytes());
                frame.extend_from_slice(b"\r\n\r\n");
                frame.extend_from_slice(&bytes);
                frame.extend_from_slice(b"\r\n");
                return Some((Ok::<Bytes, std::io::Error>(Bytes::from(frame)), p));
            }
        }
    }));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "multipart/x-mixed-replace; boundary=frame")
        .header(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")
        .body(body)
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "stream").into_response())
}

async fn screen_png(State(st): State<Arc<AppState>>, Query(q): Query<HashMap<String, String>>) -> Response {
    if !authorized(&st, &q) {
        return (StatusCode::UNAUTHORIZED, "access key required").into_response();
    }
    let mode = st.cfg_clone().mode;
    let res = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let shot = capture::grab(&mode)?;
        capture::encode_png(&shot.rgb, shot.width, shot.height)
    })
    .await;

    match res {
        Ok(Ok(bytes)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ------------------------------ настройки и состояние (для GUI) ------------------------------

async fn api_config_get(State(st): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, "только с самого сервера").into_response();
    }
    Json(serde_json::json!({ "ok": true, "config": st.cfg_clone() })).into_response()
}

async fn api_config_post(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, "только с самого сервера").into_response();
    }
    let mut cfg = st.cfg_clone();

    if let Some(v) = body.get("mode").and_then(|x| x.as_str()) {
        cfg.mode = if v == "primary" { "primary".into() } else { "high".into() };
    }
    if let Some(v) = body.get("quality").and_then(|x| x.as_u64()) {
        cfg.quality = (v as u8).clamp(1, 100);
    }
    if let Some(v) = body.get("fps").and_then(|x| x.as_u64()) {
        cfg.fps = (v as u32).clamp(1, 30);
    }
    if let Some(v) = body.get("scale").and_then(|x| x.as_f64()) {
        cfg.scale = (v as f32).clamp(0.1, 1.0);
    }
    if let Some(v) = body.get("port").and_then(|x| x.as_u64()) {
        cfg.port = Some((v as u16).max(1));
    }
    if let Some(v) = body.get("bind").and_then(|x| x.as_str()) {
        if !v.trim().is_empty() {
            cfg.bind = v.trim().to_string();
        }
    }
    if let Some(v) = body.get("draw_cursor").and_then(|x| x.as_bool()) {
        cfg.draw_cursor = v;
    }
    if let Some(v) = body.get("trust_local_network").and_then(|x| x.as_bool()) {
        cfg.trust_local_network = v;
    }
    if let Some(v) = body.get("extra_trusted_ips") {
        let raw: Vec<String> = match v {
            serde_json::Value::String(s) => vec![s.clone()],
            serde_json::Value::Array(items) => items.iter()
                .filter_map(|x| x.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        };
        match crate::networks::parse_extra_rules(&raw) {
            Ok(rules) => cfg.extra_trusted_ips = rules,
            Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
        }
    }

    cfg = cfg.normalized();
    cfg.save(&st.config_path);
    capture::set_draw_cursor(cfg.draw_cursor);

    log_line_path(
        &st.log_path,
        &format!(
            "настройки обновлены: mode={} quality={} fps={} scale={} draw_cursor={} trust_local_network={} extra_trusted_ips={}",
            cfg.mode, cfg.quality, cfg.fps, cfg.scale, cfg.draw_cursor, cfg.trust_local_network, cfg.extra_trusted_ips.join(",")
        ),
    );

    *st.cfg.write().unwrap() = cfg.clone();
    Json(serde_json::json!({ "ok": true, "config": cfg })).into_response()
}

async fn api_status(State(st): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, "только с самого сервера").into_response();
    }
    let cfg = st.cfg_clone();
    let sessions = st.sessions.lock().map(|m| m.len()).unwrap_or(0);

    Json(serde_json::json!({
        "ok": true,
        "service": "SiaDeskService",
        "instance_id": crate::instance::instance_id(),
        "version": env!("CARGO_PKG_VERSION"),
        "pc": pc_name(),
        "uptime_sec": st.started.elapsed().as_secs(),
        "port": cfg.resolved_port(),
        "bind": cfg.bind,
        "mode": cfg.mode,
        "quality": cfg.quality,
        "fps": cfg.fps,
        "scale": cfg.scale,
        "draw_cursor": cfg.draw_cursor,
        "trust_local_network": cfg.trust_local_network,
        "extra_trusted_ips": cfg.extra_trusted_ips,
        "local_networks": crate::networks::local_networks_cidr(),
        "connections": conn_count(),
        "sessions": sessions,
        "registered": auth::is_registered(&st.exe_dir),
        "owner_login": auth::stored_login(&st.exe_dir),
        "exe_dir": st.exe_dir.display().to_string(),
        "service_installed": crate::service::is_installed(),
        "service_running": crate::service::is_running(),
        "log_path": st.log_path.display().to_string(),
    }))
    .into_response()
}

/// Последние строки журнала — для окна настроек.
async fn api_log(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, "только с самого сервера").into_response();
    }
    let lines = q
        .get("lines")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(10, 5000);

    let text = std::fs::read_to_string(&st.log_path).unwrap_or_default();
    let collected: Vec<&str> = text.lines().collect();
    let from = collected.len().saturating_sub(lines);
    let tail = collected[from..].join("\n");

    (StatusCode::OK, tail).into_response()
}

#[derive(serde::Deserialize)]
struct ServiceAction {
    action: String,
}

/// Установка/снятие/запуск/остановка службы — только с этого ПК.
async fn api_manage_service(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(b): Json<ServiceAction>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, "только с самого сервера").into_response();
    }

    let result = match b.action.as_str() {
        "install" => crate::service::install(),
        "uninstall" => crate::service::uninstall(),
        "start" => crate::service::start_service(),
        "stop" => crate::service::stop_service(),
        other => Err(format!("неизвестное действие: {other}")),
    };

    match result {
        Ok(msg) => {
            log_line_path(&st.log_path, &format!("служба: {} — {msg}", b.action));
            Json(serde_json::json!({ "ok": true, "message": msg })).into_response()
        }
        Err(e) => {
            log_line_path(&st.log_path, &format!("служба: {} — ошибка: {e}", b.action));
            (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "ok": false, "error": e })))
                .into_response()
        }
    }
}

/// Остановить сервер (нужно настройке, чтобы применить смену порта/службы).
async fn api_manage_shutdown(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !is_local(&addr) {
        return (StatusCode::FORBIDDEN, "только с самого сервера").into_response();
    }
    log_line_path(&st.log_path, "сервер остановлен по команде настройки");
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        std::process::exit(0);
    });
    Json(serde_json::json!({ "ok": true })).into_response()
}

// ------------------------------ ввод ------------------------------

/// GET /ws?key=<токен> — мышь и клавиатура. Только роль admin.
async fn ws_input(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let role = q.get("key").and_then(|k| token_role(&st.sessions, k));
    if role.as_deref() != Some(auth::ROLE_ADMIN) {
        return (StatusCode::UNAUTHORIZED, "admin only").into_response();
    }

    let guard = ConnGuard::control();
    let ip = addr.ip().to_string();
    ws.on_upgrade(move |socket| async move {
        let _guard = guard;
        crate::input::ilog(&format!("ввод: клиент {ip} — подключён"));
        ws_input_loop(socket).await;
        crate::input::ilog(&format!("ввод: клиент {ip} — отключён"));
    })
}

async fn ws_input_loop(mut socket: WebSocket) {
    while let Some(incoming) = socket.recv().await {
        match incoming {
            Ok(Message::Text(t)) => {
                let line = t.trim();
                if !line.is_empty() {
                    let _ = crate::input::handle_line(line);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

/* ===================== Тайловый поток (dirty-rect) =====================
   Кадр делится на сетку cols×rows (задаёт клиент), плитки сравниваются с
   предыдущим кадром, шлются только изменившиеся.
   Формат бинарных сообщений (little-endian):
     [1] геометрия:  u8=1, u16 W, u16 H, u16 плиткаW, u16 плиткаH
     [2] плитки:     u8=2, u16 count, count × (u16 x,y,w,h, u32 len, JPEG/PNG)
     [3] курсор:     u8=3, i32 x, i32 y, u8 видим, u8 тип
   Если изменилась половина экрана и больше — шлём кадр целиком одной плиткой. */

const TILE_COLS_DEFAULT: u32 = 6;
const TILE_ROWS_DEFAULT: u32 = 3;

/// Сколько пикселей различается между плиткой текущего и предыдущего кадра.
fn tile_diff_pixels(
    cur: &[u8],
    prev: &[u8],
    full_w: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    tol: u16,
) -> u64 {
    let row = (w * 3) as usize;
    let tol = tol as i32;
    let mut n = 0u64;

    for r in y..y + h {
        let s = ((r * full_w + x) * 3) as usize;
        let a = &cur[s..s + row];
        let b = &prev[s..s + row];
        if a == b {
            continue;
        }

        let mut i = 0usize;
        while i + 3 <= row {
            let d0 = (a[i] as i32 - b[i] as i32).abs();
            let d1 = (a[i + 1] as i32 - b[i + 1] as i32).abs();
            let d2 = (a[i + 2] as i32 - b[i + 2] as i32).abs();
            if d0 > tol || d1 > tol || d2 > tol {
                n += 1;
            }
            i += 3;
        }
    }

    n
}

/// Сравнить кадр с предыдущим и закодировать изменившиеся плитки.
fn build_tiles(
    rgb: Vec<u8>,
    w: u32,
    h: u32,
    tw: u32,
    th: u32,
    quality: u8,
    lossless: bool,
    tol: u16,
    minpix: u32,
    prev: Option<Vec<u8>>,
) -> (Vec<(u16, u16, u16, u16, Vec<u8>)>, Vec<u8>) {
    let full = (w as usize) * (h as usize) * 3;
    let mut changed: Vec<(u32, u32, u32, u32)> = Vec::new();

    match &prev {
        Some(pb) if pb.len() == full => {
            let mut y = 0;
            while y < h {
                let ch = th.min(h - y);
                let mut x = 0;
                while x < w {
                    let cw = tw.min(w - x);
                    let diff = tile_diff_pixels(&rgb, pb, w, x, y, cw, ch, tol);
                    if diff >= minpix as u64 {
                        changed.push((x, y, cw, ch));
                    }
                    x += tw;
                }
                y += th;
            }
        }
        _ => changed.push((0, 0, w, h)),
    }

    let mut out: Vec<(u16, u16, u16, u16, Vec<u8>)> = Vec::new();
    if !changed.is_empty() {
        let total: u64 = (w as u64) * (h as u64);
        let area: u64 = changed.iter().map(|c| (c.2 as u64) * (c.3 as u64)).sum();

        if area * 2 >= total {
            let enc = if lossless {
                crate::capture::encode_png(&rgb, w, h)
            } else {
                crate::capture::encode_jpeg(&rgb, w, h, quality)
            };
            if let Ok(j) = enc {
                out.push((0, 0, w as u16, h as u16, j));
            }
        } else {
            for (x, y, tw, th) in changed {
                let enc = if lossless {
                    crate::capture::encode_tile_png(&rgb, w, x, y, tw, th)
                } else {
                    crate::capture::encode_tile_jpeg(&rgb, w, x, y, tw, th, quality)
                };
                if let Ok(j) = enc {
                    out.push((x as u16, y as u16, tw as u16, th as u16, j));
                }
            }
        }
    }

    (out, rgb)
}

async fn tiles_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&st, &q) {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    }

    let p = st.stream_params(&q);
    let cols = q
        .get("cols")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(TILE_COLS_DEFAULT)
        .clamp(1, 128);
    let rows = q
        .get("rows")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(TILE_ROWS_DEFAULT)
        .clamp(1, 128);
    let lossless = q.get("codec").map(|v| v == "png").unwrap_or(false);
    let tol = q
        .get("tol")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(8)
        .min(128);
    let minpix = q
        .get("minpix")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 1_000_000);
    let draw_cursor = q
        .get("cursor")
        .map(|v| v == "1" || v == "true")
        .unwrap_or_else(capture::draw_cursor);

    let guard = ConnGuard::control();
    let lab = q.get("codec").map(|value| value == "lab").unwrap_or(false);
    ws.on_upgrade(move |socket| async move {
        let _guard = guard;
        if lab {
            lab_loop(socket, p, cols, rows, draw_cursor).await
        } else {
            tiles_loop(socket, p, cols, rows, lossless, tol, minpix, draw_cursor).await
        }
    })
}

fn all_tiles(
    grid: &TileGridEncoder,
    w: u32,
    h: u32,
    tw: u32,
    th: u32,
) -> Vec<(usize, usize, u32, u32, u32, u32)> {
    let mut list = Vec::new();
    for ty in 0..grid.rows() {
        for tx in 0..grid.cols() {
            let x = tx * tw as usize;
            let y = ty * th as usize;
            let cw = tw.min(w - x as u32);
            let ch = th.min(h - y as u32);
            list.push((tx, ty, x as u32, y as u32, cw, ch));
        }
    }
    list
}

async fn lab_loop(
    mut socket: WebSocket,
    p: StreamParams,
    cols: u32,
    rows: u32,
    draw_cursor: bool,
) {
    let mut tile_grid: Option<TileGridEncoder> = None;
    let mut dims: Option<(u32, u32)> = None;
    let mut previous_bgra: Option<Vec<u8>> = None;
    let mut last_cursor: (i32, i32, bool, u8) = (i32::MIN, i32::MIN, false, 255);

    loop {
        let (mode, quality, fps, scale) = (p.mode.clone(), p.quality, p.fps, p.scale);
        let crop = p.crop;
        tokio::time::sleep(Duration::from_millis(1000 / fps.max(1) as u64)).await;

        let shot = match tokio::task::spawn_blocking(move || {
            capture::grab_scaled_cursor_crop(&mode, scale, draw_cursor, crop)
        })
        .await
        {
            Ok(Ok(shot)) => shot,
            _ => continue,
        };

        let (w, h) = (shot.width, shot.height);
        if w == 0 || h == 0 {
            continue;
        }

        let tile_w = ((w + cols.max(1) - 1) / cols.max(1)).max(1);
        let tile_h = ((h + rows.max(1) - 1) / rows.max(1)).max(1);
        if dims != Some((w, h)) {
            let mut m = vec![1u8];
            m.extend_from_slice(&(w as u16).to_le_bytes());
            m.extend_from_slice(&(h as u16).to_le_bytes());
            m.extend_from_slice(&(tile_w as u16).to_le_bytes());
            m.extend_from_slice(&(tile_h as u16).to_le_bytes());
            if socket.send(Message::Binary(m)).await.is_err() {
                break;
            }
            dims = Some((w, h));
            tile_grid = Some(TileGridEncoder::new(
                w as usize,
                h as usize,
                tile_w as usize,
                tile_h as usize,
            ));
            previous_bgra = None;
        }

        let chroma = if quality >= 85 {
            ChromaMode::Mode444
        } else if quality >= 65 {
            ChromaMode::Mode422
        } else {
            ChromaMode::Mode420
        };
        let mut grid = match tile_grid.take() {
            Some(grid) => grid,
            None => continue,
        };
        let prev = previous_bgra.take();

        let (w32, h32, tw32, th32) = (w, h, tile_w, tile_h);
        let built = match tokio::task::spawn_blocking(move || {
            // Кодек ждёт BGRA; захват отдаёт RGB — переводим один раз.
            let pixels = w32 as usize * h32 as usize;
            let mut bgra = vec![0u8; pixels * 4];
            for (source, target) in shot.rgb.chunks_exact(3).zip(bgra.chunks_exact_mut(4)) {
                target[0] = source[2];
                target[1] = source[1];
                target[2] = source[0];
                target[3] = 255;
            }

            // Какие тайлы изменились relative к прошлому кадру.
            let changed: Vec<(usize, usize, u32, u32, u32, u32)> =
                match prev.as_ref() {
                    Some(previous) if previous.len() == pixels * 4 => {
                        let mut list = Vec::new();
                        for ty in 0..grid.rows() {
                            for tx in 0..grid.cols() {
                                let x = tx * tw32 as usize;
                                let y = ty * th32 as usize;
                                let cw = tw32.min(w32 - x as u32) as usize;
                                let ch = th32.min(h32 - y as u32) as usize;
                                if TileGridEncoder::tile_changed(
                                    &bgra,
                                    previous,
                                    w32 as usize,
                                    h32 as usize,
                                    x,
                                    y,
                                    cw,
                                    ch,
                                ) {
                                    list.push((tx, ty, x as u32, y as u32, cw as u32, ch as u32));
                                }
                            }
                        }
                        list
                    }
                    _ => all_tiles(&grid, w32, h32, tw32, th32),
                };

            // Кодируем только изменившиеся тайлы.
            let mut tiles: Vec<(u32, u32, u32, u32, Vec<u8>)> = Vec::new();
            for (tx, ty, x, y, cw, ch) in &changed {
                if let Ok(encoded) = grid.encode_tile(
                    *tx,
                    *ty,
                    &bgra,
                    w32 as usize,
                    h32 as usize,
                    chroma,
                ) {
                    tiles.push((*x, *y, *cw, *ch, encoded.packet));
                }
            }

            (grid, bgra, tiles)
        })
        .await
        {
            Ok(value) => value,
            Err(_) => {
                tile_grid = None;
                previous_bgra = None;
                continue;
            }
        };

        let (grid, new_prev, tiles) = built;
        tile_grid = Some(grid);
        previous_bgra = Some(new_prev);

        // Тип 6: кодек-тайлы (пустой счётчик = экран без изменений).
        let mut m = vec![6u8];
        m.extend_from_slice(&(tiles.len() as u16).to_le_bytes());
        for (x, y, cw, ch, packet) in &tiles {
            m.extend_from_slice(&(*x as u16).to_le_bytes());
            m.extend_from_slice(&(*y as u16).to_le_bytes());
            m.extend_from_slice(&(*cw as u16).to_le_bytes());
            m.extend_from_slice(&(*ch as u16).to_le_bytes());
            m.extend_from_slice(&(packet.len() as u32).to_le_bytes());
            m.extend_from_slice(packet);
        }
        if socket.send(Message::Binary(m)).await.is_err() {
            break;
        }

        if !draw_cursor && !demo::enabled() {
            let mode_cur = p.mode.clone();
            if let Ok(cur) = tokio::task::spawn_blocking(move || {
                capture::cursor_in_frame_crop(&mode_cur, scale, crop)
            })
            .await
            {
                if cur != last_cursor {
                    last_cursor = cur;
                    let mut cm = vec![3u8];
                    cm.extend_from_slice(&cur.0.to_le_bytes());
                    cm.extend_from_slice(&cur.1.to_le_bytes());
                    cm.push(if cur.2 { 1 } else { 0 });
                    cm.push(cur.3);
                    if socket.send(Message::Binary(cm)).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
}

async fn tiles_loop(
    mut socket: WebSocket,
    p: StreamParams,
    cols: u32,
    rows: u32,
    lossless: bool,
    tol: u16,
    minpix: u32,
    draw_cursor: bool,
) {
    let mut prev: Option<(u32, u32, Vec<u8>)> = None;
    // Позиция, видимость и ТИП курсора — шлём только при изменении.
    let mut last_cursor: (i32, i32, bool, u8) = (i32::MIN, i32::MIN, false, 255);

    loop {
        let (mode, quality, fps, scale) = (p.mode.clone(), p.quality, p.fps, p.scale);
        let crop = p.crop;

        tokio::time::sleep(Duration::from_millis(1000 / fps.max(1) as u64)).await;

        let mode_c = mode.clone();
        let shot = match tokio::task::spawn_blocking(move || {
            capture::grab_scaled_cursor_crop(&mode, scale, draw_cursor, crop)
        })
        .await
        {
            Ok(Ok(s)) => s,
            _ => continue,
        };

        let (w, h) = (shot.width, shot.height);
        let tw = ((w + cols - 1) / cols).max(1);
        let th = ((h + rows - 1) / rows).max(1);

        let geo_changed = match &prev {
            Some((pw, ph, _)) => *pw != w || *ph != h,
            None => true,
        };

        if geo_changed {
            let mut m = vec![1u8];
            m.extend_from_slice(&(w as u16).to_le_bytes());
            m.extend_from_slice(&(h as u16).to_le_bytes());
            m.extend_from_slice(&(tw as u16).to_le_bytes());
            m.extend_from_slice(&(th as u16).to_le_bytes());
            if socket.send(Message::Binary(m)).await.is_err() {
                break;
            }
        }

        let prev_buf = prev.take().map(|(_, _, v)| v);
        let built = tokio::task::spawn_blocking(move || {
            build_tiles(shot.rgb, w, h, tw, th, quality, lossless, tol, minpix, prev_buf)
        })
        .await;

        let (tiles, new_prev) = match built {
            Ok(v) => v,
            Err(_) => continue,
        };
        prev = Some((w, h, new_prev));

        // Курсор: позиция + видимость + тип (чтобы клиент показывал палочку,
        // руку, часы, а не всегда стрелку).
        // В демо-кадре курсора нет: экран чужой не снимаем, и настоящие координаты
        // мыши к картинке 800×500 не подходят — не шлём их вовсе.
        if !draw_cursor && !demo::enabled() {
            let mode_cur = mode_c.clone();
            if let Ok(cur) = tokio::task::spawn_blocking(move || {
                capture::cursor_in_frame_crop(&mode_cur, scale, crop)
            })
            .await
            {
                if cur != last_cursor {
                    last_cursor = cur;
                    let mut cm = vec![3u8];
                    cm.extend_from_slice(&cur.0.to_le_bytes());
                    cm.extend_from_slice(&cur.1.to_le_bytes());
                    cm.push(if cur.2 { 1 } else { 0 });
                    cm.push(cur.3);
                    if socket.send(Message::Binary(cm)).await.is_err() {
                        break;
                    }
                }
            }
        }

        if tiles.is_empty() {
            continue;
        }

        let mut m: Vec<u8> = vec![2u8];
        m.extend_from_slice(&(tiles.len() as u16).to_le_bytes());
        for (x, y, tw, th, data) in &tiles {
            m.extend_from_slice(&x.to_le_bytes());
            m.extend_from_slice(&y.to_le_bytes());
            m.extend_from_slice(&tw.to_le_bytes());
            m.extend_from_slice(&th.to_le_bytes());
            m.extend_from_slice(&(data.len() as u32).to_le_bytes());
            m.extend_from_slice(data);
        }
        if socket.send(Message::Binary(m)).await.is_err() {
            break;
        }
    }
}

fn pc_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string())
}
