//! Checks on objects that the server and this plugin use through separate copies of the engine.

use std::sync::{Arc, Weak};

use sculith_core::{
    plugin::{
        BoxFuture, Context, EventHandler, EventPriority, server::server_load::ServerLoadEvent,
    },
    server::Server,
};

pub fn register(context: &Arc<Context>) {
    context.register_event::<ServerLoadEvent, _>(
        Arc::new(SharedState(Arc::downgrade(context))),
        EventPriority::Normal,
        true,
    );
}

struct SharedState(Weak<Context>);

impl EventHandler<ServerLoadEvent> for SharedState {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        _event: &'a mut ServerLoadEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(context) = self.0.upgrade() {
                context.log(match check(&context) {
                    Ok(()) => "PROBE_NATIVE_STATE_SHARED".into(),
                    Err(error) => format!("PROBE_NATIVE_STATE_FAILED {error}"),
                });
            }
        })
    }
}

struct Ignore;

impl EventHandler<ServerLoadEvent> for Ignore {}

fn check(context: &Context) -> Result<(), String> {
    // The server is reading this map right now to call us. Registering a listener replaces it.
    let dispatched = Arc::downgrade(&context.handlers.load());
    context.register_event::<ServerLoadEvent, _>(Arc::new(Ignore), EventPriority::Normal, false);
    if dispatched.strong_count() == 0 {
        return Err("registering a listener freed the map the server was reading".into());
    }
    Ok(())
}
