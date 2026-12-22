# ImpactExchange: a backtest in which your own orders use up liquidity

This fork of [hftbacktest](https://github.com/nkaz001/hftbacktest) adds an exchange model in which an
execution removes the quantity it traded against. hftbacktest replays recorded market data, which
cannot react to simulated orders. Its existing models can therefore take the same quantity over and
over, and fill several orders in full from one trade.

## What this fork adds

| Change | Where |
| --- | --- |
| `ImpactExchange`: executions consume liquidity, which recovers over time | [`impactexchange.rs`](hftbacktest/src/backtest/proc/impactexchange.rs), [`impact.rs`](hftbacktest/src/backtest/models/impact.rs) |
| `PerActionLatency`: separate latencies for new, modify, cancel and fill messages, for every exchange model | [`latency.rs`](hftbacktest/src/backtest/models/latency.rs) |
| Resting orders in a slab with a linked list per price level, instead of nested hash maps | [`ownbook.rs`](hftbacktest/src/backtest/proc/ownbook.rs) |
| Three bug fixes in the existing code, listed below | `local.rs`, `partialfillexchange.rs`, `depth/` |

Everything else is the work of the hftbacktest authors.

## How it works

For every price level, the model tracks how much of the recorded quantity the simulated orders have
already taken: `available = recorded - consumed`.

* **Recovery.** `consumed` halves every `recovery_half_life`, as others refill the level.
* **Recorded cancellation.** If 30% of a level is canceled, 30% of `consumed` is assumed to have been
  among those orders.
* **Recorded trade.** `consumed` doesn't change. The aggressor takes its quantity from what is left.
* **Resting orders.** One recorded trade is shared by all the resting orders it would reach, in
  price-time priority, after the queue ahead of them.
* **Remainders.** What is left of a GTC order rests in the book. The existing model fills it in full,
  whatever the quantity.

```rust
L2AssetBuilder::new()
    .exchange(ExchangeKind::ImpactExchange(ImpactParams {
        recovery_half_life: Some(1_000_000_000), // 1 s
        ..Default::default()
    }))
    .latency_model(PerActionLatency::new(
        ConstantLatency::new(5_000_000, 5_000_000), // new
        ConstantLatency::new(5_000_000, 5_000_000), // modify
        ConstantLatency::new(2_000_000, 2_000_000), // cancel
        ConstantLatency::new(0, 1_000_000),         // fill
    ))
```

## Results on real data

The data is the public Binance USDⓈ-M futures feed of SOLUSDT on 2024-03-28. A strategy sends an IOC
order for 1,000 SOL at the best price every 100 ms, alternating between 10 s of buying and 10 s of
selling. The table shows the volume it executes, as a
percentage of all the volume that traded in the market.

| Window (hours) | `NoPartialFill` | `PartialFill` | `Impact`, 1 s half-life | `Impact`, no recovery |
| --- | --- | --- | --- | --- |
| 0–4 | 5,208% | 294% | 95% | 80% |
| 4–8 | 7,038% | 501% | 119% | 90% |
| 8–12 | 6,325% | 428% | 124% | 103% |
| 12–16 | 3,376% | 204% | 84% | 75% |
| 16–20 | 7,463% | 445% | 127% | 105% |
| 20–24 | 5,813% | 477% | 117% | 81% |

`PartialFill` executes 2.4 to 4.2 times as much as `Impact` with a 1 s half-life. With orders of 1 SOL,
all the models agree to within 4%, as they should when an order is too small to matter.

To reproduce it, see [`impact_binance.rs`](hftbacktest/examples/impact_binance.rs).

## Speed

[`exchange_bench.rs`](hftbacktest/examples/exchange_bench.rs), on one core of an Intel Xeon at
2.3 GHz, median of 7 runs:

| Resting orders | `PartialFill`, ns per event | `Impact`, ns per event |
| --- | --- | --- |
| 0 | 29 | 40 |
| 10 | 55 | 48 |
| 100 | 93 | 52 |
| 1,000 | 435 | 170 |

This feed never fills the orders. While an order consumes liquidity, the bookkeeping costs more than
the storage saves: the backtest above runs at 5.4 to 6.9 million events per second with `Impact`, and
at 7.0 to 8.7 million with `PartialFill`.

## Tests

* **Reference model.** A second implementation of the same rules, with plain vectors and full scans,
  has to produce the same responses over 200,000 random events and requests.
* **Existing model.** With immediate recovery, IOC orders match `PartialFillExchange` over 20,000
  random orders.
* **Mutation testing.** [`cargo-mutants`](https://mutants.rs) made 242 viable changes to the new files.
  The tests detect 238. The other 4 move the boundary of a comparison without changing the result.

```sh
cargo test -p hftbacktest --no-default-features --features backtest --lib
```

## Bugs fixed in the existing code

* The strategy's position, balance and fee missed partial fills. An order that swept two levels was
  counted only for the second.
* An order filled by exactly its remaining quantity stayed in `PartialFillExchange`'s book, and the
  next trade at its price stopped the backtest with `InvalidOrderStatus`. The real data triggers it.
* After a partial depth clear, the search for the new best price skipped the first remaining level.
  `ROIVectorMarketDepth` also didn't clear asks.

## Limitations

* The strategy keeps seeing the recorded feed, not the liquidity it consumed.
* Impact is temporary. The recorded price doesn't move because of a simulated order, and other
  participants don't react to it.
* The half-life is a parameter, not an estimate. It should be calibrated against live fills.
* The public Binance files have only the best bid and ask, so deeper levels in the example are
  approximate. A quote that leaves the best price and returns counts as new liquidity, which is one
  reason why the simulated volume can still exceed the market's.

## License

MIT, as in the original project. See [LICENSE](LICENSE).
