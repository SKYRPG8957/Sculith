#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::significant_drop_in_scrutinee)]
// Not warn event sending macros
#![allow(unused_labels, deprecated)]

pub mod args;
mod biome;
pub mod command_suggestions;
pub mod concurrent_store;
pub mod logging;
pub mod plugin;
pub mod scheduler;
pub mod signature;
pub mod sound;
pub mod state;
