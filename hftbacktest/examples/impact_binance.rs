//! Compares the exchange models on real Binance USDⓈ-M futures data as the order size grows.
//!
//! The same strategy runs with different order sizes under each exchange model.
//!
//! * `maker` quotes at the best bid and ask with post-only orders.
//! * `taker` sends an IOC order at the best price every 100 ms, buying for 10 s and then selling for
//!   10 s.
//!
//! The data is public and doesn't need an account. For example, for SOLUSDT on 2024-03-28:
//!
//! ```sh
//! URL=https://data.binance.vision/data/futures/um/daily
//! for KIND in bookTicker trades; do
//!     curl -O $URL/$KIND/SOLUSDT/SOLUSDT-$KIND-2024-03-28.zip
//!     unzip SOLUSDT-$KIND-2024-03-28.zip
//! done
//! cargo run --release --example impact_binance -- \
//!     --book SOLUSDT-bookTicker-2024-03-28.csv --trades SOLUSDT-trades-2024-03-28.csv
//! ```
//!
//! `bookTicker` has only the best bid and ask. Deeper levels are filled in with the quantity they had
//! when they were last the best.
use std::{
    collections::HashSet,
    fs::File,
    io::{BufRead, BufReader},
    time::Instant,
};

use clap::Parser;
use hftbacktest::{
    backtest::{
        Backtest,
        ExchangeKind,
        L2AssetBuilder,
        assettype::LinearAsset,
        data::{Data, DataSource},
        models::{
            CommonFees,
            ConstantLatency,
            ImpactParams,
            PowerProbQueueFunc3,
            ProbQueueModel,
            TradingValueFeeModel,
        },
    },
    prelude::*,
};

const MS: i64 = 1_000_000;

#[derive(Clone, Copy, clap::ValueEnum)]
enum Strategy {
    Maker,
    Taker,
}

#[derive(Parser)]
struct Args {
    #[arg(long, value_enum, default_value = "maker")]
    strategy: Strategy,
    #[arg(long)]
    book: String,
    #[arg(long)]
    trades: String,
    #[arg(long, default_value_t = 0.001)]
    tick_size: f64,
    #[arg(long, default_value_t = 1.0)]
    lot_size: f64,
    /// Start of the simulated window, in hours since the start of the data.
    #[arg(long, default_value_t = 0.0)]
    from_hour: f64,
    #[arg(long, default_value_t = 24.0)]
    hours: f64,
    #[arg(long, value_delimiter = ',', default_value = "1,10,100,1000")]
    qty: Vec<f64>,
    /// Fee rates of 0.5 bps and 5 bps by default.
    #[arg(long, default_value_t = 0.00005, allow_negative_numbers = true)]
    maker_fee: f64,
    #[arg(long, default_value_t = 0.0005)]
    taker_fee: f64,
}

/// Reads the rows of a CSV file that has a header, calling `f` with the fields.
fn read_csv(path: &str, mut f: impl FnMut(&[&str]) -> bool) {
    let reader = BufReader::new(File::open(path).unwrap());
    for line in reader.lines().skip(1) {
        let line = line.unwrap();
        if !f(&line.split(',').collect::<Vec<_>>()) {
            break;
        }
    }
}

fn load(args: &Args) -> Vec<Event> {
    let mut events = vec![];
    let event = |ev: u64, ts_ms: i64, px: f64, qty: f64| Event {
        ev: ev | EXCH_EVENT | LOCAL_EVENT,
        exch_ts: ts_ms * MS,
        // A constant feed latency of 5 ms.
        local_ts: (ts_ms + 5) * MS,
        px,
        qty,
        order_id: 0,
        ival: 0,
        fval: 0.0,
    };

    let (mut from, mut to) = (0, 0);
    let mut best = [None, None];
    read_csv(&args.book, |row| {
        let num = |i: usize| row[i].parse::<f64>().unwrap();
        let ts = row[5].parse::<i64>().unwrap();
        if to == 0 {
            from = ts + (args.from_hour * 3_600_000.0) as i64;
            to = from + (args.hours * 3_600_000.0) as i64;
        }
        if ts < from {
            return true;
        }
        let new = [(num(1), num(2)), (num(3), num(4))];
        let sides = [BUY_EVENT, SELL_EVENT];
        // The levels that were better than the new best price are gone. They are removed first, so
        // the book is never crossed. The worse ones are only out of sight, and stay as last seen.
        for (i, cleared) in [new[0].0 + args.tick_size, new[1].0 - args.tick_size]
            .into_iter()
            .enumerate()
        {
            let sign = [1.0, -1.0][i];
            if best[i].is_some_and(|(px, _): (f64, f64)| (px - new[i].0) * sign > 0.0) {
                events.push(event(sides[i] | DEPTH_CLEAR_EVENT, ts, cleared, 0.0));
            }
        }
        for i in 0..2 {
            if best[i] != Some(new[i]) {
                events.push(event(sides[i] | DEPTH_EVENT, ts, new[i].0, new[i].1));
                best[i] = Some(new[i]);
            }
        }
        ts < to
    });
    read_csv(&args.trades, |row| {
        let ts = row[4].parse::<i64>().unwrap();
        if ts >= from {
            let side = if row[5] == "true" {
                SELL_EVENT
            } else {
                BUY_EVENT
            };
            let (px, qty) = (row[1].parse().unwrap(), row[2].parse().unwrap());
            events.push(event(side | TRADE_EVENT, ts, px, qty));
        }
        ts < to
    });
    // Timestamps are in milliseconds. Within one, trades precede the book changes they cause.
    events.sort_by_key(|ev| (ev.exch_ts, !ev.is(TRADE_EVENT)));
    events
}

fn market_taking(hbt: &mut Backtest<HashMapMarketDepth>, qty: f64) {
    let mut next_id = 1;
    while hbt.elapse(100 * MS).unwrap() == ElapseResult::Ok {
        hbt.clear_inactive_orders(Some(0));
        let (side, price) = if next_id / 100 % 2 == 0 {
            (Side::Buy, hbt.depth(0).best_ask())
        } else {
            (Side::Sell, hbt.depth(0).best_bid())
        };
        if price.is_nan() {
            continue;
        }
        let order = OrderRequest {
            order_id: next_id,
            price,
            qty,
            side,
            time_in_force: TimeInForce::IOC,
            order_type: OrdType::Limit,
        };
        next_id += 1;
        hbt.submit_order(0, order, false).unwrap();
    }
}

fn market_making(hbt: &mut Backtest<HashMapMarketDepth>, qty: f64) {
    let max_position = qty * 5.0;
    let mut next_id = 1;
    while hbt.elapse(100 * MS).unwrap() == ElapseResult::Ok {
        hbt.clear_inactive_orders(Some(0));
        let depth = hbt.depth(0);
        let quotes = [
            (Side::Buy, depth.best_bid_tick()),
            (Side::Sell, depth.best_ask_tick()),
        ];
        if quotes[0].1 == INVALID_MIN || quotes[1].1 == INVALID_MAX {
            continue;
        }
        let tick_size = depth.tick_size();
        let position = hbt.position(0);

        let mut quoted = HashSet::new();
        let mut cancels = vec![];
        for order in hbt.orders(0).values() {
            if quotes.contains(&(order.side, order.price_tick)) {
                quoted.insert(order.price_tick);
            } else if order.cancellable() {
                cancels.push(order.order_id);
            }
        }
        for order_id in cancels {
            hbt.cancel(0, order_id, false).unwrap();
        }
        for (side, tick) in quotes {
            let exposure = position * AsRef::<f64>::as_ref(&side);
            if quoted.contains(&tick) || exposure >= max_position {
                continue;
            }
            let order = OrderRequest {
                order_id: next_id,
                price: tick as f64 * tick_size,
                qty,
                side,
                time_in_force: TimeInForce::GTX,
                order_type: OrdType::Limit,
            };
            next_id += 1;
            hbt.submit_order(0, order, false).unwrap();
        }
    }
}

fn main() {
    let args = Args::parse();
    let events = load(&args);
    let traded: f64 = events
        .iter()
        .filter(|ev| ev.is(TRADE_EVENT))
        .map(|ev| ev.qty)
        .sum();
    println!("{} events, market volume {traded:.0}", events.len());

    let impact = |recovery_half_life| {
        ExchangeKind::ImpactExchange(ImpactParams {
            recovery_half_life,
            ..Default::default()
        })
    };
    println!("model,order_qty,volume,share_of_market,pnl,pnl_bps,million_events_per_sec");
    for &qty in &args.qty {
        for (name, kind) in [
            ("NoPartialFill", ExchangeKind::NoPartialFillExchange),
            ("PartialFill", ExchangeKind::PartialFillExchange),
            ("Impact, 1 s half-life", impact(Some(1_000 * MS))),
            ("Impact, no recovery", impact(None)),
        ] {
            let (tick_size, lot_size) = (args.tick_size, args.lot_size);
            let mut hbt = Backtest::builder()
                .add_asset(
                    L2AssetBuilder::new()
                        .data(vec![DataSource::Data(Data::from_data(&events))])
                        .latency_model(ConstantLatency::new(5 * MS, 5 * MS))
                        .asset_type(LinearAsset::new(1.0))
                        .fee_model(TradingValueFeeModel::new(CommonFees::new(
                            args.maker_fee,
                            args.taker_fee,
                        )))
                        .queue_model(ProbQueueModel::new(PowerProbQueueFunc3::new(3.0)))
                        .exchange(kind)
                        .depth(move || HashMapMarketDepth::new(tick_size, lot_size))
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap();
            let start = Instant::now();
            match args.strategy {
                Strategy::Maker => market_making(&mut hbt, qty),
                Strategy::Taker => market_taking(&mut hbt, qty),
            }
            // Each event is processed by both the local and the exchange.
            let rate = events.len() as f64 / start.elapsed().as_secs_f64() / 1e6;
            let mid = (hbt.depth(0).best_bid() + hbt.depth(0).best_ask()) / 2.0;
            let state = hbt.state_values(0);
            let pnl = state.balance + state.position * mid - state.fee;
            println!(
                "{name},{qty},{:.0},{:.2}%,{:.0},{:.2},{rate:.1}",
                state.trading_volume,
                state.trading_volume / traded * 100.0,
                pnl,
                pnl / state.trading_value * 1e4,
            );
        }
    }
}
