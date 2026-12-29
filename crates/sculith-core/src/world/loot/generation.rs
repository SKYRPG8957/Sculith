use crate::world::map::{ExplorerRequest, ExplorerSearches, PendingExplorer};
use sculith_data::data_component_impl::{ItemNameImpl, MapIdImpl};
use sculith_util::math::position::BlockPos;
use std::collections::HashSet;

mod components;
mod enchant;

use super::{
    DynamicLootCondition, DynamicLootEntry, DynamicLootEntryKind, DynamicLootFunction,
    DynamicLootPool, DynamicLootTable, Item, ItemStack, LootCondition, LootContextParameters,
    LootEntry, LootEntryKind, LootFunction, LootFunctionKind, LootNumberProvider, LootPool,
    LootTable, LootTableHandle, RandomGenerator, RandomImpl, Taggable, Xoroshiro, add_stew_effect,
    apply_bonus_formula, check_condition, check_dynamic_condition, get_loot_table, smelt,
};
use sculith_data::data_component::DataComponent;
use sculith_data::data_component_impl::DataComponentImpl;
use sculith_data::effect::StatusEffect;

#[derive(Clone, Copy)]
pub(super) enum Table<'a> {
    Static(&'a LootTable),
    Dynamic(&'a DynamicLootTable),
}

#[derive(Clone, Copy)]
enum Pool<'a> {
    Static(&'a LootPool),
    Dynamic(&'a DynamicLootPool),
}
#[derive(Clone, Copy)]
enum Entries<'a> {
    Static(&'a [LootEntry]),
    Dynamic(&'a [DynamicLootEntry]),
}
#[derive(Clone, Copy)]
enum Entry<'a> {
    Static(&'a LootEntry),
    Dynamic(&'a DynamicLootEntry),
}
#[derive(Clone, Copy)]
enum Functions<'a> {
    Static(&'a [LootFunction]),
    Dynamic(&'a [DynamicLootFunction]),
}
#[derive(Clone, Copy)]
enum Condition<'a> {
    Static(LootCondition),
    Dynamic(&'a DynamicLootCondition),
}

enum Kind<'a> {
    Item(&'a str),
    Dynamic(&'a str),
    Empty,
    Tag(&'a str, bool),
    Alternatives(Entries<'a>),
    Group(Entries<'a>),
    Sequence(Entries<'a>),
    Table(&'a str),
    InlineTable(Table<'a>),
}

impl<'a> Table<'a> {
    fn pools(self) -> impl Iterator<Item = Pool<'a>> {
        let (s, d): (&[_], &[_]) = match self {
            Self::Static(table) => (table.pools, &[]),
            Self::Dynamic(table) => (&[], &table.pools),
        };
        s.iter()
            .map(Pool::Static)
            .chain(d.iter().map(Pool::Dynamic))
    }
    fn functions(self) -> Functions<'a> {
        match self {
            Self::Static(table) => Functions::Static(table.functions),
            Self::Dynamic(table) => Functions::Dynamic(&table.functions),
        }
    }
    const fn identity(self) -> *const () {
        match self {
            Self::Static(table) => std::ptr::from_ref(table).cast(),
            Self::Dynamic(table) => std::ptr::from_ref(table).cast(),
        }
    }
}
impl<'a> Pool<'a> {
    fn entries(self) -> Entries<'a> {
        match self {
            Self::Static(pool) => Entries::Static(pool.entries),
            Self::Dynamic(pool) => Entries::Dynamic(&pool.entries),
        }
    }
    const fn condition(self) -> Condition<'a> {
        match self {
            Self::Static(pool) => Condition::Static(pool.condition),
            Self::Dynamic(pool) => Condition::Dynamic(&pool.condition),
        }
    }
    fn functions(self) -> Functions<'a> {
        match self {
            Self::Static(pool) => Functions::Static(pool.functions),
            Self::Dynamic(pool) => Functions::Dynamic(&pool.functions),
        }
    }
    const fn rolls(self) -> (LootNumberProvider, LootNumberProvider) {
        match self {
            Self::Static(pool) => (pool.rolls, pool.bonus_rolls),
            Self::Dynamic(pool) => (pool.rolls, pool.bonus_rolls),
        }
    }
}
impl<'a> Entries<'a> {
    fn iter(self) -> impl Iterator<Item = Entry<'a>> {
        let (s, d): (&[_], &[_]) = match self {
            Self::Static(entries) => (entries, &[]),
            Self::Dynamic(entries) => (&[], entries),
        };
        s.iter()
            .map(Entry::Static)
            .chain(d.iter().map(Entry::Dynamic))
    }
}
impl<'a> Entry<'a> {
    fn kind(self) -> Kind<'a> {
        match self {
            Self::Static(entry) => match &entry.kind {
                LootEntryKind::Item(name) => Kind::Item(name),
                LootEntryKind::Dynamic(name) => Kind::Dynamic(name),
                LootEntryKind::Empty => Kind::Empty,
                LootEntryKind::Tag { name, expand } => Kind::Tag(name, *expand),
                LootEntryKind::Alternatives(entries) => {
                    Kind::Alternatives(Entries::Static(entries))
                }
                LootEntryKind::Group(children) => Kind::Group(Entries::Static(children)),
                LootEntryKind::Sequence(children) => Kind::Sequence(Entries::Static(children)),
                LootEntryKind::Table(key) => Kind::Table(key),
                LootEntryKind::InlineTable(table) => Kind::InlineTable(Table::Static(table)),
            },
            Self::Dynamic(entry) => match &entry.kind {
                DynamicLootEntryKind::Item(name) => Kind::Item(name),
                DynamicLootEntryKind::Dynamic(name) => Kind::Dynamic(name),
                DynamicLootEntryKind::Empty => Kind::Empty,
                DynamicLootEntryKind::Tag { name, expand } => Kind::Tag(name, *expand),
                DynamicLootEntryKind::Alternatives(entries) => {
                    Kind::Alternatives(Entries::Dynamic(entries))
                }
                DynamicLootEntryKind::Group(children) => Kind::Group(Entries::Dynamic(children)),
                DynamicLootEntryKind::Sequence(children) => {
                    Kind::Sequence(Entries::Dynamic(children))
                }
                DynamicLootEntryKind::Table(key) => Kind::Table(key),
                DynamicLootEntryKind::InlineTable(table) => {
                    Kind::InlineTable(Table::Dynamic(table))
                }
            },
        }
    }
    const fn condition(self) -> Condition<'a> {
        match self {
            Self::Static(entry) => Condition::Static(entry.condition),
            Self::Dynamic(entry) => Condition::Dynamic(&entry.condition),
        }
    }
    fn functions(self) -> Functions<'a> {
        match self {
            Self::Static(entry) => Functions::Static(entry.functions),
            Self::Dynamic(entry) => Functions::Dynamic(&entry.functions),
        }
    }
    fn weight(self, luck: f32) -> i32 {
        let (weight, quality) = match self {
            Self::Static(entry) => (entry.weight, entry.quality),
            Self::Dynamic(entry) => (entry.weight, entry.quality),
        };
        (weight as f32 + quality as f32 * luck).floor().max(0.0) as i32
    }
}
impl<'a> Functions<'a> {
    fn iter(self) -> impl Iterator<Item = (&'a LootFunctionKind, Condition<'a>, Option<&'a str>)> {
        let (s, d): (&[_], &[_]) = match self {
            Self::Static(functions) => (functions, &[]),
            Self::Dynamic(functions) => (&[], functions),
        };
        s.iter()
            .map(|function: &LootFunction| {
                (
                    &function.kind,
                    Condition::Static(function.condition),
                    function.enchantment,
                )
            })
            .chain(d.iter().map(|function: &DynamicLootFunction| {
                (
                    &function.kind,
                    Condition::Dynamic(&function.condition),
                    function.enchantment.as_deref(),
                )
            }))
    }
    const fn is_empty(self) -> bool {
        match self {
            Self::Static(functions) => functions.is_empty(),
            Self::Dynamic(functions) => functions.is_empty(),
        }
    }
}

struct Candidate<'a> {
    entry: Entry<'a>,
    item: Option<&'static Item>,
    parents: Vec<Functions<'a>>,
}
struct Stack {
    item: &'static Item,
    count: i32,
    patch: Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>,
}

impl Stack {
    fn set_item_name(&mut self, name: std::borrow::Cow<'static, str>) {
        self.edit(|item| item.set_data_component(ItemNameImpl { name }));
    }

    fn has_map_id(&mut self) -> bool {
        let mut assigned = false;
        self.edit(|item| assigned = item.get_data_component::<MapIdImpl>().is_some());
        assigned
    }

    fn edit(&mut self, operation: impl FnOnce(&mut ItemStack)) {
        if self.count <= 0 {
            return;
        }
        let mut item = ItemStack::new(1, self.item);
        item.patch = std::mem::take(&mut self.patch);
        operation(&mut item);
        if self.item == &Item::BOOK && item.item == &Item::ENCHANTED_BOOK {
            self.count = 1;
        }
        self.item = item.item;
        self.patch = item.patch;
    }
}

fn roll(
    table: Table<'_>,
    seed: i64,
    params: &LootContextParameters<'_>,
    searches: &mut ExplorerSearches,
) -> (Vec<ItemStack>, Vec<PendingExplorer>) {
    let mut rng = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(seed as u64));
    generate_with_rng(table, &mut rng, params, searches)
}

impl LootTableHandle {
    /// A command may have no recipient, no free slots or a vetoed spawn.
    /// Keep IDs and structure claims provisional until actual delivery.
    pub(crate) fn roll_for_command(
        &self,
        seed: i64,
        params: &LootContextParameters<'_>,
        searches: &mut ExplorerSearches,
    ) -> (Vec<ItemStack>, Vec<PendingExplorer>) {
        roll(self.table(), seed, params, searches)
    }
}

pub(super) fn generate(
    table: Table<'_>,
    seed: i64,
    params: &LootContextParameters<'_>,
) -> Vec<ItemStack> {
    let (items, mut maps) = roll(table, seed, params, &mut ExplorerSearches::default());
    if !maps.is_empty() {
        for item in &items {
            PendingExplorer::publish_for(&mut maps, item);
        }
    }
    items
}

pub(super) fn generate_with_rng(
    table: Table<'_>,
    rng: &mut RandomGenerator,
    params: &LootContextParameters<'_>,
    searches: &mut ExplorerSearches,
) -> (Vec<ItemStack>, Vec<PendingExplorer>) {
    let has_silk_touch = params
        .tool
        .as_ref()
        .is_some_and(|tool| tool.get_enchantment_level(&sculith_data::Enchantment::SILK_TOUCH) > 0);
    let has_shears = params
        .tool
        .as_ref()
        .is_some_and(|tool| tool.item == &Item::SHEARS);
    let mut generator = Generator {
        params,
        rng,
        visited: HashSet::new(),
        maps: Vec::new(),
        searches,
        has_silk_touch,
        has_shears,
    };
    let mut stacks = Vec::new();
    generator.table(table, &[], &mut stacks);
    let mut result = Vec::new();
    let server = params.world.and_then(|world| world.server.upgrade());
    for stack in stacks {
        if server.as_ref().is_some_and(|s| !s.content.item(stack.item)) {
            continue;
        }
        let max_count = i32::from(ItemStack::new(1, stack.item).get_max_stack_size());
        let mut count = stack.count;
        while count > 0 {
            let split = count.min(max_count);
            let mut item_stack = ItemStack::new(split as u8, stack.item);
            item_stack.patch = stack
                .patch
                .iter()
                .map(|(component, value)| {
                    (*component, value.as_ref().map(|value| value.clone_dyn()))
                })
                .collect();
            result.push(item_stack);
            count -= split;
        }
    }
    (result, generator.maps)
}

struct Generator<'a, 'b> {
    maps: Vec<PendingExplorer>,
    searches: &'a mut ExplorerSearches,
    params: &'a LootContextParameters<'b>,
    rng: &'a mut RandomGenerator,
    visited: HashSet<*const ()>,
    has_silk_touch: bool,
    has_shears: bool,
}

fn chain<'a>(functions: Functions<'a>, outer: &[Functions<'a>]) -> Vec<Functions<'a>> {
    let mut chain = Vec::with_capacity(outer.len() + usize::from(!functions.is_empty()));
    if !functions.is_empty() {
        chain.push(functions);
    }
    chain.extend_from_slice(outer);
    chain
}

impl Generator<'_, '_> {
    fn test(&mut self, condition: Condition<'_>) -> bool {
        match condition {
            Condition::Static(condition) => check_condition(
                condition,
                self.has_silk_touch,
                self.has_shears,
                self.params,
                self.rng,
            ),
            Condition::Dynamic(condition) => check_dynamic_condition(
                condition,
                self.has_silk_touch,
                self.has_shears,
                self.params,
                self.rng,
            ),
        }
    }
    fn number_int(&mut self, provider: LootNumberProvider) -> i32 {
        match provider {
            LootNumberProvider::Constant(value) => value as i32,
            LootNumberProvider::Uniform { min, max } => {
                super::between(self.rng, min as i32, max as i32)
            }
            LootNumberProvider::Binomial { n, probability } => {
                (0..n).filter(|_| self.rng.next_f32() < probability).count() as i32
            }
        }
    }
    fn number_float(&mut self, provider: LootNumberProvider) -> f32 {
        match provider {
            LootNumberProvider::Constant(value) => value as f32,
            LootNumberProvider::Uniform { min, max } => {
                let (min, max) = (min as f32, max as f32);
                if min >= max {
                    min
                } else {
                    min + self.rng.next_f32() * (max - min)
                }
            }
            LootNumberProvider::Binomial { .. } => self.number_int(provider) as f32,
        }
    }
    fn table(&mut self, table: Table<'_>, outer: &[Functions<'_>], output: &mut Vec<Stack>) {
        let identity = table.identity();
        if !self.visited.insert(identity) {
            tracing::warn!("Detected recursive loot table");
            return;
        }
        let chain = chain(table.functions(), outer);
        for pool in table.pools() {
            self.pool(pool, &chain, output);
        }
        self.visited.remove(&identity);
    }
    fn pool(&mut self, pool: Pool<'_>, outer: &[Functions<'_>], output: &mut Vec<Stack>) {
        if !self.test(pool.condition()) {
            return;
        }
        let functions = chain(pool.functions(), outer);
        let (rolls, bonus) = pool.rolls();
        let rolls = self
            .number_int(rolls)
            .saturating_add((self.number_float(bonus) * self.params.luck).floor() as i32);
        for _ in 0..rolls {
            let mut candidates = Vec::new();
            for entry in pool.entries().iter() {
                self.expand(entry, &mut Vec::new(), &mut candidates);
            }
            candidates.retain(|candidate| candidate.entry.weight(self.params.luck) > 0);
            let Some(total) = candidates.iter().try_fold(0i32, |sum, candidate| {
                sum.checked_add(candidate.entry.weight(self.params.luck))
            }) else {
                tracing::warn!("Loot pool weights overflow");
                continue;
            };
            if candidates.is_empty() || total <= 0 {
                continue;
            }
            let selected = if candidates.len() == 1 {
                0
            } else {
                let mut pick = self.rng.next_bounded_i32(total);
                let Some(index) = candidates.iter().position(|candidate| {
                    pick -= candidate.entry.weight(self.params.luck);
                    pick < 0
                }) else {
                    continue;
                };
                index
            };
            let candidate = &candidates[selected];
            let mut entry_functions = chain(candidate.entry.functions(), &[]);
            entry_functions.extend(candidate.parents.iter().rev().copied());
            entry_functions.extend_from_slice(&functions);
            self.create(candidate, &entry_functions, output);
        }
    }
    fn expand<'a>(
        &mut self,
        entry: Entry<'a>,
        parents: &mut Vec<Functions<'a>>,
        output: &mut Vec<Candidate<'a>>,
    ) -> bool {
        if !self.test(entry.condition()) {
            return false;
        }
        if let Kind::Alternatives(children) | Kind::Group(children) | Kind::Sequence(children) =
            entry.kind()
        {
            let has_functions = !entry.functions().is_empty();
            if has_functions {
                parents.push(entry.functions());
            }
            let result = match entry.kind() {
                Kind::Alternatives(_) => children
                    .iter()
                    .any(|child| self.expand(child, parents, output)),
                Kind::Sequence(_) => children
                    .iter()
                    .all(|child| self.expand(child, parents, output)),
                Kind::Group(_) => {
                    let mut children = children.iter();
                    match (children.next(), children.next()) {
                        (None, _) => true,
                        (Some(first), None) => self.expand(first, parents, output),
                        (Some(first), Some(second)) => {
                            self.expand(first, parents, output);
                            self.expand(second, parents, output);
                            for child in children {
                                self.expand(child, parents, output);
                            }
                            true
                        }
                    }
                }
                _ => false,
            };
            if has_functions {
                parents.pop();
            }
            return result;
        }
        if let Kind::Tag(name, true) = entry.kind() {
            for name in Item::get_tag_values(name).unwrap_or_default() {
                if let Some(item) = Item::from_registry_key(name.trim_start_matches("minecraft:")) {
                    output.push(Candidate {
                        entry,
                        item: Some(item),
                        parents: parents.clone(),
                    });
                }
            }
        } else {
            output.push(Candidate {
                entry,
                item: None,
                parents: parents.clone(),
            });
        }
        true
    }
    fn create(
        &mut self,
        candidate: &Candidate<'_>,
        functions: &[Functions<'_>],
        output: &mut Vec<Stack>,
    ) {
        if let Some(item) = candidate.item {
            self.emit(
                Stack {
                    item,
                    count: 1,
                    patch: Vec::new(),
                },
                functions,
                output,
            );
            return;
        }
        match candidate.entry.kind() {
            Kind::Item(name) => {
                if let Some(item) = Item::from_registry_key(name.trim_start_matches("minecraft:")) {
                    self.emit(
                        Stack {
                            item,
                            count: 1,
                            patch: Vec::new(),
                        },
                        functions,
                        output,
                    );
                }
            }
            Kind::Dynamic(name) => {
                if matches!(name, "minecraft:sherds" | "sherds")
                    && let Some(world) = self.params.world
                    && let Some(pos) = self.params.position
                    && let Some(entity) =
                        world.get_block_entity(&sculith_util::math::position::BlockPos::floored_v(
                            pos,
                        ))
                    && let Some(pot) = entity
                        .as_any()
                        .downcast_ref::<crate::block::entities::decorated_pot::DecoratedPotBlockEntity>()
                {
                    let decorations = pot.get_decorations();
                    for side in [
                        decorations.left,
                        decorations.back,
                        decorations.front,
                        decorations.right,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        self.emit(
                            Stack {
                                item: side.item,
                                count: i32::from(side.item_count),
                                patch: side.patch,
                            },
                            functions,
                            output,
                        );
                    }
                }
            }
            Kind::Tag(name, _) => {
                for name in Item::get_tag_values(name).unwrap_or_default() {
                    if let Some(item) =
                        Item::from_registry_key(name.trim_start_matches("minecraft:"))
                    {
                        self.emit(
                            Stack {
                                item,
                                count: 1,
                                patch: Vec::new(),
                            },
                            functions,
                            output,
                        );
                    }
                }
            }
            Kind::Table(key) => {
                let handle = self
                    .params
                    .world
                    .map_or_else(|| get_loot_table(key), |world| world.get_loot_table(key));
                if let Some(handle) = handle {
                    match &handle {
                        LootTableHandle::Static(table) => {
                            self.table(Table::Static(table), functions, output);
                        }
                        LootTableHandle::Dynamic(table) => {
                            self.table(Table::Dynamic(table), functions, output);
                        }
                    }
                } else {
                    tracing::warn!("Unknown loot table {key}");
                }
            }
            Kind::InlineTable(table) => self.table(table, functions, output),
            Kind::Empty | Kind::Alternatives(_) | Kind::Group(_) | Kind::Sequence(_) => {}
        }
    }
    fn roll_stew(
        &mut self,
        stack: &mut Stack,
        effects: &[sculith_util::loot_table::LootStewEffect],
    ) {
        if stack.item != &Item::SUSPICIOUS_STEW || effects.is_empty() {
            return;
        }
        let entry = &effects[self.rng.next_bounded_i32(effects.len() as i32) as usize];
        let duration = self.number_int(entry.duration);
        let Some(effect) = StatusEffect::from_minecraft_name(&entry.effect) else {
            return;
        };
        stack.edit(|item| add_stew_effect(item, effect, duration));
    }

    fn explore(&mut self, stack: &mut Stack, kind: &LootFunctionKind) {
        let LootFunctionKind::ExplorationMap {
            destination,
            decoration,
            zoom,
            search_radius,
            skip_existing_chunks,
        } = kind
        else {
            return;
        };
        let (Some(world), Some(pos)) = (self.params.world, self.params.position) else {
            return;
        };
        let request = ExplorerRequest {
            destination,
            decoration,
            zoom: *zoom,
            search_radius: *search_radius,
            skip_existing: *skip_existing_chunks,
        };
        if stack.count > 0
            && let Some(map) =
                PendingExplorer::prepare(self.searches, world, BlockPos::floored_v(pos), &request)
        {
            stack.edit(|item| map.attach(item));
            self.maps.push(map);
        }
    }

    fn increase_enchanted_count(
        &mut self,
        stack: &mut Stack,
        enchantment: Option<&str>,
        count: LootNumberProvider,
        limit: i32,
    ) {
        let level = enchantment.map_or(0, |name| {
            super::attacker_enchantment_level(self.params, name)
        });
        if level > 0 {
            let addition =
                (f64::from(level as f32 * self.number_float(count)) + 0.5).floor() as i32;
            stack.count = stack.count.max(0).saturating_add(addition);
            if limit > 0 {
                stack.count = stack.count.min(limit);
            }
        }
    }

    fn emit(&mut self, mut stack: Stack, functions: &[Functions<'_>], output: &mut Vec<Stack>) {
        for functions in functions {
            for (kind, condition, enchantment) in functions.iter() {
                if !self.test(condition) {
                    continue;
                }
                match kind {
                    LootFunctionKind::SetItemName(name) => stack.set_item_name(name.clone()),
                    LootFunctionKind::ExplorationMap { .. } => self.explore(&mut stack, kind),
                    LootFunctionKind::DiscardIfNoMapId if !stack.has_map_id() => return,
                    LootFunctionKind::DiscardIfNoMapId => {}
                    LootFunctionKind::EnchantWithLevels { levels, options } => {
                        let level = self.number_int(*levels);
                        enchant::with_levels(&mut stack, self.rng, options, level);
                    }
                    LootFunctionKind::EnchantRandomly {
                        options,
                        only_compatible,
                    } => {
                        enchant::randomly(&mut stack, self.rng, options, *only_compatible);
                    }
                    LootFunctionKind::SetEnchantments { levels, add } => {
                        let values = levels.iter().filter_map(|(name, level)| {
                            let enchantment = sculith_data::Enchantment::from_name(name)?;
                            Some((enchantment, self.number_int(*level)))
                        });
                        enchant::set(&mut stack, values, *add);
                    }
                    LootFunctionKind::ItemModifier(modifier) => {
                        stack.edit(|item| self.apply_modifier(item, modifier));
                    }
                    LootFunctionKind::SetCount { count, add } => {
                        let count = self.number_int(*count);
                        stack.count = if *add {
                            stack.count.max(0).saturating_add(count)
                        } else {
                            count
                        };
                    }
                    LootFunctionKind::ApplyBonus(formula) => {
                        if self.params.tool.is_none() {
                            continue;
                        }
                        stack.count = apply_bonus_formula(
                            stack.count.max(0),
                            *formula,
                            enchantment
                                .map_or(0, |name| super::tool_enchantment_level(self.params, name)),
                            self.rng,
                        );
                    }
                    LootFunctionKind::EnchantedCountIncrease { count, limit } => {
                        self.increase_enchanted_count(&mut stack, enchantment, *count, *limit);
                    }
                    LootFunctionKind::LimitCount { min, max } => {
                        let count = stack.count.max(0);
                        let min = min.map(|value| self.number_int(value));
                        let max = max.map(|value| self.number_int(value));
                        stack.count = match (min, max) {
                            (Some(min), _) if count < min => min,
                            (_, Some(max)) => count.min(max),
                            _ => count,
                        };
                    }
                    LootFunctionKind::ExplosionDecay => {
                        if let Some(radius) = self.params.explosion_radius
                            && radius > 1.0
                        {
                            stack.count = (0..stack.count.max(0))
                                .filter(|_| self.rng.next_f32() <= 1.0 / radius)
                                .count() as i32;
                        }
                    }
                    LootFunctionKind::FurnaceSmelt => {
                        if stack.count <= 0 {
                            continue;
                        }
                        let (item, count) = smelt(stack.item, stack.count);
                        stack.item = item;
                        stack.count = count;
                    }
                    LootFunctionKind::SetStewEffect(effects) => {
                        self.roll_stew(&mut stack, effects);
                    }
                }
            }
        }
        output.push(stack);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::{
        data_component_impl::MapDecorationsImpl, map_decoration::MapDecorationType,
    };
    use sculith_nbt::compound::NbtCompound;

    #[test]
    fn generated_camp_names_survive_map_components_and_save() -> Result<(), &'static str> {
        let Some(LootTableHandle::Static(table)) =
            get_loot_table("chests/abandoned_camp_common_chest")
        else {
            return Err("missing generated camp table");
        };
        let mut pool = DynamicLootPool::from(*table.pools.last().ok_or("no camp map pool")?);
        let entries = std::mem::take(&mut pool.entries);
        assert_eq!(entries.len(), 8);
        let mut names = HashSet::new();
        for mut entry in entries {
            // Exercise each generated name without a terrain search. Adding the
            // shared marker and ID afterwards must not erase the variant.
            entry.condition = DynamicLootCondition::None;
            entry.functions.truncate(1);
            let table = DynamicLootTable {
                pools: vec![DynamicLootPool {
                    entries: vec![entry],
                    ..pool.clone()
                }],
                functions: Vec::new(),
            };
            let mut drops = generate(Table::Dynamic(&table), 7, &LootContextParameters::default());
            let [item] = drops.as_mut_slice() else {
                return Err("expected one camp map");
            };
            assert_eq!(item.item.id, Item::ABANDONED_CAMP_MAP.id);
            item.set_data_component(MapIdImpl { id: 5 });
            item.set_data_component(MapDecorationsImpl::target(
                &MapDecorationType::ABANDONED_CAMP,
                224,
                80,
            ));
            let mut saved = NbtCompound::new();
            item.write_item_stack(&mut saved);
            let restored = ItemStack::read_item_stack(&saved).ok_or("invalid saved map")?;
            assert!(item.are_equal(&restored));
            assert!(restored.get_custom_name().is_none());
            let name = restored
                .get_data_component::<ItemNameImpl>()
                .ok_or("missing item name")?;
            assert!(name.name.starts_with("filled_map.") && name.name.ends_with("_camp_map"));
            assert!(names.insert(name.name.clone()));
        }
        Ok(())
    }
}
