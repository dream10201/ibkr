use crate::{
    config::{Config, Fees, Stock},
    strategy::{Lot, Side, Signal, Trail},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use rust_decimal::Decimal as D;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pending {
    pub id: i32,
    pub reference: String,
    pub perm_id: Option<i64>,
    pub submitted: i64,
    pub side: Side,
    pub limit: D,
    pub quantity: u32,
    pub filled: u32,
    pub value: D,
    pub terminal: Option<u32>,
}

impl Pending {
    pub fn reserved(&self, fees: &Fees) -> D {
        if self.side == Side::Sell {
            return D::ZERO;
        }
        let n = self.quantity - self.filled;
        self.limit * D::from(n) + fees.estimate(Side::Buy, self.limit, n)
    }

    pub fn identify(&mut self, perm_id: i64) -> Result<()> {
        if perm_id > 0 {
            ensure!(
                self.perm_id.is_none_or(|id| id == perm_id),
                "订单永久编号冲突"
            );
            self.perm_id = Some(perm_id);
        }
        Ok(())
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Grid {
    pub lots: Vec<Lot>,
    pub anchors: Vec<D>,
    pub trail: Trail,
    pub pending: Option<Pending>,
    pub signature: String,
}

impl Grid {
    pub fn quantity(&self) -> u32 {
        self.lots.iter().map(|l| l.quantity).sum()
    }
    pub fn cost(&self) -> D {
        self.lots
            .iter()
            .map(|l| l.price * D::from(l.quantity))
            .sum()
    }
    pub fn signature(cfg: &Config, s: &Stock) -> Result<String> {
        Ok(serde_json::to_string(&(
            s,
            &cfg.fees,
            cfg.engine.outside_rth,
            cfg.engine.include_early,
            cfg.broker.mode,
        ))?)
    }
    fn settle(&mut self) {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.filled == p.quantity || p.terminal == Some(p.filled))
        {
            self.pending = None;
            self.trail = Trail::default();
        }
    }
}

pub struct Fill<'a> {
    pub execution: &'a str,
    pub reference: &'a str,
    pub side: Side,
    pub quantity: u32,
    pub price: D,
    pub perm_id: i64,
    pub time: &'a str,
}

#[derive(Serialize)]
pub struct Trade {
    con_id: i32,
    side: String,
    quantity: u32,
    price: String,
    time: String,
    fee: Option<String>,
    currency: Option<String>,
}

pub struct Store {
    db: Connection,
    pub grids: BTreeMap<i32, Grid>,
    pub max_id: i32,
}

impl Store {
    pub fn open(path: &Path, cfg: &Config) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS owner (id INTEGER PRIMARY KEY CHECK(id=1),account TEXT,client INTEGER);
            CREATE TABLE IF NOT EXISTS grids (con_id INTEGER PRIMARY KEY,state TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS orders (id INTEGER PRIMARY KEY,ref TEXT UNIQUE,con_id INTEGER,side TEXT,qty INTEGER,price TEXT,submitted INTEGER);
            CREATE TABLE IF NOT EXISTS executions (exec TEXT PRIMARY KEY,ref TEXT,qty INTEGER,price TEXT,time TEXT);
            CREATE TABLE IF NOT EXISTS commissions (exec TEXT PRIMARY KEY,fee TEXT,currency TEXT);")?;
        let owner = params![cfg.broker.account, cfg.broker.client_id];
        let bound: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM owner WHERE account!=?1 OR client!=?2)",
            owner,
            |r| r.get(0),
        )?;
        ensure!(!bound, "账户或 client_id 与数据库不匹配");
        let mut grids = BTreeMap::new();
        {
            let mut stmt = db.prepare("SELECT con_id,state FROM grids")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: i32 = row.get(0)?;
                grids.insert(id, serde_json::from_str(&row.get::<_, String>(1)?)?);
            }
        }
        let max_id = db.query_row("SELECT COALESCE(MAX(id),0) FROM orders", [], |r| r.get(0))?;
        let mut store = Self { db, grids, max_id };
        store.configure(cfg)?;
        Ok(store)
    }

    pub fn validate(&self, cfg: &Config) -> Result<()> {
        for (id, g) in &self.grids {
            if g.pending.is_some() || !g.lots.is_empty() {
                ensure!(
                    cfg.stocks.iter().any(|s| s.enabled && s.con_id == *id),
                    "合约 {id} 有持仓或挂单，不能停用或移除"
                );
            }
        }
        Ok(())
    }

    fn configure(&mut self, cfg: &Config) -> Result<()> {
        self.validate(cfg)?;
        for stock in &cfg.stocks {
            let g = self.grids.entry(stock.con_id).or_default();
            let signature = Grid::signature(cfg, stock)?;
            if g.pending.is_none() && g.signature != signature {
                g.trail = Trail::default();
                g.signature = signature;
                self.save(stock.con_id)?;
            }
        }
        Ok(())
    }

    pub fn save(&self, id: i32) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO grids VALUES (?,?)",
            params![id, serde_json::to_string(&self.grids[&id])?],
        )?;
        Ok(())
    }

    pub fn exposure(&self, fees: &Fees) -> (D, D) {
        let mut cost = D::ZERO;
        let mut reserve = D::ZERO;
        for g in self.grids.values() {
            cost += g.cost();
            if let Some(p) = &g.pending {
                reserve += p.reserved(fees);
            }
        }
        (cost, reserve)
    }

    pub fn prepare(
        &mut self,
        cfg: &Config,
        con_id: i32,
        id: i32,
        signal: &Signal,
        now: i64,
    ) -> Result<Pending> {
        let mut g = self.grids[&con_id].clone();
        ensure!(id > self.max_id && g.pending.is_none(), "重复订单");
        let p = Pending {
            id,
            reference: format!("grid-{}-{id}-{now}", cfg.broker.client_id),
            perm_id: None,
            submitted: now,
            side: signal.side,
            limit: signal.price,
            quantity: signal.quantity,
            filled: 0,
            value: D::ZERO,
            terminal: None,
        };
        g.pending = Some(p.clone());
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO owner VALUES(1,?,?)",
            params![cfg.broker.account, cfg.broker.client_id],
        )?;
        tx.execute(
            "INSERT INTO orders VALUES(?,?,?,?,?,?,?)",
            params![
                id,
                p.reference,
                con_id,
                format!("{:?}", p.side),
                p.quantity,
                p.limit.to_string(),
                now
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO grids VALUES(?,?)",
            params![con_id, serde_json::to_string(&g)?],
        )?;
        tx.commit()?;
        self.grids.insert(con_id, g);
        self.max_id = id;
        Ok(p)
    }

    pub fn confirm(&mut self, id: i32, perm_id: i64, terminal: Option<u32>) -> Result<()> {
        let g = self.grids.get_mut(&id).context("未知合约")?;
        let p = g.pending.as_mut().context("无待确认订单")?;
        let old = p.perm_id;
        p.identify(perm_id)?;
        if let Some(n) = terminal {
            ensure!(
                n >= p.filled && n <= p.quantity && p.terminal.is_none_or(|v| v == n),
                "订单成交数量冲突"
            );
            p.terminal = Some(n);
        } else if old == p.perm_id {
            return Ok(());
        }
        g.settle();
        self.save(id)
    }

    pub fn fill(&mut self, id: i32, f: Fill<'_>) -> Result<bool> {
        let tx = self.db.transaction()?;
        if tx
            .query_row(
                "SELECT 1 FROM executions WHERE exec=?",
                [f.execution],
                |r| r.get::<_, i32>(0),
            )
            .optional()?
            .is_some()
        {
            return Ok(false);
        }
        let mut g = self.grids.get(&id).context("未知合约")?.clone();
        let Some(p) = g.pending.as_mut().filter(|p| p.reference == f.reference) else {
            bail!("合约 {id} 出现未匹配成交或历史成交修订，请核对");
        };
        ensure!(
            p.side == f.side
                && !f.execution.is_empty()
                && f.quantity > 0
                && f.quantity <= p.terminal.unwrap_or(p.quantity) - p.filled
                && f.price > D::ZERO
                && f.price <= D::from(100_000_000),
            "成交数据异常"
        );
        if let Some((prefix, _)) = f.execution.rsplit_once('.') {
            let corrected: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM executions WHERE ref=? AND instr(exec,?)=1)",
                params![p.reference, format!("{prefix}.")],
                |r| r.get(0),
            )?;
            ensure!(!corrected, "发现成交修订，请核对");
        }
        p.identify(f.perm_id)?;
        p.value += D::from(f.quantity) * f.price;
        let first = p.filled == 0;
        p.filled += f.quantity;
        let avg = p.value / D::from(p.filled);
        match p.side {
            Side::Buy => {
                if first {
                    g.anchors.pop();
                    g.lots.push(Lot {
                        quantity: 0,
                        price: avg,
                    });
                }
                let lot = g.lots.last_mut().context("缺少买入阶梯")?;
                lot.quantity = p.filled;
                lot.price = avg;
            }
            Side::Sell => {
                let lot = g.lots.last_mut().context("缺少可卖持仓")?;
                lot.quantity = lot.quantity.checked_sub(f.quantity).context("超卖")?;
                if lot.quantity == 0 {
                    g.lots.pop();
                    g.anchors.push(avg);
                }
            }
        }
        g.trail = Trail::default();
        g.settle();
        tx.execute(
            "INSERT INTO executions VALUES(?,?,?,?,?)",
            params![
                f.execution,
                f.reference,
                f.quantity,
                f.price.to_string(),
                f.time
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO grids VALUES(?,?)",
            params![id, serde_json::to_string(&g)?],
        )?;
        tx.commit()?;
        self.grids.insert(id, g);
        Ok(true)
    }

    pub fn fee(&self, exec: &str, fee: D, currency: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO commissions VALUES(?,?,?)",
            params![exec, fee.to_string(), currency],
        )?;
        Ok(())
    }

    pub fn recent(&self) -> Result<Vec<Trade>> {
        let mut stmt=self.db.prepare("SELECT con_id,side,e.qty,e.price,time,fee,currency FROM executions e JOIN orders USING(ref) LEFT JOIN commissions USING(exec) ORDER BY e.rowid DESC LIMIT 20")?;
        let rows = stmt.query_map([], |r| {
            Ok(Trade {
                con_id: r.get(0)?,
                side: r.get(1)?,
                quantity: r.get(2)?,
                price: r.get(3)?,
                time: r.get(4)?,
                fee: r.get(5)?,
                currency: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sample;

    fn signal(side: Side) -> Signal {
        Signal {
            side,
            quantity: 5,
            price: D::from(100),
        }
    }
    fn fill<'a>(p: &'a Pending, exec: &'a str, n: u32, price: i32) -> Fill<'a> {
        Fill {
            execution: exec,
            reference: &p.reference,
            side: p.side,
            quantity: n,
            price: D::from(price),
            perm_id: 42,
            time: "20261215",
        }
    }

    #[test]
    fn crash_recovery_partial_fills_and_replay() -> Result<()> {
        let cfg = sample();
        let id = cfg.stocks[0].con_id;
        let path = std::env::temp_dir().join(format!(
            "ibkr-{}-{}.db",
            std::process::id(),
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let buy = signal(Side::Buy);
        let p = Store::open(&path, &cfg)?.prepare(&cfg, id, 7, &buy, 100)?;
        let mut db = Store::open(&path, &cfg)?;
        assert!(db.prepare(&cfg, id, 8, &buy, 101).is_err());
        assert_eq!(db.exposure(&cfg.fees), (D::ZERO, D::from(501)));
        assert!(db.fill(id, fill(&p, "a.1", 2, 98))?);
        drop(db);
        let mut db = Store::open(&path, &cfg)?;
        assert!(!db.fill(id, fill(&p, "a.1", 2, 98))?);
        assert!(db.fill(id, fill(&p, "a.2", 2, 98)).is_err());
        assert_eq!(db.exposure(&cfg.fees), (D::from(196), D::from(301)));
        db.confirm(id, 42, Some(5))?;
        assert!(db.grids[&id].pending.is_some());
        assert!(db.fill(id, fill(&p, "b.1", 3, 100))?);
        assert!(db.grids[&id].pending.is_none());
        assert_eq!(db.grids[&id].lots.len(), 1);
        assert_eq!(db.grids[&id].lots[0].price, D::new(992, 1));
        db.fee("a.1", D::ONE, "USD")?;
        assert_eq!(db.recent()?.len(), 2);
        let mut wrong = cfg.clone();
        wrong.broker.account.push('1');
        assert!(Store::open(&path, &wrong).is_err());
        drop(db);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn partial_sell_cancel_and_final_exit() -> Result<()> {
        let cfg = sample();
        let id = cfg.stocks[0].con_id;
        let mut db = Store::open(Path::new(":memory:"), &cfg)?;
        let p = db.prepare(&cfg, id, 1, &signal(Side::Buy), 0)?;
        db.fill(id, fill(&p, "1.1", 5, 99))?;
        let p = db.prepare(&cfg, id, 2, &signal(Side::Sell), 10)?;
        db.confirm(id, 42, Some(2))?;
        db.fill(id, fill(&p, "2.1", 2, 110))?;
        assert!(db.grids[&id].pending.is_none());
        assert_eq!(db.grids[&id].quantity(), 3);
        assert!(db.grids[&id].anchors.is_empty());
        let mut invalid = cfg.clone();
        invalid.stocks[0].enabled = false;
        assert!(db.validate(&invalid).is_err());
        let p = db.prepare(
            &cfg,
            id,
            3,
            &Signal {
                quantity: 3,
                ..signal(Side::Sell)
            },
            20,
        )?;
        db.fill(id, fill(&p, "3.1", 3, 112))?;
        assert_eq!(db.grids[&id].anchors, vec![D::from(112)]);
        assert!(db.grids[&id].lots.is_empty());
        Ok(())
    }
}
