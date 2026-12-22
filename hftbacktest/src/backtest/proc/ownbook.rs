use std::collections::HashMap;

use crate::types::{Order, OrderId, Side};

const NIL: u32 = u32::MAX;

struct Slot {
    /// `None` if the slot is free.
    order: Option<Order>,
    prev: u32,
    next: u32,
}

struct Level {
    price_tick: i64,
    head: u32,
    tail: u32,
}

/// The user's resting orders in price-time priority.
///
/// Orders live in a slab and are chained within their price level, so the priority is deterministic
/// and iterating a level follows indices instead of hashing order IDs. Levels are kept sorted with
/// the best price last, because levels come and go mostly near the best price.
#[derive(Default)]
pub(super) struct OwnBook {
    slots: Vec<Slot>,
    free: Vec<u32>,
    index: HashMap<OrderId, u32>,
    bids: Vec<Level>,
    asks: Vec<Level>,
}

impl OwnBook {
    fn levels(&self, side: Side) -> &Vec<Level> {
        if side == Side::Buy {
            &self.bids
        } else {
            &self.asks
        }
    }

    fn levels_mut(&mut self, side: Side) -> &mut Vec<Level> {
        if side == Side::Buy {
            &mut self.bids
        } else {
            &mut self.asks
        }
    }

    fn find_level(&self, side: Side, price_tick: i64) -> Result<usize, usize> {
        if side == Side::Buy {
            self.bids
                .binary_search_by(|level| level.price_tick.cmp(&price_tick))
        } else {
            self.asks
                .binary_search_by(|level| price_tick.cmp(&level.price_tick))
        }
    }

    pub fn contains(&self, order_id: OrderId) -> bool {
        self.index.contains_key(&order_id)
    }

    /// Returns the best price among the resting orders of the side.
    pub fn best_tick(&self, side: Side) -> Option<i64> {
        self.levels(side).last().map(|level| level.price_tick)
    }

    /// Returns the slot of the oldest order at the best price of the side.
    pub fn best_slot(&self, side: Side) -> Option<u32> {
        self.levels(side).last().map(|level| level.head)
    }

    /// Returns the slot of the oldest order at the price.
    pub fn first_at(&self, side: Side, price_tick: i64) -> Option<u32> {
        self.find_level(side, price_tick)
            .ok()
            .map(|i| self.levels(side)[i].head)
    }

    /// Returns the slot of the order that has the next priority at the same price.
    pub fn next(&self, slot: u32) -> Option<u32> {
        let next = self.slots[slot as usize].next;
        (next != NIL).then_some(next)
    }

    pub fn get_mut(&mut self, slot: u32) -> &mut Order {
        self.slots[slot as usize].order.as_mut().unwrap()
    }

    pub fn find_mut(&mut self, order_id: OrderId) -> Option<&mut Order> {
        let slot = *self.index.get(&order_id)?;
        Some(self.get_mut(slot))
    }

    /// Adds the order behind the others at the same price.
    pub fn insert(&mut self, order: Order) {
        let (order_id, side, price_tick) = (order.order_id, order.side, order.price_tick);
        let slot = match self.free.pop() {
            Some(slot) => slot,
            None => {
                self.slots.push(Slot {
                    order: None,
                    prev: NIL,
                    next: NIL,
                });
                (self.slots.len() - 1) as u32
            }
        };
        let prev = match self.find_level(side, price_tick) {
            Ok(i) => {
                let level = &mut self.levels_mut(side)[i];
                let prev = level.tail;
                level.tail = slot;
                self.slots[prev as usize].next = slot;
                prev
            }
            Err(i) => {
                self.levels_mut(side).insert(
                    i,
                    Level {
                        price_tick,
                        head: slot,
                        tail: slot,
                    },
                );
                NIL
            }
        };
        self.slots[slot as usize] = Slot {
            order: Some(order),
            prev,
            next: NIL,
        };
        self.index.insert(order_id, slot);
    }

    pub fn remove(&mut self, order_id: OrderId) -> Option<Order> {
        let slot = self.index.remove(&order_id)?;
        let Slot { order, prev, next } = std::mem::replace(
            &mut self.slots[slot as usize],
            Slot {
                order: None,
                prev: NIL,
                next: NIL,
            },
        );
        self.free.push(slot);
        let order = order.unwrap();

        if prev != NIL {
            self.slots[prev as usize].next = next;
        }
        if next != NIL {
            self.slots[next as usize].prev = prev;
        }
        if prev == NIL || next == NIL {
            let i = self.find_level(order.side, order.price_tick).unwrap();
            let levels = self.levels_mut(order.side);
            match (prev, next) {
                (NIL, NIL) => {
                    levels.remove(i);
                }
                (NIL, next) => levels[i].head = next,
                (prev, _) => levels[i].tail = prev,
            }
        }
        Some(order)
    }
}

#[cfg(test)]
mod test {
    use super::OwnBook;
    use crate::types::{OrdType, Order, OrderId, Side, TimeInForce};

    fn order(order_id: OrderId, side: Side, price_tick: i64) -> Order {
        Order::new(
            order_id,
            price_tick,
            1.0,
            1.0,
            side,
            OrdType::Limit,
            TimeInForce::GTC,
        )
    }

    fn ids_at(book: &mut OwnBook, side: Side, price_tick: i64) -> Vec<OrderId> {
        let mut ids = vec![];
        let mut cur = book.first_at(side, price_tick);
        while let Some(slot) = cur {
            ids.push(book.get_mut(slot).order_id);
            cur = book.next(slot);
        }
        ids
    }

    #[test]
    fn keeps_price_time_priority() {
        let mut book = OwnBook::default();
        for (id, tick) in [(1, 10), (2, 12), (3, 11), (4, 12), (5, 12)] {
            book.insert(order(id, Side::Buy, tick));
            book.insert(order(id + 10, Side::Sell, tick + 10));
        }
        assert_eq!(book.best_tick(Side::Buy), Some(12));
        assert_eq!(book.best_tick(Side::Sell), Some(20));
        assert_eq!(ids_at(&mut book, Side::Buy, 12), [2, 4, 5]);
        assert_eq!(ids_at(&mut book, Side::Sell, 22), [12, 14, 15]);

        // Removes from the middle, the front, and the back.
        assert!(book.remove(4).is_some());
        assert_eq!(ids_at(&mut book, Side::Buy, 12), [2, 5]);
        book.insert(order(6, Side::Buy, 12));
        assert!(book.remove(2).is_some());
        assert_eq!(ids_at(&mut book, Side::Buy, 12), [5, 6]);
        assert!(book.remove(6).is_some());
        book.insert(order(7, Side::Buy, 12));
        assert_eq!(ids_at(&mut book, Side::Buy, 12), [5, 7]);

        // The next level becomes the best once the level is empty.
        book.remove(5);
        book.remove(7);
        assert_eq!(book.best_tick(Side::Buy), Some(11));
        assert_eq!(book.first_at(Side::Buy, 12), None);

        assert!(book.remove(7).is_none());
        assert!(!book.contains(7));
        assert!(book.contains(3));
        assert_eq!(book.find_mut(3).unwrap().price_tick, 11);
        // Freed slots are reused.
        assert_eq!(book.slots.len(), 10);
    }
}
