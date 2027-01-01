use std::{
    future::Future,
    sync::{Arc, Weak},
};

use wasmtime::component::{Resource, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::{
    RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView,
};

use crate::plugin::WasmPlugin;
use sculith_core::{
    entity::player::Player,
    plugin::Context,
    server::{Server, recipe::DynamicRecipe},
    world::World,
};

pub struct WasmCommand {
    pub names: Vec<String>,
    pub builder: sculith_core::command::argument_builder::CommandArgumentBuilder,
}

impl WasmCommand {
    #[must_use]
    pub fn new(names: Vec<String>, description: String) -> Self {
        let primary = names.first().cloned().unwrap_or_default();
        let builder = sculith_core::command::argument_builder::command(primary, description);
        Self { names, builder }
    }

    #[must_use]
    pub fn then(mut self, child: WasmCommandNode) -> Self {
        use sculith_core::command::argument_builder::ArgumentBuilder;
        self.builder = self.builder.then(child.into_detached_node());
        self
    }

    #[must_use]
    pub fn executes(
        mut self,
        executor: impl sculith_core::command::node::CommandExecutor + 'static,
    ) -> Self {
        use sculith_core::command::argument_builder::ArgumentBuilder;
        self.builder = self.builder.executes(executor);
        self
    }
}

pub enum WasmCommandNode {
    Literal(sculith_core::command::argument_builder::LiteralArgumentBuilder),
    Argument(sculith_core::command::argument_builder::RequiredArgumentBuilder),
}

impl WasmCommandNode {
    #[must_use]
    pub fn then(self, child: Self) -> Self {
        use sculith_core::command::argument_builder::ArgumentBuilder;
        match self {
            Self::Literal(b) => Self::Literal(b.then(child.into_detached_node())),
            Self::Argument(b) => Self::Argument(b.then(child.into_detached_node())),
        }
    }

    #[must_use]
    pub fn executes(
        self,
        executor: impl sculith_core::command::node::CommandExecutor + 'static,
    ) -> Self {
        use sculith_core::command::argument_builder::ArgumentBuilder;
        match self {
            Self::Literal(b) => Self::Literal(b.executes(executor)),
            Self::Argument(b) => Self::Argument(b.executes(executor)),
        }
    }

    #[must_use]
    pub fn suggests(
        self,
        provider: impl sculith_core::command::suggestion::provider::SuggestionProvider + 'static,
    ) -> Self {
        match self {
            Self::Literal(b) => Self::Literal(b),
            Self::Argument(b) => Self::Argument(b.suggests(provider)),
        }
    }

    #[must_use]
    pub fn into_detached_node(self) -> sculith_core::command::node::detached::DetachedNode {
        use sculith_core::command::argument_builder::ArgumentBuilder;
        match self {
            Self::Literal(b) => {
                sculith_core::command::node::detached::DetachedNode::Literal(b.build())
            }
            Self::Argument(b) => {
                sculith_core::command::node::detached::DetachedNode::Argument(b.build())
            }
        }
    }
}

#[derive(Clone)]
pub enum ScoreboardProvider {
    World(Arc<World>),
    Player(Arc<Player>),
}

#[derive(Clone)]
pub enum InventoryProvider {
    Generic(Arc<dyn sculith_inventory::Inventory>),
    PlayerMain(Arc<Player>),
    PlayerEnderChest(Arc<Player>),
}

/// The index of a slot that a plugin chose, if the inventory has it. Inventories panic otherwise.
///
/// Plugins read a missing slot as empty and change nothing when they write to one.
#[must_use]
pub fn slot_index(inventory: &dyn sculith_inventory::Inventory, slot: u32) -> Option<usize> {
    let slot = slot as usize;
    (slot < inventory.size()).then_some(slot)
}

#[derive(Clone)]
pub struct ContainerBlockEntity {
    pub provider: Arc<dyn sculith_core::block::entities::BlockEntity>,
    pub inventory: Arc<dyn sculith_inventory::Inventory>,
}

#[derive(Clone)]
pub struct ChunkBuffer {
    pub x: i32,
    pub z: i32,
    pub min_y: i32,
    pub height: u32,
    pub proto_chunk: Arc<std::sync::Mutex<sculith_world::ProtoChunk>>,
}

pub struct PluginHostState {
    pub wasi_ctx: WasiCtx,
    pub wasi_http_ctx: WasiHttpCtx,
    pub wasi_http_hooks: PluginHttpHooks,
    pub resource_table: ResourceTable,
    pub limits: wasmtime::StoreLimits,
    pub plugin: Option<Weak<WasmPlugin>>,
    pub context: Weak<Context>,
    pub server: Option<Arc<Server>>,
    pub permissions: Vec<String>,
    pub name: Option<String>,
    pub marketplace_metadata: Option<crate::signature::MarketplaceMetadata>,
}

impl Default for PluginHostState {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginHostState {
    /// Tells the author of the plugin why a packet does not arrive.
    pub fn report_dropped_packet(&self, edition: &str) {
        tracing::warn!(
            plugin = self.name.as_deref().unwrap_or("unknown"),
            "Dropped a {edition} packet of the plugin because one of its values does not fit into its field"
        );
    }

    pub fn register_recipe(&self, recipe: DynamicRecipe) -> wasmtime::Result<()> {
        self.context
            .upgrade()
            .ok_or_else(|| wasmtime::Error::msg("Plugin context unavailable"))?
            .register_recipe(recipe)
            .map_err(wasmtime::Error::msg)
    }

    #[must_use]
    pub fn new() -> Self {
        let resource_table = ResourceTable::new();
        Self {
            wasi_ctx: WasiCtxBuilder::new()
                .inherit_stdout() // allow messages & errors to be printed
                .inherit_stderr() // before `on_load`, e.g. during metadata retrieval
                .build(),
            wasi_http_ctx: WasiHttpCtx::new(),
            wasi_http_hooks: PluginHttpHooks::new(),
            resource_table,
            limits: wasmtime::StoreLimitsBuilder::new().build(),
            plugin: None,
            context: Weak::new(),
            server: None,
            permissions: Vec::new(),
            name: None,
            marketplace_metadata: None,
        }
    }

    /// get a **borrowed** (or **owned**) [`Resource`]'s value from the resource table
    pub fn get<T: FromResource>(&self, res: &Resource<T>) -> wasmtime::Result<&T::Internal> {
        Ok(self.resource_table.get(&Resource::new_borrow(res.rep()))?)
    }

    pub fn get_mut<T: FromResource>(
        &mut self,
        res: &Resource<T>,
    ) -> wasmtime::Result<&mut T::Internal> {
        Ok(self
            .resource_table
            .get_mut(&Resource::new_borrow(res.rep()))?)
    }

    /// always returns an owned [`Resource`]
    pub fn add<T: FromResource>(&mut self, item: T::Internal) -> wasmtime::Result<Resource<T>> {
        Ok(Resource::new_own(self.resource_table.push(item)?.rep()))
    }

    /// take the value of an **owned** [`Resource`] from the resource table
    #[expect(
        clippy::needless_pass_by_value,
        reason = "Our 'cloning' then deletion of the handle wouldn't be sound if it still exists"
    )]
    pub fn take<T: FromResource>(&mut self, res: Resource<T>) -> wasmtime::Result<T::Internal> {
        debug_assert!(res.owned());
        Ok(self.resource_table.delete(Resource::new_own(res.rep()))?)
    }

    /// requires an **owned** [`Resource`]
    pub fn drop<T: FromResource>(&mut self, res: Resource<T>) -> wasmtime::Result<()> {
        self.take(res)?;
        Ok(())
    }

    pub fn discard<T: FromResource>(&mut self, res: Resource<T>) {
        let _ = self.drop(res);
    }

    pub fn discard_to_be_removed<T: FromResource>(&mut self, res: &Resource<T>) {
        assert!(res.owned());
        let _ = self
            .resource_table
            .delete::<T::Internal>(Resource::new_own(res.rep()));
    }
}

/// This trait could also be replaced with a bunch of `with: {}` definitions in the-
/// bindgen! macro. That would however enforce that said macro stays in this crate.
pub trait FromResource: Sized + 'static
where
    Resource<Self>: Send + Sync + 'static,
{
    type Internal: Send + Sync + 'static;
}

pub struct PluginHttpHooks {
    pub allow_outbound: bool,
}

impl PluginHttpHooks {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            allow_outbound: false,
        }
    }
}

impl Default for PluginHttpHooks {
    fn default() -> Self {
        Self::new()
    }
}

impl WasiHttpHooks for PluginHttpHooks {
    fn send_request(
        &mut self,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: Box<dyn Future<Output = wasmtime_wasi_http::Result<()>> + Send>,
    ) -> Box<
        dyn Future<
                Output = wasmtime_wasi_http::Result<(
                    hyper::Response<WasiBody>,
                    Box<dyn Future<Output = wasmtime_wasi_http::Result<()>> + Send>,
                )>,
            > + Send,
    > {
        if !self.allow_outbound {
            return Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) });
        }

        wasmtime_wasi_http::default_hooks().send_request(request, options, fut)
    }
}

impl WasiView for PluginHostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi_ctx,
            table: &mut self.resource_table,
        }
    }
}

impl WasiHttpView for PluginHostState {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.wasi_http_ctx,
            table: &mut self.resource_table,
            hooks: &mut self.wasi_http_hooks,
        }
    }
}

#[cfg(test)]
mod tests {
    use sculith_inventory::SimpleInventory;

    use super::slot_index;

    #[test]
    fn a_slot_past_the_end_of_a_chest_is_not_used() {
        let chest = SimpleInventory::new(27);
        for (slot, index) in [(0, Some(0)), (26, Some(26)), (27, None), (u32::MAX, None)] {
            assert_eq!(slot_index(&chest, slot), index);
        }
    }
}
