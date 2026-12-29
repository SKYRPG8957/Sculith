use crate::{
    entity::{EntityBase, player::Player},
    net::ClientPlatform,
};
use sculith_inventory::screen_handler::ScreenHandlerFactory;
use sculith_nbt::{NbtCompound, tag::NbtTag};
use sculith_protocol::{
    bedrock::{client::CUpdateTrade, network_item::item_compound},
    codec::{var_int::VarInt, var_long::VarLong},
    java::client::play::{CMerchantOffers, MerchantOffer},
};

#[derive(Clone, Copy)]
pub(super) enum Merchant {
    Villager { level: i32, xp: i32 },
    Wandering,
}

impl Merchant {
    pub(super) fn send(
        self,
        trader: &(impl EntityBase + ScreenHandlerFactory),
        player: &Player,
        sync_id: u8,
        offers: &[MerchantOffer],
    ) {
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                let (level, xp, leveled) = match self {
                    Self::Villager { level, xp } => (level, xp, true),
                    Self::Wandering => (1, 0, false),
                };
                let packet = CMerchantOffers::new(
                    VarInt(i32::from(sync_id)),
                    offers.to_owned(),
                    VarInt(level),
                    VarInt(xp),
                    leveled,
                    leveled,
                );
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                let packet = self.bedrock_packet(
                    sync_id,
                    trader.get_entity().entity_id,
                    player.entity_id(),
                    ScreenHandlerFactory::get_display_name(trader).to_pretty_console(),
                    offers,
                    !client.uses_26_70_layout(),
                );
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
        }
    }

    fn bedrock_packet(
        self,
        sync_id: u8,
        trader_id: i32,
        player_id: i32,
        display_name: String,
        offers: &[MerchantOffer],
        legacy: bool,
    ) -> CUpdateTrade {
        CUpdateTrade {
            container_id: sync_id,
            r#type: 15,
            size: VarInt(0),
            trader_tier: VarInt(self.tier()),
            entity_unique_id: VarLong(i64::from(trader_id)),
            last_trading_player: VarLong(i64::from(player_id)),
            display_name,
            use_new_trade_screen: true,
            using_economy_trade: true,
            data: self.trade_data(offers, legacy),
        }
    }

    fn tier(self) -> i32 {
        match self {
            Self::Villager { level, .. } => level.saturating_sub(1).clamp(0, 4),
            Self::Wandering => 0,
        }
    }

    fn trade_data(self, offers: &[MerchantOffer], legacy: bool) -> NbtCompound {
        let tier = self.tier();
        let (preview, thresholds): (bool, &[i32]) = match self {
            Self::Villager { level, .. } => (level < 5, &[0, 10, 70, 150, 250]),
            Self::Wandering => (false, &[0]),
        };
        let mut recipes = Vec::with_capacity(offers.len() + usize::from(preview));
        for (index, offer) in offers.iter().enumerate() {
            let base_cost = &offer.base_cost_a.0;
            let mut recipe = NbtCompound::new();
            recipe.put_int("netId", index as i32 + 1);
            recipe.put_int(
                "maxUses",
                if offer.is_out_of_stock() {
                    0
                } else {
                    offer.max_uses
                },
            );
            recipe.put_int("traderExp", offer.xp);
            recipe.put_float("priceMultiplierA", offer.price_multiplier);
            recipe.put_float("priceMultiplierB", 0.0);
            recipe.put_compound(
                "sell",
                item_compound(&offer.output.0, offer.output.0.item_count, legacy)
                    .unwrap_or_default(),
            );
            recipe.put_int("buyCountA", i32::from(base_cost.item_count));
            recipe.put_int(
                "buyCountB",
                offer
                    .cost_b
                    .as_ref()
                    .map_or(0, |cost| i32::from(cost.0.item_count)),
            );
            recipe.put_int("demand", offer.demand);
            recipe.put_int("tier", (index as i32 / 2).min(tier));
            recipe.put_compound(
                "buyA",
                item_compound(base_cost, offer.adjusted_cost_a_count(), legacy).unwrap_or_default(),
            );
            recipe.put_compound(
                "buyB",
                offer.cost_b.as_ref().map_or_else(NbtCompound::new, |cost| {
                    item_compound(&cost.0, cost.0.item_count, legacy).unwrap_or_default()
                }),
            );
            recipe.put_int("uses", offer.uses);
            recipe.put_byte("rewardExp", i8::from(offer.reward_exp));
            recipes.push(NbtTag::Compound(recipe));
        }

        // Bedrock uses this hidden next-tier entry to render the villager XP bar.
        if preview {
            let mut recipe = NbtCompound::new();
            recipe.put_int("maxUses", 0);
            recipe.put_int("traderExp", 0);
            recipe.put_float("priceMultiplierA", 0.0);
            recipe.put_float("priceMultiplierB", 0.0);
            recipe.put_int("buyCountA", 0);
            recipe.put_int("buyCountB", 0);
            recipe.put_int("demand", 0);
            recipe.put_int("tier", 5);
            recipe.put_int("uses", 0);
            recipe.put_byte("rewardExp", 0);
            recipes.push(NbtTag::Compound(recipe));
        }

        let mut data = NbtCompound::new();
        data.put_list("Recipes", recipes);
        data.put_list(
            "TierExpRequirements",
            thresholds
                .iter()
                .copied()
                .enumerate()
                .map(|(tier, xp)| {
                    let mut requirement = NbtCompound::new();
                    requirement.put_int(&tier.to_string(), xp);
                    NbtTag::Compound(requirement)
                })
                .collect(),
        );
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::{data_component_impl::MapIdImpl, item::Item, item_stack::ItemStack};
    use sculith_protocol::{
        codec::item_stack_seralizer::ItemStackSerializer,
        serial::{PacketRead, PacketWrite},
    };
    use std::{
        borrow::Cow,
        io::{Error, Result},
    };

    fn offer() -> MerchantOffer {
        let mut map = ItemStack::new(1, &Item::FILLED_MAP);
        map.set_data_component(MapIdImpl { id: 42 });
        MerchantOffer {
            base_cost_a: ItemStackSerializer(Cow::Owned(ItemStack::new(12, &Item::EMERALD))),
            output: ItemStackSerializer(Cow::Owned(map)),
            cost_b: Some(ItemStackSerializer(Cow::Owned(ItemStack::new(
                1,
                &Item::COMPASS,
            )))),
            reward_exp: true,
            uses: 1,
            max_uses: 12,
            xp: 5,
            special_price: -2,
            price_multiplier: 0.1,
            demand: 3,
        }
    }

    #[test]
    fn bedrock_trade_preserves_map_identity_and_the_adjusted_price() -> Result<()> {
        let offers = [offer()];
        for (merchant, count, tiers) in [
            (Merchant::Villager { level: 2, xp: 10 }, 2, 5),
            (Merchant::Villager { level: 5, xp: 250 }, 1, 5),
            (Merchant::Wandering, 1, 1),
        ] {
            for legacy in [false, true] {
                let mut wire = Vec::new();
                merchant
                    .bedrock_packet(1, 2, 3, "Trader".into(), &offers, legacy)
                    .write(&mut wire)?;
                let mut body = wire.as_slice();
                let decoded = CUpdateTrade::read(&mut body)?;
                assert!(body.is_empty());
                assert_eq!(decoded.trader_tier.0, merchant.tier());
                assert_eq!(decoded.entity_unique_id.0, 2);
                let data = decoded.data;
                assert_eq!(
                    data.get_list("TierExpRequirements").map(<[_]>::len),
                    Some(tiers)
                );
                let recipes = data
                    .get_list("Recipes")
                    .ok_or_else(|| Error::other("missing recipes"))?;
                assert_eq!(recipes.len(), count);
                let recipe = recipes[0]
                    .extract_compound()
                    .ok_or_else(|| Error::other("missing recipe"))?;
                assert_eq!(recipe.get_int("buyCountA"), Some(12));
                assert_eq!(
                    recipe
                        .get_compound("buyA")
                        .and_then(|item| item.get_byte("Count")),
                    Some(13)
                );
                assert_eq!(
                    recipe
                        .get_compound("buyB")
                        .and_then(|item| item.get_string("Name")),
                    Some("minecraft:compass")
                );
                let map = recipe
                    .get_compound("sell")
                    .ok_or_else(|| Error::other("missing map"))?;
                assert_eq!(map.get_string("Name"), Some("minecraft:filled_map"));
                let tag = map
                    .get_compound("tag")
                    .ok_or_else(|| Error::other("missing item tag"))?;
                assert_eq!(tag.get_long("map_uuid"), Some(43));
                assert_eq!(tag.get_int("map_name_index"), Some(43));
                if count == 2 {
                    assert_eq!(
                        recipes[1]
                            .extract_compound()
                            .and_then(|item| item.get_int("tier")),
                        Some(5)
                    );
                }
            }
        }
        assert_eq!(offers[0].base_cost_a.0.item_count, 12);
        Ok(())
    }
}
