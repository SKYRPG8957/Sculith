//! Bounds how long one guest call may hold its Store.

use std::{
    fmt,
    future::{Future, poll_fn},
    pin::pin,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use wasmtime::{Engine, EngineWeak, Store, UpdateDeadline};

/// Time between two epoch ticks.
const TICK: Duration = Duration::from_millis(10);

/// Ticks a call may run before it lets other work on the thread continue. The next tick can come
/// at any moment, so a single one would interrupt short calls at random.
pub const FIRST_SLICE: u64 = 2;
const NEXT_SLICE: u64 = 1;

/// How long guest code may hold its Store. `None` sets no limit.
#[derive(Clone, Copy, Debug, Default)]
pub struct CallLimits {
    /// One event, command, task or message.
    pub call: Option<Duration>,
    /// Creating, loading or unloading the plugin.
    pub lifecycle: Option<Duration>,
}

/// Selects the limit that applies to a call.
#[derive(Clone, Copy, Debug)]
pub enum CallKind {
    Call,
    Lifecycle,
}

/// A call that used up its time.
#[derive(Debug)]
pub struct TimeLimitExceeded(Duration);

impl fmt::Display for TimeLimitExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "The call took longer than the limit of {:?}",
            self.0
        )
    }
}

impl std::error::Error for TimeLimitExceeded {}

/// Measures the running guest calls of one Store.
///
/// Time does not count while the guest waits for an operation of the server. That operation can
/// call other plugins, which are measured on their own clocks.
#[derive(Default)]
pub struct CallClock {
    calls: Mutex<Calls>,
}

#[derive(Default)]
struct Calls {
    limits: CallLimits,
    next_id: u64,
    running: Vec<RunningCall>,
}

struct RunningCall {
    id: u64,
    limit: Duration,
    deadline: Instant,
    /// Operations of the server that the call is waiting for, and the time it had left before.
    pauses: u32,
    left: Duration,
    /// Wakes a call that waits for something other than the server.
    waker: Option<Waker>,
}

impl RunningCall {
    fn is_overdue(&self, now: Instant) -> bool {
        self.pauses == 0 && now >= self.deadline
    }
}

impl CallClock {
    /// Creates the clock for a new Store and lets it interrupt the guest.
    ///
    /// The Store's engine must have epoch interruption switched on.
    pub fn attach<T: 'static>(store: &mut Store<T>, limits: CallLimits) -> Arc<Self> {
        let clock = Arc::new(Self::default());
        clock.set_limits(limits);
        store.set_epoch_deadline(FIRST_SLICE);
        let guest = Arc::clone(&clock);
        store.epoch_deadline_callback(move |_| {
            guest
                .overdue_limit()
                .map_or(Ok(UpdateDeadline::Yield(NEXT_SLICE)), |limit| {
                    Err(TimeLimitExceeded(limit).into())
                })
        });
        TICKER.watch(store.engine(), &clock);
        clock
    }

    /// Applies to calls that start from now on.
    pub fn set_limits(&self, limits: CallLimits) {
        self.calls().limits = limits;
    }

    /// Runs one guest call and drops it once its time has passed. The Store cannot be used again
    /// after that.
    pub(crate) async fn measure<R>(
        &self,
        kind: CallKind,
        call: impl Future<Output = R>,
    ) -> Result<R, TimeLimitExceeded> {
        let Some((running, limit)) = self.start(kind) else {
            return Ok(call.await);
        };
        let mut call = pin!(call);
        poll_fn(|context| match call.as_mut().poll(context) {
            Poll::Ready(output) => Poll::Ready(Ok(output)),
            Poll::Pending if running.is_overdue_or_registers(context) => {
                Poll::Ready(Err(TimeLimitExceeded(limit)))
            }
            Poll::Pending => Poll::Pending,
        })
        .await
    }

    /// Stops the time of every call that is running now until the guard is dropped.
    pub(crate) fn pause(&self) -> Pause<'_> {
        let now = Instant::now();
        let mut calls = self.calls();
        for call in &mut calls.running {
            if call.pauses == 0 {
                call.left = call.deadline.saturating_duration_since(now);
            }
            call.pauses += 1;
        }
        Pause {
            clock: self,
            before: calls.next_id,
        }
    }

    /// `None` if no limit applies.
    fn start(&self, kind: CallKind) -> Option<(Running<'_>, Duration)> {
        let mut calls = self.calls();
        let limit = match kind {
            CallKind::Call => calls.limits.call,
            CallKind::Lifecycle => calls.limits.lifecycle,
        }?;
        // A limit beyond the range of the clock never ends.
        let deadline = Instant::now().checked_add(limit)?;
        let id = calls.next_id;
        calls.next_id += 1;
        calls.running.push(RunningCall {
            id,
            limit,
            deadline,
            pauses: 0,
            left: limit,
            waker: None,
        });
        Some((Running { clock: self, id }, limit))
    }

    fn overdue_limit(&self) -> Option<Duration> {
        let now = Instant::now();
        self.calls()
            .running
            .iter()
            .find(|call| call.is_overdue(now))
            .map(|call| call.limit)
    }

    fn wake_overdue(&self, now: Instant) {
        let wakers: Vec<_> = self
            .calls()
            .running
            .iter_mut()
            .filter(|call| call.is_overdue(now))
            .filter_map(|call| call.waker.take())
            .collect();
        for waker in wakers {
            waker.wake();
        }
    }

    fn calls(&self) -> MutexGuard<'_, Calls> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Running<'a> {
    clock: &'a CallClock,
    id: u64,
}

impl Running<'_> {
    /// The ticker checks under the same lock, so a call cannot miss its wake-up in between.
    fn is_overdue_or_registers(&self, context: &Context<'_>) -> bool {
        let now = Instant::now();
        let mut calls = self.clock.calls();
        let Some(call) = calls.running.iter_mut().find(|call| call.id == self.id) else {
            return false;
        };
        if call.is_overdue(now) {
            return true;
        }
        match &mut call.waker {
            Some(waker) => waker.clone_from(context.waker()),
            empty => *empty = Some(context.waker().clone()),
        }
        false
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.clock.calls().running.retain(|call| call.id != self.id);
    }
}

pub struct Pause<'a> {
    clock: &'a CallClock,
    /// Calls with this id or a later one started during the pause.
    before: u64,
}

impl Drop for Pause<'_> {
    fn drop(&mut self) {
        let now = Instant::now();
        for call in &mut self.clock.calls().running {
            if call.id < self.before {
                call.pauses -= 1;
                if call.pauses == 0 {
                    call.deadline = now.checked_add(call.left).unwrap_or(call.deadline);
                }
            }
        }
    }
}

static TICKER: Ticker = Ticker {
    watched: Mutex::new(Watched {
        engines: Vec::new(),
        clocks: Vec::new(),
        started: false,
    }),
    changed: Condvar::new(),
};

/// One thread that advances the epoch of every engine in use.
struct Ticker {
    watched: Mutex<Watched>,
    changed: Condvar,
}

struct Watched {
    engines: Vec<EngineWeak>,
    clocks: Vec<Weak<CallClock>>,
    started: bool,
}

impl Ticker {
    fn watch(&'static self, engine: &Engine, clock: &Arc<CallClock>) {
        let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        // A second entry would let the time of this engine pass twice as fast.
        let known = watched
            .engines
            .iter()
            .filter_map(EngineWeak::upgrade)
            .any(|known| Engine::same(&known, engine));
        if !known {
            watched.engines.push(engine.weak());
        }
        watched.clocks.push(Arc::downgrade(clock));
        if !watched.started {
            match std::thread::Builder::new()
                .name("Wasm-Clock".to_owned())
                .spawn(move || self.run())
            {
                Ok(_) => watched.started = true,
                Err(error) => tracing::warn!(
                    %error,
                    "Wasm plugins run without a time limit because its thread could not start"
                ),
            }
        }
        drop(watched);
        self.changed.notify_one();
    }

    fn run(&self) {
        let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            watched
                .engines
                .retain(|engine| engine.upgrade().inspect(Engine::increment_epoch).is_some());
            let now = Instant::now();
            watched.clocks.retain(|clock| {
                clock
                    .upgrade()
                    .inspect(|clock| clock.wake_overdue(now))
                    .is_some()
            });
            watched = if watched.engines.is_empty() {
                self.changed
                    .wait(watched)
                    .unwrap_or_else(PoisonError::into_inner)
            } else {
                self.changed
                    .wait_timeout(watched, TICK)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use wasm_encoder::{
        BlockType, CodeSection, ExportKind, ExportSection, Function, FunctionSection, Instruction,
        TypeSection,
    };
    use wasmtime::{Config, Instance, Module};

    use super::*;

    fn clock(call: Duration, lifecycle: Option<Duration>) -> CallClock {
        let clock = CallClock::default();
        clock.set_limits(CallLimits {
            call: Some(call),
            lifecycle,
        });
        clock
    }

    #[test]
    fn a_pause_stops_only_the_calls_that_were_running() {
        let limit = Duration::from_millis(40);
        let clock = clock(Duration::ZERO, Some(limit));
        let _outer = clock.start(CallKind::Lifecycle);
        let deadline = || clock.calls().running[0].deadline;
        let before = deadline();
        let pause = clock.pause();
        let paused = Instant::now();
        let inner = clock.start(CallKind::Call);
        assert_eq!(clock.overdue_limit(), Some(Duration::ZERO));
        // A callback waits for the server in turn while its caller is already waiting.
        let nested = clock.pause();
        std::thread::sleep(limit);
        assert_eq!(clock.overdue_limit(), None);
        drop(nested);
        assert_eq!(clock.overdue_limit(), Some(Duration::ZERO));
        drop(inner);
        assert_eq!(clock.overdue_limit(), None);
        // Holds however slowly this thread runs.
        let length = paused.elapsed();
        drop(pause);
        assert!(deadline() >= before + length);
        while clock.overdue_limit() != Some(limit) {
            std::thread::yield_now();
        }
    }

    #[tokio::test]
    async fn a_waiting_call_ends_at_its_limit() -> wasmtime::Result<()> {
        let limit = Duration::from_millis(20);
        let clock = Arc::new(clock(limit, None));
        let waiting = Arc::clone(&clock);
        let started = Instant::now();
        let call = tokio::spawn(async move {
            waiting
                .measure(CallKind::Call, std::future::pending::<()>())
                .await
        });
        while !call.is_finished() {
            clock.wake_overdue(Instant::now());
            tokio::task::yield_now().await;
        }
        assert!(started.elapsed() >= limit);
        let Err(error) = call.await? else {
            return Err(wasmtime::Error::msg("the call did not reach its limit"));
        };
        assert!(error.to_string().contains("limit of 20ms"), "{error}");
        assert!(clock.calls().running.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_finished_or_unlimited_call_keeps_its_result() -> wasmtime::Result<()> {
        let clock = clock(Duration::ZERO, None);
        let limited = clock.measure(CallKind::Call, std::future::ready(1));
        assert_eq!(limited.await?, 1);
        let unlimited = clock.measure(CallKind::Lifecycle, async {
            tokio::task::yield_now().await;
            2
        });
        assert_eq!(unlimited.await?, 2);
        Ok(())
    }

    /// `(module (func (export "spin") (loop br 0)))`
    fn endless_module() -> Vec<u8> {
        let mut types = TypeSection::new();
        types.ty().function([], []);
        let mut functions = FunctionSection::new();
        functions.function(0);
        let mut exports = ExportSection::new();
        exports.export("spin", ExportKind::Func, 0);
        let mut spin = Function::new([]);
        spin.instruction(&Instruction::Loop(BlockType::Empty));
        spin.instruction(&Instruction::Br(0));
        spin.instruction(&Instruction::End);
        spin.instruction(&Instruction::End);
        let mut code = CodeSection::new();
        code.function(&spin);
        let mut module = wasm_encoder::Module::new();
        module.section(&types).section(&functions);
        module.section(&exports).section(&code);
        module.finish()
    }

    /// Nobody else checks the time of this call, so the error also tells where the guest was.
    #[tokio::test]
    async fn endless_guest_code_is_stopped_where_it_runs() -> wasmtime::Result<()> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let module = Module::new(&engine, endless_module())?;
        let mut store = Store::new(&engine, ());
        let limits = CallLimits {
            call: Some(Duration::from_millis(20)),
            lifecycle: None,
        };
        let clock = CallClock::attach(&mut store, limits);
        let instance = Instance::new_async(&mut store, &module, &[]).await?;
        let spin = instance.get_typed_func::<(), ()>(&mut store, "spin")?;

        let _running = clock.start(CallKind::Call);
        let call = spin.call_async(&mut store, ());
        let Err(error) = tokio::time::timeout(Duration::from_secs(5), call).await? else {
            return Err(wasmtime::Error::msg("the call did not reach its limit"));
        };
        let error = format!("{error:#}");
        assert!(error.contains("limit of 20ms"), "{error}");
        assert!(error.contains("wasm backtrace"), "{error}");
        Ok(())
    }
}
