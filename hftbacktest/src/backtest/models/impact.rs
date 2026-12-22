use std::collections::HashMap;

use crate::types::Side;

/// Parameters of [`ImpactExchange`](crate::backtest::proc::ImpactExchange).
#[derive(Clone, Copy, Debug)]
pub struct ImpactParams {
    /// How long it takes until half of the liquidity consumed at a price level is replenished, in
    /// the time unit of the data's timestamps. `Some(0)` replenishes it immediately and `None`
    /// never does, other than through the changes observed in the historical book.
    pub recovery_half_life: Option<i64>,
    /// How far from the best price a market order can execute, in ticks.
    pub market_order_band: i64,
}

impl Default for ImpactParams {
    fn default() -> Self {
        Self {
            recovery_half_life: None,
            market_order_band: 100,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Consumed {
    /// Consumed quantity that has not been replenished as of `timestamp`.
    qty: f64,
    timestamp: i64,
    /// Historical trades at this level that the historical book has yet to reflect.
    traded_qty: f64,
}

/// Tracks the liquidity that the user's executions removed from a replayed market depth.
///
/// Replayed data cannot react to the user's orders, so this keeps the difference between the
/// historical book and the book that would have been left after the user's executions:
/// `available = historical - consumed`. `consumed` shrinks for three reasons.
///
/// * Recovery: other participants refill the level, exponentially in time.
/// * Cancellation: when a historical cancellation removes a fraction of the level, the same
///   fraction of the consumed quantity is assumed to have been among the canceled orders. Those
///   orders were already gone, so canceling them does not reduce the available quantity.
/// * The level shrinks below the consumed quantity, which caps it.
///
/// Historical trades leave `consumed` as is. The aggressor still wants its quantity, and takes it
/// from what the user left.
pub struct LiquidityImpact {
    half_life: Option<i64>,
    lot_size: f64,
    bid: HashMap<i64, Consumed>,
    ask: HashMap<i64, Consumed>,
}

impl LiquidityImpact {
    /// Constructs an instance of `LiquidityImpact`.
    pub fn new(half_life: Option<i64>, lot_size: f64) -> Self {
        Self {
            half_life,
            lot_size,
            bid: Default::default(),
            ask: Default::default(),
        }
    }

    fn levels(&self, side: Side) -> &HashMap<i64, Consumed> {
        if side == Side::Buy {
            &self.bid
        } else {
            &self.ask
        }
    }

    fn levels_mut(&mut self, side: Side) -> &mut HashMap<i64, Consumed> {
        if side == Side::Buy {
            &mut self.bid
        } else {
            &mut self.ask
        }
    }

    fn remaining(half_life: Option<i64>, consumed: &Consumed, timestamp: i64) -> f64 {
        match half_life {
            None => consumed.qty,
            Some(half_life) if half_life <= 0 => 0.0,
            Some(half_life) => {
                let elapsed = (timestamp - consumed.timestamp).max(0) as f64;
                consumed.qty * (-elapsed / half_life as f64).exp2()
            }
        }
    }

    /// Returns the consumed quantity at the level that has not been replenished yet.
    pub fn consumed(&self, side: Side, price_tick: i64, timestamp: i64) -> f64 {
        self.levels(side)
            .get(&price_tick)
            .map(|consumed| Self::remaining(self.half_life, consumed, timestamp))
            .unwrap_or(0.0)
    }

    /// Returns the quantity available at the level, in whole lots, where `hist_qty` is the quantity
    /// in the historical book.
    pub fn available(&self, side: Side, price_tick: i64, hist_qty: f64, timestamp: i64) -> f64 {
        let qty = hist_qty - self.consumed(side, price_tick, timestamp);
        // The tolerance keeps a whole number of lots from being rounded down by one.
        let lots = (qty / self.lot_size + 1e-6).floor();
        lots.max(0.0) * self.lot_size
    }

    /// Records that the user's execution removed `qty` from the level.
    pub fn consume(&mut self, side: Side, price_tick: i64, qty: f64, timestamp: i64) {
        let half_life = self.half_life;
        let consumed = self.levels_mut(side).entry(price_tick).or_insert(Consumed {
            qty: 0.0,
            timestamp,
            traded_qty: 0.0,
        });
        consumed.qty = Self::remaining(half_life, consumed, timestamp) + qty;
        consumed.timestamp = timestamp;
    }

    /// Records a historical trade that executed against the `side` of the book.
    pub fn on_trade(&mut self, side: Side, price_tick: i64, qty: f64) {
        if let Some(consumed) = self.levels_mut(side).get_mut(&price_tick) {
            consumed.traded_qty += qty;
        }
    }

    /// Adjusts the consumed quantity to a change of the level in the historical book.
    pub fn on_depth(
        &mut self,
        side: Side,
        price_tick: i64,
        prev_qty: f64,
        new_qty: f64,
        timestamp: i64,
    ) {
        let half_life = self.half_life;
        let min_qty = self.lot_size * 1e-3;
        let levels = self.levels_mut(side);
        let Some(consumed) = levels.get_mut(&price_tick) else {
            return;
        };
        let mut qty = Self::remaining(half_life, consumed, timestamp);
        let after_trades = prev_qty - consumed.traded_qty;
        let canceled = after_trades - new_qty;
        if canceled > 0.0 {
            qty *= new_qty / after_trades;
        }
        qty = qty.min(new_qty);
        if qty < min_qty {
            levels.remove(&price_tick);
        } else {
            *consumed = Consumed {
                qty,
                timestamp,
                traded_qty: 0.0,
            };
        }
    }

    /// Forgets the levels that are cleared from the historical book: bids at or above
    /// `clear_upto_tick`, asks at or below it, or the whole side if it is `None`.
    pub fn on_clear(&mut self, side: Side, clear_upto_tick: Option<i64>) {
        self.levels_mut(side)
            .retain(|&price_tick, _| match clear_upto_tick {
                Some(upto) if side == Side::Buy => price_tick < upto,
                Some(upto) => price_tick > upto,
                None => false,
            });
    }
}

#[cfg(test)]
mod test {
    use super::LiquidityImpact;
    use crate::types::Side::{Buy, Sell};

    #[test]
    fn recovers_by_half_every_half_life() {
        let mut impact = LiquidityImpact::new(Some(100), 1.0);
        impact.consume(Sell, 10, 8.0, 1000);
        assert_eq!(impact.available(Sell, 10, 10.0, 1000), 2.0);
        assert_eq!(impact.available(Sell, 10, 10.0, 1100), 6.0);
        assert_eq!(impact.available(Sell, 10, 10.0, 1200), 8.0);
        // The other side and the other levels are untouched.
        assert_eq!(impact.available(Buy, 10, 10.0, 1000), 10.0);
        assert_eq!(impact.available(Sell, 11, 10.0, 1000), 10.0);

        // A later execution adds to what is left of the earlier one.
        impact.consume(Sell, 10, 1.0, 1100);
        assert_eq!(impact.consumed(Sell, 10, 1100), 5.0);
        assert_eq!(impact.consumed(Sell, 10, 1200), 2.5);
        // Only whole lots are available.
        assert_eq!(impact.available(Sell, 10, 10.0, 1200), 7.0);
    }

    #[test]
    fn available_is_in_whole_lots() {
        let mut impact = LiquidityImpact::new(None, 0.1);
        impact.consume(Sell, 10, 0.3, 0);
        // 0.7 - 0.3 is slightly less than 0.4 in floating point.
        assert!((impact.available(Sell, 10, 0.7, 0) - 0.4).abs() < 1e-9);
        assert!((impact.available(Sell, 10, 0.75, 0) - 0.4).abs() < 1e-9);
        assert_eq!(impact.available(Sell, 10, 0.35, 0), 0.0);
    }

    #[test]
    fn zero_half_life_recovers_immediately() {
        let mut impact = LiquidityImpact::new(Some(0), 1.0);
        impact.consume(Sell, 10, 8.0, 1000);
        assert_eq!(impact.available(Sell, 10, 10.0, 1000), 10.0);
    }

    #[test]
    fn trades_keep_consumed_and_cancels_scale_it() {
        // 6 out of 10 are consumed, so 4 are available.
        let mut impact = LiquidityImpact::new(None, 1.0);
        impact.consume(Buy, 10, 6.0, 0);
        // The trade takes 2 out of the 4 available.
        impact.on_trade(Buy, 10, 2.0);
        impact.on_depth(Buy, 10, 10.0, 8.0, 1);
        assert_eq!(impact.consumed(Buy, 10, 1), 6.0);
        assert_eq!(impact.available(Buy, 10, 8.0, 1), 2.0);
        // Half of the level is canceled, and so is half of the consumed quantity.
        impact.on_depth(Buy, 10, 8.0, 4.0, 2);
        assert_eq!(impact.consumed(Buy, 10, 2), 3.0);
        // An increase is new liquidity.
        impact.on_depth(Buy, 10, 4.0, 9.0, 3);
        assert_eq!(impact.available(Buy, 10, 9.0, 3), 6.0);
        // A trade and a cancellation arrive in the same update.
        impact.on_trade(Buy, 10, 1.0);
        impact.on_depth(Buy, 10, 9.0, 4.0, 4);
        assert_eq!(impact.consumed(Buy, 10, 4), 1.5);
        // An emptied level starts over.
        impact.on_depth(Buy, 10, 4.0, 0.0, 5);
        impact.on_depth(Buy, 10, 0.0, 5.0, 6);
        assert_eq!(impact.available(Buy, 10, 5.0, 6), 5.0);
    }

    #[test]
    fn consumed_never_exceeds_the_level() {
        let mut impact = LiquidityImpact::new(None, 1.0);
        impact.consume(Buy, 10, 6.0, 0);
        impact.on_trade(Buy, 10, 7.0);
        impact.on_depth(Buy, 10, 10.0, 3.0, 1);
        assert_eq!(impact.consumed(Buy, 10, 1), 3.0);
        assert_eq!(impact.available(Buy, 10, 3.0, 1), 0.0);
        impact.on_depth(Buy, 10, 3.0, 5.0, 2);
        assert_eq!(impact.available(Buy, 10, 5.0, 2), 2.0);
    }

    #[test]
    fn clear_forgets_only_cleared_levels() {
        let mut impact = LiquidityImpact::new(None, 1.0);
        for tick in [9, 10, 11] {
            impact.consume(Buy, tick, 1.0, 0);
            impact.consume(Sell, tick, 1.0, 0);
        }
        impact.on_clear(Buy, Some(10));
        impact.on_clear(Sell, Some(10));
        let left = |side| [9, 10, 11].map(|tick| impact.consumed(side, tick, 0));
        assert_eq!(left(Buy), [1.0, 0.0, 0.0]);
        assert_eq!(left(Sell), [0.0, 0.0, 1.0]);
        impact.on_clear(Buy, None);
        assert_eq!(impact.consumed(Buy, 9, 0), 0.0);
        assert_eq!(impact.consumed(Sell, 11, 0), 1.0);
    }
}
