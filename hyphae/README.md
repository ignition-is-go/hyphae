# hyphae

A high-performance concurrent reactive programming library for Rust.

## Features

- **Fast reads** - Atomic value snapshots via `arc-swap`
- **Type-safe** - Compile-time checking with heterogeneous cell combinations
- **Thread-safe** - Safe concurrent access across threads
- **Dependency tracking** - Inspect and visualize cell relationships

## Quick Start

```rust
use hyphae::{
    Cell, JoinExt, MapExt, Materialize, Mutable, Signal, Watchable, flat,
};

let x = Cell::new(5);
let y = Cell::new(10);

// join stays lazy, then creates its required fan-in coalescing boundary
// when the chain is materialized.
let sum = x.clone().join(y).map(flat!(|a, b| a + b)).materialize();

// Subscribe to changes
let _guard = sum.subscribe(|signal| {
    if let Signal::Value(v) = signal {
        println!("Sum: {}", v);
    }
});

x.set(20); // prints "Sum: 30"
```

## Pipelines vs Cells

Pure operators (`map`, `filter`, `try_map`, `tap`, `map_ok`, `map_err`,
`catch_error`, `unwrap_or`) return a `Pipeline` — an uncompiled chain that
fuses closures at compile time. Call `.materialize()` to compile the chain
into a `Cell` you can subscribe to. There is no `Pipeline::subscribe` by
design: callers make the memoization decision explicit.

All pipeline surfaces use `Materialize<T, S>`. The seedness parameter selects
the result shape: `Definite` produces `Cell<T>`, while `Empty` produces
`Cell<Option<T>>` for operators such as `filter` that may suppress their
initial emission. Import `Materialize` to call `.materialize()`.

Operators that need state or multiple sources (`debounce`, `buffer_*`, `join`,
`merge`, `switch_map`, and others) are lazy pipelines too. Their state and any
required fan-in boundary are created only when the pipeline is installed.
Call `.materialize()` at the point where you need a cached value, `get()`, or
`subscribe()`.

Pipeline values are deliberately not `Clone`. To retain a source after an
operator consumes it, clone the source handle before building the pipeline. To
share one pipeline installation across several consumers, use `.share()`, or
materialize once and clone the resulting `Cell`.

Upgrading from Hyphae 2.x? See
[Migrating to Hyphae 3.0](https://github.com/ignition-is-go/hyphae/blob/main/docs/migrating-to-v3.md).

## Operators

Transform, combine, and filter reactive streams. Pure operators below
(`map`, `filter`, `catch_error`) return pipelines — call `.materialize()`
when you need a cell. Stateful operators such as `scan`, `debounce`, and
`throttle` are lazy pipelines too.

```rust
use std::time::Duration;
use hyphae::{
    CatchErrorExt, DebounceExt, FilterExt, MapExt, Materialize, ScanExt, ThrottleExt,
};

let doubled = x.map(|v| v * 2).materialize();
let filtered = x.filter(|v| *v > 10).materialize();
let running_sum = numbers.scan(0, |acc, x| acc + x).materialize();
let debounced = input.debounce(Duration::from_millis(100)).materialize();
let throttled = input.throttle(Duration::from_millis(50)).materialize();
let safe = fallible.catch_error(|_| default).materialize();
```

## Reactive Collections

```rust
use hyphae::{CellMap, Gettable, Materialize};

let users = CellMap::<String, User>::new();
let admin = users.get(&"admin".to_string()).materialize();

users.insert("admin".to_string(), User::new());
assert!(admin.get().is_some()); // updates automatically
```

Reactive collection views (`get`, `entries`, `items`, `keys`, `size`, `len`,
and `diffs`) expose pipelines too. Some currently reuse an internal cached cell,
so their terminal `.materialize()` is a no-op today; keeping the boundary in the
public contract lets those implementations become fully deferred later without
another API break.

## Map Queries vs CellMaps

Pure `CellMap` operators build consuming, non-`Clone` `MapQuery` plans. A plan's
shape is expressed with associated types (`MapQuery<Key = K, Value = V>`), and
semantic operators make cardinality and key behavior explicit:

- `select` / `select_by` filter without changing keys;
- `map_values` / `filter_map_values` preserve keys;
- `map_entries` / `filter_map_entries` may rekey; and
- `flat_map_entries` emits locally keyed one-to-many results.

`map_entries` and `filter_map_entries` require globally unique output keys and
panic synchronously after pre-mutation validation on collision.
`flat_map_entries` changes output identity to `(source_key, local_key)`: this
prevents cross-source collisions, but each source row must emit a local key at
most once. See the migration guide and [`map_query`](https://docs.rs/hyphae/latest/hyphae/map_query/)
for the full contracts.

Plans compose without observable intermediate maps. `.materialize()` is the
sole observation boundary: it consumes the plan, installs one subscription per
interned physical root, and returns the cached, subscribable output `CellMap`.
Materialize once and clone that `CellMap` when several consumers should share
one installation.

```rust
use hyphae::{CellMap, InnerJoinExt, MapQuery, MapValuesExt};

let users = CellMap::<String, &'static str>::new();
let scores = CellMap::<String, i32>::new();
users.insert("u1".into(), "alice");
scores.insert("u1".into(), 42);

let view = users
    .clone()
    .inner_join(scores.clone())
    .map_values(|user_id, (name, score)| format!("{user_id}:{name}:{score}"))
    .materialize();

assert!(view.contains_key(&"u1".to_string()));
```

Typed foreign-key joins use one zero-sized `ForeignKeyRelation` marker for each
semantic relationship. Its extractor returns `Some(foreign_key)` for a present
relationship and `None` for an absent optional relationship. The join targets
`IdFor<Relation::Parent>::MapKey`; it does not infer identity from the current
left payload. Repeated uses of the same raw physical right source and relation
reuse one relationship index within a materialized plan.

Query closures must be deterministic, externally side-effect-free, and
nonblocking. They may be invoked repeatedly or concurrently; invocation count,
order, and thread are not API guarantees. Output diff publication remains
deterministic by logical input/emission ordinal and synchronously settled before
the initiating source mutation returns. Hash-map and initial-snapshot iteration
order are not API contracts.

On native targets, eligible expensive join regions adaptively use Hyphae's
shared dedicated Rayon pool. Wasm executes them sequentially. `HYPHAE_WORKER_THREADS=0` disables the native
pool.

## Async Support

```rust
use hyphae::{Cell, AsyncWatchableExt};

let cell = Cell::new(0);
let mut stream = cell.to_stream();

while let Some(value) = stream.next().await {
    println!("Got: {}", value);
}
```

Requires the `async` feature flag.

## Profiling

The `profiling` feature is hyphae's single observability switch. It costs
nothing per cell and ~1% on the hot path:

- `Cell::notify` / `write_value` / `fanout` become `#[inline(never)]`, so
  sampling profilers resolve them as distinct frames instead of one folded
  symbol.
- Each fanout emits a `tracing` span (`hyphae.fanout`) tagged with the cell's
  `id`. hyphae only emits spans;
  the application attaches the subscriber (`tracing-flame`, `tracing-tracy`, …).
- `hyphae::profiling::pass` / `take_report` tally per-cell re-fires inside a
  measured propagation pass.

Pair-producing inner joins maintain row deltas: changing one right row visits
only its matching left rows, not every unchanged right row in the same bucket.

For live-cell counts and memory attribution, use a heap profiler
(jemalloc/`jeprof`, or `pprof`) rather than an in-process registry. See
[`docs/profiling.md`](docs/profiling.md).

## Migrating to Hyphae 4.0

Hyphae 4.0 removes API that did nothing or had no users, gives every public
item one import path, changes when some map writes are delivered, and adds
scheduling domains. Work through the list below; each item says what to change
and what to watch for.

### Expect contained panics in a shared drain

A subscriber or operator that panics while another thread's `batch` close
drains its write no longer unwinds into that unrelated `batch`. The drain logs
the panic at error level, fails the subscriber's child domain if it has one,
and goes on. A `batch` still resumes the panic of a drain that ran only its own
writes, and an unbatched `set` still panics in its own synchronous cascade. If
you relied on catching another component's panic around your own `batch`,
watch the `hyphae` error log or the subscriber's `Domain::failure` instead.

### Remove calls to deleted API

| Removed | Replacement |
| --- | --- |
| `Cell::with_name`, `CellMap::with_name`, `Source::with_name` | Delete the call. Cells no longer store a name; the `hyphae.fanout` profiling span carries `cell.id`. |
| `BackpressureExt::drop_oldest`, `BackpressureExt::sample_latest` | Delete the call. Both returned their input unchanged. |
| `BackpressureExt::drop_newest` and the `BackpressureExt` trait | None. |
| `FirstExt::first` | `take(1)`. |
| `Clock`, `MonotonicClock`, `Tick`, `TickGuard`, `TickSource`, `IntervalTickSource` | None. Use `interval_source` for a periodic tick. |
| `BoundedInput`, `OverflowPolicy`, `BoundedInputMetrics` | None. Write to a `Cell` or `Source` from the producer. |
| `BoundedOutput` | None. Subscribe and send each value into a channel you own. |
| `AsyncWatchableExt::to_stream_bounded` | `to_stream`. |
| `NestedMap::lookup_parent` | None. |
| `NestedMap::subscribe_parent` | `NestedMap::subscribe_grouped`, ignoring other parent keys. |
| `interval_precise`, `interval_precise_source` | `interval`, `interval_source`. Every timer runs on the same deadline reactor. |
| `interval_precise_with_elapsed`, `interval_precise_with_elapsed_source` | `interval_with_elapsed`, `interval_with_elapsed_source`. |
| `ParallelCell`, `ParallelExt::parallel` | Delete the call. Wide fan-out already runs on the scheduler's worker pool. |
| `DepNode::name`, `display_name`, `dependency_count`, `has_dependencies`, `dependency_tree`, `print_dependency_tree` | None. `DepNode` is now sealed and hidden; it is not an extension point. |
| `SubscriptionGuard::source`, `Cell::notify`, `Cell::own_keyed` | None; they are crate-private. |
| `scheduler::set_wave_threshold_for_test` | `scheduler::set_wave_threshold`, now documented and supported. |
| The `scheduler` Cargo feature | Delete it from `features = [...]`. The scheduler is always compiled. |
| `HYPHAE_WAVE_THREADS` | `HYPHAE_WORKER_THREADS`. |
| `HYPHAE_PAIR_JOIN_DELTA` | None. Pair joins always maintain row deltas. |

```rust
// 3.x
let tick = interval_precise_source(Duration::from_micros(4167));
let status = Cell::new(Status::Idle).with_name("status");

// 4.0
let tick = interval_source(Duration::from_micros(4167));
let status = Cell::new(Status::Idle);
```

Plan, pipeline and join-region structs such as `LeftJoinPlan`,
`MapValuesPlan`, `JoinRegion` and `JCons` are no longer exported. Operators
still return them, and their methods still work on the returned value, but code
cannot name them. Write `impl MapQuery` or `impl Materialize` where a signature
needs the type.

### Import every item from the crate root

Each public item now has one path. The `traits`, `operators` and `collections`
modules and the per-type modules (`cell`, `cell_map`, `cell_set`, `signal`,
`pipeline`, `map_query`, `source`, `subscription`, `nested_map`,
`constructors`, `async_support`) are private. Import their items from the
crate root.

| 3.x path | 4.0 path |
| --- | --- |
| `hyphae::cell::WeakCell` | `hyphae::WeakCell` |
| `hyphae::cell_map::MapWrite` | `hyphae::MapWrite` |
| `hyphae::pipeline::PipelineSeed` | `hyphae::PipelineSeed` |
| `hyphae::traits::CellValue`, `hyphae::traits::InnerJoinExt`, and every other `hyphae::traits::*` item | `hyphae::CellValue`, `hyphae::InnerJoinExt`, ... |
| `hyphae::signal::Signal` and every other item of a per-type module | `hyphae::Signal`, ... |
| `hyphae::scheduler::domain::Domain`, `hyphae::scheduler::domain::DomainError` | `hyphae::scheduler::Domain`, `hyphae::scheduler::DomainError` |
| `hyphae::scheduler::batch` | `hyphae::batch` |

`scheduler` is the one public module for general use. It holds `Domain`,
`DomainError`, `no_coalesce` and `set_wave_threshold`. The feature-gated
`profiling` and `region_calibration` modules stay as they are.

```rust
// 3.x
use hyphae::{cell::WeakCell, scheduler::domain::Domain, traits::CellValue};

// 4.0
use hyphae::{CellValue, WeakCell, scheduler::Domain};
```

### Check code that depends on delivery timing

- **Map diffs can arrive batched.** Adjacent row writes a batch makes to one
  map may be delivered as one `MapDiff::Batch` instead of separate diffs.
  Handle `MapDiff::Batch` wherever you match on `MapDiff`.
- **Each key's diffs arrive in store order, across threads.** A batch that
  writes a key another thread's open batch has also written is delivered when
  that batch closes, not when its own `batch` call returns. An unbatched write
  that follows another thread's delivery to the same key may return before it
  is delivered. Wait on the cell or call `Domain::flush` instead of assuming a
  write has propagated when it returns.
- **A write can return before it is delivered.** A write made outside a batch
  while another thread has a batch open, or is draining, is delivered by that
  thread's drain after the write has returned. `hyphae::scheduler::settle()`
  blocks until every root write that returned before the call has been
  propagated. It needs no child domain.
- **`switch_map` keeps its inner for an equal outer value.** It no longer calls
  its closure or re-emits when the outer value equals the one the current inner
  was built from. A completed or errored inner is still rebuilt.
- **`batch` is always available.** Default-feature builds now contain the
  scheduler, and join regions may run on the worker pool.

### Expect two-join plans to fail stop after a panic

A panic in a callback of two consecutive key-preserving left joins now poisons
the materialized query, as it already did for three or more joins. The failed
write publishes none of its changes, and every later write to any root of that
query panics with `"hyphae join region is poisoned after a prior callback
panic"`. In 3.x the plan kept running on the state the panic left behind.
Rebuild the query after a callback panic.

### Adopt scheduling domains where you need isolation

Programs that never create a `scheduler::Domain` behave as before: every cell
is a root cell. Child domains add rules that panic when broken:

- A child may depend on a root cell; a root cell may not depend on a child, and
  siblings may not depend on each other. Use `Cell::try_own` to get a
  `DomainError` instead of a panic.
- A write from one domain's propagation to another domain's cell, including a
  `CellMap`, panics with `DomainError::CrossDomainWrite`. Cross with
  `Domain::hand_off` instead.
- Entering root or a sibling from a child's wave panics with
  `DomainError::EnterAgainstFlow`.

Upgrading from Hyphae 2.x? Read
[Migrating to Hyphae 3.0](https://github.com/ignition-is-go/hyphae/blob/main/docs/migrating-to-v3.md)
first.

## License

MIT OR Apache-2.0
