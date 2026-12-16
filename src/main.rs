mod broker;
mod config;
mod engine;
mod market;
mod storage;
mod strategy;
mod web;

use anyhow::{Context, Result, ensure};
use config::{Broker, Config, Mode};
use serde_json::json;
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    time::Duration,
};
use storage::Store;
use tokio::{sync::mpsc, time};
use tracing::{error, info};

const CONFIG: &str = "config.toml";

fn read_config() -> Result<String> {
    ensure!(fs::metadata(CONFIG)?.len() <= 128 * 1024, "配置文件过大");
    Ok(fs::read_to_string(CONFIG)?)
}

fn save_config(raw: &str) -> Result<()> {
    let name = "config.toml.tmp";
    let mut file = File::options().write(true).create_new(true).open(name)?;
    file.write_all(raw.as_bytes())?;
    file.sync_all()?;
    fs::rename(name, CONFIG)?;
    File::open(".")?.sync_all()?;
    Ok(())
}

fn reload(current: &Config, raw: &str, previous: Option<&str>) -> Result<Config> {
    let cfg = Config::parse(raw)?;
    ensure!(
        cfg.broker == current.broker,
        "切换账户、连接或交易模式需要在本地修改配置并重启"
    );
    if let Some(previous) = previous {
        ensure!(read_config()? == previous, "配置已被修改，请重新读取");
    }
    let store = Store::open(Path::new("ibkr.db"), current)?;
    store.validate(&cfg)?;
    if previous.is_some() {
        save_config(raw)?;
    }
    Ok(cfg)
}

async fn supervise(
    mut cfg: Config,
    mut raw: String,
    web: web::Panel,
    mut channel: mpsc::Receiver<web::Edit>,
) -> Result<()> {
    let mut poll = time::interval(Duration::from_secs(2));
    let mut observed = raw.clone();
    loop {
        info!(mode=?cfg.broker.mode,"引擎启动");
        web.status.send_replace(json!({"state":"connecting"}));
        web.settings.send_replace(web::Settings::new(&cfg, &raw));
        let mut running = Box::pin(engine::run(&cfg, &web.status));
        let next = loop {
            let (text, edit) = tokio::select! {
                _=&mut running=>anyhow::bail!("交易引擎退出"),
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
    tokio::select! {
        result=gateway(broker)=>result,
        result=web::serve(panel.clone())=>result,
        result=supervise(cfg,raw,panel,channel)=>result,
        result=shutdown()=>result,
    }
}
