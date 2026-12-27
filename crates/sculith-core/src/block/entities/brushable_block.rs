use super::{
    BlockEntity,
    bedrock::{BedrockBlockActorBuilder, bedrock_item_name},
};
use sculith_data::{BlockId, BlockStateId, item_stack::ItemStack};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use std::sync::{
    Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};

pub struct BrushableBlockBlockEntity {
    pub position: BlockPos,
    pub item: Mutex<Option<ItemStack>>,
    pub hits: Mutex<i32>,
    pub hit_direction: Mutex<Option<u8>>,
    pub loot_table: Mutex<Option<String>>,
    pub loot_table_seed: Mutex<i64>,
    // The clock lock also serializes snapshots with commits. Never hold it through a hook.
    clock: Mutex<BrushClock>,
    busy: AtomicBool,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct BrushClock {
    pub cooldown_until: i64,
    pub reset_at: i64,
}

#[derive(Clone)]
pub(crate) struct BrushProgress {
    pub hits: i32,
    pub direction: Option<u8>,
    pub clock: BrushClock,
    pub item: Option<ItemStack>,
    pub table: Option<String>,
    pub seed: i64,
}

pub(crate) struct BrushPermit<'a>(&'a AtomicBool);

impl Drop for BrushPermit<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl BrushableBlockBlockEntity {
    pub const ID: &'static str = "minecraft:brushable_block";
    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            item: Mutex::new(None),
            hits: Mutex::new(0),
            hit_direction: Mutex::new(None),
            loot_table: Mutex::new(None),
            loot_table_seed: Mutex::new(0),
            clock: Mutex::new(BrushClock {
                cooldown_until: 0,
                reset_at: 0,
            }),
            busy: AtomicBool::new(false),
        }
    }

    // ItemSpawnEvent may synchronously cause a second use or a scheduled tick.
    pub(crate) fn reserve(&self) -> Option<BrushPermit<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| BrushPermit(&self.busy))
    }

    pub(crate) fn progress(&self) -> BrushProgress {
        let clock = self.clock.lock().unwrap_or_else(PoisonError::into_inner);
        let hits = (*self.hits.lock().unwrap_or_else(PoisonError::into_inner)).clamp(0, 9);
        let direction = *self
            .hit_direction
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let table = self
            .loot_table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let seed = *self
            .loot_table_seed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let item = self
            .item
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        BrushProgress {
            hits,
            direction,
            clock: *clock,
            item,
            table,
            seed,
        }
    }

    // Native callbacks can edit a live actor without replacing its Arc.
    pub(crate) fn still_matches(&self, original: &BrushProgress) -> bool {
        let current = self.progress();
        current.hits == original.hits
            && current.direction == original.direction
            && current.table == original.table
            && current.seed == original.seed
            && match (&current.item, &original.item) {
                (None, None) => true,
                (Some(a), Some(b)) => a.uid == b.uid && a.are_equal(b),
                _ => false,
            }
    }

    pub(crate) fn commit(&self, next: BrushProgress) {
        let mut clock = self.clock.lock().unwrap_or_else(PoisonError::into_inner);
        *self.hits.lock().unwrap_or_else(PoisonError::into_inner) = next.hits;
        *self
            .hit_direction
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next.direction;
        *self
            .loot_table
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next.table;
        *self
            .loot_table_seed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next.seed;
        *self.item.lock().unwrap_or_else(PoisonError::into_inner) = next.item;
        *clock = next.clock;
    }

    /// The Java initial chunk must expose only the same tags as a live actor update.
    pub(crate) fn public_nbt(saved: &NbtCompound) -> NbtCompound {
        let mut result = NbtCompound::new();
        if saved.get_int("hits").is_some_and(|count| count > 0)
            && saved.get_string("LootTable").is_none()
        {
            if let Some(stack) = saved.get_compound("item") {
                result.put_compound("item", stack.clone());
            }
            if let Some(face) = saved
                .get_byte("hit_direction")
                .filter(|dir| (0..6).contains(dir))
            {
                result.put_byte("hit_direction", face);
            }
        }
        result
    }
}

impl BlockEntity for BrushableBlockBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }
    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self {
        let actor = Self::new(position);
        let hits = nbt.get_int("hits").unwrap_or(0).clamp(0, 9);
        let direction = nbt
            .get_byte("hit_direction")
            .or_else(|| nbt.get_byte("direction"))
            .filter(|face| hits > 0 && (0..6).contains(face))
            .map(i8::cast_unsigned);
        actor.commit(BrushProgress {
            hits,
            direction,
            table: nbt.get_string("LootTable").map(str::to_owned),
            seed: nbt.get_long("LootTableSeed").unwrap_or(0),
            item: nbt
                .get_compound("item")
                .and_then(ItemStack::read_item_stack)
                .filter(|stack| !stack.is_empty()),
            clock: BrushClock {
                cooldown_until: nbt.get_long("SculithBrushCooldown").unwrap_or(0),
                reset_at: nbt.get_long("SculithBrushReset").unwrap_or(0),
            },
        });
        actor
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let progress = self.progress();
        if let Some(table) = progress.table {
            nbt.put_string("LootTable", table);
            if progress.seed != 0 {
                nbt.put_long("LootTableSeed", progress.seed);
            }
        } else if let Some(item) = progress.item {
            let mut stack = NbtCompound::new();
            item.write_item_stack(&mut stack);
            nbt.put_compound("item", stack);
        }
        if progress.hits > 0 {
            nbt.put_int("hits", progress.hits);
            nbt.put_long("SculithBrushCooldown", progress.clock.cooldown_until);
            nbt.put_long("SculithBrushReset", progress.clock.reset_at);
            if let Some(face) = progress.direction {
                nbt.put_byte("hit_direction", face.cast_signed());
            }
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut saved = NbtCompound::new();
        self.write_nbt(&mut saved);
        Some(Self::public_nbt(&saved))
    }

    fn bedrock_block_actor_data(&self, state_id: BlockStateId) -> Option<NbtCompound> {
        let kind = match state_id.to_block().id {
            BlockId::SUSPICIOUS_SAND => "minecraft:suspicious_sand",
            BlockId::SUSPICIOUS_GRAVEL => "minecraft:suspicious_gravel",
            _ => return None,
        };
        let progress = self.progress();
        let mut builder = BedrockBlockActorBuilder::new("BrushableBlock", self.position)
            .put_int("BlockEntityVersion", 0)
            .put_string("type", kind)
            .put_int("brush_count", progress.hits)
            .put_byte(
                "brush_direction",
                progress.direction.unwrap_or(6).cast_signed(),
            );
        if progress.hits > 0
            && progress.table.is_none()
            && let Some(item) = progress.item
        {
            let mut stack = NbtCompound::new();
            stack.put_string("Name", bedrock_item_name(item.item.registry_key));
            stack.put_byte("Count", item.item_count.cast_signed());
            stack.put_short("Damage", 0);
            builder = builder.put_compound("item", stack);
        }
        Some(builder.finish())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
