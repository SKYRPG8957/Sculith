use sculith_data::{
    item::Item,
    item_stack::ItemStack,
    recipes::{CookingRecipe, CookingRecipeKind},
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::codec::recipe::{
    DynamicRecipe, OwnedCookingRecipe, OwnedCookingRecipeType, OwnedRecipeIngredient,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
};

/// A preview never acquires a Bedrock stack ID. Only a successful insertion
/// creates an inventory stack with a fresh ID.
#[doc(hidden)]
#[must_use]
pub fn checked_cooking_output(
    recipe: &CookingRecipe,
    output: &ItemStack,
    max_count: u8,
) -> Option<ItemStack> {
    let item = sculith_data::item::Item::from_registry_key(recipe.result.id)?;
    let mut result = ItemStack::static_new_java(recipe.result.count, item);
    for (component, value) in recipe.result.components {
        result.patch.push((*component, Some(value.clone_dyn())));
    }
    fits_output(&result, output, max_count).then_some(result)
}

fn fits_output(result: &ItemStack, output: &ItemStack, max_count: u8) -> bool {
    if result.is_empty() || (!output.is_empty() && !output.are_items_and_components_equal(result)) {
        return false;
    }
    let used = if output.is_empty() {
        0
    } else {
        output.item_count
    };
    let capacity = max_count.min(result.get_max_stack_size());
    result.item_count <= capacity.saturating_sub(used)
}

// Bedrock persists furnace XP as a signed short. Do not consume an ingredient
// whose XP cannot be credited in full. Taking the output frees this budget.
const MAX_COOKING_XP: f64 = i16::MAX as f64;

pub struct RegisteredCooking {
    id: Arc<str>,
    ticks: u16,
    experience: f64,
    result: ItemStack,
}

impl RegisteredCooking {
    fn new(recipe: &OwnedCookingRecipe, enabled: &impl Fn(&Item) -> bool) -> Option<Self> {
        let ticks = u16::try_from(recipe.cooking_time).ok()?;
        let experience = f64::from(recipe.experience);
        if ticks == 0
            || !(0.0..=MAX_COOKING_XP).contains(&experience)
            || !valid_recipe_id(&recipe.recipe_id)
            || !(1..=99).contains(&recipe.result.count)
            || !enabled(Item::from_registry_key(&recipe.result.item_id)?)
        {
            return None;
        }
        let result = recipe.result.to_item_stack()?;
        if !(1..=99).contains(&result.get_max_stack_size()) {
            return None;
        }
        Some(Self {
            id: Arc::from(recipe.recipe_id.as_str()),
            ticks,
            experience,
            result,
        })
    }

    // Never load a persisted result as an instruction to cook it. It is only
    // compared with the live recipe when deciding whether to resume progress.
    fn read_job(job: &NbtCompound) -> Option<Self> {
        let id = job.get_string("id").filter(|id| valid_recipe_id(id))?;
        let ticks = job.get_short("ticks").filter(|n| *n != 0)? as u16;
        let experience = job
            .get_double("experience")
            .filter(|xp| (0.0..=MAX_COOKING_XP).contains(xp))?;
        let result = ItemStack::read_item_stack(job.get_compound("result")?)?;
        Some(Self {
            id: Arc::from(id),
            ticks,
            experience,
            result,
        })
    }

    fn write_job(&self) -> NbtCompound {
        let mut job = NbtCompound::new();
        job.put_string("id", self.id.to_string());
        job.put_short("ticks", self.ticks as i16);
        job.put_double("experience", self.experience);
        let mut result = NbtCompound::new();
        self.result.write_item_stack(&mut result);
        job.put_compound("result", result);
        job
    }

    fn matches(self: &Arc<Self>, other: &Arc<Self>) -> bool {
        Arc::ptr_eq(self, other)
            || (self.id == other.id
                && self.ticks == other.ticks
                && self.experience.to_bits() == other.experience.to_bits()
                && self.result.are_equal(&other.result))
    }

    pub fn complete(
        &self,
        slots: &RwLock<[ItemStack; 3]>,
        input: &ItemStack,
        limit: u8,
        state: &Mutex<DynamicCooking>,
    ) -> bool {
        let Ok(mut items) = slots.try_write() else {
            return false;
        };
        if items[0].is_empty()
            || !items[0].are_equal(input)
            || !fits_output(&self.result, &items[2], limit)
        {
            return false;
        }
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.xp + self.experience > MAX_COOKING_XP {
            return false;
        }
        if items[2].is_empty() {
            items[2] = self.result.copy_with_count(self.result.item_count);
        } else {
            items[2].increment(self.result.item_count);
        }
        items[0].decrement(1);
        state.xp += self.experience;
        true
    }
}

fn valid_recipe_id(id: &str) -> bool {
    !id.is_empty()
        && i16::try_from(id.len()).is_ok()
        && id.bytes().all(|byte| byte.is_ascii_graphic())
}

type CookingMap = HashMap<u16, Arc<RegisteredCooking>>;

#[derive(Default)]
pub struct CookingIndex {
    active_rows: HashMap<usize, DynamicRecipe>,
    smelting: CookingMap,
    blasting: CookingMap,
    smoking: CookingMap,
}

impl CookingIndex {
    pub(crate) fn build<'a>(
        recipes: impl Iterator<Item = &'a DynamicRecipe>,
        enabled: impl Fn(&Item) -> bool,
    ) -> Self {
        let mut index = Self::default();
        for (row, entry) in recipes.enumerate() {
            let DynamicRecipe::Cooking(station) = entry else {
                continue;
            };
            let (recipe, kind, map) = match station {
                OwnedCookingRecipeType::Smelting(recipe) => {
                    (recipe, CookingRecipeKind::Smelting, &mut index.smelting)
                }
                OwnedCookingRecipeType::Blasting(recipe) => {
                    (recipe, CookingRecipeKind::Blasting, &mut index.blasting)
                }
                OwnedCookingRecipeType::Smoking(recipe) => {
                    (recipe, CookingRecipeKind::Smoking, &mut index.smoking)
                }
                OwnedCookingRecipeType::CampfireCooking(_) => continue,
            };
            // At most one prototype per recipe and one reference per item per
            // station. Tags are already flattened by the item registry.
            let mut prototype = None;
            let mut candidates = 0usize;
            let mut accepted = Vec::new();
            let mut register = |item: &Item| {
                candidates += 1;
                if item.id == Item::AIR.id || !enabled(item) {
                    return;
                }
                let std::collections::hash_map::Entry::Vacant(slot) = map.entry(item.id) else {
                    return;
                };
                let Some(result) = prototype
                    .get_or_insert_with(|| RegisteredCooking::new(recipe, &enabled).map(Arc::new))
                else {
                    return;
                };
                // As in the crafting grid, built-in recipes have priority.
                if sculith_data::recipes::get_cooking_recipe_with_ingredient(item, kind.clone())
                    .and_then(|builtin| Item::from_registry_key(builtin.result.id))
                    .is_none_or(|output| !enabled(output))
                {
                    slot.insert(Arc::clone(result));
                    accepted.push(format!("minecraft:{}", item.registry_key));
                }
            };
            match &recipe.ingredient {
                OwnedRecipeIngredient::Simple(id) => {
                    if let Some(item) = Item::from_registry_key(id) {
                        register(item);
                    }
                }
                OwnedRecipeIngredient::OneOf(ids) => {
                    for item in ids.iter().filter_map(|id| Item::from_registry_key(id)) {
                        register(item);
                    }
                }
                OwnedRecipeIngredient::Tagged(tag) => {
                    let tag = OwnedRecipeIngredient::item_tag(tag);
                    if let Some(ids) =
                        sculith_data::tag::get_tag_ids(sculith_data::tag::RegistryKey::Item, &tag)
                    {
                        for item in ids.iter().filter_map(|&id| Item::from_id(id)) {
                            register(item);
                        }
                    }
                }
            }
            if accepted.is_empty() {
                continue;
            }
            // Expose exactly the inputs that cook this result. A tag or OneOf
            // can overlap vanilla or an earlier row without being fully hidden.
            let mut display = station.clone();
            let inner = match &mut display {
                OwnedCookingRecipeType::Smelting(inner)
                | OwnedCookingRecipeType::Blasting(inner)
                | OwnedCookingRecipeType::Smoking(inner) => inner,
                OwnedCookingRecipeType::CampfireCooking(_) => continue,
            };
            if accepted.len() != candidates
                || !matches!(&inner.ingredient, OwnedRecipeIngredient::Tagged(_))
            {
                inner.ingredient = if accepted.len() == 1 {
                    OwnedRecipeIngredient::Simple(accepted.swap_remove(0))
                } else {
                    OwnedRecipeIngredient::OneOf(accepted)
                };
            }
            index
                .active_rows
                .insert(row, DynamicRecipe::Cooking(display));
        }
        index
    }

    pub(crate) fn book_row<'a>(
        &'a self,
        row: usize,
        recipe: &'a DynamicRecipe,
    ) -> Option<&'a DynamicRecipe> {
        match recipe {
            DynamicRecipe::Cooking(
                OwnedCookingRecipeType::Smelting(_)
                | OwnedCookingRecipeType::Blasting(_)
                | OwnedCookingRecipeType::Smoking(_),
            ) => self.active_rows.get(&row),
            _ => Some(recipe),
        }
    }

    pub(crate) fn get(
        &self,
        station: &CookingRecipeKind,
        item: u16,
    ) -> Option<Arc<RegisteredCooking>> {
        match station {
            CookingRecipeKind::Smelting => &self.smelting,
            CookingRecipeKind::Blasting => &self.blasting,
            CookingRecipeKind::Smoking => &self.smoking,
            CookingRecipeKind::CampfireCooking => return None,
        }
        .get(&item)
        .cloned()
    }
}

// A completed recipe can disappear before the player takes its result.
// Keep its earned XP independent of both the plugin and vanilla RecipesUsed.
#[derive(Default)]
pub struct DynamicCooking {
    xp: f64,
    snapshot: Option<Arc<RegisteredCooking>>,
}

impl DynamicCooking {
    pub fn read(nbt: &NbtCompound, spent: &mut u16) -> Self {
        let snapshot = nbt
            .get_compound("SculithCookingJob")
            .and_then(RegisteredCooking::read_job)
            .map(Arc::new);
        if nbt.has("SculithCookingJob") && snapshot.is_none() {
            *spent = 0;
        }
        Self {
            xp: nbt
                .get_double("SculithCookingXp")
                .filter(|value| (0.0..=MAX_COOKING_XP).contains(value))
                .unwrap_or_default(),
            snapshot,
        }
    }

    pub fn write(&self, nbt: &mut NbtCompound, spent: u16) {
        if self.xp > 0.0 {
            nbt.put_double("SculithCookingXp", self.xp);
        }
        if spent != 0
            && let Some(recipe) = &self.snapshot
        {
            nbt.put_compound("SculithCookingJob", recipe.write_job());
        }
    }

    pub fn take_xp(&mut self) -> f32 {
        std::mem::take(&mut self.xp) as f32
    }

    // A reload that changed the output, duration or XP cannot complete an old
    // job. Unrelated recipe changes leave an in-flight event duration intact.
    pub fn changed(&mut self, plan: Option<&CookingPlan>) -> bool {
        let Some(CookingPlan::Dynamic(recipe)) = plan else {
            return self.snapshot.take().is_some();
        };
        if self
            .snapshot
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, recipe))
        {
            return false;
        }
        let previous = self.snapshot.replace(recipe.clone());
        previous.is_none_or(|old| !old.matches(recipe))
    }
}

pub enum CookingPlan {
    Builtin(&'static CookingRecipe),
    Dynamic(Arc<RegisteredCooking>),
}

impl CookingPlan {
    pub fn select(
        world: &crate::world::World,
        kind: &CookingRecipeKind,
        input: &ItemStack,
    ) -> Option<Self> {
        if input.is_empty() || input.item_count > input.get_max_stack_size() {
            return None;
        }
        let server = world.server.upgrade();
        if server
            .as_ref()
            .is_some_and(|server| !server.content.item(input.item))
        {
            return None;
        }
        // Keep ordinary cooking on the built-in fast path. A plugin can
        // supply an alternative when the built-in result is disabled.
        if let Some(recipe) =
            sculith_data::recipes::get_cooking_recipe_with_ingredient(input.item, kind.clone())
            && let Some(result) = Item::from_registry_key(recipe.result.id)
            && server
                .as_ref()
                .is_none_or(|server| server.content.item(result))
        {
            return Some(Self::Builtin(recipe));
        }
        server?
            .recipe_manager
            .furnace_recipe(kind, input.item.id)
            .map(Self::Dynamic)
    }

    // Each callback runs without registry or inventory locks. A plugin may
    // remove or replace its own recipe while the event is in flight.
    pub fn current(
        &self,
        world: &crate::world::World,
        kind: &CookingRecipeKind,
        input: &ItemStack,
    ) -> bool {
        match self {
            Self::Builtin(_) => true,
            Self::Dynamic(recipe) => world
                .server
                .upgrade()
                .and_then(|server| server.recipe_manager.furnace_recipe(kind, input.item.id))
                .is_some_and(|current| current.matches(recipe)),
        }
    }

    pub fn accepts(
        &self,
        items: &[ItemStack; 3],
        input: &ItemStack,
        limit: u8,
        state: &Mutex<DynamicCooking>,
    ) -> bool {
        if items[0].is_empty() || !items[0].are_equal(input) {
            return false;
        }
        match self {
            Self::Builtin(recipe) => checked_cooking_output(recipe, &items[2], limit).is_some(),
            Self::Dynamic(recipe) => {
                fits_output(&recipe.result, &items[2], limit)
                    && state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .xp
                        + recipe.experience
                        <= MAX_COOKING_XP
            }
        }
    }

    #[must_use]
    pub fn ticks(&self, kind: &CookingRecipeKind) -> u16 {
        match self {
            Self::Builtin(recipe) => sculith_world::cooking::recipe_ticks(recipe, kind) as u16,
            // The plugin API and data packs supply final station-specific ticks.
            Self::Dynamic(recipe) => recipe.ticks,
        }
    }

    #[must_use]
    pub fn result_id(&self) -> String {
        match self {
            Self::Builtin(recipe) => recipe.result.id.to_owned(),
            Self::Dynamic(recipe) => format!("minecraft:{}", recipe.result.item.registry_key),
        }
    }
}

#[cfg(test)]
mod tests;
