use crate::{plugin::WasmPlugin, task_queue};

pub use task_queue::{ScheduleError, TaskId};
pub type ScheduledTask = task_queue::ScheduledTask<WasmPlugin>;
pub type TaskScheduler = task_queue::TaskQueue<WasmPlugin>;
