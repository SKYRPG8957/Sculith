use std::sync::Arc;

use sculith_data::{
    data_component_impl::EquipmentSlot,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    villager::{VillagerProfession, VillagerType},
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::{boundingbox::BoundingBox, vector3::Vector3};

use super::lighting::SpawnLighting;
use crate::{entity::EntityBase, world::World};

const MAX_CHOICES: usize = 64;
const SLOTS: [&str; 8] = [
    "mainhand", "offhand", "feet", "legs", "chest", "head", "body", "saddle",
];

/// Identity and passengers never propagate to spawned entities. A placement
/// override is kept separate from the traits applied after collision checks.
pub(super) struct Template {
    pub kind: &'static EntityType,
    settings: NbtCompound,
    pub(super) position: Option<Vector3<f64>>,
    pub(super) lighting: Option<SpawnLighting>,
}

fn coordinate(value: &NbtTag) -> Option<f64> {
    let n = match value {
        NbtTag::Double(n) => *n,
        NbtTag::Float(n) => f64::from(*n),
        NbtTag::Long(n) => *n as f64,
        NbtTag::Int(n) => f64::from(*n),
        NbtTag::Short(n) => f64::from(*n),
        NbtTag::Byte(n) => f64::from(*n),
        _ => return None,
    };
    n.is_finite().then_some(n)
}

fn stack_from_tag(value: &NbtTag) -> Option<ItemStack> {
    let (id, count) = if let Some(stack) = value.extract_compound() {
        let count = match stack.get("count") {
            None => 1,
            Some(NbtTag::Int(count)) => *count,
            Some(NbtTag::Byte(count)) => i32::from(*count),
            _ => return None,
        };
        (stack.get_string("id")?, count)
    } else {
        (value.extract_string()?, 1)
    };
    let item = Item::from_registry_key(id)?;
    let stack = ItemStack::new(u8::try_from(count).ok()?, item);
    (!stack.is_empty() && stack.item_count <= stack.get_max_stack_size()).then_some(stack)
}

fn equipment(raw: &NbtCompound) -> NbtCompound {
    let mut slots = NbtCompound::new();
    for slot in SLOTS {
        if let Some(stack) = raw.get(slot).and_then(stack_from_tag) {
            let mut item = NbtCompound::new();
            item.put_string("id", format!("minecraft:{}", stack.item.registry_key));
            item.put_int("count", i32::from(stack.item_count));
            slots.put_compound(slot, item);
        }
    }
    slots
}

fn villager(raw: &NbtCompound) -> NbtCompound {
    let mut data = NbtCompound::new();
    if let Some(kind) = raw.get_string("type").and_then(VillagerType::from_name) {
        data.put_string("type", format!("minecraft:{}", kind.to_name()));
    }
    if let Some(job) = raw
        .get_string("profession")
        .and_then(VillagerProfession::from_name)
    {
        data.put_string("profession", format!("minecraft:{}", job.to_name()));
    }
    if let Some(level) = raw.get_int("level") {
        data.put_int("level", level.clamp(1, 5));
    }
    data
}

impl Template {
    fn read(data: &NbtCompound) -> Option<Arc<Self>> {
        let raw = data.get_compound("entity").unwrap_or(data);
        let id = raw.get_string("id").or_else(|| data.get_string("id"))?;
        let kind = EntityType::from_name(id)?;
        if !kind.summonable {
            return None;
        }
        // Java ignores incomplete lists. All three numeric components form
        // one absolute position, never a mix of fixed and random coordinates.
        let position = match raw.get_list("Pos") {
            Some([x, y, z]) => Some(Vector3::new(coordinate(x)?, coordinate(y)?, coordinate(z)?)),
            _ => None,
        };
        let mut settings = NbtCompound::new();
        if let Some(age) = raw.get_int("Age") {
            settings.put_int("Age", age.max(-i32::MAX));
        }
        if let Some(baby) = raw.get_bool("IsBaby") {
            settings.put_bool("IsBaby", baby);
        }
        if kind == &EntityType::SHEEP {
            if let Some(color) = raw.get_byte("Color").filter(|c| (0..16).contains(c)) {
                settings.put_byte("Color", color);
            }
            if let Some(sheared) = raw.get_bool("Sheared") {
                settings.put_bool("Sheared", sheared);
            }
        }
        if (kind == &EntityType::SLIME || kind == &EntityType::MAGMA_CUBE)
            && let Some(size) = raw.get_int("Size")
        {
            settings.put_int("Size", size.clamp(0, 126));
        }
        if (kind == &EntityType::VILLAGER || kind == &EntityType::ZOMBIE_VILLAGER)
            && let Some(data) = raw.get_compound("VillagerData").map(villager)
            && !data.is_empty()
        {
            settings.put_compound("VillagerData", data);
        }
        if let Some(slots) = raw.get_compound("equipment").map(equipment)
            && !slots.is_empty()
        {
            settings.put_compound("equipment", slots);
        }
        Some(Arc::new(Self {
            kind,
            settings,
            position,
            lighting: SpawnLighting::read(data).ok()?,
        }))
    }

    pub fn customized(&self) -> bool {
        !self.settings.is_empty()
    }

    fn data(&self) -> NbtCompound {
        let mut entity = self.settings.clone();
        entity.put_string("id", format!("minecraft:{}", self.kind.resource_name));
        if let Some(pos) = self.position {
            entity.put_list(
                "Pos",
                vec![
                    NbtTag::Double(pos.x),
                    NbtTag::Double(pos.y),
                    NbtTag::Double(pos.z),
                ],
            );
        }
        let mut data = NbtCompound::new();
        data.put_compound("entity", entity);
        if let Some(rules) = self.lighting {
            rules.write(&mut data);
        }
        data
    }

    /// Test enlarged cubes before construction. Applying size or age to a
    /// provisional mob can publish Bedrock metadata before a spawn veto.
    pub fn larger_cube_bounds(&self, pos: Vector3<f64>) -> Option<BoundingBox> {
        let scale = (self.settings.get_int("Size")? + 1) as f32;
        if scale <= self.kind.spawn_dimensions_scale {
            return None;
        }
        let size = self.kind.physical_dimensions(false).scale(scale);
        Some(BoundingBox::new_from_pos(pos.x, pos.y, pos.z, &size))
    }

    fn apply_traits(&self, entity: &dyn EntityBase) {
        let Some(mob) = entity.get_mob() else {
            return;
        };
        if let Some(ageable) = mob.as_ageable() {
            if self.settings.has("Age") {
                ageable.read_ageable_nbt(&self.settings);
            } else if let Some(baby) = self.settings.get_bool("IsBaby") {
                ageable.set_baby(baby);
            }
        }
        if self.settings.has("Color")
            || self.settings.has("Sheared")
            || self.settings.has("VillagerData")
            || self.settings.has("Size")
            || (self.settings.has("IsBaby") && mob.as_ageable().is_none())
        {
            mob.mob_read_nbt(&self.settings);
        }
        if self.settings.has("Size")
            && let Some(living) = entity.get_living_entity()
        {
            // The cube loader preserves saved health. A new spawn starts at
            // the maximum for its configured size instead.
            living.health.store(living.get_max_health());
        }
    }

    /// Run after spawn vetoes and before tracking. The default mob initializer
    /// would roll random equipment over the explicit slots.
    pub fn init(&self, entity: &dyn EntityBase, world: &World) {
        let Some(mob) = entity.get_mob() else {
            entity.init_data_tracker();
            return;
        };
        self.apply_traits(entity);
        if let Some(slots) = self.settings.get_compound("equipment")
            && let Some(server) = world.server.upgrade()
        {
            let living = &mob.get_mob_entity().living_entity;
            let mut worn = living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (name, tag) in &slots.child_tags {
                if let Some(slot) = EquipmentSlot::get_from_name(name)
                    && let Some(stack) = stack_from_tag(tag)
                    && server.content.item(stack.item)
                {
                    worn.put(slot, stack);
                }
            }
            drop(worn);
            living.apply_current_equipment_attribute_modifiers();
        }
        mob.mob_init_data_tracker();
    }
}

pub(super) struct Templates {
    pub current: Option<Arc<Template>>,
    choices: Vec<(i32, Arc<Template>)>,
}

impl Templates {
    pub const fn empty() -> Self {
        Self {
            current: None,
            choices: Vec::new(),
        }
    }

    pub fn from_nbt(nbt: &NbtCompound) -> Self {
        let choices = nbt
            .get_list("SpawnPotentials")
            .unwrap_or_default()
            .iter()
            .take(MAX_CHOICES)
            .filter_map(|value| {
                let entry = value.extract_compound()?;
                let weight = entry.get_int("weight").unwrap_or(1);
                if weight <= 0 {
                    return None;
                }
                Some((
                    weight,
                    Template::read(entry.get_compound("data").unwrap_or(entry))?,
                ))
            })
            .collect();
        let mut result = Self {
            current: nbt.get_compound("SpawnData").and_then(Template::read),
            choices,
        };
        if result.current.is_none() {
            result.current = result.pick(|_| true);
        }
        result
    }

    pub fn pick(&self, allowed: impl Fn(&EntityType) -> bool) -> Option<Arc<Template>> {
        // Up to 64 positive i32 weights fit in u64. Disabled choices stay
        // on disk so enabling a module later restores their original weights.
        let possible = self.choices.iter().filter(|(_, t)| allowed(t.kind));
        let total: u64 = possible.clone().map(|(weight, _)| *weight as u64).sum();
        if total == 0 {
            return None;
        }
        let mut roll = rand::random_range(0..total);
        for (weight, template) in possible {
            let weight = *weight as u64;
            if roll < weight {
                return Some(template.clone());
            }
            roll -= weight;
        }
        None
    }

    pub fn write(&self, nbt: &mut NbtCompound) {
        if let Some(template) = &self.current {
            nbt.put_compound("SpawnData", template.data());
        }
        if !self.choices.is_empty() {
            let entries = self
                .choices
                .iter()
                .map(|(weight, template)| {
                    let mut entry = NbtCompound::new();
                    entry.put_int("weight", *weight);
                    entry.put_compound("data", template.data());
                    NbtTag::Compound(entry)
                })
                .collect();
            nbt.put_list("SpawnPotentials", entries);
        }
    }
}
