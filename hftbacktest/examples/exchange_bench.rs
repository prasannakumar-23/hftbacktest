//! Measures how fast the exchange models process feed events and orders, depending on the number of
//! the user's resting orders.
//!
//! ```sh
//! cargo run --release --example exchange_bench
//! ```
use std::time::Instant;

use hftbacktest::{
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
        proc::{ImpactExchange, PartialFillExchange, Processor},
        state::State,
    },
    prelude::*,
};

const MID: i64 = 10_000;
const NUM_EVENTS: usize = 1_000_000;
const NUM_CYCLES: usize = 200_000;
const REPEATS: usize = 7;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as i64 % n
    }
}

fn event(ev: u64, tick: i64, qty: f64, ts: i64) -> Event {
    Event {
        ev: ev | EXCH_EVENT,
        exch_ts: ts,
        local_ts: ts,
        px: tick as f64,
        qty,
        order_id: 0,
        ival: 0,
        fval: 0.0,
    }
}

/// Depth changes within 20 ticks of the mid price, and one trade at the best price in ten
/// events. The levels are far larger than the trades, so the resting orders are never filled.
fn feed() -> Vec<Event> {
    let mut rng = Rng(1);
    (0..NUM_EVENTS as i64)
        .map(|i| {
            let is_bid = rng.below(2) == 0;
            let is_trade = rng.below(10) == 0;
            let away = if is_trade { 1 } else { 1 + rng.below(20) };
            let tick = if is_bid { MID - away } else { MID + away };
            if is_trade {
                let side = if is_bid { SELL_EVENT } else { BUY_EVENT };
                event(side | TRADE_EVENT, tick, 1.0, i)
            } else {
                let side = if is_bid { BUY_EVENT } else { SELL_EVENT };
                event(side | DEPTH_EVENT, tick, 1e9 + rng.below(100) as f64, i)
            }
        })
        .collect()
}

fn order(id: u64, rng: &mut Rng) -> Order {
    let (side, tick) = if id.is_multiple_of(2) {
        (Side::Buy, MID - 1 - rng.below(20))
    } else {
        (Side::Sell, MID + 1 + rng.below(20))
    };
    Order::new(id, tick, 1.0, 1.0, side, OrdType::Limit, TimeInForce::GTX)
}

fn request<E: Processor>(
    exch: &mut E,
    bus: &mut LocalToExch<ConstantLatency>,
    mut order: Order,
    req: Status,
    now: i64,
) {
    order.req = req;
    order.local_timestamp = now;
    bus.request(order, |_| unreachable!());
    exch.process_recv_order(now, None).unwrap();
    while bus.receive(now).is_some() {}
}

/// Returns nanoseconds per feed event, and per pair of a submission and a cancellation.
fn bench<E: Processor>(
    (mut exch, mut bus): (E, LocalToExch<ConstantLatency>),
    feed: &[Event],
    num_orders: u64,
) -> (f64, f64) {
    let mut rng = Rng(2);
    for i in 1..=20 {
        for ev in [
            event(BUY_EVENT | DEPTH_EVENT, MID - i, 1e9, 0),
            event(SELL_EVENT | DEPTH_EVENT, MID + i, 1e9, 0),
        ] {
            exch.process(&ev).unwrap();
        }
    }
    for id in 0..num_orders {
        request(&mut exch, &mut bus, order(id, &mut rng), Status::New, 0);
    }

    let start = Instant::now();
    for ev in feed {
        exch.process(ev).unwrap();
    }
    let per_event = start.elapsed().as_nanos() as f64 / feed.len() as f64;

    let now = feed.len() as i64;
    let start = Instant::now();
    for i in 0..NUM_CYCLES as u64 {
        // Replaces the oldest order.
        let id = num_orders + i;
        let new = order(id, &mut rng);
        request(&mut exch, &mut bus, new, Status::New, now);
        request(
            &mut exch,
            &mut bus,
            order(i, &mut rng),
            Status::Canceled,
            now,
        );
    }
    let per_cycle = start.elapsed().as_nanos() as f64 / NUM_CYCLES as f64;
    (per_event, per_cycle)
}

fn median(mut runs: Vec<(f64, f64)>) -> (f64, f64) {
    let mid = runs.len() / 2;
    runs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let per_event = runs[mid].0;
    runs.sort_by(|a, b| a.1.total_cmp(&b.1));
    (per_event, runs[mid].1)
}

fn main() {
    let feed = feed();
    let depth = || HashMapMarketDepth::new(1.0, 1.0);
    let state = || {
        State::new(
            LinearAsset::new(1.0),
            TradingValueFeeModel::new(CommonFees::new(0.0, 0.0)),
        )
    };
    println!("resting_orders,model,ns_per_event,ns_per_submit_and_cancel");
    for num_orders in [0, 10, 100, 1000] {
        let partial = (0..REPEATS)
            .map(|_| {
                let (e2l, l2e) = order_bus(ConstantLatency::new(0, 0));
                let queue_model = RiskAdverseQueueModel::new();
                let exch = PartialFillExchange::new(depth(), state(), queue_model, e2l);
                bench((exch, l2e), &feed, num_orders)
            })
            .collect();
        let impact = (0..REPEATS)
            .map(|_| {
                let (e2l, l2e) = order_bus(ConstantLatency::new(0, 0));
                let queue_model = RiskAdverseQueueModel::new();
                let params = ImpactParams::default();
                let exch = ImpactExchange::new(depth(), state(), queue_model, e2l, params);
                bench((exch, l2e), &feed, num_orders)
            })
            .collect();
        for (name, runs) in [("PartialFill", partial), ("Impact", impact)] {
            let (per_event, per_cycle) = median(runs);
            println!("{num_orders},{name},{per_event:.0},{per_cycle:.0}");
        }
    }
}
