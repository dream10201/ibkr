use crate::{
    broker::{Broker, data},
    config::{Config, Mode, Stock},
    market::{LongbridgeQuotes, Market, Quote},
    storage::{Grid, Store},
    strategy::{self, Side, Signal},
};
use anyhow::{Context, Result, bail, ensure};
use ibapi::prelude::*;
use rust_decimal::Decimal as D;
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path, time::Duration};
use time::OffsetDateTime;
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{self as timer, Instant, MissedTickBehavior, timeout},
};
use tracing::{error, info, warn};

const DEADLINE: Duration = Duration::from_secs(20);

fn blocked(
    cfg: &Config,
    stock: &Stock,
    grid: &Grid,
    broker: &Broker,
    open: bool,
    quote: Result<Option<Quote>, i32>,
    now: i64,
) -> Option<&'static str> {
    let account = &broker.account;
    let id = stock.con_id;
    if !account.ready || !account.positions_ready {
        return Some("等待账户同步");
    }
    if broker.foreign.contains(&id) {
        return Some("存在未接管挂单");
    }
    if let Some(p) = &grid.pending {
        if p.terminal.is_some() {
            return Some("等待成交明细");
        }
        return Some(if broker.open.contains(&p.id) {
            "等待成交"
        } else {
            "订单结果待核对"
        });
    }
    if account.positions.get(&id).copied().unwrap_or_default() != f64::from(grid.quantity()) {
        return Some("券商持仓与本地不符");
    }
    let Ok(quote) = quote else {
        return Some("缺少 API 实时行情权限");
    };
    if !open {
        return Some("休市");
    }
    if !(0..=420).contains(&(now - account.updated)) {
        return Some("账户数据过期");
    }
    if !quote.is_some_and(|q| q.fresh(now, cfg.engine.max_quote_age_secs)) {
        return Some("等待实时行情");
    }
    None
}

fn buy_block(
    cfg: &Config,
    stock: &Stock,
    signal: &Signal,
    broker: &Broker,
    cost: D,
    reserved: D,
) -> Option<&'static str> {
    let amount = signal.price * D::from(signal.quantity)
        + cfg.fees.estimate(Side::Buy, signal.price, signal.quantity);
    if amount + cost + reserved > cfg.engine.max_exposure {
        return Some("超过最大投入");
    }
    if !broker
        .account
        .capacity(stock.use_margin)
        .is_some_and(|v| v >= reserved + amount)
    {
        return Some("资金不足或购买力未知");
    }
    None
}

struct Session<'a> {
    cfg: &'a Config,
    db: Store,
    broker: Broker,
    markets: HashMap<i32, Market>,
    cancelled: HashMap<i32, Instant>,
    view: &'a watch::Sender<Value>,
}

impl Session<'_> {
    async fn cancel_due(&mut self, client: &Client) -> Result<()> {
        let cfg = self.cfg;
        if cfg.broker.mode == Mode::DryRun {
            return Ok(());
        }
        let now = OffsetDateTime::now_utc().unix_timestamp();
        for stock in &cfg.stocks {
            let g = &self.db.grids[&stock.con_id];
            let Some(p) = &g.pending else { continue };
            if p.terminal.is_some() || !self.broker.open.contains(&p.id) {
                continue;
            }
            if now - p.submitted < cfg.engine.order_timeout_secs as i64
                && g.signature == Grid::signature(cfg, stock)?
            {
                continue;
            }
            if self
                .cancelled
                .get(&p.id)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
            {
                continue;
            }
            warn!(reference=%p.reference,"请求撤单");
            let _reply = timeout(DEADLINE, client.cancel_order(p.id)).await??;
            self.cancelled.insert(p.id, Instant::now());
        }
        self.cancelled.retain(|id, _| self.broker.open.contains(id));
        Ok(())
    }

    async fn evaluate(&mut self, client: &Client) -> Result<()> {
        let cfg = self.cfg;
        let mut rows = Vec::new();
        let mut simulated = D::ZERO;
        for stock in cfg.stocks.iter().filter(|s| s.enabled) {
            let id = stock.con_id;
            let market = &self.markets[&id];
            let now = OffsetDateTime::now_utc();
            let quote = *market.quote.borrow();
            let open = market.is_open(now);
            let grid = &self.db.grids[&id];
            let mut reason = blocked(
                cfg,
                stock,
                grid,
                &self.broker,
                open,
                quote,
                now.unix_timestamp(),
            );
            let mut decision = None;
            if let Ok(Some(q)) = quote
                && reason.is_none()
            {
                let signature = Grid::signature(cfg, stock)?;
                let trail = if grid.signature == signature {
                    grid.trail
                } else {
                    Default::default()
                };
                let mut d = strategy::evaluate(
                    stock,
                    &cfg.fees,
                    &grid.lots,
                    grid.anchors.last().copied(),
                    trail,
                    q.price,
                );
                if d.trail != grid.trail || grid.signature != signature {
                    let g = self.db.grids.get_mut(&id).unwrap();
                    g.signature = signature;
                    g.trail = d.trail;
                    self.db.save(id)?;
                }
                if let Some(signal) = &mut d.signal {
                    signal.price = market.limit(signal.price)?;
                    if signal.side == Side::Buy {
                        let (cost, reserve) = self.db.exposure(&cfg.fees);
                        reason =
                            buy_block(cfg, stock, signal, &self.broker, cost, reserve + simulated);
                    }
                    if reason.is_none() {
                        if cfg.broker.mode == Mode::DryRun {
                            if signal.side == Side::Buy {
                                simulated += signal.price * D::from(signal.quantity)
                                    + cfg
                                        .fees
                                        .estimate(signal.side, signal.price, signal.quantity);
                            }
                            reason = Some(if signal.side == Side::Buy {
                                "演练 · 买入"
                            } else {
                                "演练 · 卖出"
                            });
                        } else {
                            timeout(
                                DEADLINE,
                                self.broker.submit(
                                    client,
                                    cfg,
                                    &mut self.db,
                                    &market.contract,
                                    signal,
                                ),
                            )
                            .await??;
                            reason = Some("已提交，等待确认");
                        }
                    }
                }
                reason = reason.or(Some(d.reason));
                decision = Some(d);
            }
            let g = &self.db.grids[&id];
            rows.push(json!({"symbol":stock.symbol,"con_id":id,"open":open,"reason":reason,
                "quote":quote.ok().flatten(),"market_error":quote.err(),
                "position":self.broker.account.positions.get(&id).copied().unwrap_or_default(),
                "cost":g.cost(),"lots":g.lots,"max_lots":stock.max_lots,"trail":g.trail,"pending":g.pending,
                "decision":decision}));
        }
        let (cost, reserved) = self.db.exposure(&cfg.fees);
        self.view.send_replace(json!({"state":"ready","updated":OffsetDateTime::now_utc().unix_timestamp(),
            "account":self.broker.account,"stocks":rows,"cost":cost,"reserved":reserved,"limit":cfg.engine.max_exposure,
            "trades":self.db.recent()?,"order_timeout":cfg.engine.order_timeout_secs}));
        Ok(())
    }

    async fn run(
        &mut self,
        client: &Client,
        mut notices: NoticeStream,
        quotes: &LongbridgeQuotes,
    ) -> Result<()> {
        let cfg = self.cfg;
        let account = &cfg.broker.account;
        ensure!(
            client.handshake_managed_accounts().contains(account),
            "Gateway 未授权目标账户"
        );
        let mut tasks = JoinSet::new();
        let mut orders = client.order_update_stream().await?;
        let mut accounts = client.account_updates(account.as_str()).await?;
        let mut positions = client.positions().await?;
        for s in cfg.stocks.iter().filter(|s| s.enabled) {
            let market = timeout(
                DEADLINE,
                Market::subscribe(client, s, cfg, quotes, &mut tasks),
            )
            .await??;
            self.markets.insert(s.con_id, market);
            timer::sleep(Duration::from_millis(100)).await;
        }
        let mut eval = timer::interval(Duration::from_secs(cfg.engine.evaluation_secs));
        let mut check = timer::interval(Duration::from_secs(cfg.engine.reconcile_secs));
        let mut clock = timer::interval(Duration::from_secs(1));
        for t in [&mut eval, &mut check, &mut clock] {
            t.set_missed_tick_behavior(MissedTickBehavior::Skip);
        }
        let start = Instant::now();
        let date = OffsetDateTime::now_utc().date();
        let mut synced = false;
        loop {
            tokio::select! {
                biased;
                event=notices.next()=>match event.context("通知通道关闭")? {
                    NoticeEvent::Notice(n) if matches!(n.code,1100|1101|1300|2110)=>bail!("Gateway 连接中断 {n}"),
                    NoticeEvent::Notice(n) if n.code==1102=>{synced=false;check.reset_immediately();}
                    NoticeEvent::Notice(n)=>info!("{n}"),
                    other=>bail!("Gateway 事件丢失 {other:?}"),
                },
                event=tasks.join_next(),if !tasks.is_empty()=>{event.context("行情任务退出")???;},
                item=orders.next()=>if let Some(event)=data(item.context("订单订阅结束")?)? {
                    self.broker.update(cfg,&mut self.db,event)?;
                },
                item=accounts.next()=>if let Some(event)=data(item.context("账户订阅结束")?)? {
                    self.broker.account.update(event,account,OffsetDateTime::now_utc().unix_timestamp());
                },
                item=positions.next()=>if let Some(event)=data(item.context("持仓订阅结束")?)? {
                    self.broker.account.position(event,account);
                },
                _=check.tick()=>{
                    timeout(DEADLINE,self.broker.reconcile(client,cfg,&mut self.db)).await??;
                    synced=true;
                }
                _=clock.tick()=>{
                    ensure!(client.is_connected(),"Gateway 已断开");
                    let now=OffsetDateTime::now_utc();
                    if now.date()!=date {return Ok(())}
                    let a=&self.broker.account;
                    ensure!(start.elapsed()<Duration::from_secs(60) || (a.ready && a.positions_ready && now.unix_timestamp()-a.updated<=420),"账户同步超时");
                    if synced {self.cancel_due(client).await?;}
                }
                _=eval.tick(),if synced && self.broker.account.ready && self.broker.account.positions_ready=>{
                    self.evaluate(client).await?;
                }
            }
        }
    }
}

async fn connect(
    cfg: &Config,
    view: &watch::Sender<Value>,
    quotes: &LongbridgeQuotes,
) -> Result<()> {
    let db = Store::open(Path::new("ibkr.db"), cfg)?;
    let (client, notices) = timeout(
        DEADLINE,
        Client::builder()
            .address(cfg.broker.address.clone())
            .client_id(cfg.broker.client_id)
            .max_reconnect_attempts(0)
            .connect_with_notice_stream(),
    )
    .await?
    .map_err(|e| match &e {
        Error::Io(io)
            if cfg.broker.embedded && io.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            anyhow::Error::new(e).context(format!(
                "内置 Gateway API {} 暂未接受连接，请检查网关启动和登录状态",
                cfg.broker.address
            ))
        }
        _ => e.into(),
    })?;
    view.send_replace(json!({"state":"syncing"}));
    let mut session = Session {
        cfg,
        db,
        broker: Broker::default(),
        markets: HashMap::new(),
        cancelled: HashMap::new(),
        view,
    };
    let result = session.run(&client, notices, quotes).await;
    let _ = timeout(Duration::from_secs(2), client.disconnect()).await;
    result
}

pub async fn run(cfg: &Config, view: &watch::Sender<Value>, quotes: &LongbridgeQuotes) {
    let mut backoff = 1;
    loop {
        let started = Instant::now();
        match connect(cfg, view, quotes).await {
            Ok(()) => {
                view.send_replace(json!({"state":"syncing"}));
                backoff = 1;
            }
            Err(e) => {
                if started.elapsed() > Duration::from_secs(120) {
                    backoff = 1;
                }
                error!("交易暂停，{backoff} 秒后重试：{e:#}");
                view.send_replace(
                    json!({"state":"offline","error":format!("{e:#}"),"retry_secs":backoff}),
                );
                timer::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(60);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sample;

    #[test]
    fn checks_reservations_cash_margin_and_global_cap() {
        let mut cfg = sample();
        let mut s = cfg.stocks.remove(0);
        let mut b = Broker::default();
        b.account.funds = Some(D::from(1000));
        b.account.buying_power = Some(D::from(2000));
        b.account.cash = Some(D::from(900));
        let signal = Signal {
            side: Side::Buy,
            quantity: 5,
            price: D::from(100),
        };
        assert!(buy_block(&cfg, &s, &signal, &b, D::ZERO, D::ZERO).is_none());
        assert!(buy_block(&cfg, &s, &signal, &b, D::ZERO, D::from(400)).is_some());
        s.use_margin = true;
        assert!(buy_block(&cfg, &s, &signal, &b, D::ZERO, D::from(400)).is_none());
        assert!(buy_block(&cfg, &s, &signal, &b, D::from(4100), D::from(400)).is_some());
    }

    #[test]
    fn no_trade_until_synchronized_and_fresh() {
        let cfg = sample();
        let s = &cfg.stocks[0];
        let g = Grid::default();
        let mut b = Broker::default();
        let q = Ok(Some(Quote {
            price: D::ONE,
            timestamp: 1000,
        }));
        assert!(blocked(&cfg, s, &g, &b, true, q, 1000).is_some());
        b.account.ready = true;
        b.account.positions_ready = true;
        b.account.updated = 1000;
        assert!(blocked(&cfg, s, &g, &b, true, q, 1000).is_none());
        for open in [true, false] {
            assert_eq!(
                blocked(&cfg, s, &g, &b, open, Err(10089), 1000),
                Some("缺少 API 实时行情权限")
            );
        }
        assert!(blocked(&cfg, s, &g, &b, true, q, 1020).is_some());
        assert!(blocked(&cfg, s, &g, &b, false, q, 1000).is_some());
        b.account.positions.insert(s.con_id, 1.0);
        assert!(blocked(&cfg, s, &g, &b, true, q, 1000).is_some());
    }
}
