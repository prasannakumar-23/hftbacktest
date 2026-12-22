use crate::{
    backtest::{
        BacktestError,
        assettype::AssetType,
        models::{FeeModel, ImpactParams, LatencyModel, LiquidityImpact, OrderAction, QueueModel},
        order::ExchToLocal,
        proc::{Processor, ownbook::OwnBook},
        state::State,
    },
    depth::{INVALID_MAX, INVALID_MIN, L2MarketDepth, MarketDepth},
    types::{
        EXCH_ASK_DEPTH_CLEAR_EVENT,
        EXCH_ASK_DEPTH_EVENT,
        EXCH_ASK_DEPTH_SNAPSHOT_EVENT,
        EXCH_BID_DEPTH_CLEAR_EVENT,
        EXCH_BID_DEPTH_EVENT,
        EXCH_BID_DEPTH_SNAPSHOT_EVENT,
        EXCH_BUY_TRADE_EVENT,
        EXCH_DEPTH_CLEAR_EVENT,
        EXCH_EVENT,
        EXCH_SELL_TRADE_EVENT,
        Event,
        OrdType,
        Order,
        OrderId,
        Side,
        Status,
        TimeInForce,
    },
};

fn opposite(side: Side) -> Side {
    if side == Side::Buy {
        Side::Sell
    } else {
        Side::Buy
    }
}

/// Returns by how many ticks `price_tick` is more aggressive than `other` for an order of the side.
fn ticks_through(side: Side, price_tick: i64, other: i64) -> i64 {
    if side == Side::Buy {
        price_tick.saturating_sub(other)
    } else {
        other.saturating_sub(price_tick)
    }
}

/// Returns the price that is one tick less favorable to a taker of the side.
fn next_tick(side: Side, price_tick: i64) -> i64 {
    if side == Side::Buy {
        price_tick + 1
    } else {
        price_tick - 1
    }
}

/// The exchange model in which the user's executions consume the liquidity they trade against.
///
/// * Support order types: [`OrdType::Limit`], [`OrdType::Market`]
/// * Support time-in-force: [`TimeInForce::GTC`], [`TimeInForce::FOK`], [`TimeInForce::IOC`],
///   [`TimeInForce::GTX`]
///
/// [`PartialFillExchange`](super::PartialFillExchange) executes each order against the historical
/// book as if the user had never traded: the same quantity can be taken repeatedly, and one
/// historical trade can fill several of the user's orders in full. This model accounts for every
/// historical lot at most once.
///
/// **Liquidity-Taking Order**
///
/// Executes level by level against the historical quantity minus what earlier executions consumed.
/// See [`LiquidityImpact`] for how the consumed quantity is replenished. The remainder of a GTC
/// order rests in the book at its limit price, instead of being filled regardless of quantity. An
/// order never trades with the user's own resting orders: it stops there and its remainder expires.
///
/// **Resting Order**
///
/// * A historical trade fills the orders at better prices than the trade price first, and then the
///   orders at the trade price once the queue ahead of them is exhausted, in price-time priority.
///   All of them share the traded quantity.
/// * Historical liquidity that appears at or through the price of a resting order, on the opposite
///   side, executes against it up to the available quantity, and is consumed.
///
/// **Limitations**
///
/// * Only the exchange side is affected. The strategy keeps observing the historical feed, which
///   doesn't show the consumed liquidity.
/// * Impact is temporary. The historical price path doesn't move with the user's executions, and a
///   historical aggressor that finds a consumed level doesn't walk to the next one.
pub struct ImpactExchange<AT, LM, QM, MD, FM>
where
    AT: AssetType,
    LM: LatencyModel,
    QM: QueueModel<MD>,
    MD: MarketDepth,
    FM: FeeModel,
{
    own: OwnBook,
    order_e2l: ExchToLocal<LM>,
    depth: MD,
    state: State<AT, FM>,
    queue_model: QM,
    impact: LiquidityImpact,
    market_order_band: i64,
}

impl<AT, LM, QM, MD, FM> ImpactExchange<AT, LM, QM, MD, FM>
where
    AT: AssetType,
    LM: LatencyModel,
    QM: QueueModel<MD>,
    MD: MarketDepth,
    FM: FeeModel,
{
    /// Constructs an instance of `ImpactExchange`.
    pub fn new(
        depth: MD,
        state: State<AT, FM>,
        queue_model: QM,
        order_e2l: ExchToLocal<LM>,
        params: ImpactParams,
    ) -> Self {
        Self {
            own: Default::default(),
            order_e2l,
            impact: LiquidityImpact::new(params.recovery_half_life, depth.lot_size()),
            depth,
            state,
            queue_model,
            market_order_band: params.market_order_band,
        }
    }

    /// Returns the best price of the historical book.
    fn hist_best_tick(&self, side: Side) -> Option<i64> {
        if side == Side::Buy {
            Some(self.depth.best_bid_tick()).filter(|&tick| tick != INVALID_MIN)
        } else {
            Some(self.depth.best_ask_tick()).filter(|&tick| tick != INVALID_MAX)
        }
    }

    /// Returns the quantity that can still be executed against at the level.
    fn available(&self, side: Side, price_tick: i64, timestamp: i64) -> f64 {
        let hist_qty = if side == Side::Buy {
            self.depth.bid_qty_at_tick(price_tick)
        } else {
            self.depth.ask_qty_at_tick(price_tick)
        };
        self.impact.available(side, price_tick, hist_qty, timestamp)
    }

    /// Executes the order and reports it to the local.
    fn fill(
        &mut self,
        order: &mut Order,
        timestamp: i64,
        maker: bool,
        exec_price_tick: i64,
        exec_qty: f64,
    ) {
        let lot_size = self.depth.lot_size();
        order.maker = maker;
        order.exec_price_tick = exec_price_tick;
        order.exec_qty = exec_qty;
        order.leaves_qty = ((order.leaves_qty - exec_qty) / lot_size).round() * lot_size;
        order.status = if order.leaves_qty > 0.0 {
            Status::PartiallyFilled
        } else {
            Status::Filled
        };
        order.exch_timestamp = timestamp;
        self.state.apply_fill(order);
        self.order_e2l.respond_to(order.clone(), OrderAction::Fill);
    }

    /// Executes a resting order at its price, and removes it if it is filled.
    fn fill_resting(&mut self, slot: u32, timestamp: i64, exec_qty: f64) {
        // Filling needs the whole exchange, so works on a copy of the order.
        let mut order = self.own.get_mut(slot).clone();
        let price_tick = order.price_tick;
        self.fill(&mut order, timestamp, true, price_tick, exec_qty);
        if order.status == Status::Filled {
            self.own.remove(order.order_id);
        } else {
            *self.own.get_mut(slot) = order;
        }
    }

    /// Fills the resting orders of the side with the historical trade that would hit them.
    fn on_trade(&mut self, side: Side, price_tick: i64, qty: f64, timestamp: i64) {
        self.impact.on_trade(side, price_tick, qty);

        let lot_size = self.depth.lot_size();
        let mut own_qty = 0.0;
        // The aggressor would have reached these orders before the trade price.
        while let Some(slot) = self.own.best_slot(side) {
            let order = self.own.get_mut(slot);
            if ticks_through(side, order.price_tick, price_tick) <= 0 {
                break;
            }
            let exec_qty = order.leaves_qty.min(qty - own_qty);
            if exec_qty < lot_size * 0.5 {
                break;
            }
            self.fill_resting(slot, timestamp, exec_qty);
            own_qty += exec_qty;
        }

        let mut cur = self.own.first_at(side, price_tick);
        while let Some(slot) = cur {
            cur = self.own.next(slot);
            let order = self.own.get_mut(slot);
            self.queue_model
                .trade_behind_own(order, qty, own_qty, &self.depth);
            let exec_qty = self
                .queue_model
                .is_filled(order, &self.depth)
                .min(order.leaves_qty);
            if exec_qty > 0.0 {
                self.fill_resting(slot, timestamp, exec_qty);
                own_qty += exec_qty;
            }
        }
    }

    /// Updates the queue position and the consumed quantity of a level in the historical book.
    fn on_qty_chg(
        &mut self,
        side: Side,
        price_tick: i64,
        prev_qty: f64,
        new_qty: f64,
        timestamp: i64,
    ) {
        self.impact
            .on_depth(side, price_tick, prev_qty, new_qty, timestamp);
        let mut cur = self.own.first_at(side, price_tick);
        while let Some(slot) = cur {
            self.queue_model
                .depth(self.own.get_mut(slot), prev_qty, new_qty, &self.depth);
            cur = self.own.next(slot);
        }
    }

    /// Fills the resting orders of the side with the historical liquidity that crosses them.
    fn match_crossed(&mut self, side: Side, timestamp: i64) {
        let hist_side = opposite(side);
        let Some(mut price_tick) = self.hist_best_tick(hist_side) else {
            return;
        };
        while self
            .own
            .best_tick(side)
            .is_some_and(|own_tick| ticks_through(side, own_tick, price_tick) >= 0)
        {
            // Each level is used once per event, even if it recovers immediately.
            let mut qty = self.available(hist_side, price_tick, timestamp);
            while qty > 0.0
                && let Some(slot) = self.own.best_slot(side)
            {
                let order = self.own.get_mut(slot);
                if ticks_through(side, order.price_tick, price_tick) < 0 {
                    break;
                }
                let exec_qty = order.leaves_qty.min(qty);
                qty -= exec_qty;
                self.impact
                    .consume(hist_side, price_tick, exec_qty, timestamp);
                self.fill_resting(slot, timestamp, exec_qty);
            }
            price_tick = next_tick(side, price_tick);
        }
    }

    /// Returns the last price at which the order can execute without reaching the user's own
    /// resting orders, and whether those orders are what limits it.
    fn taker_limit(&self, side: Side, limit_tick: i64) -> (i64, bool) {
        match self.own.best_tick(opposite(side)) {
            Some(own_tick) if ticks_through(side, limit_tick, own_tick) >= 0 => {
                // One tick before the user's order.
                (next_tick(opposite(side), own_tick), true)
            }
            _ => (limit_tick, false),
        }
    }

    /// Returns whether at least `qty` can be taken at `limit_tick` or better.
    fn can_take(&self, side: Side, limit_tick: i64, qty: f64, timestamp: i64) -> bool {
        let hist_side = opposite(side);
        let Some(mut price_tick) = self.hist_best_tick(hist_side) else {
            return false;
        };
        let mut cum_qty = 0.0;
        while ticks_through(side, limit_tick, price_tick) >= 0 {
            cum_qty += self.available(hist_side, price_tick, timestamp);
            if cum_qty > qty - self.depth.lot_size() * 0.5 {
                return true;
            }
            price_tick = next_tick(side, price_tick);
        }
        false
    }

    /// Takes the liquidity available at `limit_tick` or better.
    fn take(&mut self, order: &mut Order, limit_tick: i64, timestamp: i64) {
        let side = order.side;
        let hist_side = opposite(side);
        let Some(mut price_tick) = self.hist_best_tick(hist_side) else {
            return;
        };
        while order.status != Status::Filled && ticks_through(side, limit_tick, price_tick) >= 0 {
            let exec_qty = self
                .available(hist_side, price_tick, timestamp)
                .min(order.leaves_qty);
            if exec_qty > 0.0 {
                self.impact
                    .consume(hist_side, price_tick, exec_qty, timestamp);
                self.fill(order, timestamp, false, price_tick, exec_qty);
            }
            price_tick = next_tick(side, price_tick);
        }
    }

    fn ack_new(&mut self, order: &mut Order, timestamp: i64) -> Result<(), BacktestError> {
        if self.own.contains(order.order_id) {
            return Err(BacktestError::OrderIdExist);
        }
        if order.side != Side::Buy && order.side != Side::Sell {
            return Err(BacktestError::InvalidOrderRequest);
        }
        order.exch_timestamp = timestamp;

        let side = order.side;
        let (price_limit, rests) = match (order.order_type, order.time_in_force) {
            (OrdType::Market, _) => {
                let Some(best_tick) = self.hist_best_tick(opposite(side)) else {
                    order.status = Status::Expired;
                    return Ok(());
                };
                let band = self.market_order_band;
                let limit = if side == Side::Buy {
                    best_tick + band
                } else {
                    best_tick - band
                };
                (limit, false)
            }
            (OrdType::Limit, TimeInForce::GTC | TimeInForce::GTX) => (order.price_tick, true),
            (OrdType::Limit, TimeInForce::FOK | TimeInForce::IOC) => (order.price_tick, false),
            _ => return Err(BacktestError::InvalidOrderRequest),
        };
        let (limit_tick, stopped_by_own) = self.taker_limit(side, price_limit);

        let lot_size = self.depth.lot_size();
        let accepted = match order.time_in_force {
            TimeInForce::GTX => {
                !stopped_by_own && !self.can_take(side, limit_tick, lot_size, timestamp)
            }
            TimeInForce::FOK if order.order_type == OrdType::Limit => {
                self.can_take(side, limit_tick, order.qty, timestamp)
            }
            _ => true,
        };
        if accepted {
            self.take(order, limit_tick, timestamp);
        }
        if order.status == Status::Filled {
            return Ok(());
        }

        // The executions have already been reported.
        order.exec_qty = 0.0;
        if accepted && rests && !stopped_by_own {
            if order.status != Status::PartiallyFilled {
                order.status = Status::New;
            }
            self.queue_model.new_order(order, &self.depth);
            self.own.insert(order.clone());
        } else {
            order.status = Status::Expired;
        }
        Ok(())
    }

    fn ack_cancel(&mut self, order: &mut Order, timestamp: i64) {
        let local_timestamp = order.local_timestamp;
        match self.own.remove(order.order_id) {
            Some(exch_order) => {
                *order = exch_order;
                order.local_timestamp = local_timestamp;
                order.exec_qty = 0.0;
                order.status = Status::Canceled;
            }
            // The order can be already deleted due to fill or expiration.
            None => order.req = Status::Rejected,
        }
        order.exch_timestamp = timestamp;
    }

    /// Modifies the order. `order.qty` is the quantity to leave open, regardless of what has been
    /// executed. The order keeps its priority unless the price changes or the quantity increases.
    fn ack_modify(&mut self, order: &mut Order, timestamp: i64) -> Result<(), BacktestError> {
        order.exch_timestamp = timestamp;
        order.exec_qty = 0.0;
        order.leaves_qty = order.qty;
        order.status = Status::New;
        let Some(exch_order) = self.own.find_mut(order.order_id) else {
            order.req = Status::Rejected;
            return Ok(());
        };
        if exch_order.price_tick == order.price_tick && order.qty <= exch_order.leaves_qty {
            exch_order.qty = order.qty;
            exch_order.leaves_qty = order.qty;
            exch_order.status = Status::New;
            exch_order.exch_timestamp = timestamp;
            Ok(())
        } else {
            self.own.remove(order.order_id);
            self.ack_new(order, timestamp)
        }
    }
}

impl<AT, LM, QM, MD, FM> Processor for ImpactExchange<AT, LM, QM, MD, FM>
where
    AT: AssetType,
    LM: LatencyModel,
    QM: QueueModel<MD>,
    MD: MarketDepth + L2MarketDepth,
    FM: FeeModel,
{
    fn event_seen_timestamp(&self, event: &Event) -> Option<i64> {
        event.is(EXCH_EVENT).then_some(event.exch_ts)
    }

    fn process(&mut self, event: &Event) -> Result<(), BacktestError> {
        let timestamp = event.exch_ts;
        let tick_size = self.depth.tick_size();
        let clear_upto_tick = event
            .px
            .is_finite()
            .then(|| (event.px / tick_size).round() as i64);

        if event.is(EXCH_BID_DEPTH_CLEAR_EVENT) {
            self.depth.clear_depth(Side::Buy, event.px);
            self.impact.on_clear(Side::Buy, clear_upto_tick);
        } else if event.is(EXCH_ASK_DEPTH_CLEAR_EVENT) {
            self.depth.clear_depth(Side::Sell, event.px);
            self.impact.on_clear(Side::Sell, clear_upto_tick);
        } else if event.is(EXCH_DEPTH_CLEAR_EVENT) {
            self.depth.clear_depth(Side::None, 0.0);
            self.impact.on_clear(Side::Buy, None);
            self.impact.on_clear(Side::Sell, None);
        } else if event.is(EXCH_BID_DEPTH_EVENT) || event.is(EXCH_BID_DEPTH_SNAPSHOT_EVENT) {
            let (price_tick, _, _, prev_qty, new_qty, _) =
                self.depth.update_bid_depth(event.px, event.qty, timestamp);
            self.on_qty_chg(Side::Buy, price_tick, prev_qty, new_qty, timestamp);
            self.match_crossed(Side::Sell, timestamp);
        } else if event.is(EXCH_ASK_DEPTH_EVENT) || event.is(EXCH_ASK_DEPTH_SNAPSHOT_EVENT) {
            let (price_tick, _, _, prev_qty, new_qty, _) =
                self.depth.update_ask_depth(event.px, event.qty, timestamp);
            self.on_qty_chg(Side::Sell, price_tick, prev_qty, new_qty, timestamp);
            self.match_crossed(Side::Buy, timestamp);
        } else if event.is(EXCH_BUY_TRADE_EVENT) {
            let price_tick = (event.px / tick_size).round() as i64;
            self.on_trade(Side::Sell, price_tick, event.qty, timestamp);
        } else if event.is(EXCH_SELL_TRADE_EVENT) {
            let price_tick = (event.px / tick_size).round() as i64;
            self.on_trade(Side::Buy, price_tick, event.qty, timestamp);
        }
        Ok(())
    }

    fn process_recv_order(
        &mut self,
        timestamp: i64,
        _wait_resp_order_id: Option<OrderId>,
    ) -> Result<bool, BacktestError> {
        while let Some(mut order) = self.order_e2l.receive(timestamp) {
            let action = OrderAction::from_request(order.req);
            match std::mem::replace(&mut order.req, Status::None) {
                Status::New => self.ack_new(&mut order, timestamp)?,
                Status::Canceled => self.ack_cancel(&mut order, timestamp),
                Status::Replaced => self.ack_modify(&mut order, timestamp)?,
                _ => return Err(BacktestError::InvalidOrderRequest),
            }
            // A filled order has already been reported by its last execution.
            if order.status != Status::Filled {
                self.order_e2l.respond_to(order, action);
            }
        }
        Ok(false)
    }

    fn earliest_recv_order_timestamp(&self) -> i64 {
        self.order_e2l
            .earliest_recv_order_timestamp()
            .unwrap_or(i64::MAX)
    }

    fn earliest_send_order_timestamp(&self) -> i64 {
        self.order_e2l
            .earliest_send_order_timestamp()
            .unwrap_or(i64::MAX)
    }
}

#[cfg(test)]
mod test;
