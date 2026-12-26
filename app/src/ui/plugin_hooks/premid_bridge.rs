//! PreMiDBridge UI hooks: built-in localhost HTTP bridge server (`127.0.0.1:<port>`),
//! SSE keepalive disconnect clearing, async asset resolution, and local Rich Presence
//! publishing (ported from Lencord's `premidBridge.desktop`).

use super::super::Root;
use crate::net::Request;
use crate::plugins::premid_bridge::{
    CLIENT_TIMEOUT_MS, ID, IncomingActivity, MAX_ASSET_CACHE, MAX_BODY_BYTES, STALE_TIMEOUT_MS,
    build_discord_activity, build_from_web_presence, fallback_site_icon, is_allowed_host,
    is_allowed_origin, primary_large_image_key, resolve_asset_input, resolved_app_id, safe_port,
};
use gpui::Context;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Dedicated local activity slot distinct from CustomRPC (`u64::MAX`),
/// MusicRichPresence (`u64::MAX - 1`), and RichPresence hub (`u64::MAX - 100..=106`).
const SLOT: u64 = u64::MAX - 120;
const ASSETS_KEY: &str = "premid-assets:";
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const SSE_PING_INTERVAL: Duration = Duration::from_secs(15);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BridgeConfig {
    port: u16,
    token: String,
    show_buttons: bool,
}

#[derive(Clone, Debug)]
enum CachedAsset {
    Pending,
    Resolved(Option<String>),
}

struct BridgeInner {
    token: String,
    latest_seq: u64,
    latest_activity: Option<IncomingActivity>,
    latest_updated_at_ms: i64,
    last_active_client: Option<(String, i64)>,
}

struct BridgeShared {
    port: u16,
    stop: AtomicBool,
    active_streams: AtomicUsize,
    inner: Mutex<BridgeInner>,
}

impl BridgeShared {
    fn new(port: u16, token: String) -> Self {
        Self {
            port,
            stop: AtomicBool::new(false),
            active_streams: AtomicUsize::new(0),
            inner: Mutex::new(BridgeInner {
                token,
                latest_seq: 0,
                latest_activity: None,
                latest_updated_at_ms: 0,
                last_active_client: None,
            }),
        }
    }

    fn set_latest(&self, activity: Option<IncomingActivity>, now: i64) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.latest_updated_at_ms = if activity.is_some() { now } else { 0 };
            inner.latest_activity = activity;
            inner.latest_seq = inner.latest_seq.wrapping_add(1);
        }
    }

    fn clear_all(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.last_active_client = None;
            inner.latest_activity = None;
            inner.latest_updated_at_ms = 0;
            inner.latest_seq = inner.latest_seq.wrapping_add(1);
        }
    }

    fn poll(&self, last_seq: i64, now: i64) -> Option<(u64, Option<IncomingActivity>)> {
        let mut inner = self.inner.lock().ok()?;
        if inner.latest_activity.is_some()
            && inner.latest_updated_at_ms > 0
            && now - inner.latest_updated_at_ms > STALE_TIMEOUT_MS
        {
            inner.last_active_client = None;
            inner.latest_activity = None;
            inner.latest_updated_at_ms = 0;
            inner.latest_seq = inner.latest_seq.wrapping_add(1);
        }
        if last_seq >= 0 && inner.latest_seq == last_seq as u64 {
            return None;
        }
        Some((inner.latest_seq, inner.latest_activity.clone()))
    }

    fn token_is_set(&self) -> bool {
        self.inner.lock().is_ok_and(|g| !g.token.is_empty())
    }

    fn is_authorized(&self, provided: Option<&str>) -> bool {
        let Ok(inner) = self.inner.lock() else {
            return false;
        };
        if inner.token.is_empty() {
            return true;
        }
        provided.is_some_and(|p| p == inner.token)
    }
}

struct BridgeServer {
    shared: Arc<BridgeShared>,
    port: u16,
    token: String,
    handle: Option<thread::JoinHandle<()>>,
}

impl BridgeServer {
    fn start(port: u16, token: String) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|err| format!("bind 127.0.0.1:{port} failed: {err}"))?;
        let bound_port = listener.local_addr().map_err(|err| err.to_string())?.port();
        listener
            .set_nonblocking(true)
            .map_err(|err| err.to_string())?;

        let shared = Arc::new(BridgeShared::new(bound_port, token.clone()));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("premid-bridge".to_owned())
            .spawn(move || accept_loop(listener, worker_shared))
            .map_err(|err| err.to_string())?;

        Ok(Self {
            shared,
            port: bound_port,
            token,
            handle: Some(handle),
        })
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.clear_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<BridgeShared>) {
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let conn_shared = Arc::clone(&shared);
                let _ = thread::Builder::new()
                    .name("premid-bridge-conn".to_owned())
                    .spawn(move || handle_connection(stream, conn_shared));
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(80));
            }
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, (u16, &'static str)> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return Ok(None),
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
                if buf.len() > 32 * 1024 {
                    return Err((400, "Headers too large"));
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        }
    };

    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| (400, "Invalid HTTP headers"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or((400, "Missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or((400, "Missing method"))?.to_owned();
    let raw_target = parts.next().ok_or((400, "Missing path"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or("/")
        .to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err((413, "Payload too large"));
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        let take = (buf.len() - body_start).min(content_length);
        body.extend_from_slice(&buf[body_start..body_start + take]);
    }
    while body.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = content_length - body.len();
                body.extend_from_slice(&tmp[..n.min(remaining)]);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err((400, "Incomplete body")),
        }
    }

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    }
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    origin: Option<&str>,
    port: u16,
) {
    let payload = if status == 204 {
        Vec::new()
    } else {
        serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec())
    };
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n",
        status_reason(status),
        payload.len()
    );
    if let Some(orig) = origin
        && is_allowed_origin(Some(orig), port)
    {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {orig}\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, X-Lencord-Token\r\n"
        ));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if !payload.is_empty() {
        let _ = stream.write_all(&payload);
    }
    let _ = stream.flush();
}

fn handle_sse_stream(mut stream: TcpStream, shared: Arc<BridgeShared>, origin: Option<&str>) {
    let mut head = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n",
    );
    if let Some(orig) = origin
        && is_allowed_origin(Some(orig), shared.port)
    {
        head.push_str(&format!("Access-Control-Allow-Origin: {orig}\r\n"));
    }
    head.push_str("\r\n: connected\n\n");
    if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    shared.active_streams.fetch_add(1, Ordering::SeqCst);
    let mut last_ping = Instant::now();
    let mut probe = [0u8; 1];

    while !shared.stop.load(Ordering::Relaxed) {
        match stream.read(&mut probe) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err)
                if err.kind() == ErrorKind::WouldBlock
                    || err.kind() == ErrorKind::TimedOut
                    || err.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
        if last_ping.elapsed() >= SSE_PING_INTERVAL {
            if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                break;
            }
            last_ping = Instant::now();
        }
    }

    if shared.active_streams.fetch_sub(1, Ordering::SeqCst) == 1 {
        shared.clear_all();
    }
}

fn handle_connection(mut stream: TcpStream, shared: Arc<BridgeShared>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let req = match read_http_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err((status, msg)) => {
            write_json(&mut stream, status, &json!({ "ok": false, "error": msg }), None, shared.port);
            return;
        }
    };

    let origin = req.headers.get("origin").map(String::as_str);
    let host = req.headers.get("host").map(String::as_str);
    let port = shared.port;

    if !is_allowed_host(host, port) {
        write_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "Invalid Host" }),
            origin,
            port,
        );
        return;
    }
    if !is_allowed_origin(origin, port) {
        write_json(
            &mut stream,
            403,
            &json!({ "ok": false, "error": "Forbidden origin" }),
            origin,
            port,
        );
        return;
    }
    if req.method == "OPTIONS" {
        write_json(&mut stream, 204, &json!({}), origin, port);
        return;
    }

    if req.method == "GET" && req.path == "/health" {
        write_json(
            &mut stream,
            200,
            &json!({
                "ok": true,
                "status": "ok",
                "rpcConnected": true,
                "discordConnected": true,
                "bridgeConnected": false,
                "bridgeClients": 0,
                "reconnectScheduled": false,
                "name": "CinderPreMiDBridge",
                "version": 2,
                "requiresToken": shared.token_is_set(),
            }),
            origin,
            port,
        );
        return;
    }

    let provided_token = req.headers.get("x-lencord-token").map(String::as_str);
    if !shared.is_authorized(provided_token) {
        write_json(
            &mut stream,
            401,
            &json!({ "ok": false, "error": "Invalid token" }),
            origin,
            port,
        );
        return;
    }

    if req.method == "GET" && req.path == "/events" {
        handle_sse_stream(stream, shared, origin);
        return;
    }

    if req.method == "POST" && req.path == "/update-rpc" {
        let parsed: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(err) => {
                write_json(
                    &mut stream,
                    400,
                    &json!({ "error": err.to_string() }),
                    origin,
                    port,
                );
                return;
            }
        };
        let Some(data) = parsed.get("data").filter(|d| d.is_object()) else {
            write_json(
                &mut stream,
                400,
                &json!({ "error": "Invalid data object" }),
                origin,
                port,
            );
            return;
        };
        let now = now_ms();
        let client_id = parsed
            .get("clientId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_owned();

        let status_on = match data.get("status") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
            _ => true,
        };

        let mut blocked = false;
        if let Ok(mut inner) = shared.inner.lock() {
            if let Some((active_id, ts)) = &inner.last_active_client
                && now - *ts < CLIENT_TIMEOUT_MS
                && active_id != &client_id
            {
                blocked = true;
            } else {
                inner.last_active_client = Some((client_id, now));
                if !status_on {
                    inner.latest_activity = None;
                    inner.latest_updated_at_ms = 0;
                    inner.latest_seq = inner.latest_seq.wrapping_add(1);
                } else {
                    inner.latest_activity = Some(build_from_web_presence(data, now));
                    inner.latest_updated_at_ms = now;
                    inner.latest_seq = inner.latest_seq.wrapping_add(1);
                }
            }
        }
        if blocked {
            write_json(
                &mut stream,
                200,
                &json!({ "success": true, "message": "Another Client is Active" }),
                origin,
                port,
            );
        } else if !status_on {
            write_json(
                &mut stream,
                200,
                &json!({ "success": true, "action": "cleared" }),
                origin,
                port,
            );
        } else {
            write_json(
                &mut stream,
                200,
                &json!({ "success": true, "action": "updated" }),
                origin,
                port,
            );
        }
        return;
    }

    if req.method == "POST" && req.path == "/clear-rpc" {
        let parsed: Value = if req.body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    write_json(
                        &mut stream,
                        400,
                        &json!({ "error": err.to_string() }),
                        origin,
                        port,
                    );
                    return;
                }
            }
        };
        let client_id = parsed.get("clientId").and_then(Value::as_str).unwrap_or("");
        let now = now_ms();
        let mut ignored = false;
        if let Ok(mut inner) = shared.inner.lock() {
            if let Some((active_id, ts)) = &inner.last_active_client
                && !client_id.is_empty()
                && active_id != client_id
                && now - *ts < CLIENT_TIMEOUT_MS
            {
                ignored = true;
            } else {
                inner.last_active_client = None;
                inner.latest_activity = None;
                inner.latest_updated_at_ms = 0;
                inner.latest_seq = inner.latest_seq.wrapping_add(1);
            }
        }
        if ignored {
            write_json(
                &mut stream,
                200,
                &json!({ "success": true, "ignored": true }),
                origin,
                port,
            );
        } else {
            write_json(&mut stream, 200, &json!({ "success": true }), origin, port);
        }
        return;
    }

    if (req.method == "POST" && req.path == "/clear")
        || (req.method == "DELETE" && req.path == "/activity")
    {
        shared.clear_all();
        write_json(&mut stream, 200, &json!({ "ok": true }), origin, port);
        return;
    }

    if req.method == "POST" && req.path == "/activity" {
        let parsed: IncomingActivity = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(err) => {
                write_json(
                    &mut stream,
                    400,
                    &json!({ "ok": false, "error": err.to_string() }),
                    origin,
                    port,
                );
                return;
            }
        };
        shared.set_latest(Some(parsed), now_ms());
        write_json(&mut stream, 200, &json!({ "ok": true }), origin, port);
        return;
    }

    write_json(
        &mut stream,
        404,
        &json!({ "ok": false, "error": "Not found" }),
        origin,
        port,
    );
}

#[derive(Default)]
struct BridgeUiState {
    config: Option<(u64, Option<BridgeConfig>)>,
    server: Option<BridgeServer>,
    bind_failed_for: Option<(u16, String)>,
    last_seq: i64,
    current_activity: Option<IncomingActivity>,
    last_show_buttons: bool,
    asset_cache: HashMap<(String, String), CachedAsset>,
    last_sent: Option<Value>,
    timer_running: bool,
}

thread_local! {
    static UI_STATE: RefCell<BridgeUiState> = RefCell::new(BridgeUiState::default());
}

fn current_cfg() -> Option<BridgeConfig> {
    if crate::plugins::bypassed() {
        return None;
    }
    let rev = crate::plugins::revision();
    UI_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if let Some((cached_rev, cached)) = &st.config
            && *cached_rev == rev
        {
            return cached.clone();
        }
        let fresh = crate::plugins::with(|state| {
            if !state.is_on(ID) {
                return None;
            }
            let port = state
                .value(ID, "port")
                .as_f64()
                .map(safe_port)
                .unwrap_or(3000);
            let token = state
                .value(ID, "authToken")
                .as_str()
                .unwrap_or("")
                .trim()
                .to_owned();
            let show_buttons = state.value(ID, "showButtons") != Value::Bool(false);
            Some(BridgeConfig {
                port,
                token,
                show_buttons,
            })
        });
        st.config = Some((rev, fresh.clone()));
        fresh
    })
}

fn lookup_asset(
    cache: &mut HashMap<(String, String), CachedAsset>,
    app_id: &str,
    raw_key: Option<&str>,
    missing: &mut Vec<String>,
) -> Option<Option<String>> {
    let Some(final_key) = resolve_asset_input(raw_key) else {
        return Some(None);
    };
    let slot = (app_id.to_owned(), final_key.clone());
    match cache.get(&slot) {
        Some(CachedAsset::Resolved(val)) => Some(val.clone()),
        Some(CachedAsset::Pending) => None,
        None => {
            if cache.len() > MAX_ASSET_CACHE {
                cache.clear();
            }
            cache.insert(slot, CachedAsset::Pending);
            if !missing.contains(&final_key) {
                missing.push(final_key);
            }
            None
        }
    }
}

impl Root {
    pub(in crate::ui) fn premid_bridge_frame(&mut self, cx: &mut Context<Self>) {
        if self.stores.current_user.is_none() || crate::inert::on() {
            return;
        }
        let Some(cfg) = current_cfg() else {
            let had_activity = UI_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if let Some(mut srv) = st.server.take() {
                    srv.stop();
                }
                st.bind_failed_for = None;
                st.last_seq = -1;
                st.current_activity = None;
                st.asset_cache.clear();
                st.last_sent.take().is_some()
            });
            if had_activity {
                self.set_rich_presence_activity(SLOT, None);
            }
            return;
        };

        crate::plugins::note(ID);

        let polled = UI_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            let need_restart = match &st.server {
                Some(srv) => srv.port != cfg.port || srv.token != cfg.token,
                None => true,
            };
            if need_restart {
                if let Some(mut srv) = st.server.take() {
                    srv.stop();
                }
                st.last_seq = -1;
                st.asset_cache.clear();
                if st.bind_failed_for.as_ref() != Some(&(cfg.port, cfg.token.clone())) {
                    match BridgeServer::start(cfg.port, cfg.token.clone()) {
                        Ok(srv) => {
                            st.bind_failed_for = None;
                            tracing::info!(
                                port = srv.port,
                                "PreMiDBridge listening on 127.0.0.1"
                            );
                            st.server = Some(srv);
                        }
                        Err(err) => {
                            st.bind_failed_for = Some((cfg.port, cfg.token.clone()));
                            tracing::error!(port = cfg.port, error = %err, "PreMiDBridge failed to start");
                        }
                    }
                }
            }
            let poll = st
                .server
                .as_ref()
                .and_then(|srv| srv.shared.poll(st.last_seq, now_ms()));
            if let Some((seq, activity)) = poll {
                st.last_seq = seq as i64;
                st.current_activity = activity;
                st.last_show_buttons = cfg.show_buttons;
                true
            } else if st.last_show_buttons != cfg.show_buttons {
                st.last_show_buttons = cfg.show_buttons;
                true
            } else {
                false
            }
        });

        if polled {
            self.premid_bridge_apply(cfg.show_buttons);
        }

        let need_timer = UI_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            if !st.timer_running {
                st.timer_running = true;
                true
            } else {
                false
            }
        });
        if need_timer {
            let root = cx.weak_entity();
            cx.spawn(async move |_, cx| {
                loop {
                    cx.background_executor().timer(POLL_INTERVAL).await;
                    let keep = root
                        .update(cx, |this, cx| {
                            if current_cfg().is_none() {
                                UI_STATE.with(|cell| cell.borrow_mut().timer_running = false);
                                this.premid_bridge_frame(cx);
                                return false;
                            }
                            this.premid_bridge_frame(cx);
                            true
                        })
                        .unwrap_or(false);
                    if !keep {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    pub(in crate::ui) fn premid_bridge_fetched(&mut self, key: &str, body: &Value) -> bool {
        let Some(app_id) = key.strip_prefix(ASSETS_KEY) else {
            return false;
        };
        UI_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            if let Some(map) = body.as_object() {
                for (name, val) in map {
                    let resolved = val.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                    st.asset_cache
                        .insert((app_id.to_owned(), name.clone()), CachedAsset::Resolved(resolved));
                }
            }
        });
        let show_buttons = current_cfg().is_none_or(|c| c.show_buttons);
        self.premid_bridge_apply(show_buttons);
        true
    }

    fn premid_bridge_apply(&mut self, show_buttons: bool) {
        let (incoming, cleared) = UI_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            match st.current_activity.clone() {
                Some(act) => (Some(act), false),
                None => (None, st.last_sent.take().is_some()),
            }
        });
        let Some(incoming) = incoming else {
            if cleared {
                self.set_rich_presence_activity(SLOT, None);
            }
            return;
        };

        let app_id = resolved_app_id(&incoming).to_owned();
        let fallback_icon = fallback_site_icon(&incoming);
        let primary_key = primary_large_image_key(&incoming, fallback_icon.as_deref());

        let (large_image, small_image, missing) = UI_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            let mut missing = Vec::new();
            let mut large = lookup_asset(&mut st.asset_cache, &app_id, primary_key.as_deref(), &mut missing);
            let small = lookup_asset(
                &mut st.asset_cache,
                &app_id,
                incoming.small_image_key.as_deref(),
                &mut missing,
            );
            // If primary cover art finished resolving as empty, fall back to the site icon.
            if let Some(None) = &large
                && let Some(fb) = fallback_icon.as_deref()
                && primary_key.as_deref() != Some(fb)
            {
                large = lookup_asset(&mut st.asset_cache, &app_id, Some(fb), &mut missing);
            }
            (large, small, missing)
        });

        if !missing.is_empty() {
            let _ = self.requests.send(Request::PluginRpcAssets {
                key: format!("{ASSETS_KEY}{app_id}"),
                app_id,
                keys: missing,
            });
            return;
        }

        let (Some(large_opt), Some(small_opt)) = (large_image, small_image) else {
            return;
        };

        let activity = build_discord_activity(
            &incoming,
            large_opt.as_deref(),
            small_opt.as_deref(),
            show_buttons,
        );
        let changed = UI_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            if st.last_sent.as_ref() == Some(&activity) {
                false
            } else {
                st.last_sent = Some(activity.clone());
                true
            }
        });
        if changed {
            self.set_rich_presence_activity(SLOT, Some(activity));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send_raw_http(
        port: u16,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
        let mut has_host = false;
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("host") {
                has_host = true;
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if has_host {
            req = format!("{method} {path} HTTP/1.1\r\n");
            for (k, v) in headers {
                req.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        if !body.is_empty() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        req.push_str("Connection: close\r\n\r\n");
        req.push_str(body);
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let (head, body_out) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, body_out.to_owned())
    }

    #[test]
    fn http_bridge_handles_health_auth_cors_and_activity_lifecycle() {
        let mut srv = BridgeServer::start(0, "secret".to_owned()).unwrap();
        let port = srv.port;

        // Health is open even when token is configured.
        let (status, body) = send_raw_http(port, "GET", "/health", &[], "");
        assert_eq!(status, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["rpcConnected"], true);
        assert_eq!(v["requiresToken"], true);

        // Bad host / origin checks.
        let (status, _) = send_raw_http(port, "GET", "/health", &[("Host", "evil.test:80")], "");
        assert_eq!(status, 400);
        let (status, _) =
            send_raw_http(port, "GET", "/health", &[("Origin", "https://evil.test")], "");
        assert_eq!(status, 403);

        // Missing or wrong token returns 401.
        let (status, _) = send_raw_http(port, "POST", "/activity", &[], r#"{"name":"Test"}"#);
        assert_eq!(status, 401);
        let (status, _) = send_raw_http(
            port,
            "POST",
            "/activity",
            &[("X-Lencord-Token", "wrong")],
            r#"{"name":"Test"}"#,
        );
        assert_eq!(status, 401);

        // Generic /activity works with valid token and updates poll.
        let (status, _) = send_raw_http(
            port,
            "POST",
            "/activity",
            &[
                ("X-Lencord-Token", "secret"),
                ("Origin", "chrome-extension://abc"),
            ],
            r#"{"name":"YouTube","details":"Video"}"#,
        );
        assert_eq!(status, 200);
        let polled = srv.shared.poll(-1, now_ms()).unwrap();
        assert_eq!(polled.1.unwrap().name.as_deref(), Some("YouTube"));

        // DELETE /activity clears.
        let (status, _) = send_raw_http(
            port,
            "DELETE",
            "/activity",
            &[("X-Lencord-Token", "secret")],
            "",
        );
        assert_eq!(status, 200);
        let polled = srv.shared.poll(polled.0 as i64, now_ms()).unwrap();
        assert!(polled.1.is_none());

        srv.stop();
    }

    #[test]
    fn http_bridge_handles_web_presence_lock_clear_and_stale_expiry() {
        let mut srv = BridgeServer::start(0, String::new()).unwrap();
        let port = srv.port;

        let payload_a = json!({
            "clientId": "tab-a",
            "data": { "status": true, "mode": "watch", "title": "A", "source": "SiteA" }
        })
        .to_string();
        let (status, _) = send_raw_http(port, "POST", "/update-rpc", &[], &payload_a);
        assert_eq!(status, 200);

        // Competing client is locked out while tab-a is active.
        let payload_b = json!({
            "clientId": "tab-b",
            "data": { "status": true, "mode": "watch", "title": "B", "source": "SiteB" }
        })
        .to_string();
        let (status, body) = send_raw_http(port, "POST", "/update-rpc", &[], &payload_b);
        assert_eq!(status, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["message"], "Another Client is Active");

        // Clear from competing client is ignored.
        let (status, body) =
            send_raw_http(port, "POST", "/clear-rpc", &[], r#"{"clientId":"tab-b"}"#);
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["ignored"], true);

        // Current activity is still tab-a.
        let (seq, act) = srv.shared.poll(-1, now_ms()).unwrap();
        assert_eq!(act.unwrap().details.as_deref(), Some("A"));

        // Advancing time past STALE_TIMEOUT_MS clears activity automatically.
        let (seq2, act2) = srv.shared.poll(seq as i64, now_ms() + STALE_TIMEOUT_MS + 10).unwrap();
        assert!(seq2 > seq);
        assert!(act2.is_none());

        srv.stop();
    }
}
