use super::ImpactExchange;
use crate::{
    backtest::{
        assettype::LinearAsset,
        models::{
            CommonFees,
            ConstantLatency,
            ImpactParams,
            RiskAdverseQueueModel,
            TradingValueFeeModel,
        },
        order::{LocalToExch, order_bus},
        proc::{PartialFillExchange, Processor},
        state::State,
    },
    depth::HashMapMarketDepth,
    types::{
        EXCH_ASK_DEPTH_CLEAR_EVENT,
        EXCH_ASK_DEPTH_EVENT,
        EXCH_BID_DEPTH_CLEAR_EVENT,
        EXCH_BID_DEPTH_EVENT,
        EXCH_BUY_TRADE_EVENT,
        EXCH_DEPTH_CLEAR_EVENT,
        EXCH_SELL_TRADE_EVENT,
        Event,
        LOCAL_BID_DEPTH_EVENT,
        OrdType::{self, Limit, Market},
        Order,
        OrderId,
        Side::{self, Buy, Sell},
        Status::{self, Canceled, Expired, Filled, New, PartiallyFilled, Rejected, Replaced},
        TimeInForce::{self, FOK, GTC, GTX, IOC},
    },
};

type Impact = ImpactExchange<
    LinearAsset,
    ConstantLatency,
    RiskAdverseQueueModel<HashMapMarketDepth>,
    HashMapMarketDepth,
    TradingValueFeeModel<CommonFees>,
>;

/// What the local learns from a response.
#[derive(Clone, Debug, PartialEq)]
struct Resp {
    id: OrderId,
    status: Status,
    rejected: bool,
    /// `(price_tick, qty, maker)` if the response reports an execution.
    exec: Option<(i64, f64, bool)>,
    leaves: f64,
}

const TICK_SIZE: f64 = 0.1;
const LOT_SIZE: f64 = 0.01;

fn lots(qty: f64) -> f64 {
    let lots = qty / LOT_SIZE;
    assert!(
        (lots - lots.round()).abs() < 1e-6,
        "{qty} is not in whole lots"
    );
    lots.round()
}

/// Drives an exchange without latency. Prices are in ticks and quantities are in lots.
struct Sim<E> {
    exch: E,
    bus: LocalToExch<ConstantLatency>,
    now: i64,
}

fn state() -> State<LinearAsset, TradingValueFeeModel<CommonFees>> {
    State::new(
        LinearAsset::new(1.0),
        TradingValueFeeModel::new(CommonFees::new(0.0, 0.0)),
    )
}

fn impact_sim(recovery_half_life: Option<i64>) -> Sim<Impact> {
    let (e2l, l2e) = order_bus(ConstantLatency::new(0, 0));
    Sim {
        exch: ImpactExchange::new(
            HashMapMarketDepth::new(TICK_SIZE, LOT_SIZE),
            state(),
            RiskAdverseQueueModel::new(),
            e2l,
            ImpactParams {
                recovery_half_life,
                market_order_band: 3,
            },
        ),
        bus: l2e,
        now: 1,
    }
}

type Partial = PartialFillExchange<
    LinearAsset,
    ConstantLatency,
    RiskAdverseQueueModel<HashMapMarketDepth>,
    HashMapMarketDepth,
    TradingValueFeeModel<CommonFees>,
>;

fn partial_sim() -> Sim<Partial> {
    let (e2l, l2e) = order_bus(ConstantLatency::new(0, 0));
    Sim {
        exch: PartialFillExchange::new(
            HashMapMarketDepth::new(TICK_SIZE, LOT_SIZE),
            state(),
            RiskAdverseQueueModel::new(),
            e2l,
        ),
        bus: l2e,
        now: 1,
    }
}

impl<E: Processor> Sim<E> {
    fn drain(&mut self) -> Vec<Resp> {
        let mut resps = vec![];
        while let Some(order) = self.bus.receive(self.now) {
            let executed = matches!(order.status, Filled | PartiallyFilled) && order.exec_qty > 0.0;
            resps.push(Resp {
                id: order.order_id,
                status: order.status,
                rejected: order.req == Rejected,
                exec: executed.then(|| (order.exec_price_tick, lots(order.exec_qty), order.maker)),
                leaves: lots(order.leaves_qty),
            });
        }
        resps
    }

    fn event(&mut self, ev: u64, tick: i64, qty: f64) -> Vec<Resp> {
        self.exch
            .process(&Event {
                ev,
                exch_ts: self.now,
                local_ts: self.now,
                px: tick as f64 * TICK_SIZE,
                qty: qty * LOT_SIZE,
                order_id: 0,
                ival: 0,
                fval: 0.0,
            })
            .unwrap();
        self.drain()
    }

    fn depth(&mut self, side: Side, tick: i64, qty: f64) -> Vec<Resp> {
        let ev = if side == Buy {
            EXCH_BID_DEPTH_EVENT
        } else {
            EXCH_ASK_DEPTH_EVENT
        };
        self.event(ev, tick, qty)
    }

    fn request(&mut self, req: Status, mut order: Order) -> Vec<Resp> {
        order.req = req;
        order.tick_size = TICK_SIZE;
        order.qty *= LOT_SIZE;
        order.leaves_qty *= LOT_SIZE;
        order.local_timestamp = self.now;
        self.bus.request(order, |_| unreachable!());
        self.exch.process_recv_order(self.now, None).unwrap();
        self.drain()
    }

    fn send(
        &mut self,
        id: OrderId,
        side: Side,
        tick: i64,
        qty: f64,
        tif: TimeInForce,
    ) -> Vec<Resp> {
        self.request(New, Order::new(id, tick, 1.0, qty, side, Limit, tif))
    }

    /// Submits an order and returns its executions as `(price_tick, qty)`.
    fn execs(
        &mut self,
        id: OrderId,
        side: Side,
        tick: i64,
        qty: f64,
        tif: TimeInForce,
    ) -> Vec<(i64, f64)> {
        self.send(id, side, tick, qty, tif)
            .iter()
            .filter_map(|resp| resp.exec.map(|(tick, qty, _)| (tick, qty)))
            .collect()
    }
}

fn exec(id: OrderId, status: Status, tick: i64, qty: f64, maker: bool, leaves: f64) -> Resp {
    Resp {
        id,
        status,
        rejected: false,
        exec: Some((tick, qty, maker)),
        leaves,
    }
}

fn ack(id: OrderId, status: Status, leaves: f64) -> Resp {
    Resp {
        id,
        status,
        rejected: false,
        exec: None,
        leaves,
    }
}

#[test]
fn liquidity_is_taken_only_once() {
    let mut sim = impact_sim(None);
    sim.depth(Sell, 100, 5.0);
    sim.depth(Sell, 101, 5.0);
    assert_eq!(sim.execs(1, Buy, 101, 7.0, IOC), [(100, 5.0), (101, 2.0)]);
    assert_eq!(sim.execs(2, Buy, 101, 7.0, IOC), [(101, 3.0)]);
    assert_eq!(sim.execs(3, Buy, 101, 7.0, IOC), []);
    assert_eq!(lots(sim.exch.state.values().position), 10.0);
    // Liquidity added to the historical book is available.
    sim.depth(Sell, 100, 6.0);
    assert_eq!(sim.execs(4, Buy, 101, 7.0, IOC), [(100, 1.0)]);
}

#[test]
fn liquidity_recovers_over_time() {
    let mut sim = impact_sim(Some(10));
    sim.depth(Sell, 100, 8.0);
    assert_eq!(sim.execs(1, Buy, 100, 8.0, IOC), [(100, 8.0)]);
    assert_eq!(sim.execs(2, Buy, 100, 8.0, IOC), []);
    sim.now += 10;
    assert_eq!(sim.execs(3, Buy, 100, 8.0, IOC), [(100, 4.0)]);
}

#[test]
fn gtc_remainder_rests_and_absorbs_new_liquidity() {
    let mut sim = impact_sim(None);
    sim.depth(Sell, 100, 5.0);
    assert_eq!(
        sim.send(1, Buy, 100, 8.0, GTC),
        [
            exec(1, PartiallyFilled, 100, 5.0, false, 3.0),
            ack(1, PartiallyFilled, 3.0)
        ]
    );
    // An unchanged book has nothing left to give.
    assert_eq!(sim.depth(Sell, 101, 1.0), []);
    assert_eq!(
        sim.depth(Sell, 100, 7.0),
        [exec(1, PartiallyFilled, 100, 2.0, true, 1.0)]
    );
    assert_eq!(
        sim.depth(Sell, 99, 4.0),
        [exec(1, Filled, 100, 1.0, true, 0.0)]
    );
    // The resting order used one lot of the four.
    assert_eq!(sim.execs(2, Buy, 99, 9.0, IOC), [(99, 3.0)]);
}

#[test]
fn one_trade_is_shared_by_all_orders() {
    let mut sim = impact_sim(None);
    sim.depth(Buy, 99, 10.0);
    sim.send(1, Buy, 99, 5.0, GTX);
    sim.send(2, Buy, 99, 5.0, GTX);
    sim.send(3, Buy, 100, 2.0, GTX);
    // 2 for the better price, 10 for the queue, and 1 for the first order in the queue.
    assert_eq!(
        sim.event(EXCH_SELL_TRADE_EVENT, 99, 13.0),
        [
            exec(3, Filled, 100, 2.0, true, 0.0),
            exec(1, PartiallyFilled, 99, 1.0, true, 4.0)
        ]
    );
    assert_eq!(
        sim.event(EXCH_SELL_TRADE_EVENT, 98, 6.0),
        [
            exec(1, Filled, 99, 4.0, true, 0.0),
            exec(2, PartiallyFilled, 99, 2.0, true, 3.0)
        ]
    );
}

#[test]
fn time_in_force() {
    let mut sim = impact_sim(None);
    sim.depth(Sell, 100, 5.0);
    assert_eq!(sim.send(1, Buy, 100, 6.0, FOK), [ack(1, Expired, 6.0)]);
    assert_eq!(sim.send(2, Buy, 100, 1.0, GTX), [ack(2, Expired, 1.0)]);
    assert_eq!(sim.send(3, Buy, 99, 1.0, IOC), [ack(3, Expired, 1.0)]);
    assert_eq!(
        sim.send(4, Buy, 100, 5.0, FOK),
        [exec(4, Filled, 100, 5.0, false, 0.0)]
    );
    // Nothing is left to trade against, so the post-only order is accepted.
    assert_eq!(sim.send(5, Buy, 100, 1.0, GTX), [ack(5, New, 1.0)]);
}

#[test]
fn market_order_takes_what_is_within_the_band() {
    let mut sim = impact_sim(None);
    sim.depth(Sell, 100, 1.0);
    sim.depth(Sell, 103, 1.0);
    sim.depth(Sell, 104, 1.0);
    // The time-in-force of a market order doesn't matter.
    let order = Order::new(1, 0, 1.0, 5.0, Buy, Market, FOK);
    assert_eq!(
        sim.request(New, order),
        [
            exec(1, PartiallyFilled, 100, 1.0, false, 4.0),
            exec(1, PartiallyFilled, 103, 1.0, false, 3.0),
            ack(1, Expired, 3.0)
        ]
    );
}

#[test]
fn reports_the_next_timestamps() {
    let mut sim = impact_sim(None);
    let event = |ev| Event {
        ev,
        exch_ts: 7,
        local_ts: 8,
        px: 10.0,
        qty: 1.0,
        order_id: 0,
        ival: 0,
        fval: 0.0,
    };
    let seen = |ev| sim.exch.event_seen_timestamp(&event(ev));
    assert_eq!(seen(EXCH_BID_DEPTH_EVENT), Some(7));
    assert_eq!(seen(LOCAL_BID_DEPTH_EVENT), None);

    assert_eq!(sim.exch.earliest_recv_order_timestamp(), i64::MAX);
    assert_eq!(sim.exch.earliest_send_order_timestamp(), i64::MAX);
    let mut order = Order::new(1, 100, TICK_SIZE, LOT_SIZE, Buy, Limit, GTC);
    order.req = New;
    order.local_timestamp = 5;
    sim.bus.request(order, |_| unreachable!());
    assert_eq!(sim.exch.earliest_recv_order_timestamp(), 5);
    sim.exch.process_recv_order(5, None).unwrap();
    assert_eq!(sim.exch.earliest_send_order_timestamp(), 5);
}

#[test]
fn never_trades_with_own_orders() {
    let mut sim = impact_sim(None);
    sim.depth(Sell, 100, 1.0);
    sim.depth(Sell, 102, 5.0);
    sim.send(1, Sell, 101, 1.0, GTC);
    assert_eq!(
        sim.send(2, Buy, 102, 3.0, GTC),
        [
            exec(2, PartiallyFilled, 100, 1.0, false, 2.0),
            ack(2, Expired, 2.0)
        ]
    );
    assert_eq!(sim.send(3, Buy, 101, 1.0, GTX), [ack(3, Expired, 1.0)]);
}

#[test]
fn modify_keeps_priority_only_when_reducing() {
    let mut sim = impact_sim(None);
    let modify = |id, qty| Order::new(id, 99, 1.0, qty, Buy, Limit, GTC);
    sim.send(1, Buy, 99, 5.0, GTC);
    sim.send(2, Buy, 99, 5.0, GTC);
    assert_eq!(sim.request(Replaced, modify(1, 2.0)), [ack(1, New, 2.0)]);
    assert_eq!(
        sim.event(EXCH_SELL_TRADE_EVENT, 99, 1.0),
        [exec(1, PartiallyFilled, 99, 1.0, true, 1.0)]
    );
    assert_eq!(sim.request(Replaced, modify(1, 3.0)), [ack(1, New, 3.0)]);
    assert_eq!(
        sim.event(EXCH_SELL_TRADE_EVENT, 99, 1.0),
        [exec(2, PartiallyFilled, 99, 1.0, true, 4.0)]
    );
    assert!(sim.request(Replaced, modify(9, 3.0))[0].rejected);
    assert!(sim.request(Canceled, modify(9, 3.0))[0].rejected);
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as i64 % n
    }

    fn side(&mut self) -> Side {
        [Buy, Sell][self.below(2) as usize]
    }
}

/// An unoptimized statement of the same rules: plain vectors, full scans, and `(tick * sign)` in
/// place of a side. It shares no code with [`ImpactExchange`].
#[derive(Default)]
struct Reference {
    half_life: Option<i64>,
    /// `[bid, ask]`, `(tick, qty)`
    book: [Vec<(i64, f64)>; 2],
    /// `[bid, ask]`, `(tick, consumed, as of, traded)`
    consumed: [Vec<(i64, f64, i64, f64)>; 2],
    /// In the order of arrival.
    own: Vec<RefOrder>,
    position: f64,
    out: Vec<Resp>,
}

#[derive(Clone, Debug)]
struct RefOrder {
    id: OrderId,
    side: usize,
    tick: i64,
    leaves: f64,
    ahead: f64,
}

impl Reference {
    fn hist(&self, side: usize, tick: i64) -> f64 {
        self.book[side]
            .iter()
            .find(|level| level.0 == tick)
            .map_or(0.0, |level| level.1)
    }

    fn left(&self, side: usize, tick: i64, now: i64) -> f64 {
        let Some(c) = self.consumed[side].iter().find(|c| c.0 == tick) else {
            return 0.0;
        };
        match self.half_life {
            None => c.1,
            Some(0) => 0.0,
            Some(h) => c.1 * 2f64.powf(-((now - c.2) as f64) / h as f64),
        }
    }

    fn available(&self, side: usize, tick: i64, now: i64) -> f64 {
        let qty = self.hist(side, tick) - self.left(side, tick, now);
        (qty + 1e-6).floor().max(0.0)
    }

    fn consume(&mut self, side: usize, tick: i64, qty: f64, now: i64) {
        let total = self.left(side, tick, now) + qty;
        match self.consumed[side].iter_mut().find(|c| c.0 == tick) {
            Some(c) => (c.1, c.2) = (total, now),
            None => self.consumed[side].push((tick, total, now, 0.0)),
        }
    }

    fn report(&mut self, id: OrderId, side: usize, tick: i64, qty: f64, maker: bool, leaves: f64) {
        self.position += if side == 0 { qty } else { -qty };
        let status = if leaves == 0.0 {
            Filled
        } else {
            PartiallyFilled
        };
        self.out.push(exec(id, status, tick, qty, maker, leaves));
    }

    /// Executes the resting order at index `i`.
    fn hit(&mut self, i: usize, qty: f64) {
        self.own[i].leaves -= qty;
        let o = self.own[i].clone();
        self.report(o.id, o.side, o.tick, qty, true, o.leaves);
    }

    /// Resting orders of the side by price-time priority.
    fn priority(&self, side: usize) -> Vec<usize> {
        let sign = if side == 0 { -1 } else { 1 };
        let mut own: Vec<_> = (0..self.own.len())
            .filter(|&i| self.own[i].side == side)
            .collect();
        own.sort_by_key(|&i| self.own[i].tick * sign);
        own
    }

    fn depth(&mut self, side: usize, tick: i64, qty: f64, now: i64) {
        let prev = self.hist(side, tick);
        let left = self.left(side, tick, now);
        self.book[side].retain(|level| level.0 != tick);
        if qty > 0.0 {
            self.book[side].push((tick, qty));
        }
        if let Some(i) = self.consumed[side].iter().position(|c| c.0 == tick) {
            let traded = self.consumed[side].remove(i).3;
            let kept = if prev - traded > qty {
                left * qty / (prev - traded)
            } else {
                left
            };
            let kept = kept.min(qty);
            if kept >= 1e-3 {
                self.consumed[side].push((tick, kept, now, 0.0));
            }
        }
        for o in self.own.iter_mut() {
            if o.side == side && o.tick == tick {
                o.ahead = o.ahead.min(qty);
            }
        }
        // New liquidity executes against the resting orders on the other side.
        for step in 0..200 {
            let tick = if side == 1 { step } else { 200 - step };
            let mut left = self.available(side, tick, now);
            for i in self.priority(1 - side) {
                let crosses = if side == 1 {
                    tick <= self.own[i].tick
                } else {
                    tick >= self.own[i].tick
                };
                let qty = left.min(self.own[i].leaves);
                if crosses && qty > 0.0 {
                    left -= qty;
                    self.consume(side, tick, qty, now);
                    self.hit(i, qty);
                }
            }
        }
        self.own.retain(|o| o.leaves > 0.0);
    }

    fn trade(&mut self, side: usize, tick: i64, qty: f64) {
        for c in self.consumed[side].iter_mut().filter(|c| c.0 == tick) {
            c.3 += qty;
        }
        let mut left = qty;
        for i in self.priority(side) {
            let o = self.own[i].clone();
            let better = if side == 0 {
                o.tick > tick
            } else {
                o.tick < tick
            };
            if better {
                let exec = o.leaves.min(left);
                if exec > 0.0 {
                    self.hit(i, exec);
                    left -= exec;
                }
            } else if o.tick == tick {
                let past = left - o.ahead;
                self.own[i].ahead = (-past).max(0.0);
                let exec = past.min(o.leaves);
                if exec > 0.0 {
                    self.hit(i, exec);
                    left -= exec;
                }
            }
        }
        self.own.retain(|o| o.leaves > 0.0);
    }

    fn clear(&mut self, side: usize, upto: i64) {
        let keep = |tick: i64| if side == 0 { tick < upto } else { tick > upto };
        self.book[side].retain(|level| keep(level.0));
        self.consumed[side].retain(|c| keep(c.0));
    }

    #[allow(clippy::too_many_arguments)]
    fn submit(
        &mut self,
        id: OrderId,
        side: usize,
        tick: i64,
        qty: f64,
        kind: OrdType,
        tif: TimeInForce,
        now: i64,
    ) {
        let other = 1 - side;
        // Prices that the order may take, from the best one.
        let mut ticks: Vec<_> = self.book[other].iter().map(|level| level.0).collect();
        ticks.sort();
        if side == 1 {
            ticks.reverse();
        }
        let best = ticks.first().copied();
        let within = |t: i64, limit: i64| if side == 0 { t <= limit } else { t >= limit };
        let limit = match (kind, best) {
            (Market, Some(best)) => best + if side == 0 { 3 } else { -3 },
            _ => tick,
        };
        let own = self
            .own
            .iter()
            .filter(|o| o.side == other && within(o.tick, limit));
        let own = if side == 0 {
            own.map(|o| o.tick).min()
        } else {
            own.map(|o| o.tick).max()
        };
        ticks.retain(|&t| within(t, limit) && own.is_none_or(|own| t != own && within(t, own)));
        let total: f64 = ticks.iter().map(|&t| self.available(other, t, now)).sum();
        let accepted = match tif {
            GTX => total == 0.0 && own.is_none(),
            FOK => total >= qty,
            _ => true,
        };
        let mut leaves = qty;
        if accepted {
            for t in ticks {
                let exec = self.available(other, t, now).min(leaves);
                if exec > 0.0 {
                    leaves -= exec;
                    self.consume(other, t, exec, now);
                    self.report(id, side, t, exec, false, leaves);
                }
            }
        }
        if leaves == 0.0 {
            return;
        }
        if accepted && own.is_none() && kind == Limit && matches!(tif, GTC | GTX) {
            let status = if leaves < qty { PartiallyFilled } else { New };
            self.out.push(ack(id, status, leaves));
            self.own.push(RefOrder {
                id,
                side,
                tick,
                leaves,
                ahead: self.hist(side, tick),
            });
        } else {
            self.out.push(ack(id, Expired, leaves));
        }
    }

    fn reject(&mut self, id: OrderId, status: Status, leaves: f64) {
        self.out.push(Resp {
            rejected: true,
            ..ack(id, status, leaves)
        });
    }
}

fn run_against_reference(seed: u64, half_life: Option<i64>, steps: usize) -> (usize, usize) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut sim = impact_sim(half_life);
    let mut reference = Reference {
        half_life,
        ..Default::default()
    };
    let (mut next_id, mut makers, mut takers) = (0, 0, 0);
    // The historical book stays around this price, uncrossed.
    let mut mid = 100;

    for step in 0..steps {
        sim.now += rng.below(4);
        let now = sim.now;
        let side = rng.side();
        let s = (side == Sell) as usize;
        let away = |mid: i64, d: i64| if s == 0 { mid - 1 - d } else { mid + d };
        let qty = (1 + rng.below(9)) as f64;

        let resps = match rng.below(20) {
            0..=8 => {
                let tick = away(mid, rng.below(5));
                let qty = if rng.below(4) == 0 { 0.0 } else { qty };
                reference.depth(s, tick, qty, now);
                sim.depth(side, tick, qty)
            }
            9 => {
                // Moves the price by clearing the levels in the way.
                mid = (mid + rng.below(3) - 1).clamp(90, 110);
                let mut resps = vec![];
                for (side, s, ev, upto) in [
                    (Buy, 0, EXCH_BID_DEPTH_CLEAR_EVENT, mid),
                    (Sell, 1, EXCH_ASK_DEPTH_CLEAR_EVENT, mid - 1),
                ] {
                    if reference.book[s]
                        .iter()
                        .any(|l| (l.0 < mid) != (side == Buy))
                    {
                        reference.clear(s, upto);
                        resps.extend(sim.event(ev, upto, 0.0));
                    }
                }
                if rng.below(20) == 0 {
                    reference.clear(0, i64::MIN);
                    reference.clear(1, i64::MAX);
                    resps.extend(sim.event(EXCH_DEPTH_CLEAR_EVENT, 0, 0.0));
                }
                resps
            }
            10..=12 => {
                let tick = away(mid, rng.below(3));
                let qty = qty * 2.0;
                reference.trade(s, tick, qty);
                let ev = [EXCH_SELL_TRADE_EVENT, EXCH_BUY_TRADE_EVENT][s];
                sim.event(ev, tick, qty)
            }
            13..=17 => {
                next_id += 1;
                let tick = away(mid, rng.below(8) - 4);
                let tif = [GTC, GTC, GTX, GTX, IOC, FOK][rng.below(6) as usize];
                let (kind, tif) = if rng.below(10) == 0 {
                    (Market, GTC)
                } else {
                    (Limit, tif)
                };
                reference.submit(next_id, s, tick, qty, kind, tif, now);
                sim.request(New, Order::new(next_id, tick, 1.0, qty, side, kind, tif))
            }
            kind => {
                // Mostly an open order, sometimes one that is already gone.
                let pick = rng.below(reference.own.len() as i64 + 1) as usize;
                let open = reference.own.get(pick).cloned();
                let (id, s, tick) = open
                    .as_ref()
                    .map_or((0, 0, 100), |o| (o.id, o.side, o.tick));
                let side = [Buy, Sell][s];
                if kind == 18 {
                    match &open {
                        Some(o) => {
                            reference.own.remove(pick);
                            reference.out.push(ack(id, Canceled, o.leaves));
                        }
                        None => reference.reject(id, Status::None, qty),
                    }
                    let order = Order::new(id, tick, 1.0, qty, side, Limit, GTC);
                    sim.request(Canceled, order)
                } else {
                    let tick = tick + [0, 0, 1, -1][rng.below(4) as usize];
                    match &open {
                        Some(o) if o.tick == tick && qty <= o.leaves => {
                            reference.own[pick].leaves = qty;
                            reference.out.push(ack(id, New, qty));
                        }
                        Some(_) => {
                            reference.own.remove(pick);
                            reference.submit(id, s, tick, qty, Limit, GTC, now);
                        }
                        None => reference.reject(id, New, qty),
                    }
                    let order = Order::new(id, tick, 1.0, qty, side, Limit, GTC);
                    sim.request(Replaced, order)
                }
            }
        };

        for (_, _, maker) in resps.iter().filter_map(|resp| resp.exec) {
            *(if maker { &mut makers } else { &mut takers }) += 1;
        }
        assert_eq!(
            resps,
            std::mem::take(&mut reference.out),
            "seed={seed} half_life={half_life:?} step={step}"
        );
        assert_eq!(lots(sim.exch.state.values().position), reference.position);
    }
    (makers, takers)
}

#[test]
fn matches_reference() {
    let (mut makers, mut takers) = (0, 0);
    for half_life in [None, Some(0), Some(7), Some(100)] {
        for seed in 1..=10 {
            let (m, t) = run_against_reference(seed, half_life, 5_000);
            makers += m;
            takers += t;
        }
    }
    // Guards against a workload that stops exercising the model.
    assert!(makers > 10_000 && takers > 10_000, "{makers} {takers}");
}

/// An order that a trade fills exactly has to leave the book, or the next trade hits it again.
#[test]
fn exactly_filled_order_leaves_the_book() {
    let mut partial = partial_sim();
    partial.send(1, Buy, 99, 5.0, GTC);
    let filled = [exec(1, Filled, 99, 5.0, true, 0.0)];
    assert_eq!(partial.event(EXCH_SELL_TRADE_EVENT, 99, 5.0), filled);
    assert_eq!(partial.event(EXCH_SELL_TRADE_EVENT, 99, 5.0), []);
    partial.send(2, Sell, 101, 5.0, GTC);
    let filled = [exec(2, Filled, 101, 5.0, true, 0.0)];
    assert_eq!(partial.event(EXCH_BUY_TRADE_EVENT, 101, 5.0), filled);
    assert_eq!(partial.event(EXCH_BUY_TRADE_EVENT, 101, 5.0), []);
}

/// With immediate recovery, an IOC order is executed as if the user had never traded, which is what
/// `PartialFillExchange` does.
#[test]
fn immediate_recovery_matches_partial_fill_exchange() {
    let mut partial = partial_sim();
    let mut impact = impact_sim(Some(0));
    let mut rng = Rng(7);
    let mut num_execs = 0;
    for id in 0..20_000 {
        let side = rng.side();
        let qty = rng.below(6) as f64;
        let tick = 100 + rng.below(5) + if side == Sell { 5 } else { 0 };
        partial.depth(side, tick, qty);
        impact.depth(side, tick, qty);
        let side = rng.side();
        let tick = 100 + rng.below(10);
        let execs = impact.execs(id, side, tick, qty + 1.0, IOC);
        num_execs += execs.len();
        assert_eq!(execs, partial.execs(id, side, tick, qty + 1.0, IOC));
    }
    assert!(num_execs > 10_000);
}
