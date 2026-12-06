use std::sync::{Arc, Weak};

use sculith_core::{
    plugin::{
        BoxFuture, Context, EventHandler, EventPriority, block::block_damage::BlockDamageEvent,
    },
    server::Server,
};

pub(super) fn register(context: &Context, logger: &Weak<Context>) {
    for (stage, priority, blocking) in [
        ("observe", EventPriority::Lowest, false),
        ("highest", EventPriority::Highest, true),
        ("normal-a", EventPriority::Normal, true),
        ("low", EventPriority::Low, true),
        ("high", EventPriority::High, true),
        ("normal-b", EventPriority::Normal, true),
    ] {
        context.register_event::<BlockDamageEvent, _>(
            Arc::new(Observer {
                context: logger.clone(),
                stage,
            }),
            priority,
            blocking,
        );
    }
    context.log("INTEROP_EVENT_PRIORITY_READY");
}

struct Observer {
    context: Weak<Context>,
    stage: &'static str,
}

impl Observer {
    fn log_event(&self, event: &BlockDamageEvent) -> Option<i32> {
        let position = event.block_pos.0;
        if position.x != 4 || position.y != -59 || !matches!(position.z, 4 | 12) {
            return None;
        }
        if let Some(context) = self.context.upgrade() {
            context.log(format!(
                "INTEROP_EVENT_PRIORITY stage={} z={} block=minecraft:{} insta_break={} cancelled={}",
                self.stage, position.z, event.block.name, event.insta_break, event.cancelled
            ));
        }
        Some(position.z)
    }
}

impl EventHandler<BlockDamageEvent> for Observer {
    fn handle<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a BlockDamageEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.log_event(event);
        })
    }

    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut BlockDamageEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(z) = self.log_event(event)
                && self.stage == "highest"
            {
                event.cancelled = z == 12;
            }
        })
    }
}
