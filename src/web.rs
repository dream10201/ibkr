use crate::config::{Config, Mode, QuoteSource};
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

#[derive(Clone)]
pub struct Panel {
    pub status: watch::Sender<Value>,
    pub longbridge: watch::Sender<LongbridgeStatus>,
    pub settings: watch::Sender<Settings>,
    token: Option<String>,
    vnc: bool,
    channel: mpsc::Sender<Edit>,
}

#[derive(Default, Serialize)]
pub struct LongbridgeStatus {
    pub expires_at: Option<i64>,
    pub token_error: Option<String>,
    pub quote_error: Option<String>,
}

#[derive(Serialize)]
pub struct Settings {
    #[serde(skip)]
    raw: String,
    mode: Mode,
    quote_source: QuoteSource,
    embedded: bool,
    stocks: Vec<Value>,
    pub error: Option<String>,
}

impl Settings {
    pub fn new(cfg: &Config, raw: &str) -> Self {
        let stocks = cfg
            .stocks
            .iter()
            .filter(|s| s.enabled)
            .map(|s| json!({"symbol":s.symbol,"con_id":s.con_id,"max_lots":s.max_lots}))
            .collect();
        Self {
            raw: raw.to_owned(),
            mode: cfg.broker.mode,
            quote_source: cfg.broker.quote_source,
            embedded: cfg.broker.embedded,
            stocks,
            error: None,
        }
    }
}

pub struct Edit {
    pub raw: String,
    pub previous: String,
    pub reply: oneshot::Sender<Result<(), String>>,
}

#[derive(Deserialize)]
struct Input {
    raw: String,
    previous: String,
}

impl Panel {
    pub fn new(cfg: &Config, raw: &str) -> Result<(Self, mpsc::Receiver<Edit>)> {
        let (channel, rx) = mpsc::channel(4);
        let token = env::var("IBKR_ADMIN_SECRET").ok().filter(|t| !t.is_empty());
        ensure!(
            token
                .as_ref()
                .is_none_or(|s| s.len() >= 16 && s.bytes().all(|b| b.is_ascii_graphic())),
            "管理密钥至少需要 16 个可见 ASCII 字符"
        );
        Ok((
            Self {
                status: watch::channel(json!({"state":"connecting"})).0,
                longbridge: watch::channel(LongbridgeStatus::default()).0,
                settings: watch::channel(Settings::new(cfg, raw)).0,
                token,
                vnc: cfg!(unix) && cfg.broker.embedded,
                channel,
            },
            rx,
        ))
    }
    fn auth(&self, headers: &HeaderMap, admin: bool) -> Result<(), StatusCode> {
        let Some(token) = &self.token else {
            return if admin {
                Err(StatusCode::FORBIDDEN)
            } else {
                Ok(())
            };
        };
        let header = headers
            .get("x-admin-secret")
            .ok_or(StatusCode::UNAUTHORIZED)?
            .as_bytes();
        if !matches_token(token, header) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(())
    }
}

fn matches_token(token: &str, provided: &[u8]) -> bool {
    token.len() == provided.len()
        && token
            .bytes()
            .zip(provided)
            .fold(0, |acc, (a, b)| acc | (a ^ b))
            == 0
}

async fn status(State(p): State<Panel>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    p.auth(&h, false)?;
    let view = p.status.borrow();
    Ok(Json(
        json!({"view":*view,"config":*p.settings.borrow(),"editable":p.token.is_some(),"vnc":p.vnc,
            "longbridge":*p.longbridge.borrow()}),
    ))
}

async fn config(State(p): State<Panel>, h: HeaderMap) -> Result<String, StatusCode> {
    p.auth(&h, true)?;
    Ok(p.settings.borrow().raw.clone())
}

async fn edit(
    State(p): State<Panel>,
    h: HeaderMap,
    Json(input): Json<Input>,
) -> Result<StatusCode, (StatusCode, String)> {
    p.auth(&h, true).map_err(|s| (s, String::new()))?;
    let (tx, rx) = oneshot::channel();
    let unavailable = || (StatusCode::SERVICE_UNAVAILABLE, "配置服务不可用".to_owned());
    p.channel
        .try_send(Edit {
            raw: input.raw,
            previous: input.previous,
            reply: tx,
        })
        .map_err(|_| unavailable())?;
    rx.await
        .map_err(|_| unavailable())?
        .map_err(|s| (StatusCode::BAD_REQUEST, s))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn novnc(Path(file): Path<String>) -> Result<impl IntoResponse, StatusCode> {
    if !file.strip_suffix(".js").is_some_and(|name| {
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/".contains(&b))
    }) {
        return Err(StatusCode::NOT_FOUND);
    }
    let js = tokio::fs::read(format!("/opt/novnc/{file}"))
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    Ok((
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        js,
    ))
}

fn same_origin(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST) else {
        return false;
    };
    headers.get(header::ORIGIN).is_some_and(|origin| {
        let origin = origin.as_bytes();
        origin
            .strip_prefix(b"https://")
            .or_else(|| origin.strip_prefix(b"http://"))
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host.as_bytes()))
    })
}

async fn vnc(
    State(p): State<Panel>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    if !same_origin(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(ws
        .max_frame_size(128 * 1024)
        .max_message_size(128 * 1024)
        .on_upgrade(move |mut socket| async move {
            if let Some(token) = p.token {
                let Ok(Some(Ok(Message::Text(secret)))) =
                    timeout(Duration::from_secs(5), socket.recv()).await
                else {
                    return;
                };
                if !matches_token(&token, secret.as_bytes()) {
                    return;
                }
            }
            #[cfg(unix)]
            if let Err(err) = relay_vnc(&mut socket).await {
                tracing::debug!("VNC 连接结束：{err}");
            }
            let _ = socket.send(Message::Close(None)).await;
        }))
}

#[cfg(unix)]
async fn relay_vnc(socket: &mut WebSocket) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut vnc = tokio::net::UnixStream::connect("/dev/shm/ibkr-vnc.sock").await?;
    let mut buf = [0; 16384];
    loop {
        tokio::select! {
            result = vnc.read(&mut buf) => {
                let n = result?;
                if n == 0 {
                    return Ok(());
                }
                socket.send(Message::Binary(Bytes::copy_from_slice(&buf[..n]))).await?;
            }
            msg = socket.recv() => match msg.transpose()? {
                Some(Message::Binary(data)) => vnc.write_all(&data).await?,
                Some(Message::Ping(_) | Message::Pong(_)) => continue,
                _ => return Ok(()),
            }
        }
    }
}

pub async fn serve(panel: Panel) -> Result<()> {
    let addr = env::var("IBKR_LISTEN").unwrap_or_else(|_| "127.0.0.1:20017".into());
    let listener = TcpListener::bind(&addr).await?;
    tracing::info!(%addr,"管理面板");
    let mut app = Router::new();
    if panel.vnc {
        app = app
            .route("/novnc/{*file}", get(novnc))
            .route("/api/vnc", get(vnc));
    }
    let app = app
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [("content-type", "text/javascript; charset=utf-8")],
                    include_str!("../web/app.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [("content-type", "text/css")],
                    include_str!("../web/style.css"),
                )
            }),
        )
        .route("/api/status", get(status))
        .route("/api/config", get(config).put(edit))
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/readyz",
            get(|State(p): State<Panel>| async move {
                if p.status.borrow()["state"] == "ready" {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        )
        .layer(DefaultBodyLimit::max(512 * 1024))
        .layer(axum::middleware::map_response(
            |mut res: axum::response::Response| async move {
                res.headers_mut()
                    .insert("cache-control", "no-store".parse().unwrap());
                res.headers_mut().insert(
                    "content-security-policy",
                    "default-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'"
                        .parse()
                        .unwrap(),
                );
                res
            },
        ))
        .with_state(panel);
    axum::serve(listener, app).await?;
    Ok(())
}

#[test]
fn vnc_requires_panel_origin() {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, "panel.local:20017".parse().unwrap());
    assert!(!same_origin(&headers));
    for (origin, allowed) in [
        ("http://panel.local:20017", true),
        ("https://panel.local:20017", true),
        ("https://panel.local", false),
        ("http://other.local:20017", false),
        ("null", false),
    ] {
        headers.insert(header::ORIGIN, origin.parse().unwrap());
        assert_eq!(same_origin(&headers), allowed, "{origin}");
    }
}
