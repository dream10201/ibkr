use rust_decimal::Decimal as D;
use serde::{Deserialize, Serialize};

use crate::config::{Fees, Stock};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Lot {
    pub quantity: u32,
    pub price: D,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Trail {
    pub low: Option<D>,
    pub high: Option<D>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Clone, Debug, Serialize)]
pub struct Signal {
    pub side: Side,
    pub quantity: u32,
    pub price: D,
}

#[derive(Default, Debug, Serialize)]
pub struct Decision {
    pub trail: Trail,
    pub buy: Option<D>,
    pub sell: Option<D>,
    pub profit: Option<D>,
    pub signal: Option<Signal>,
    pub reason: &'static str,
}

impl Fees {
    pub fn estimate(&self, side: Side, price: D, quantity: u32) -> D {
        let n = D::from(quantity);
        self.minimum.max(self.per_share * n)
            + if side == Side::Sell {
                price * n * self.sell_rate
            } else {
                D::ZERO
            }
    }
}

fn buy_target(s: &Stock, lots: &[Lot], last_sell: Option<D>) -> Option<D> {
    if lots.len() >= s.max_lots {
        return None;
    }
    let Some(reference) = lots.last().map(|l| l.price).or(last_sell) else {
        return Some(s.initial_price);
    };
    let (mut a, mut b) = (1, 2);
    for _ in 1..lots.len() {
        (a, b) = (b, a + b);
    }
    let drop = s.buy_percent * D::from(b) / D::from(200);
    (drop < D::ONE).then(|| reference * (D::ONE - drop))
}

pub fn evaluate(
    s: &Stock,
    fees: &Fees,
    lots: &[Lot],
    last_sell: Option<D>,
    mut trail: Trail,
    price: D,
) -> Decision {
    let pct = s.trail_percent / D::ONE_HUNDRED;
    let up = D::ONE + pct;
    let down = D::ONE - pct;
    let mut d = Decision {
        reason: "等待触发",
        ..Default::default()
    };
    if let Some(base) = buy_target(s, lots, last_sell) {
        let target = |low: D| base.min(low * up);
        trail.low = trail
            .low
            .filter(|&low| low <= base && price <= target(low) * up);
        if price <= base {
            trail.low = Some(price.min(trail.low.unwrap_or(price)));
        }
        d.buy = Some(trail.low.map_or(base, target));
        if let Some(low) = trail.low {
            d.reason = "追踪反弹";
            if price > low && price >= target(low) {
                d.signal = Some(Signal {
                    side: Side::Buy,
                    quantity: s.order_quantity,
                    price,
                });
                d.reason = "反弹买入";
            }
        }
    } else {
        trail.low = None;
    }
    if let Some(lot) = lots.last() {
        let n = lot.quantity;
        let net = (price - lot.price) * D::from(n)
            - fees.estimate(Side::Buy, lot.price, n)
            - fees.estimate(Side::Sell, price, n);
        d.profit = Some(net);
        let enough = net >= s.min_profit * D::from(n) / D::from(s.order_quantity);
        let base = lot.price * (D::ONE + s.sell_percent / D::ONE_HUNDRED);
        let target = |high: D| base.max(high * down);
        trail.high = trail
            .high
            .filter(|&high| high >= base && price >= target(high) * down);
        if price >= base && enough {
            trail.high = Some(price.max(trail.high.unwrap_or(price)));
        }
        d.sell = Some(trail.high.map_or(base, target));
        if let Some(high) = trail.high
            && d.signal.is_none()
        {
            d.reason = if enough {
                "追踪回撤"
            } else {
                "净利不足"
            };
            if enough && price < high && price <= target(high) {
                d.signal = Some(Signal {
                    side: Side::Sell,
                    quantity: n,
                    price: price.max(target(high)),
                });
                d.reason = "回撤卖出";
            }
        }
    } else {
        trail.high = None;
    }
    d.trail = trail;
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sample;

    fn lot(n: u32, price: u32) -> Lot {
        Lot {
            quantity: n,
            price: D::from(price),
        }
    }
    fn run(lots: &[Lot], anchor: Option<D>, trail: Trail, cents: i64) -> Decision {
        let cfg = sample();
        evaluate(
            &cfg.stocks[0],
            &cfg.fees,
            lots,
            anchor,
            trail,
            D::new(cents, 2),
        )
    }

    #[test]
    fn first_buy_requires_rebound_and_rejects_gap() {
        let d = run(&[], None, Trail::default(), 10000);
        assert!(d.signal.is_none());
        assert_eq!(d.trail.low, Some(D::from(100)));
        let low = run(&[], None, d.trail, 9500);
        assert_eq!(low.buy, Some(D::new(9595, 2)));
        assert!(run(&[], None, low.trail, 9594).signal.is_none());
        assert_eq!(
            run(&[], None, low.trail, 9595).signal.unwrap().side,
            Side::Buy
        );
        assert!(run(&[], None, low.trail, 10200).trail.low.is_none());
    }

    #[test]
    fn fibonacci_and_anchor_precedence() {
        let mut s = sample().stocks.remove(0);
        s.max_lots = 5;
        let lots = vec![lot(10, 100); 5];
        let anchor = Some(D::from(110));
        assert_eq!(buy_target(&s, &[], anchor), Some(D::new(1078, 1)));
        for (n, price) in [(1, 98), (2, 97), (3, 95), (4, 92), (2, 97)] {
            assert_eq!(buy_target(&s, &lots[..n], anchor), Some(D::from(price)));
        }
        assert!(buy_target(&s, &lots, anchor).is_none());
        let d = run(
            &lots[..2],
            anchor,
            Trail {
                low: Some(D::from(99)),
                high: None,
            },
            9800,
        );
        assert!(d.trail.low.is_none());
    }

    #[test]
    fn pullback_protects_limit_and_uses_original_quantity() {
        let lots = [lot(10, 100)];
        let base = run(&lots, None, Trail::default(), 10400);
        assert!(base.signal.is_none());
        let high = run(&lots, None, base.trail, 11000);
        assert!(high.signal.is_none());
        let d = run(&lots, None, high.trail, 10850);
        let signal = d.signal.unwrap();
        assert_eq!(signal.side, Side::Sell);
        assert_eq!(signal.price, D::new(10890, 2));
        assert_eq!(signal.quantity, 10);
        assert!(run(&lots, None, high.trail, 10600).signal.is_none());
        assert!(run(&lots, None, high.trail, 10100).trail.high.is_none());
    }

    #[test]
    fn profit_threshold_charges_both_sides_and_scales_partial_lots() {
        let mut cfg = sample();
        let s = &mut cfg.stocks[0];
        s.min_profit = D::from(15);
        let low = evaluate(
            s,
            &cfg.fees,
            &[lot(1, 100)],
            None,
            Trail::default(),
            D::from(104),
        );
        assert_eq!(low.profit, Some(D::from(2)));
        assert!(low.trail.high.is_none());
        let high = evaluate(
            s,
            &cfg.fees,
            &[lot(1, 100)],
            None,
            Trail::default(),
            D::from(105),
        );
        assert_eq!(high.trail.high, Some(D::from(105)));
    }
}
