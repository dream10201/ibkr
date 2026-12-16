use crate::{
    config::{Config, QuoteSource, Stock},
    web::LongbridgeStatus,
};
use anyhow::{Context, Result, bail, ensure};
use ibapi::{contracts::tick_types::TickType, prelude::*};
use longbridge::{
    QuoteContext,
    quote::{PushEventDetail, PushQuote, SubFlags, TradeSession, TradeStatus},
};
use rust_decimal::Decimal as D;
use serde::Serialize;
use std::{collections::HashMap, sync::Arc, time::Duration};
use time::{OffsetDateTime, PrimitiveDateTime};
use time_tz::{OffsetDateTimeExt, timezones};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{sleep, timeout},
};

type QuoteSender = watch::Sender<Result<Option<Quote>, i32>>;
pub type LongbridgeQuotes = HashMap<String, QuoteSender>;
pub type Credentials = watch::Receiver<Option<Arc<longbridge::Config>>>;

pub fn channels(cfg: &Config) -> LongbridgeQuotes {
    cfg.stocks
        .iter()
        .filter(|s| s.enabled && cfg.broker.quote_source == QuoteSource::Longbridge)
        .map(|s| (format!("{}.US", s.symbol), watch::channel(Ok(None)).0))
        .collect()
}

pub async fn stream(
    quotes: &LongbridgeQuotes,
    mut credentials: Credentials,
    outside_rth: bool,
    status: &watch::Sender<LongbridgeStatus>,
) {
    status.send_modify(|s| s.quote_error = None);
    loop {
        let config = credentials.borrow_and_update().clone();
        let Some(config) = config else {
            if credentials.changed().await.is_err() {
                return;
            }
            continue;
        };
        let result = tokio::select! {
            biased;
            _ = credentials.changed() => None,
            result = receive(quotes, config, outside_rth, status) => Some(result),
        };
        for tx in quotes.values() {
            let _ = tx.send_replace(Ok(None));
        }
        if let Some(Err(error)) = result {
            tracing::warn!("长桥行情中断，稍后重试：{error}");
            status.send_modify(|s| s.quote_error = Some(error.to_string()));
            tokio::select! {
                _ = credentials.changed() => (),
                _ = sleep(Duration::from_secs(15)) => (),
            }
        }
    }
}

async fn receive(
    quotes: &LongbridgeQuotes,
    config: Arc<longbridge::Config>,
    outside_rth: bool,
    status: &watch::Sender<LongbridgeStatus>,
) -> Result<()> {
    let config = if outside_rth {
        Arc::new((*config).clone().enable_overnight())
    } else {
        config
    };
    let (ctx, mut events) = QuoteContext::new(config);
    timeout(
        Duration::from_secs(20),
        ctx.subscribe(quotes.keys(), SubFlags::QUOTE),
    )
    .await
    .context("长桥行情订阅超时")?
    .map_err(|e| crate::config::sdk_error("长桥行情订阅", e))?;
    status.send_modify(|s| s.quote_error = None);
    while let Some(event) = events.recv().await {
        if let PushEventDetail::Quote(q) = event.detail
            && let Some(tx) = quotes.get(&event.symbol)
        {
            update_longbridge(tx, q, outside_rth);
        }
    }
    bail!("长桥行情订阅结束")
}

fn update_longbridge(tx: &QuoteSender, q: PushQuote, outside_rth: bool) {
    if q.trade_status != TradeStatus::Normal {
        let _ = tx.send_replace(Ok(None));
    } else if (outside_rth || q.trade_session == TradeSession::Intraday)
        && q.timestamp.unix_timestamp() <= OffsetDateTime::now_utc().unix_timestamp() + 1
        && let Some(quote) = Quote::new(q.last_done, q.timestamp.unix_timestamp())
    {
        quote.publish(tx);
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Quote {
    pub price: D,
    pub timestamp: i64,
}

impl Quote {
    fn parse(value: &str) -> Option<Self> {
        let mut fields = value.split(';');
        let price: D = fields.next()?.parse().ok()?;
        let millis = fields.nth(1)?.parse::<i64>().ok()?;
        Self::new(price, millis / 1000)
    }

    fn new(price: D, timestamp: i64) -> Option<Self> {
        (price > D::ZERO && price <= D::from(10_000_000) && timestamp > 0)
            .then_some(Self { price, timestamp })
    }

    fn publish(self, tx: &QuoteSender) {
        tx.send_if_modified(|last| {
            if matches!(last, Ok(Some(old)) if old.timestamp > self.timestamp) {
                return false;
            }
            *last = Ok(Some(self));
            true
        });
    }

    pub fn fresh(self, now: i64, max_age: i64) -> bool {
        (-1..=max_age).contains(&now.saturating_sub(self.timestamp))
    }
}

pub struct Market {
    pub contract: Contract,
    sessions: Vec<TradingSession>,
    zone: &'static time_tz::Tz,
    increments: Vec<(D, D)>,
    pub quote: watch::Receiver<Result<Option<Quote>, i32>>,
}

fn ceiling(increments: &[(D, D)], price: D) -> Result<D> {
    let &(base, tick) = increments
        .iter()
        .rev()
        .find(|(low, _)| price >= *low)
        .context("报价区间缺失")?;
    let result = base + ((price - base) / tick).ceil() * tick;
    Ok(increments
        .iter()
        .find(|(low, _)| *low > price)
        .map_or(result, |(next, _)| result.min(*next)))
}

impl Market {
    pub async fn subscribe(
        client: &Client,
        stock: &Stock,
        cfg: &Config,
        quotes: &LongbridgeQuotes,
        tasks: &mut JoinSet<Result<()>>,
    ) -> Result<Self> {
        let engine = &cfg.engine;
        let mut contract = Contract::stock(stock.symbol.as_str()).build();
        contract.contract_id = stock.con_id;
        let mut matches = client.contract_details(&contract).fetch().await?;
        ensure!(
            matches.len() == 1,
            "{} 合约匹配数为 {}",
            stock.symbol,
            matches.len()
        );
        let details = matches.pop().unwrap();
        let c = &details.contract;
        ensure!(
            c.contract_id == stock.con_id
                && c.symbol == contract.symbol
                && c.currency.as_str() == "USD"
                && c.security_type == Some(SecurityType::Stock),
            "{} 合约不匹配",
            stock.symbol
        );
        ensure!(
            !engine.include_early || client.server_version() >= 228,
            "EARLY 需要 Gateway 协议版本 228 或更高"
        );
        let sessions = if engine.outside_rth {
            details.trading_sessions()?
        } else {
            details.liquid_sessions()?
        };
        ensure!(!sessions.is_empty(), "{} 交易日历缺失", stock.symbol);
        let zone = timezones::get_by_name(match details.time_zone_id.as_str() {
            "EST" | "EST5EDT" | "US/Eastern" => "America/New_York",
            z => z,
        })
        .context("交易时区无效")?;
        let rule = client
            .market_rule(
                details
                    .market_rule_id("SMART")
                    .context("缺少 SMART 价格规则")?,
            )
            .await?;
        let mut increments = Vec::new();
        for band in rule.price_increments {
            let tick = D::try_from(band.increment)?;
            ensure!(tick >= D::new(1, 9), "无效报价单位");
            increments.push((D::try_from(band.low_edge)?, tick));
        }
        increments.sort();
        ensure!(!increments.is_empty(), "空报价规则");
        let quote = match cfg.broker.quote_source {
            QuoteSource::Longbridge => quotes
                .get(&format!("{}.US", stock.symbol))
                .context("长桥行情通道缺失")?
                .subscribe(),
            QuoteSource::Ibkr => Self::ibkr_quotes(client, &contract, tasks).await?,
        };
        Ok(Self {
            contract,
            sessions,
            zone,
            increments,
            quote,
        })
    }

    async fn ibkr_quotes(
        client: &Client,
        contract: &Contract,
        tasks: &mut JoinSet<Result<()>>,
    ) -> Result<watch::Receiver<Result<Option<Quote>, i32>>> {
        let mut ticks = client
            .market_data(contract)
            .generic_ticks([GenericTick::RT_TRADE_VOLUME])
            .subscribe()
            .await?;
        let (tx, quote) = watch::channel(Ok(None::<Quote>));
        tasks.spawn(async move {
            let mut realtime = false;
            while let Some(item) = ticks.next().await {
                match item {
                    Err(Error::Notice(n)) if matches!(n.code, 354 | 10089 | 10168 | 10186) => {
                        let _ = tx.send_replace(Err(n.code));
                        tracing::warn!("缺少 API 实时行情权限 {n}");
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                    Ok(SubscriptionItem::Data(TickTypes::MarketDataType(kind))) => {
                        realtime = kind == MarketDataType::Realtime;
                        if !realtime {
                            let _ = tx.send_replace(Ok(None));
                        }
                    }
                    Ok(SubscriptionItem::Data(TickTypes::String(t)))
                        if realtime && t.tick_type == TickType::RtTrdVolume =>
                    {
                        if let Some(q) = Quote::parse(&t.value) {
                            q.publish(&tx);
                        }
                    }
                    Ok(SubscriptionItem::Gap(g)) => bail!("行情中断 {g}"),
                    Ok(SubscriptionItem::Notice(n)) => tracing::warn!("行情通知 {n}"),
                    _ => {}
                }
            }
            bail!("行情订阅结束")
        });
        Ok(quote)
    }

    pub fn is_open(&self, now: OffsetDateTime) -> bool {
        let local = now.to_timezone(self.zone);
        let t = PrimitiveDateTime::new(local.date(), local.time());
        self.sessions
            .iter()
            .any(|s| matches!(s,TradingSession::Open{start,end} if *start<=t && t<*end))
    }

    pub fn limit(&self, price: D) -> Result<D> {
        ceiling(&self.increments, price)
    }
}

#[test]
fn longbridge_subscribes_only_enabled_us_stocks() {
    let raw = include_str!("../config.toml");
    let mut cfg = Config::parse(raw).unwrap();
    let feeds = channels(&cfg);
    assert_eq!(feeds.len(), 1);
    assert!(feeds.contains_key("AAPL.US"));
    cfg.stocks[0].enabled = false;
    assert!(channels(&cfg).is_empty());
    let legacy = Config::parse(&raw.replace("quote_source = \"longbridge\"", "")).unwrap();
    assert_eq!(legacy.broker.quote_source, QuoteSource::Ibkr);
    assert!(channels(&legacy).is_empty());
    assert!(Config::parse(&raw.replace("longbridge", "invalid")).is_err());
}

#[test]
fn longbridge_checks_session_status_and_trade_time() {
    let (tx, rx) = watch::channel(Ok(None));
    let mut q = PushQuote {
        last_done: D::TEN,
        timestamp: OffsetDateTime::from_unix_timestamp(1000).unwrap(),
        trade_session: TradeSession::Pre,
        ..Default::default()
    };
    update_longbridge(&tx, q.clone(), false);
    assert!(rx.borrow().unwrap().is_none());
    update_longbridge(&tx, q.clone(), true);
    assert_eq!(rx.borrow().unwrap().unwrap().timestamp, 1000);
    q.trade_session = TradeSession::Intraday;
    q.last_done = D::ONE;
    q.timestamp = OffsetDateTime::from_unix_timestamp(999).unwrap();
    update_longbridge(&tx, q.clone(), false);
    assert_eq!(rx.borrow().unwrap().unwrap().price, D::TEN);
    q.timestamp = OffsetDateTime::from_unix_timestamp(1001).unwrap();
    update_longbridge(&tx, q.clone(), false);
    assert_eq!(rx.borrow().unwrap().unwrap().price, D::ONE);
    q.trade_status = TradeStatus::Halted;
    update_longbridge(&tx, q, false);
    assert!(rx.borrow().unwrap().is_none());
}

#[test]
fn rejects_stale_and_invalid_trades() {
    let q = Quote::parse("123.45;5;1710000000000;100;11;true").unwrap();
    assert!(q.fresh(1710000015, 15));
    assert!(!q.fresh(1710000016, 15));
    assert!(!q.fresh(1709999900, 15));
    assert!(Quote::parse(";0;0").is_none());
    assert!(Quote::parse("-1;10;123").is_none());
}

#[test]
fn price_bands_round_up() {
    let bands = [(D::ZERO, D::new(1, 4)), (D::ONE, D::new(1, 2))];
    assert_eq!(ceiling(&bands, D::new(99999, 5)).unwrap(), D::ONE);
    assert_eq!(ceiling(&bands, D::new(1011, 3)).unwrap(), D::new(102, 2));
}
