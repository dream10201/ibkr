mod broker;
mod config;
mod engine;
mod market;
mod storage;
mod strategy;
mod web;

use ::time::OffsetDateTime;
use anyhow::{Context, Result, ensure};
use config::{Broker, Config, Longbridge, Mode, QuoteSource, token_expiry};
use serde_json::json;
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    sync::Arc,
    time::Duration,
};
use storage::Store;
use tokio::{
    sync::{mpsc, watch},
    time,
};
use tracing::{error, info, instrument::WithSubscriber, subscriber::NoSubscriber};

const CONFIG: &str = "config.toml";

fn read_config() -> Result<String> {
    ensure!(fs::metadata(CONFIG)?.len() <= 128 * 1024, "配置文件过大");
    Ok(fs::read_to_string(CONFIG)?)
}

fn save_file(path: &str, raw: &str) -> Result<()> {
    let name = format!("{path}.tmp");
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(&name)?;
    if let Err(error) = file
        .write_all(raw.as_bytes())
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&name, path))
    {
        let _ = fs::remove_file(&name);
        return Err(error.into());
    }
    File::open(".")?.sync_all()?;
    Ok(())
}

fn read_env() -> Result<String> {
    match fs::read_to_string(".env") {
        Ok(raw) => Ok(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).context("无法读取长桥 .env"),
    }
}

async fn refresh(config: &longbridge::Config, expiry: i64) -> Result<(String, i64)> {
    // SDK 的 HTTP 日志包含响应正文。
    let token = config
        .refresh_access_token(None)
        .with_subscriber(NoSubscriber::default())
        .await
        .map_err(|e| config::sdk_error("长桥 Token 续期", e))?;
    let next = token_expiry(&token)?;
    ensure!(next > expiry, "长桥返回的 Token 未延长有效期");
    Ok((token, next))
}

const REFRESH_BEFORE: i64 = 48 * 3600;

async fn manage_tokens(
    tx: watch::Sender<Option<Arc<longbridge::Config>>>,
    status: &watch::Sender<web::LongbridgeStatus>,
) {
    let report = |error: anyhow::Error| {
        error!("{error:#}");
        status.send_modify(|s| s.token_error = Some(error.to_string()));
    };
    let now = || OffsetDateTime::now_utc().unix_timestamp();
    loop {
        let load = || {
            let auth = Longbridge::load(&read_env()?)?;
            let expiry = token_expiry(&auth.token)?;
            ensure!(expiry > now(), "长桥 Token 已过期，请重新获取");
            Ok((auth, expiry))
        };
        let (mut auth, mut expiry) = match load() {
            Ok(pair) => pair,
            Err(e) => {
                report(e);
                time::sleep(Duration::from_secs(60)).await;
                continue;
            }
        };
        let mut sdk = Arc::new(auth.sdk());
        tx.send_replace(Some(sdk.clone()));
        status.send_modify(|s| {
            s.expires_at = Some(expiry);
            s.token_error = None;
        });
        let mut previous_token = None::<String>;
        let mut retry = 60;
        while expiry > now() {
            let error = if let Some(previous) = &previous_token {
                let save = read_env()
                    .and_then(|raw| auth.updated_env(&raw, previous))
                    .and_then(|raw| save_file(".env", &raw));
                match save {
                    Ok(()) => {
                        previous_token = None;
                        retry = 60;
                        status.send_modify(|s| s.token_error = None);
                        continue;
                    }
                    Err(e) => anyhow::anyhow!("长桥 Token 已续期，写回 .env 失败，正在重试。{e}"),
                }
            } else if expiry - now() > REFRESH_BEFORE {
                let delay = (expiry - now() - REFRESH_BEFORE).clamp(1, 3600);
                time::sleep(Duration::from_secs(delay as u64)).await;
                continue;
            } else {
                match refresh(&sdk, expiry).await {
                    Ok((token, next)) => {
                        previous_token = Some(std::mem::replace(&mut auth.token, token));
                        expiry = next;
                        sdk = Arc::new(auth.sdk());
                        tx.send_replace(Some(sdk.clone()));
                        info!(expires_at = expiry, "长桥 Token 已续期");
                        status.send_modify(|s| s.expires_at = Some(expiry));
                        retry = 60;
                        continue;
                    }
                    Err(e) => e,
                }
            };
            report(error);
            time::sleep(Duration::from_secs(
                retry.min((expiry - now()).max(0)) as u64
            ))
            .await;
            retry = (retry * 2).min(1800);
        }
        tx.send_replace(None);
    }
}

fn reload(current: &Config, raw: &str, previous: Option<&str>) -> Result<Config> {
    let cfg = Config::parse(raw)?;
    ensure!(
        cfg.broker == current.broker,
        "切换账户、连接、行情源或交易模式需要在本地修改配置并重启"
    );
    if let Some(previous) = previous {
        ensure!(read_config()? == previous, "配置已被修改，请重新读取");
    }
    let store = Store::open(Path::new("ibkr.db"), current)?;
    store.validate(&cfg)?;
    if previous.is_some() {
        save_file(CONFIG, raw)?;
    }
    Ok(cfg)
}

async fn supervise(
    mut cfg: Config,
    mut raw: String,
    web: web::Panel,
    mut channel: mpsc::Receiver<web::Edit>,
    credentials: market::Credentials,
) -> Result<()> {
    let mut poll = time::interval(Duration::from_secs(2));
    let mut observed = raw.clone();
    loop {
        info!(mode=?cfg.broker.mode,"引擎启动");
        web.status.send_replace(json!({"state":"connecting"}));
        web.settings.send_replace(web::Settings::new(&cfg, &raw));
        let quotes = market::channels(&cfg);
        let mut stream = std::pin::pin!(market::stream(
            &quotes,
            credentials.clone(),
            cfg.engine.outside_rth,
            &web.longbridge
        ));
        let mut running = Box::pin(engine::run(&cfg, &web.status, &quotes));
        let next = loop {
            let (text, edit) = tokio::select! {
                _=&mut running=>anyhow::bail!("交易引擎退出"),
                _=&mut stream, if !quotes.is_empty()=>anyhow::bail!("长桥行情任务退出"),
                msg=channel.recv()=>{
                    let edit=msg.context("配置通道关闭")?;
                    (edit.raw.clone(),Some(edit))
                },
                _=poll.tick()=>{
                    match read_config() {
                        Ok(text) if observed!=text=>{observed.clone_from(&text); (text,None)}
                        Ok(_)=>continue,
                        Err(e)=>{
                            web.settings.send_modify(|s|s.error=Some(e.to_string()));
                            observed.clear();
                            continue
                        }
                    }
                }
            };
            match reload(&cfg, &text, edit.as_ref().map(|e| e.previous.as_str())) {
                Ok(next) => {
                    if let Some(edit) = edit {
                        let _ = edit.reply.send(Ok(()));
                    }
                    observed.clone_from(&text);
                    raw = text;
                    break next;
                }
                Err(e) => {
                    error!("配置未生效：{e}");
                    if let Some(edit) = edit {
                        let _ = edit.reply.send(Err(e.to_string()));
                    } else {
                        web.settings.send_modify(|s| s.error = Some(e.to_string()));
                    }
                }
            }
        };
        drop(running);
        cfg = next;
    }
}

async fn shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {_=term.recv()=>{},result=tokio::signal::ctrl_c()=>result?}
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

async fn gateway(broker: Broker) -> Result<()> {
    if !broker.embedded {
        return std::future::pending().await;
    }
    drop(std::net::TcpListener::bind(&broker.address).context("内置网关端口已占用")?);
    let status = tokio::process::Command::new("/usr/bin/xvfb-run")
        .args([
            "-a",
            "/bin/bash",
            "/opt/gateway.sh",
            broker.gateway_mode(),
            if broker.mode == Mode::DryRun {
                "yes"
            } else {
                "no"
            },
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("TZ", "America/New_York")
        .env("HOME", "/data/gateway")
        .env(
            "IBKR_2FA_DEVICE",
            std::env::var("IBKR_2FA_DEVICE").unwrap_or_default(),
        )
        .kill_on_drop(true)
        .status()
        .await
        .context("无法启动内置网关")?;
    anyhow::bail!("内置网关退出 {status}")
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_ansi(false).init();
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(".ibkr.lock")?;
    lock.try_lock().context("数据目录已被占用")?;
    let raw = read_config()?;
    let cfg = Config::parse(&raw)?;
    Store::open(Path::new("ibkr.db"), &cfg)?;
    let (panel, channel) = web::Panel::new(&cfg, &raw)?;
    let broker = cfg.broker.clone();
    let (tx, credentials) = watch::channel(None);
    let use_longbridge = broker.quote_source == QuoteSource::Longbridge;
    tokio::select! {
        result=gateway(broker)=>result,
        result=web::serve(panel.clone())=>result,
        _=manage_tokens(tx,&panel.longbridge),if use_longbridge=>anyhow::bail!("长桥 Token 任务退出"),
        result=supervise(cfg,raw,panel.clone(),channel,credentials)=>result,
        result=shutdown()=>result,
    }
}

#[tokio::test]
async fn refresh_uses_sdk_and_requires_a_later_expiry() {
    use axum::{Json, Router, http::HeaderMap, routing::get};
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let next = format!(
        "header.{}.signature",
        URL_SAFE_NO_PAD.encode(br#"{"exp":2000000000}"#)
    );
    let response = json!({"code":0,"message":"ok","data":{"token":next}});
    let api = Router::new().route(
        "/v1/token/refresh",
        get(async move |headers: HeaderMap| {
            assert_eq!(headers["authorization"], "initial");
            Json(response)
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sdk = longbridge::Config::from_apikey("key", "secret", "initial")
        .http_url(format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, api).await.unwrap() });
    let (token, expiry) = refresh(&sdk, 1900000000).await.unwrap();
    assert_eq!(token, next);
    assert_eq!(expiry, 2000000000);
    assert!(refresh(&sdk, expiry).await.is_err());
    server.abort();
}
