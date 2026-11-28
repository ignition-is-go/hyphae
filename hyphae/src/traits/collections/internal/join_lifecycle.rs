use std::{
    hash::Hash,
    sync::{Arc, Mutex},
};

use crate::{
    cell_map::MapDiff,
    map_query::{
        BoxedMapDiffSink, MapQuery, compile_runtime_into,
        compiler::{CompileContext, QUERY_POISONED_MESSAGE, QueryPoison},
    },
    subscription::SubscriptionGuard,
    traits::CellValue,
};

pub(super) enum RuntimeStorage<Serial, Sharded> {
    Serial(Serial),
    Sharded {
        runtime: Sharded,
        parallel_active: bool,
    },
}

impl<Serial, Sharded> RuntimeStorage<Serial, Sharded> {
    pub(super) const fn is_serial(&self) -> bool {
        matches!(self, Self::Serial(_))
    }

    pub(super) fn promote_with(&mut self, build: impl FnOnce(&Serial) -> Sharded) -> bool {
        let Self::Serial(serial) = self else {
            return false;
        };
        let runtime = build(serial);
        *self = Self::Sharded {
            runtime,
            parallel_active: false,
        };
        true
    }
}

pub(super) trait PublishChanges<K, Output> {
    fn publish(self, sink: &BoxedMapDiffSink<K, Output>);
}

impl<K, Output> PublishChanges<K, Output> for Vec<MapDiff<K, Output>> {
    fn publish(self, sink: &BoxedMapDiffSink<K, Output>) {
        for change in &self {
            sink(change);
        }
    }
}

pub(super) struct BatchedChanges<K, Output>(pub(super) Vec<MapDiff<K, Output>>);

impl<K, Output> PublishChanges<K, Output> for BatchedChanges<K, Output> {
    fn publish(self, sink: &BoxedMapDiffSink<K, Output>) {
        if !self.0.is_empty() {
            sink(&MapDiff::Batch { changes: self.0 });
        }
    }
}

/// Owns a region's state and publishes what each root callback changes.
///
/// A panicking callback may leave the state half-updated, so the host poisons
/// itself and the whole query cohort: every later callback panics with
/// [`QUERY_POISONED_MESSAGE`] instead of running on the torn state.
pub(super) struct RegionHost<State, K, Output> {
    state: Mutex<FailStopState<State>>,
    sink: BoxedMapDiffSink<K, Output>,
}

struct FailStopState<State> {
    kernel: State,
    poisoned: bool,
    query_poison: QueryPoison,
}

impl<State, K, Output> RegionHost<State, K, Output>
where
    K: Hash + Eq + CellValue,
    Output: CellValue,
{
    fn new(state: State, query_poison: QueryPoison, sink: BoxedMapDiffSink<K, Output>) -> Self {
        Self {
            state: Mutex::new(FailStopState {
                kernel: state,
                poisoned: false,
                query_poison,
            }),
            sink,
        }
    }

    #[inline]
    pub(super) fn dispatch<Changes>(&self, apply: impl FnOnce(&mut State) -> Changes)
    where
        Changes: PublishChanges<K, Output>,
    {
        let changes = run_fail_stop(&self.state, apply);
        changes.publish(&self.sink);
    }
}

#[allow(clippy::panic)]
fn run_fail_stop<State, T>(
    stored: &Mutex<FailStopState<State>>,
    apply: impl FnOnce(&mut State) -> T,
) -> T {
    let mut state = stored
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.poisoned {
        drop(state);
        std::panic::panic_any(QUERY_POISONED_MESSAGE);
    }

    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(&mut state.kernel))) {
        Ok(output) => output,
        Err(payload) => {
            state.query_poison.poison();
            state.poisoned = true;
            drop(state);
            std::panic::resume_unwind(payload);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum RootRegistrationOrder {
    LeftThenRights,
    RightsThenLeft,
}

pub(super) trait InstallRegionRights<State, K, Output>
where
    K: Hash + Eq + CellValue,
    Output: CellValue,
{
    fn install(
        self,
        cx: &mut CompileContext,
        host: &Arc<RegionHost<State, K, Output>>,
    ) -> Vec<SubscriptionGuard>;
}

fn install_left<Left, State, K, Input, Output, Changes, Apply>(
    left: Left,
    cx: &mut CompileContext,
    host: &Arc<RegionHost<State, K, Output>>,
    apply_left: Apply,
) -> Vec<SubscriptionGuard>
where
    K: Hash + Eq + CellValue,
    Input: CellValue,
    Output: CellValue,
    Left: MapQuery<Key = K, Value = Input>,
    State: Send + 'static,
    Changes: PublishChanges<K, Output>,
    Apply: Fn(&mut State, &MapDiff<K, Input>) -> Changes + Send + Sync + 'static,
{
    let left_host = Arc::clone(host);
    compile_runtime_into(
        left,
        cx,
        Arc::new(move |diff: &MapDiff<K, Input>| {
            left_host.dispatch(|kernel| apply_left(kernel, diff));
        }),
    )
}

pub(super) struct RegionRuntime<Rights, State, Apply> {
    rights: Rights,
    state: State,
    root_order: RootRegistrationOrder,
    apply_left: Apply,
}

impl<Rights, State, Apply> RegionRuntime<Rights, State, Apply> {
    pub(super) const fn new(
        rights: Rights,
        state: State,
        root_order: RootRegistrationOrder,
        apply_left: Apply,
    ) -> Self {
        Self {
            rights,
            state,
            root_order,
            apply_left,
        }
    }
}

pub(super) fn install_region_runtime<Left, Rights, State, K, Input, Output, Changes, Apply>(
    cx: &mut CompileContext,
    left: Left,
    runtime: RegionRuntime<Rights, State, Apply>,
    sink: BoxedMapDiffSink<K, Output>,
) -> Vec<SubscriptionGuard>
where
    K: Hash + Eq + CellValue,
    Input: CellValue,
    Output: CellValue,
    Left: MapQuery<Key = K, Value = Input>,
    State: Send + 'static,
    Changes: PublishChanges<K, Output>,
    Apply: Fn(&mut State, &MapDiff<K, Input>) -> Changes + Send + Sync + 'static,
    Rights: InstallRegionRights<State, K, Output>,
{
    let RegionRuntime {
        rights,
        state,
        root_order,
        apply_left,
    } = runtime;
    let host = Arc::new(RegionHost::new(state, cx.query_poison(), sink));
    match root_order {
        RootRegistrationOrder::LeftThenRights => {
            let mut guards = install_left(left, cx, &host, apply_left);
            guards.extend(rights.install(cx, &host));
            guards
        }
        RootRegistrationOrder::RightsThenLeft => {
            let mut guards = rights.install(cx, &host);
            guards.extend(install_left(left, cx, &host, apply_left));
            guards
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::{FailStopState, RuntimeStorage, run_fail_stop};
    use crate::map_query::compiler::{QUERY_POISONED_MESSAGE, QueryPoison};

    #[test]
    fn runtime_storage_promotes_once() {
        let mut storage = RuntimeStorage::Serial(3_u8);

        assert!(matches!(storage, RuntimeStorage::Serial(3)));
        assert!(storage.promote_with(|serial| usize::from(*serial) + 1));
        assert!(matches!(
            storage,
            RuntimeStorage::Sharded {
                runtime: 4,
                parallel_active: false
            }
        ));
        assert!(!storage.promote_with(|_| 99));
        assert!(matches!(
            storage,
            RuntimeStorage::Sharded { runtime: 4, .. }
        ));
    }

    #[test]
    #[allow(clippy::panic)]
    fn failed_promotion_keeps_serial_runtime() {
        let mut storage = RuntimeStorage::<_, usize>::Serial(7_u8);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            storage.promote_with(|_| std::panic::panic_any("promotion failed"));
        }));

        assert!(result.is_err());
        assert!(storage.is_serial());
        assert!(matches!(storage, RuntimeStorage::Serial(7)));
    }

    #[test]
    #[allow(clippy::panic)]
    fn fail_stop_transaction_rejects_every_callback_after_panic() {
        let state = Mutex::new(FailStopState {
            kernel: 1_usize,
            poisoned: false,
            query_poison: QueryPoison::default(),
        });
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_fail_stop(&state, |value| {
                *value = 2;
                std::panic::panic_any("region callback failed");
            });
        }));
        assert!(first.is_err());

        let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_fail_stop(&state, |value| {
                *value += 1;
            });
        }));
        let Err(payload) = second else {
            std::panic::panic_any("poisoned region accepted a later callback")
        };
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&QUERY_POISONED_MESSAGE)
        );
    }
}
