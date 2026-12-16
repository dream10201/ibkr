use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rust_decimal::Decimal as D;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub broker: Broker,
    pub engine: Engine,
    pub fees: Fees,
    pub stocks: Vec<Stock>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Broker {
    #[serde(default)]
    pub embedded: bool,
    pub address: String,
    pub client_id: i32,
    pub account: String,
    pub mode: Mode,
    #[serde(default)]
    pub quote_source: QuoteSource,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QuoteSource {
    #[default]
    Ibkr,
    Longbridge,
}

pub struct Longbridge {
    key: String,
    secret: String,
    pub token: String,
}

fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let (name, value) = line
        .strip_prefix("export ")
        .unwrap_or(line)
        .split_once('=')?;
    let value = value.split_whitespace().next()?;
    Some((name.trim(), value.trim_matches(['"', '\''])))
}

impl Longbridge {
    pub fn load(raw: &str) -> Result<Self> {
        let read = |name| {
            let keys = [format!("LONGBRIDGE_{name}"), format!("LONGPORT_{name}")];
            keys.iter()
                .find_map(|key| {
                    raw.lines()
                        .filter_map(assignment)
                        .find(|(k, v)| k == key && !v.is_empty())
                        .map(|(_, v)| v.to_owned())
                })
                .or_else(|| keys.iter().find_map(|key| std::env::var(key).ok()))
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_graphic()))
                .with_context(|| format!("缺少有效的 LONGBRIDGE_{name}"))
        };
        Ok(Self {
            key: read("APP_KEY")?,
            secret: read("APP_SECRET")?,
            token: read("ACCESS_TOKEN")?,
        })
    }

    pub fn updated_env(&self, raw: &str, previous: &str) -> Result<String> {
        let saved = Self::load(raw)?;
        ensure!(
            saved.key == self.key
                && saved.secret == self.secret
                && (saved.token == previous || saved.token == self.token),
            "长桥凭据已变更，未覆盖 .env"
        );
        Ok(update_token(raw, &self.token))
    }

    pub fn sdk(&self) -> longbridge::Config {
        longbridge::Config::from_apikey(&self.key, &self.secret, &self.token)
            .dont_print_quote_packages()
    }
}

pub fn sdk_error(action: &str, error: longbridge::Error) -> anyhow::Error {
    match error.openapi_error_code() {
        Some(code) => anyhow::anyhow!("{action}失败，错误码 {code}"),
        None => anyhow::anyhow!("{action}失败，请检查网络和凭据"),
    }
}

pub fn token_expiry(token: &str) -> Result<i64> {
    #[derive(Deserialize)]
    struct Claims {
        exp: i64,
    }

    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!("长桥 Token 格式无效")
    };
    ensure!(
        !header.is_empty()
            && !signature.is_empty()
            && token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "长桥 Token 格式无效"
    );
    URL_SAFE_NO_PAD
        .decode(payload)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Claims>(&bytes).ok())
        .map(|claims| claims.exp)
        .filter(|&exp| exp > 0 && time::OffsetDateTime::from_unix_timestamp(exp).is_ok())
        .context("长桥 Token 到期时间无效")
}

fn update_token(raw: &str, token: &str) -> String {
    let mut updated = String::new();
    let mut found = false;
    for line in raw.split_inclusive('\n') {
        if let Some(("LONGBRIDGE_ACCESS_TOKEN" | "LONGPORT_ACCESS_TOKEN", old)) = assignment(line)
            && !old.is_empty()
        {
            let (prefix, rest) = line.split_once('=').unwrap();
            updated.push_str(prefix);
            updated.push('=');
            updated.push_str(&rest.replacen(old, token, 1));
            found = true;
        } else {
            updated.push_str(line);
        }
    }
    if !found {
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(&format!("LONGBRIDGE_ACCESS_TOKEN={token}\n"));
    }
    updated
}

impl Broker {
    pub fn gateway_mode(&self) -> &'static str {
        if self.account.starts_with("DU") {
            "paper"
        } else {
            "live"
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    DryRun,
    Paper,
    Live,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    pub evaluation_secs: u64,
    pub order_timeout_secs: u64,
    pub reconcile_secs: u64,
    pub max_quote_age_secs: i64,
    pub max_exposure: D,
    pub outside_rth: bool,
    pub include_early: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Fees {
    pub per_share: D,
    pub minimum: D,
    pub sell_rate: D,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Stock {
    pub symbol: String,
    pub con_id: i32,
    pub initial_price: D,
    pub buy_percent: D,
    pub sell_percent: D,
    pub trail_percent: D,
    pub min_profit: D,
    pub max_lots: usize,
    pub order_quantity: u32,
    pub use_margin: bool,
    pub enabled: bool,
}

impl Config {
    pub fn parse(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw)?;
        let b = &cfg.broker;
        ensure!(
            b.client_id > 0
                && b.address
                    .rsplit_once(':')
                    .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok_and(|v| v > 0)),
            "Gateway 地址或 client_id 无效"
        );
        ensure!(
            b.account.len() >= 3 && b.account.bytes().all(|c| c.is_ascii_alphanumeric()),
            "账户无效"
        );
        if b.embedded {
            let address = if b.gateway_mode() == "paper" {
                "127.0.0.1:4002"
            } else {
                "127.0.0.1:4001"
            };
            ensure!(b.address == address, "内置网关地址必须为 {address}");
        }
        match b.mode {
            Mode::Paper => ensure!(b.account.starts_with("DU"), "模拟盘仅接受 DU 账户"),
            Mode::Live => ensure!(
                !b.account.starts_with("DU")
                    && std::env::var("IBKR_LIVE_ACCOUNT").as_ref().ok() == Some(&b.account),
                "实盘账户必须与 IBKR_LIVE_ACCOUNT 一致"
            ),
            Mode::DryRun => {}
        }
        let e = &cfg.engine;
        ensure!(
            (1..=3600).contains(&e.evaluation_secs)
                && (1..=86400).contains(&e.order_timeout_secs)
                && (10..=600).contains(&e.reconcile_secs)
                && (1..=300).contains(&e.max_quote_age_secs),
            "引擎时间参数超出范围"
        );
        ensure!(
            !e.include_early || e.outside_rth,
            "include_early 需要同时开启 outside_rth"
        );
        ensure!(
            e.max_exposure > D::ZERO && e.max_exposure <= D::from(1_000_000_000_000u64),
            "必须设置有效的最大投入"
        );
        let fees = &cfg.fees;
        ensure!(
            (D::ZERO..=D::from(100)).contains(&fees.per_share)
                && (D::ZERO..=D::from(10000)).contains(&fees.minimum)
                && (D::ZERO..D::ONE).contains(&fees.sell_rate),
            "费率无效"
        );
        let mut ids = HashSet::new();
        let mut symbols = HashSet::new();
        ensure!(!cfg.stocks.is_empty(), "缺少 stocks");
        for s in &cfg.stocks {
            ensure!(
                s.con_id > 0
                    && ids.insert(s.con_id)
                    && symbols.insert(&s.symbol)
                    && !s.symbol.is_empty()
                    && s.symbol.bytes().all(|b| b.is_ascii_uppercase()
                        || b.is_ascii_digit()
                        || b" .-".contains(&b)),
                "股票或合约编号无效或重复"
            );
            ensure!(
                s.initial_price > D::ZERO
                    && s.initial_price <= D::from(10_000_000)
                    && s.min_profit >= D::ZERO
                    && s.min_profit <= D::from(1_000_000_000)
                    && s.trail_percent > D::ZERO
                    && s.sell_percent > s.trail_percent
                    && s.sell_percent <= D::from(1000)
                    && s.buy_percent > D::ZERO
                    && s.buy_percent < D::ONE_HUNDRED
                    && (1..=32).contains(&s.max_lots)
                    && (1..=10_000_000).contains(&s.order_quantity),
                "{} 策略参数无效",
                s.symbol
            );
        }
        Ok(cfg)
    }
}

#[cfg(test)]
pub fn sample() -> Config {
    Config::parse(include_str!("../config.toml")).unwrap()
}

#[test]
fn token_rotation_preserves_other_settings() {
    let raw = "# LONGBRIDGE_ACCESS_TOKEN=ignored\r\nLONGBRIDGE_APP_KEY=key\r\nLONGBRIDGE_APP_SECRET=secret\r\nexport LONGBRIDGE_ACCESS_TOKEN=\"old\" # test\r\nLONGPORT_ACCESS_TOKEN=old";
    let mut auth = Longbridge::load(raw).unwrap();
    auth.token = "new".into();
    assert!(
        auth.updated_env(&raw.replace("old", "manual"), "old")
            .is_err()
    );
    assert!(
        auth.updated_env(&raw.replace("secret", "changed"), "old")
            .is_err()
    );
    let updated = auth.updated_env(raw, "old").unwrap();
    assert_eq!(updated, raw.replace("old", "new"));
    assert_eq!(Longbridge::load(&updated).unwrap().token, "new");
    assert_eq!(
        update_token("A=1", "new"),
        "A=1\nLONGBRIDGE_ACCESS_TOKEN=new\n"
    );
    for value in [
        "",
        "a.b.c",
        "a.e30.b",
        "a.eyJleHAiOjB9.b",
        "a.eyJleHAiOjF9.b\nX",
    ] {
        assert!(token_expiry(value).is_err());
    }
}

#[test]
fn gateway_account_and_port_must_match() {
    let raw = include_str!("../config.toml");
    let legacy = raw.replace("embedded = false", "");
    assert!(!Config::parse(&legacy).unwrap().broker.embedded);
    let paper = raw.replace("embedded = false", "embedded = true");
    assert_eq!(
        Config::parse(&paper).unwrap().broker.gateway_mode(),
        "paper"
    );
    assert!(Config::parse(&paper.replace("127.0.0.1", "192.168.0.1")).is_err());
    let live = paper.replace("DU0000000", "U0000000");
    assert!(Config::parse(&live).is_err());
    let b = Config::parse(&live.replace("4002", "4001")).unwrap().broker;
    assert_eq!(b.gateway_mode(), "live");
    assert_eq!(b.mode, Mode::DryRun);
}

#[test]
fn rejects_unsafe_settings() {
    let raw = include_str!("../config.toml");
    for (a, b) in [
        ("dry_run", "live"),
        ("evaluation_secs = 5", "evaluation_secs = 0"),
        ("trail_percent = \"1\"", "trail_percent = \"4\""),
        ("5000", "0"),
        ("enabled", "enable"),
    ] {
        assert!(Config::parse(&raw.replace(a, b)).is_err());
    }
}
