//! A transient terrain read must not turn a partial trade roll into permanent stock.
use super::{PendingExplorer, VillagerData, VillagerEntity, VillagerProfession};
use crate::entity::{EntityBase, player::Player};
use sculith_inventory::{
    player::player_inventory::PlayerInventory,
    screen_handler::{InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler},
};
use sculith_protocol::java::client::play::MerchantOffer;
use sculith_util::text::TextComponent;
use std::sync::{Arc, Mutex, PoisonError, atomic::Ordering};

pub(super) const PENDING_TRADE_LEVEL: &str = "sculith:pending_trade_level";

#[derive(Default)]
pub(super) struct TradeBatch {
    pub(super) offers: Vec<MerchantOffer>,
    pub(super) maps: Vec<(usize, PendingExplorer)>,
}

// Only this short-lived factory owns the provisional maps. Neither an inventory
// open hook nor terrain generation runs with the villager's offers locked.
struct StagedTrades<'a> {
    villager: &'a VillagerEntity,
    data: VillagerData,
    first: i32,
    batch: Mutex<TradeBatch>,
}

impl Drop for StagedTrades<'_> {
    fn drop(&mut self) {
        // Release unpublished targets before another player can roll them.
        self.batch
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .maps
            .clear();
        self.villager
            .preparing_trades
            .store(false, Ordering::Release);
    }
}

impl StagedTrades<'_> {
    fn commit(&self, replace: bool) -> bool {
        let trader = self.villager;
        let mut offers = trader.offers.lock().unwrap_or_else(PoisonError::into_inner);
        if trader.pending_trade_level.load(Ordering::Relaxed) != self.first
            || *trader
                .villager_data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                != self.data
            || trader.get_entity().is_removed()
        {
            return false;
        }
        let mut batch =
            std::mem::take(&mut *self.batch.lock().unwrap_or_else(PoisonError::into_inner));
        for (index, mut map) in batch.maps {
            PendingExplorer::publish_for(
                std::slice::from_mut(&mut map),
                &batch.offers[index].output.0,
            );
        }
        if replace {
            offers.clear();
        }
        offers.append(&mut batch.offers);
        trader.pending_trade_level.store(0, Ordering::Relaxed);
        true
    }
}

impl ScreenHandlerFactory for StagedTrades<'_> {
    fn get_display_name(&self) -> TextComponent {
        ScreenHandlerFactory::get_display_name(self.villager)
    }

    fn create_screen_handler(
        &self,
        sync_id: u8,
        inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        // Player::open_handled_screen runs the cancellable open event first.
        if !self
            .villager
            .get_entity()
            .get_server()?
            .content
            .villager_trading
            || self.villager.is_trading.load(Ordering::Acquire)
            || !self.commit(false)
        {
            return None;
        }
        self.villager
            .create_screen_handler(sync_id, inventory, player)
    }
}

impl VillagerEntity {
    // The caller holds the offers lock. Promotions form a contiguous sequence,
    // even if one quick move crosses several levels before the next AI tick.
    pub(super) fn queue_trade_level(&self, level: i32) {
        if self.pending_trade_level.load(Ordering::Relaxed) == 0 {
            self.pending_trade_level.store(level, Ordering::Relaxed);
        }
    }

    fn prepare_pending_trades(&self, allow_search: bool) -> Option<StagedTrades<'_>> {
        let (data, first) = {
            let _offers = self.offers.lock().unwrap_or_else(PoisonError::into_inner);
            let first = self.pending_trade_level.load(Ordering::Relaxed);
            if first == 0 {
                return None;
            }
            let data = *self
                .villager_data
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !(1..=5).contains(&data.level.0)
                || !(1..=data.level.0).contains(&first)
                || self.preparing_trades.swap(true, Ordering::AcqRel)
            {
                return None;
            }
            (data, first)
        };
        let mut staged = StagedTrades {
            villager: self,
            data,
            first,
            batch: Mutex::default(),
        };
        let batch = staged
            .batch
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for level in first..=data.level.0 {
            if !self.roll_trade_level(data, level, allow_search, batch) {
                return None;
            }
        }
        Some(staged)
    }

    pub(super) fn finish_pending_trades(&self, allow_search: bool) {
        if self.pending_trade_level.load(Ordering::Relaxed) != 0
            && let Some(staged) = self.prepare_pending_trades(allow_search)
        {
            staged.commit(false);
        }
    }

    pub(super) fn open_after_trade_roll(&self, player: &Arc<Player>) -> Option<u8> {
        let has_offers = {
            let offers = self.offers.lock().unwrap_or_else(PoisonError::into_inner);
            if offers.is_empty() {
                let data = *self
                    .villager_data
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if !matches!(
                    data.profession_enum(),
                    VillagerProfession::None | VillagerProfession::Nitwit
                ) && (1..=5).contains(&data.level.0)
                {
                    self.queue_trade_level(data.level.0);
                }
            }
            !offers.is_empty()
        };
        let staged = self.prepare_pending_trades(true);
        if !has_offers
            && staged.as_ref().is_none_or(|roll| {
                roll.batch
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .offers
                    .is_empty()
            })
        {
            self.set_unhappy();
            return None;
        }
        match staged {
            Some(roll) => player.open_handled_screen(&roll, None),
            None if self.preparing_trades.load(Ordering::Acquire) => None,
            None => player.open_handled_screen(self, None),
        }
    }

    pub fn add_trades(&self, profession: VillagerProfession, level: i32) {
        self.roll_requested_level(profession, level, false);
    }

    pub fn generate_trades(&self, profession: VillagerProfession, level: i32) {
        self.roll_requested_level(profession, level, true);
    }

    fn roll_requested_level(&self, profession: VillagerProfession, level: i32, replace: bool) {
        let replace = {
            let _offers = self.offers.lock().unwrap_or_else(PoisonError::into_inner);
            let data = *self
                .villager_data
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if data.profession_enum() != profession
                || data.level.0 != level
                || !(1..=5).contains(&level)
            {
                return;
            }
            // An outstanding promotion must append even when retried through
            // the public whole-stock generation entry point.
            let retry = self.pending_trade_level.load(Ordering::Relaxed) != 0;
            self.queue_trade_level(level);
            replace && !retry
        };
        if let Some(staged) = self.prepare_pending_trades(true) {
            staged.commit(replace && staged.first == level);
        }
    }
}
