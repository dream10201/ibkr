use crate::{
    config::{Config, Mode},
    storage::{Fill, Pending, Store},
    strategy::{Side, Signal},
};
use anyhow::{Context, Result, bail, ensure};
use ibapi::{
    orders::{
        CommissionAndFeesReport, ExecutionData, Executions, Order, OrderStatus, OrderStatusKind,
    },
    prelude::*,
};
use rust_decimal::Decimal as D;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;

pub fn data<T>(item: Result<SubscriptionItem<T>, ibapi::Error>) -> Result<Option<T>> {
    match item? {
        SubscriptionItem::Data(d) => Ok(Some(d)),
        SubscriptionItem::Notice(n) => {
            tracing::warn!("{n}");
            Ok(None)
        }
        SubscriptionItem::Gap(g) => bail!("订阅中断 {g}"),
    }
}

fn shares(n: f64) -> Result<u32> {
    ensure!(
        n >= 0.0 && n <= u32::MAX as f64 && n.fract() == 0.0,
        "非整数成交数量 {n}"
    );
    Ok(n as u32)
}

#[derive(Default, Serialize)]
pub struct Account {
    pub cash: Option<D>,
    pub funds: Option<D>,
    pub buying_power: Option<D>,
    pub positions: HashMap<i32, f64>,
    pub updated: i64,
    pub ready: bool,
    pub positions_ready: bool,
}

impl Account {
    pub fn update(&mut self, event: AccountUpdate, account: &str, now: i64) {
        match event {
            AccountUpdate::AccountValue(a)
                if a.account.as_deref().is_none_or(|id| id == account) && a.currency == "USD" =>
            {
                let value = a
                    .value
                    .parse::<D>()
                    .ok()
                    .filter(|v| v.abs() <= D::from(1_000_000_000_000i64));
                match a.key.as_str() {
                    "CashBalance" => self.cash = value,
                    "AvailableFunds" => self.funds = value,
                    "BuyingPower" => self.buying_power = value,
                    _ => {}
                }
            }
            AccountUpdate::End => {
                self.ready = true;
                self.updated = now;
            }
            AccountUpdate::UpdateTime(_) => self.updated = now,
            _ => {}
        }
    }
    pub fn position(&mut self, event: PositionUpdate, account: &str) {
        match event {
            PositionUpdate::Position(p) if p.account == account => {
                self.positions.insert(p.contract.contract_id, p.position);
            }
            PositionUpdate::End => self.positions_ready = true,
            _ => {}
        }
    }
    fn debit(&mut self, amount: D) {
        for balance in [&mut self.cash, &mut self.funds, &mut self.buying_power]
            .into_iter()
            .flatten()
        {
            *balance -= amount;
        }
    }
    pub fn capacity(&self, margin: bool) -> Option<D> {
        if margin {
            self.buying_power
                .filter(|_| self.funds.is_some_and(|n| n > D::ZERO))
        } else {
            Some(self.cash?.min(self.funds?))
        }
    }
}

#[derive(Default)]
pub struct Broker {
    pub account: Account,
    pub foreign: HashSet<i32>,
    pub open: HashSet<i32>,
    pub high_id: i32,
}

fn action(side: Side) -> Action {
    match side {
        Side::Buy => Action::Buy,
        Side::Sell => Action::Sell,
    }
}

pub fn order(cfg: &Config, p: &Pending) -> Result<Order> {
    ensure!(cfg.broker.mode != Mode::DryRun, "演练模式禁止提交");
    let mut order =
        order_builder::limit_order(action(p.side), p.quantity.into(), p.limit.try_into()?);
    order.account = cfg.broker.account.clone();
    order.order_ref = p.reference.clone();
    order.outside_rth = cfg.engine.outside_rth;
    order.include_early = cfg.engine.include_early;
    Ok(order)
}

impl Broker {
    pub async fn submit(
        &self,
        client: &Client,
        cfg: &Config,
        db: &mut Store,
        contract: &Contract,
        signal: &Signal,
    ) -> Result<()> {
        ensure!(
            cfg.broker.mode != Mode::DryRun && client.is_connected(),
            "交易连接不可用"
        );
        let id = client.next_order_id().max(
            self.high_id
                .max(db.max_id)
                .checked_add(1)
                .context("订单号超限")?,
        );
        ensure!(id < 1_500_000_000, "订单号超限");
        let p = db.prepare(
            cfg,
            contract.contract_id,
            id,
            signal,
            OffsetDateTime::now_utc().unix_timestamp(),
        )?;
        let order = order(cfg, &p)?;
        tracing::info!(symbol=%contract.symbol,reference=%p.reference,side=?p.side,quantity=p.quantity,limit=%p.limit,"提交限价单");
        client.submit_order(id, contract, &order).await?;
        Ok(())
    }

    fn open_order(&mut self, cfg: &Config, db: &mut Store, id: i32, o: &Order) -> Result<()> {
        self.high_id = self.high_id.max(o.order_id);
        if o.account != cfg.broker.account || !db.grids.contains_key(&id) {
            return Ok(());
        }
        let Some(p) = db.grids[&id].pending.as_ref().filter(|p| {
            p.reference == o.order_ref && p.id == o.order_id && o.client_id == cfg.broker.client_id
        }) else {
            self.foreign.insert(id);
            return Ok(());
        };
        ensure!(
            o.action == action(p.side)
                && shares(o.total_quantity)? == p.quantity
                && o.limit_price.and_then(|v| D::try_from(v).ok()) == Some(p.limit),
            "合约 {id} 挂单已被修改"
        );
        self.open.insert(p.id);
        db.confirm(id, o.perm_id, None)
    }

    fn status(&mut self, cfg: &Config, db: &mut Store, status: OrderStatus) -> Result<()> {
        if status.client_id != cfg.broker.client_id {
            return Ok(());
        }
        let Some((&id, p)) = db
            .grids
            .iter()
            .filter_map(|(id, g)| Some((id, g.pending.as_ref()?)))
            .find(|(_, p)| p.id == status.order_id)
        else {
            return Ok(());
        };
        let terminal = match status.status {
            OrderStatusKind::Filled => Some(p.quantity),
            OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled => {
                Some(shares(status.filled)?)
            }
            _ => None,
        };
        if terminal.is_some() {
            self.open.remove(&p.id);
        }
        db.confirm(id, status.perm_id, terminal)
    }

    fn execution(&mut self, cfg: &Config, db: &mut Store, event: ExecutionData) -> Result<()> {
        let e = event.execution;
        let id = event.contract.contract_id;
        if e.account != cfg.broker.account
            || e.client_id != cfg.broker.client_id
            || !e.order_ref.starts_with("grid-")
        {
            return Ok(());
        }
        let side = match e.side {
            ExecutionSide::Bought => Side::Buy,
            ExecutionSide::Sold => Side::Sell,
        };
        let price = D::try_from(e.price)?;
        let quantity = shares(e.shares)?;
        let is_new = db.fill(
            id,
            Fill {
                execution: &e.execution_id,
                reference: &e.order_ref,
                side,
                quantity,
                price,
                perm_id: e.perm_id,
                time: &e.time,
            },
        )?;
        if is_new {
            tracing::info!(id,?side,quantity,%price,"成交");
            if side == Side::Buy && self.account.ready {
                self.account
                    .debit(price * D::from(quantity) + cfg.fees.estimate(side, price, quantity));
            }
            if db.grids[&id].pending.is_none() {
                self.open.remove(&e.order_id);
            }
        }
        Ok(())
    }

    fn commission(db: &Store, r: CommissionAndFeesReport) -> Result<()> {
        db.fee(
            &r.execution_id,
            D::try_from(r.commission_and_fees)?,
            &r.currency,
        )
    }

    pub fn update(&mut self, cfg: &Config, db: &mut Store, event: OrderUpdate) -> Result<()> {
        match event {
            OrderUpdate::OrderStatus(s) => self.status(cfg, db, s),
            OrderUpdate::OpenOrder(o) => self.open_order(cfg, db, o.contract.contract_id, &o.order),
            OrderUpdate::ExecutionData(e) => self.execution(cfg, db, e),
            OrderUpdate::CommissionAndFeesReport(r) => Self::commission(db, r),
            OrderUpdate::OrderBound(_) => Ok(()),
        }
    }

    pub async fn reconcile(&mut self, client: &Client, cfg: &Config, db: &mut Store) -> Result<()> {
        let server = client.server_time().await?;
        ensure!(
            (server - OffsetDateTime::now_utc()).whole_seconds().abs() <= 5,
            "本地时间与券商偏差超过 5 秒"
        );
        self.open.clear();
        self.foreign.clear();
        let mut orders = client.all_open_orders().await?;
        while let Some(item) = orders.next().await {
            match data(item)? {
                Some(Orders::OpenOrder(o)) => {
                    self.open_order(cfg, db, o.contract.contract_id, &o.order)?
                }
                Some(Orders::OrderStatus(s)) => self.status(cfg, db, s)?,
                None => {}
            }
        }
        if db.max_id == 0 {
            return Ok(());
        }
        let filter = ExecutionFilter {
            account: cfg.broker.account.clone(),
            client_id: Some(cfg.broker.client_id),
            ..Default::default()
        };
        let mut executions = client.executions(filter).await?;
        while let Some(item) = executions.next().await {
            match data(item)? {
                Some(Executions::ExecutionData(e)) => self.execution(cfg, db, e)?,
                Some(Executions::CommissionAndFeesReport(r)) => Self::commission(db, r)?,
                None => {}
            }
        }
        if db.grids.values().any(|g| g.pending.is_some()) {
            let mut completed = client.completed_orders(ApiOnly::Yes).await?;
            while let Some(item) = completed.next().await {
                let Some(c) = data(item)? else { continue };
                let id = c.contract.contract_id;
                let o = c.order;
                if o.account != cfg.broker.account {
                    continue;
                }
                let Some(p) = db
                    .grids
                    .get(&id)
                    .and_then(|g| g.pending.as_ref())
                    .filter(|p| p.reference == o.order_ref)
                else {
                    continue;
                };
                let n = match c.order_state.status {
                    OrderStatusKind::Filled => p.quantity,
                    OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled => {
                        shares(o.filled_quantity)?
                    }
                    _ => continue,
                };
                self.open.remove(&p.id);
                db.confirm(id, o.perm_id, Some(n))?;
            }
        }
        Ok(())
    }
}
