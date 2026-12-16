use crate::config::{Config, Mode};
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::Html,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::env;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
};

#[derive(Clone)]
pub struct Panel {
    pub status: watch::Sender<Value>,
    pub settings: watch::Sender<Settings>,
    token: Option<String>,
    channel: mpsc::Sender<Edit>,
}

#[derive(Serialize)]
pub struct Settings {
    #[serde(skip)]
    raw: String,
    mode: Mode,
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
                settings: watch::channel(Settings::new(cfg, raw)).0,
                token,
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
        if token.len() != header.len()
            || token
                .bytes()
                .zip(header)
                .fold(0, |acc, (a, b)| acc | (a ^ b))
                != 0
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(())
    }
}

async fn status(State(p): State<Panel>, h: HeaderMap) -> Result<Json<Value>, StatusCode> {
    p.auth(&h, false)?;
    let view = p.status.borrow();
    Ok(Json(
        json!({"view":*view,"config":*p.settings.borrow(),"editable":p.token.is_some()}),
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

pub async fn serve(panel: Panel) -> Result<()> {
    let addr = env::var("IBKR_LISTEN").unwrap_or_else(|_| "127.0.0.1:20017".into());
    let listener = TcpListener::bind(&addr).await?;
    tracing::info!(%addr,"管理面板");
    let app = Router::new()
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
                    "default-src 'self'; frame-ancestors 'none'; base-uri 'none'"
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
