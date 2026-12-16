use crate::sculith::plugin::scheduler;
use sculith_wasm_host_common::state::PluginHostState;
use std::sync::{Arc, atomic::Ordering};

impl scheduler::Host for PluginHostState {
    fn schedule_delayed_task(&mut self, handler_id: u32, delay: u64) -> wasmtime::Result<u32> {
        let plugin = self
            .plugin
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| wasmtime::Error::msg("Plugin not found"))?;
        let server = self
            .server
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("Server not found"))?;
        let tick_count = server.tick_count.load(Ordering::Relaxed) as u64;
        let task_scheduler = Arc::clone(&plugin.task_scheduler);
        task_scheduler
            .schedule_delayed_task(plugin, handler_id, delay, tick_count)
            .map_err(|error| wasmtime::Error::msg(error.to_string()))
    }

    fn schedule_repeating_task(
        &mut self,
        handler_id: u32,
        delay: u64,
        period: u64,
    ) -> wasmtime::Result<u32> {
        let plugin = self
            .plugin
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| wasmtime::Error::msg("Plugin not found"))?;
        let server = self
            .server
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("Server not found"))?;
        let tick_count = server.tick_count.load(Ordering::Relaxed) as u64;
        let task_scheduler = Arc::clone(&plugin.task_scheduler);
        task_scheduler
            .schedule_repeating_task(plugin, handler_id, delay, period, tick_count)
            .map_err(|error| wasmtime::Error::msg(error.to_string()))
    }

    fn cancel_task(&mut self, task_id: u32) -> wasmtime::Result<()> {
        let plugin = self
            .plugin
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| wasmtime::Error::msg("Plugin not found"))?;
        plugin.task_scheduler.cancel_task(&plugin, task_id);
        Ok(())
    }
}
