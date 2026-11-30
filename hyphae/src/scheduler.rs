//! Propagation scheduler — deferred, ordered, glitch-free flushes under an
//! explicit [`batch`](crate::batch) boundary.
//!
//! Outside a [`batch`](crate::batch) (and outside a drain), propagation takes hyphae's
//! synchronous eager-push path on the writing thread.
//!
//! # Model
//!
//! Outside a batch the tick is inactive and [`Cell::notify`] runs the
//! synchronous cascade. Inside [`batch`](crate::batch), each `notify` instead **enqueues** a
//! deferred `(write_value, fanout)` op keyed by cell id, at the cell's
//! **height** (`1 + max(dep.height)`; sources are 0). Enqueues **coalesce**
//! last-write-wins per cell within the tick. The queue **drains in
//! non-decreasing height order**, settling each cell's value then running its
//! fanout (which enqueues its subscribers at strictly greater heights).
//!
//! So every height-`k` cell settles before any height-`k+1` subscriber runs,
//! and a multi-input node (a diamond's join) is popped **once**, after every
//! lower input has coalesced into it — it emits once per tick with the settled
//! value instead of once per input arrival. That is the glitch-freedom: the
//! redundant re-fires a synchronous diamond makes are collapsed.
//!
//! # Cross-thread model
//!
//! The tick queue is process-wide, not per-thread. This is load-bearing, not
//! an implementation detail: hyphae ships timer/interval constructors as the
//! documented way to build `.batched()` fan-out sources (clock/interval ticks
//! feeding a wide reactive graph — exactly the case `.batched()`'s own docs
//! recommend it for), and those timers, plus ordinary application code
//! running on an async runtime's worker pool, routinely touch overlapping
//! cell graphs from different threads. A per-thread tick queue gives each
//! thread its own "exactly once, glitch-free" guarantee in isolation, but two
//! threads' batches converging on a shared downstream cell aren't coordinated
//! with each other at all: a genuine value change from one thread's batch can
//! be silently overwritten by the other's before any subscriber observes it,
//! with no error — just updates that stop arriving, intermittently, depending
//! on how the OS scheduled the two threads that tick. That failure mode is
//! *worse* than the synchronous eager path's redundant re-fires, so the
//! scheduler serializes every thread's deferred ops through one shared queue
//! instead of promising a guarantee it can only keep within a single thread.
//!
//! Concretely: [`enqueue`] and [`drain`] share one `Mutex`-protected queue.
//! Deferral is gated by `depth > 0 || draining` (a `batch()` open anywhere,
//! or a drain in flight). A write a thread makes inside its own open batch is
//! **staged** on that thread and reaches the queue only when the thread's
//! outermost `batch()` closes, in one step under the lock. A batch is
//! therefore atomic to observers: a drain, on any thread, runs all of a
//! batch's writes or none of them, never the first half while the batch is
//! still open. A write from a thread that holds no batch, made while another
//! thread's batch is open, goes straight to the queue as before. Draining is
//! **claimed at a thread's outermost `batch()` close** by whichever such
//! close finds `draining` false and the queue non-empty; it sets `draining` (the single-drainer mutex) and drains the
//! queue empty in short bursts, then clears `draining` the instant the queue
//! runs dry. Crucially there is **no park and no "wait for the count to
//! quiesce" loop**: a thread never pins itself as a persistent drainer, so a
//! peer that keeps opening batches can't starve it. Draining hands off across
//! close boundaries instead — an op enqueued after one drain releases is
//! drained by the next outermost close that observes pending work. This is
//! strand-free because a drain's empty-check and its `draining = false`
//! release happen together under the lock: an op enqueued before that release
//! is popped by the drain; one enqueued after is seen by the next close. The
//! lock is never held while running a popped op or a `batch()`'s `f()` — both
//! may re-enter `enqueue`/`batch` for their own fanout/nesting, which would
//! deadlock against a self-held lock otherwise.
//!
//! A `CellMap` or `CellSet` stores its rows when a write is made, before the
//! batch that made the write commits. Two batches that store rows for the
//! same key commit as one group, in one step, when the later of them closes,
//! so the diffs of a key reach the queue in the order its rows were stored.
//! A batch that closes first leaves its writes with the group and returns.
//! It never waits. See [`order`].
//!
//! This means `batch()`'s "settled by the time this call returns" guarantee
//! still holds for same-thread nesting (the outer frame on the same call
//! stack drains before it returns, as before) but is *not* guaranteed for two
//! genuinely concurrent callers on different threads — a non-drainer call may
//! return slightly before the drainer has processed its contribution. No
//! update is ever lost or reordered across the height boundary because of
//! this (the drainer will still process it before giving up); only the exact
//! instant "propagation from this specific call is externally visible"
//! becomes slightly fuzzy under real cross-thread contention, which no code
//! today depends on (there was no cross-thread coordination to depend on
//! before this).
//!
//! A write made outside a batch is deferred the same way when another thread
//! has a batch open or is draining: it returns, and that thread's drain
//! delivers it. A thread that has to read what such a write produced calls
//! [`settle`], which blocks until every root write that returned before the
//! call has been propagated.
//!
//! # Scheduling domains
//!
//! "Process-wide" above describes the **root domain**, which holds every cell
//! of a program that never creates a child [`Domain`]. Each child domain has a
//! tick of its own with the same rules, so one child's batches and drains
//! never wait on root's or a sibling's. Everything in this module works on
//! one domain's tick: `notify` picks it from the cell, [`batch`](crate::batch) from the
//! calling thread's ambient domain. A thread running one domain's
//! propagation writes only that domain. See [`Domain`] for the boundary
//! between root and its children.
//!
//! # Wave-parallel draining, cheaply
//!
//! Two cells at the *same* height can never depend on each other (height is
//! `1 + max(dep.height)`, so a dependency would force a strictly greater
//! height), which makes same-height ops mathematically safe to run
//! concurrently — the same principle spreadsheet engines like Excel's
//! multithreaded recalculation use: build the dependency chain once, cheaply,
//! then dispatch each *known-independent* level of it in bulk.
//!
//! An earlier version of this module took that further than it needed to: it
//! sharded the *queue itself* by height (a `DashMap`-backed bucket per
//! height, with its own lock, plus bookkeeping to move a coalescing cell's
//! entry between buckets if its height changed mid-tick) so that pushes at
//! different heights wouldn't contend on one lock. Measured against both a
//! plain single-cell/diamond microbenchmark and a dedicated multi-thread
//! contention benchmark, it was slower in *every* case — the fixed per-push
//! cost of that sharding exceeded whatever contention it avoided, even under
//! genuine concurrent load (a trivial 4-cell diamond went from ~650ns to
//! ~8µs; 8-thread contention throughput dropped from ~2M elem/s to ~1M elem/s).
//! The mistake was sharding the cheap, frequent *enqueue* path to serve the
//! rarer, bulkier *drain* path.
//!
//! Each ordinary pending cell stores its operation inline in one ordered frontier
//! record. Only cells with several arrival-ordered event/terminal operations
//! use reusable arena storage. Repeated coalescing writes replace the inline
//! operation directly. Parallel dispatch stays on the drain side, once per height
//! rather than once per push: [`SharedTick::pop_min_height_into`]
//! pulls every op at the current minimum height out in one locked pass, grouped
//! by cell, and [`run_wave`] runs those groups — sequentially if there are few
//! (the common/resting case: a join has 2 inputs, most fan-out is a handful of
//! subscribers, and a pool dispatch's overhead alone would dwarf that), or
//! across Hyphae's shared dedicated worker pool if the wave crosses
//! [`WAVE_THRESHOLD`] (genuinely wide fan-out — many independent cells settling
//! at once). That threshold defaults high and the pool is built lazily and
//! sized small on purpose: real graphs are overwhelmingly deep rather than
//! wide, and dispatching resting `.batched()` timer waves through a big shared
//! pool was measured burning most of a process's CPU at idle for no gain (see
//! [`DEFAULT_WAVE_THRESHOLD`]).
//!
//! Sharding by connected component (so genuinely unrelated graphs never share
//! a lock at all, instead of sharding by a graph-agnostic height number that
//! unrelated graphs still collide on) would help the "many unrelated threads"
//! case further, but needs its own careful design — dynamic topology changes
//! would require a concurrent union-find to merge domains safely — and
//! wasn't pursued here; dispatch still depends on the width of the current
//! height wave.
//!
//! `join`/`join_vec`'s implementations were also hardened for this: both used
//! to have each input side independently peek at a sibling's `.get()` to
//! build a combined value, which is safe only if the sides can never run at
//! the literal same instant — true before wave-parallel draining existed, not
//! true once a wave can genuinely run two same-height ops concurrently. Both
//! now hold a lock across their entire update-and-notify sequence so
//! whichever side's push lands last in the coalescing slot is guaranteed to
//! reflect both sides' latest values, not a stale peek at one that hadn't
//! updated yet.
//!
//! # Panics in a drain
//!
//! A drain runs ops other threads queued, so a subscriber's panic in it is not
//! the drainer's by default. Every op's panic is caught, logged at error level
//! and, in a child domain, fails that domain. The drainer's batch resumes the
//! first one only when the wave that raised it was popped while the tick held
//! nothing but that batch's commit and the drain's own fanout
//! (`SharedTick::foreign` is false). That holds for every single-threaded
//! batch, so a batch's own broken subscriber still fails loudly in it. Under
//! cross-thread contention the check is conservative: a panic of the batch's own
//! writes may be logged instead of resumed, but a panic of another thread's
//! writes is never resumed into it. Delivering each panic to the thread that
//! wrote its op is not possible: that thread may have returned before the
//! drain ran, and coalescing merges several writers' ops into one.
//!
//! # Scope (Phase 0)
//!
//! Coalescing is last-write-wins, which is correct for **behavior** cells
//! (`map`/`filter`/`join`/`switch_map` — latest-value semantics, exactly where
//! the glitch lives). It is **not** correct for **event** operators
//! (`scan`/`pairwise`/`buffer`/`zip`/`merge`), where dropping an intermediate
//! value changes the result; scoping the opt-in away from those is the next
//! phase. Height is memoized per tick (topology is assumed stable within a
//! tick); recompute-at-pop for `switch_map` rewiring mid-drain is a later phase
//! too.
//!
//! Because a batch defers value settlement to the drain, a cell read *inside*
//! the batch (before the closing brace) still sees its pre-batch value — the
//! glitch-free trade-off, and the reason this is opt-in.

use std::{
    cell::RefCell,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use parking_lot::{Condvar, Mutex};
use rustc_hash::FxHashMap;
use uuid::Uuid;

use crate::traits::DepNode;

pub(crate) mod domain;
mod frontier;
pub(crate) mod order;
mod ready;

use domain::DomainInner;
pub use domain::{Domain, DomainError};
use order::{Claim, Groups, Writer};
use ready::{PendingRun, ReadyQueue, Wave};

thread_local! {
    /// Reentrancy depth of the active [`no_coalesce`] construction scope on
    /// THIS thread. Construction-time only, so it stays thread-local: the
    /// resulting stamp is baked onto each cell at birth (see
    /// [`birth_no_coalesce`]) and rides the cell for its lifetime — no
    /// per-tick, cross-thread coordination is needed for it, unlike the tick
    /// queue below.
    static NO_COALESCE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// THIS thread's batch records, one per domain it holds a batch on. A
    /// write this thread makes to a cell of a domain it holds a batch on is
    /// staged in the record and reaches the shared tick only when the
    /// thread's outermost batch of that domain closes, all at once. Until
    /// then no drain, on any thread, can run part of the batch. A record
    /// whose batch has closed stays, empty, for the thread's next batch, so
    /// a steady stream of batches neither builds a record nor allocates.
    static OPEN_BATCHES: RefCell<Vec<OpenBatch>> = const { RefCell::new(Vec::new()) };
    /// How many of [`OPEN_BATCHES`] are open, readable without borrowing
    /// it. A thread that holds no batch pays one load to learn it has
    /// nothing to stage.
    static OPEN_BATCH_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The tick whose wave THIS thread is running ops of, [`NO_WAVE`] when
    /// none. A write made here is part of that drain's own work.
    static WAVE_TICK: std::cell::Cell<u64> = const { std::cell::Cell::new(NO_WAVE) };
    /// Whether THIS thread is inside a delivery: an eager cascade, a drain or
    /// a child worker's unit. Kept in every program, unlike [`domain`]'s
    /// record of which domain is propagating, which starts with the first
    /// child domain. [`settle`] and [`Domain::flush`] refuse to wait on a
    /// thread that is delivering.
    static ACTIVITY: std::cell::Cell<Activity> = const { std::cell::Cell::new(Activity::Idle) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Idle,
    Delivering,
}

/// Marks this thread as delivering until dropped. Held by the outermost
/// delivery on the thread only.
pub(crate) struct Delivering(());

impl Delivering {
    /// `None` when this thread is already delivering.
    // NOTE(ts): a delivery nested in another only reads the mark. Counting
    // depth instead makes every level of a cascade wait for the previous
    // level's store, which measured 1 to 3% on `runtime_baseline`'s
    // 128-cell `deep_chain`.
    #[inline]
    pub(crate) fn enter() -> Option<Self> {
        match ACTIVITY.get() {
            Activity::Idle => {
                ACTIVITY.set(Activity::Delivering);
                Some(Self(()))
            }
            Activity::Delivering => None,
        }
    }
}

impl Drop for Delivering {
    #[inline]
    fn drop(&mut self) {
        ACTIVITY.set(Activity::Idle);
    }
}

const NO_WAVE: u64 = u64::MAX;

/// Whether this thread is running ops of tick `id`'s current drain.
#[inline]
fn in_wave_of(id: u64) -> bool {
    WAVE_TICK.get() == id
}

/// Marks this thread as running tick `id`'s drain until dropped. Nestable: a
/// child's drain can run inside a root wave on the same thread.
struct InWave(u64);

impl InWave {
    fn enter(id: u64) -> Self {
        Self(WAVE_TICK.replace(id))
    }
}

impl Drop for InWave {
    fn drop(&mut self) {
        WAVE_TICK.set(self.0);
    }
}

/// Largest staging list kept for reuse. A batch that staged more gives its
/// memory back.
const SPARE_STAGING_LIMIT: usize = 256;

/// One write staged by an open batch.
struct Staged {
    id: Uuid,
    height: u64,
    coalesce: bool,
    /// The batch's [`OpenBatch::stamp`] when this was last written. Orders
    /// the writes of batches that commit as one group.
    stamp: u64,
    run: PendingRun,
}

/// One thread's batch on one domain.
struct OpenBatch {
    domain: u64,
    /// Same-thread nesting. Only the close that brings this to zero commits.
    /// Zero for a closed record kept for reuse.
    nest: u32,
    staged: Vec<Staged>,
    /// Index in `staged` of each cell's latest write and whether it coalesces.
    /// Empty until `staged` outgrows [`STAGED_SCAN`].
    latest: FxHashMap<Uuid, (usize, bool)>,
    /// Stamp of the last row this batch stored under a
    /// [`WriteOrder`](order::WriteOrder), 0 before the first. A stamp is
    /// later than that of every row stored before it in the same store and
    /// of every earlier one of this batch.
    stamp: u64,
    /// This batch as a pending writer. `None` until it stores such a row.
    writer: Option<Arc<Writer>>,
    /// The stores it holds keys pending on, released when its writes are in
    /// the tick.
    claims: Vec<Claim>,
}

/// What a thread's outermost batch held when it closed.
struct ClosedBatch {
    staged: Vec<Staged>,
    writer: Option<Arc<Writer>>,
    claims: Vec<Claim>,
}

/// Longest staging list searched linearly for a cell's latest write. Most
/// batches write a handful of cells and never build the index.
const STAGED_SCAN: usize = 8;

impl OpenBatch {
    const fn is_open_on(&self, domain: u64) -> bool {
        self.nest > 0 && self.domain == domain
    }

    /// Stage `op`. A coalescing write whose cell's latest staged write also
    /// coalesces takes that write's place, exactly as the tick would coalesce
    /// the two, and the superseded write is returned for the caller to drop.
    #[inline]
    fn stage(&mut self, mut op: Staged) -> Option<PendingRun> {
        op.stamp = self.stamp;
        let indexed = self.staged.len() > STAGED_SCAN;
        if indexed && self.latest.is_empty() {
            for (index, staged) in self.staged.iter().enumerate() {
                self.latest.insert(staged.id, (index, staged.coalesce));
            }
        }
        let prior = if indexed {
            self.latest.get(&op.id).copied()
        } else {
            self.staged
                .iter()
                .rposition(|staged| staged.id == op.id)
                .and_then(|index| Some((index, self.staged.get(index)?.coalesce)))
        };
        if let Some((index, true)) = prior
            && op.coalesce
            && let Some(slot) = self.staged.get_mut(index)
        {
            slot.height = op.height;
            // The cell now holds this write, so it follows whatever another
            // batch of the same group wrote before it.
            slot.stamp = op.stamp;
            return Some(std::mem::replace(&mut slot.run, op.run));
        }
        if indexed {
            self.latest.insert(op.id, (self.staged.len(), op.coalesce));
        }
        self.staged.push(op);
        None
    }
}

/// Record one more open batch of `domain` on this thread. Returns whether
/// it is the thread's outermost batch of `domain`.
fn open_batch(domain: u64) -> bool {
    OPEN_BATCHES.with_borrow_mut(|open| {
        if let Some(batch) = open.iter_mut().find(|batch| batch.is_open_on(domain)) {
            batch.nest = batch.nest.saturating_add(1);
            return false;
        }
        match open.iter_mut().find(|batch| batch.nest == 0) {
            Some(batch) => {
                batch.domain = domain;
                batch.nest = 1;
            }
            None => open.push(OpenBatch {
                domain,
                nest: 1,
                staged: Vec::new(),
                latest: FxHashMap::default(),
                stamp: 0,
                writer: None,
                claims: Vec::new(),
            }),
        }
        OPEN_BATCH_COUNT.set(OPEN_BATCH_COUNT.get().saturating_add(1));
        true
    })
}

/// Whether this thread holds an open batch of `domain`.
pub(crate) fn holds_open_batch(domain: u64) -> bool {
    with_open_batch(domain, |_| ()).is_some()
}

/// Run `f` on this thread's open batch of `domain`, if it holds one.
fn with_open_batch<R>(domain: u64, f: impl FnOnce(&mut OpenBatch) -> R) -> Option<R> {
    if OPEN_BATCH_COUNT.get() == 0 {
        return None;
    }
    OPEN_BATCHES.with_borrow_mut(|open| {
        open.iter_mut()
            .find(|batch| batch.is_open_on(domain))
            .map(f)
    })
}

/// Close one batch of `domain` on this thread. Returns what it held when it
/// was the thread's outermost batch of that domain.
fn close_batch(domain: u64) -> Option<ClosedBatch> {
    OPEN_BATCHES.with_borrow_mut(|open| {
        let batch = open.iter_mut().find(|batch| batch.is_open_on(domain))?;
        batch.nest = batch.nest.saturating_sub(1);
        if batch.nest > 0 {
            return None;
        }
        OPEN_BATCH_COUNT.set(OPEN_BATCH_COUNT.get().saturating_sub(1));
        batch.stamp = 0;
        if !batch.latest.is_empty() {
            batch.latest = FxHashMap::default();
        }
        Some(ClosedBatch {
            staged: std::mem::take(&mut batch.staged),
            writer: batch.writer.take(),
            claims: std::mem::take(&mut batch.claims),
        })
    })
}

/// Give a committed batch's emptied lists back to a closed record of this
/// thread, so its next batch reuses them, unless they grew large.
fn recycle_lists(staged: Vec<Staged>, claims: Vec<Claim>) {
    if staged.capacity() > SPARE_STAGING_LIMIT || claims.capacity() > SPARE_STAGING_LIMIT {
        return;
    }
    OPEN_BATCHES.with_borrow_mut(|open| {
        if let Some(batch) = open
            .iter_mut()
            .find(|batch| batch.nest == 0 && batch.staged.capacity() == 0)
        {
            batch.staged = staged;
            batch.claims = claims;
        }
    });
}

/// Stage `run` in this thread's open batch of `domain`, or give it back when
/// the thread holds none.
fn stage(
    domain: u64,
    id: Uuid,
    node: &dyn DepNode,
    terminal: bool,
    run: PendingRun,
) -> Result<(), PendingRun> {
    if OPEN_BATCH_COUNT.get() == 0 {
        return Err(run);
    }
    // Walking the dependencies can drop a node, and a dropping node can write.
    // Neither may happen while the staging list is borrowed.
    let height = compute_height(node);
    let coalesce = !node.no_coalesce() && !terminal;
    let superseded = OPEN_BATCHES.with_borrow_mut(|open| {
        match open.iter_mut().find(|batch| batch.is_open_on(domain)) {
            Some(batch) => Ok(batch.stage(Staged {
                id,
                height,
                coalesce,
                stamp: 0,
                run,
            })),
            None => Err(run),
        }
    })?;
    // A superseded write can own the last handle of a cell, whose drop may
    // write again, so it is destroyed once the list is no longer borrowed.
    drop(superseded);
    Ok(())
}

/// Hides this thread's open batch of one domain while the thread drains that
/// domain's tick, so a write made by a drained op goes to the tick instead of
/// into the batch. Restores the batch when dropped.
struct SuspendedBatch(Option<OpenBatch>);

impl SuspendedBatch {
    fn of(domain: u64) -> Self {
        if OPEN_BATCH_COUNT.get() == 0 {
            return Self(None);
        }
        Self(OPEN_BATCHES.with_borrow_mut(|open| {
            let index = open.iter().position(|batch| batch.is_open_on(domain))?;
            let batch = open.swap_remove(index);
            OPEN_BATCH_COUNT.set(OPEN_BATCH_COUNT.get().saturating_sub(1));
            Some(batch)
        }))
    }
}

impl Drop for SuspendedBatch {
    fn drop(&mut self) {
        if let Some(batch) = self.0.take() {
            OPEN_BATCHES.with_borrow_mut(|open| open.push(batch));
            OPEN_BATCH_COUNT.set(OPEN_BATCH_COUNT.get().saturating_add(1));
        }
    }
}

/// One domain's propagation tick queue (the root domain's is the process-wide
/// [`TICK`], a child domain's lives in its [`DomainInner`]): height-ordered and
/// last-write-wins-coalesced per cell (see module docs). Every thread's
/// deferred ops share this one structure — the `Mutex` is what makes
/// [`batch`](crate::batch)'s glitch-free guarantee a cross-thread one instead of a
/// per-thread one that silently doesn't hold at the seams where two threads'
/// timers/dispatch converge on a shared cell.
struct SharedTick {
    ready: ReadyQueue,
    /// Batches that must commit together to keep a store's diffs in the
    /// order its rows were stored (see [`order`]).
    groups: Groups,
    /// Whether the queue holds work its drainer did not write. False only
    /// while every queued op came from the batch whose close claimed the
    /// drain, or from that drain's own waves. A panic raised by a wave
    /// popped while this is false belongs to the drainer's batch and is
    /// resumed there; any other is reported and contained (see [`drain`]).
    foreign: bool,
    /// How many times a drain has released this tick with nothing queued.
    /// Every op committed before such a release has run, so a thread waiting
    /// in [`quiesce`] is done at the first one after it began, however busy
    /// the tick is again by the time it looks.
    dry: u64,
}

impl SharedTick {
    fn new() -> Self {
        Self {
            ready: ReadyQueue::new(),
            groups: Groups::default(),
            foreign: true,
            dry: 0,
        }
    }

    /// Put `staged` in the queue in order. Each entry is left holding the
    /// closure its write superseded, or a no-op, for the caller to drop once
    /// the tick is unlocked; collecting them in a list of their own would
    /// allocate while the tick is held.
    fn commit(&mut self, staged: &mut [Staged]) {
        for op in staged {
            let run = std::mem::replace(&mut op.run, Box::new(|| {}));
            if let Some(old) = self.enqueue_locked(op.id, op.height, op.coalesce, run) {
                op.run = old;
            }
        }
    }

    /// Enqueue `run` for cell `id` at `height`. When `coalesce` is true and the
    /// cell is already queued, its previous op is dropped (last-write-wins).
    /// When false (a `no_coalesce` cell), every op is kept as a distinct
    /// arrival-ordered key so event semantics survive.
    ///
    /// Kept out of line so its two callers, [`enqueue`] and a batch's commit,
    /// share one copy with the queue's insert path inlined into it.
    #[inline(never)]
    fn enqueue_locked(
        &mut self,
        id: Uuid,
        height: u64,
        coalesce: bool,
        run: Box<dyn FnOnce() + Send>,
    ) -> Option<PendingRun> {
        self.ready.enqueue(id, height, coalesce, run)
    }

    /// Move every op at the current minimum height into `wave`, **grouped by
    /// cell id**, each group in arrival order; `false` if the frontier is empty.
    ///
    /// The parallel unit is a *cell*, not an op. Distinct groups are distinct
    /// cells at the same height — mathematically independent (see [`run_wave`]'s
    /// docs), safe to run concurrently. Ops **within** a group all target the
    /// same cell: a `no_coalesce` cell can have several ops queued here at once,
    /// and running its value-settle + fanout concurrently with itself would both
    /// reorder its events and invoke its subscribers on two threads at once. So
    /// a group must run sequentially in arrival order. A coalescing cell can
    /// also have terminal or event operations in its group.
    #[inline]
    fn pop_min_height_into(&mut self, wave: &mut Wave) -> bool {
        self.ready.pop_min_height_into(wave)
    }
}

static TICK: LazyLock<Mutex<SharedTick>> = LazyLock::new(|| Mutex::new(SharedTick::new()));

/// The root tick's [`TickState`].
static TICK_STATE: TickState = TickState::new();

/// How many batches are open on one domain's tick, summed across every
/// thread, and whether a drain of it is in flight, in one word. A fresh
/// `notify` defers whenever either is set (a batch is open anywhere, or a
/// drain is running and a popped op's fanout must enqueue into it rather than
/// cascade eagerly), so [`tick_active`] is one relaxed load and is never
/// false while the reading thread holds a batch.
///
/// Opening a batch only adds to the count, without the tick lock: an open
/// racing another thread's write is unordered with it either way. Everything
/// else changes under the tick lock, and every decision made from the word is
/// made under the lock: a close's decrement and its drain claim, a drain's
/// release, and `enqueue`'s choice to defer. An op enqueued because a batch
/// was counted is therefore seen by that batch's close, which takes the lock
/// after it, so no op is stranded.
///
/// At most one thread drains a tick at a time; the draining bit is that
/// mutual exclusion. A thread's outermost [`batch`](crate::batch) close claims the drain
/// only if nobody holds it and there's pending work, and the drainer clears
/// it the instant the queue runs empty. No thread ever *parks* as a
/// persistent drainer — draining happens in short bursts at batch-close
/// boundaries and is handed off via this bit, so a thread that keeps opening
/// batches can never starve the drainer.
pub(crate) struct TickState(AtomicU64);

impl TickState {
    const DRAINING: u64 = 1;
    const BATCH: u64 = 2;

    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Whether a fresh notify defers. Lock-free.
    #[inline]
    fn active(&self) -> bool {
        self.0.load(Ordering::Relaxed) != 0
    }

    /// Count one more open batch. Needs no lock.
    #[inline]
    fn open(&self) {
        self.0.fetch_add(Self::BATCH, Ordering::Relaxed);
    }

    /// Count one batch fewer and, when `claim`, take the drain, which the
    /// caller has seen nobody holds. Under the tick lock.
    #[inline]
    fn close(&self, _locked: &SharedTick, claim: bool) {
        let delta = if claim {
            Self::BATCH - Self::DRAINING
        } else {
            Self::BATCH
        };
        self.0.fetch_sub(delta, Ordering::Relaxed);
    }

    /// Whether any batch is open. Under the tick lock.
    #[inline]
    fn any_open(&self, _locked: &SharedTick) -> bool {
        self.0.load(Ordering::Relaxed) >= Self::BATCH
    }

    /// Whether a drain is in flight. Under the tick lock.
    #[inline]
    fn draining(&self, _locked: &SharedTick) -> bool {
        self.0.load(Ordering::Relaxed) & Self::DRAINING != 0
    }

    /// Claim or release the drain. Under the tick lock.
    #[inline]
    fn set_draining(&self, _locked: &SharedTick, draining: bool) {
        if draining {
            self.0.fetch_or(Self::DRAINING, Ordering::Relaxed);
        } else {
            self.0.fetch_and(!Self::DRAINING, Ordering::Relaxed);
        }
    }
}

/// Signalled whenever the root drain is released, for a thread waiting in
/// [`quiesce`] for the root tick to go quiet.
static TICK_RELEASED: Condvar = Condvar::new();

/// One domain's tick: the root tick is the process-wide static, a child's is a
/// field of its [`DomainInner`]. Everything below operates on a `TickRef`, so
/// the root and child paths are the same code.
#[derive(Clone, Copy)]
struct TickRef<'a> {
    id: u64,
    queue: &'a Mutex<SharedTick>,
    state: &'a TickState,
    released: &'a Condvar,
    child: Option<&'a Arc<DomainInner>>,
}

impl<'a> TickRef<'a> {
    fn of(domain: Option<&'a Arc<DomainInner>>) -> Self {
        domain.map_or_else(
            || Self {
                id: domain::ROOT_ID,
                queue: &TICK,
                state: &TICK_STATE,
                released: &TICK_RELEASED,
                child: None,
            },
            |child| Self {
                id: child.id,
                queue: &child.tick,
                state: &child.state,
                released: &child.released,
                child: Some(child),
            },
        )
    }
}

/// The node's propagation height. Heights are maintained incrementally as
/// edges are added (see `crate::cell::raise_height`), so this is one atomic
/// load for a cell.
fn compute_height(node: &dyn DepNode) -> u64 {
    node.height()
}

/// Whether a batch is active on any thread for `domain`'s tick (`None` is
/// root). Cheap — one relaxed atomic load. This is the single check `notify`
/// pays on the synchronous hot path when no batch is open.
#[inline]
pub(crate) fn tick_active(domain: Option<&Arc<DomainInner>>) -> bool {
    domain.map_or_else(|| TICK_STATE.active(), |child| child.state.active())
}

/// Defer `run` for cell `id` (height computed from `node`) if a batch is open
/// anywhere, re-validated under the lock; otherwise run it immediately,
/// synchronously, on the calling thread. Called by `notify` as a same-lock
/// combined check-and-act — splitting the check and the enqueue across two
/// lock acquisitions would reopen a stranding race (a batch closing in the
/// gap between them).
///
/// `terminal` is true for a `Complete`/`Error` notify. A terminal op is never
/// coalesced: an operator that emits a value **and then completes** in one
/// callback (e.g. `take`'s last element, `last`) enqueues `Value` then
/// `Complete` for the same cell in one batch, and if the terminal coalesced it
/// would last-write-wins-drop the value it follows — the final value would
/// silently vanish under `batch` (confirmed by repro). Kept non-coalescing, the
/// terminal takes a later position in its cell group, so the value drains
/// first and the terminal after it. The queue preserves arrival order for
/// later operations too; completion only takes effect when its operation runs.
pub(crate) fn enqueue(
    domain: Option<&Arc<DomainInner>>,
    id: Uuid,
    node: &dyn DepNode,
    terminal: bool,
    run: Box<dyn FnOnce() + Send>,
) {
    let tick = TickRef::of(domain);
    // A write this thread makes inside its own open batch is staged, so no
    // drain can run it before the rest of that batch.
    let run = match stage(tick.id, id, node, terminal, run) {
        Ok(()) => return,
        Err(run) => run,
    };
    let mut guard = tick.queue.lock();
    // Defer only if a batch is open somewhere, or a drain is in flight (a
    // popped op's fanout must land in the current drain's queue, not cascade
    // eagerly). Otherwise run synchronously on this thread — the default
    // eager path. Re-validated here under the lock, so a stale `TICK_ACTIVE`
    // hint can't strand an op in a queue nobody will drain.
    if !tick.state.active() {
        drop(guard);
        let _scope = domain::enter_propagation(domain);
        run();
        return;
    }
    let height = compute_height(node);
    let coalesce = !node.no_coalesce() && !terminal;
    if !in_wave_of(tick.id) {
        guard.foreign = true;
    }
    let displaced = guard.enqueue_locked(id, height, coalesce, run);
    drop(guard);
    // Captured values can own Cells whose final Drop re-enters scheduler paths.
    // Never destroy a superseded closure while holding the process-wide tick.
    drop(displaced);
}

/// Default minimum number of distinct-cell *groups* in one height-wave before
/// dispatching it across the wave pool is worth the cost. Overridable at
/// startup via `HYPHAE_WAVE_THRESHOLD`.
///
/// This is deliberately high. An earlier version used `8`, which made resting
/// `Source::batched()` timer ticks — which produce wide same-height waves
/// continuously — dispatch through rayon's *global* pool nonstop, burning >50%
/// of cycles in crossbeam-epoch pinning + work-steal loops (~750% CPU at idle
/// on a 24-core box) to parallelize waves whose per-group work is a trivial
/// `Cell::fanout`. Real reactive graphs are overwhelmingly deep, not wide: even
/// a heavy 1s+ rebuild wave was measured using only 1–2 cores, so parallel
/// dispatch buys little and its fixed per-wave cost is pure loss at rest. A high
/// threshold keeps the common/resting case sequential — and because
/// the shared worker pool is built lazily, so a process whose waves never cross it spawns
/// zero wave threads and pays zero idle cost.
// Rack emitter/state-frame calibration found cheap 64/128-cell waves were
// 5.7–7.7x faster sequentially. Keep wider waves eligible for compute-heavy
// callbacks; applications with expensive narrow waves can explicitly use 64.
const DEFAULT_WAVE_THRESHOLD: usize = 256;

fn env_usize(key: &str) -> Option<usize> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

/// Group threshold, seeded once from `HYPHAE_WAVE_THRESHOLD` or the default.
/// Atomic so [`set_wave_threshold`] can change it at runtime; the steady-state
/// read is a single relaxed load.
static WAVE_THRESHOLD: LazyLock<AtomicUsize> = LazyLock::new(|| {
    AtomicUsize::new(env_usize("HYPHAE_WAVE_THRESHOLD").unwrap_or(DEFAULT_WAVE_THRESHOLD))
});

#[cfg(not(target_arch = "wasm32"))]
fn wave_threshold() -> usize {
    WAVE_THRESHOLD.load(Ordering::Relaxed)
}

/// Set how many distinct cells a same-height wave must contain before the
/// scheduler runs it on the shared worker pool.
///
/// Waves with fewer cells run sequentially on the draining thread. The value
/// applies process-wide from the next wave on and replaces the one read from
/// `HYPHAE_WAVE_THRESHOLD` at startup. The default is 256. Lower it when narrow
/// waves run expensive callbacks; tests lower it to drive the parallel path at
/// a small width. A child domain's waves, and every wave on wasm, run
/// sequentially whatever the threshold.
pub fn set_wave_threshold(groups: usize) {
    WAVE_THRESHOLD.store(groups, Ordering::Relaxed);
}

/// Run one height's worth of ops, grouped by cell (see
/// [`SharedTick::pop_min_height_into`]). Distinct groups are distinct cells at
/// the same height: height is `1 + max(dep.height)`, so if one group's cell
/// depended on another's it would have a strictly greater height and never land
/// in this wave — each group only writes its own cell's value and fans out to
/// strictly-higher-height subscribers, which enqueue into a later wave. So
/// distinct groups are safe to run concurrently. Within a group every op
/// targets the *same* cell and runs sequentially in arrival order — a
/// `no_coalesce` cell can queue several ops in one wave, and running its fanout
/// concurrently with itself would reorder its events and race its subscribers.
///
/// The threshold compares the number of *groups* (distinct cells), not raw ops:
/// a single event cell fired 32× is one group and stays sequential (as it must
/// to preserve order), while a genuinely wide wave that crosses
/// [`WAVE_THRESHOLD`] gets real parallelism on the dedicated shared pool.
/// Panics are caught per-op so one buggy callback can't strand or corrupt
/// unrelated work; every payload seen is returned for the caller to pick one to
/// re-raise.
///
/// A child domain's wave always runs sequentially on its drainer: children get
/// their parallelism from running beside each other, and staying off the
/// shared pool means a wave occupying it can never hold a child up. While any
/// child domain exists, a root wave marks each thread it runs on so root-cell
/// fanouts know they belong to a root drain (see [`domain::hand_off`]).
#[cfg(not(target_arch = "wasm32"))]
fn run_wave(wave: &mut Wave, tick: TickRef<'_>) -> Vec<Box<dyn std::any::Any + Send>> {
    fn run_ops(
        ops: impl Iterator<Item = Box<dyn FnOnce() + Send>>,
    ) -> Vec<Box<dyn std::any::Any + Send>> {
        ops.filter_map(|run| std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).err())
            .collect()
    }
    let groups = wave.ends.len();
    if tick.child.is_some() {
        wave.ends.clear();
        return run_ops(wave.runs.drain(..));
    }
    let handing_off = domain::in_use();
    let _root_wave = handing_off.then(domain::enter_root_wave);
    // Common/resting case: below the threshold, or parallelism disabled — run
    // sequentially and never touch the pool (so it stays unbuilt).
    let pool = (groups >= wave_threshold())
        .then(crate::executor::worker_pool)
        .flatten();
    let Some(pool) = pool else {
        wave.ends.clear();
        return run_ops(wave.runs.drain(..));
    };
    run_parallel(pool, wave, groups, handing_off)
}

#[cfg(not(target_arch = "wasm32"))]
#[cold]
fn run_parallel(
    pool: &rayon::ThreadPool,
    wave: &mut Wave,
    groups: usize,
    handing_off: bool,
) -> Vec<Box<dyn std::any::Any + Send>> {
    use rayon::prelude::*;
    let mut split = Vec::with_capacity(groups);
    let mut runs = wave.runs.drain(..);
    let mut start = 0;
    for &end in &wave.ends {
        split.push(
            runs.by_ref()
                .take(end.saturating_sub(start))
                .collect::<Vec<_>>(),
        );
        start = end;
    }
    drop(runs);
    wave.ends.clear();
    pool.install(|| {
        split
            .into_par_iter()
            .flat_map_iter(|group| {
                let _wave = InWave::enter(domain::ROOT_ID);
                let _delivering = Delivering::enter();
                let _scope =
                    handing_off.then(|| (domain::propagate(None), domain::enter_root_wave()));
                group
                    .into_iter()
                    .filter_map(|run| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).err()
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    })
}

/// wasm is single-threaded — no real parallelism to exploit, and no
/// cross-thread race to guard against either, but this module still needs to
/// compile and behave correctly there. Groups run in order, ops within each in arrival order.
#[cfg(target_arch = "wasm32")]
fn run_wave(wave: &mut Wave, tick: TickRef<'_>) -> Vec<Box<dyn std::any::Any + Send>> {
    let _root_wave = (tick.child.is_none() && domain::in_use()).then(domain::enter_root_wave);
    wave.ends.clear();
    wave.runs
        .drain(..)
        .filter_map(|run| std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).err())
        .collect()
}

/// Drain the shared queue one height-wave at a time until it is empty, then
/// release the drain (`draining = false`) and return. Called only by the
/// thread that claimed the drain at its outermost [`batch`](crate::batch) close (see
/// [`batch`](crate::batch)).
///
/// Unlike a persistent drainer, this never waits for other threads' batches
/// to quiesce — there is no park and no "wait for the count to settle" loop,
/// so nothing to starve. It drains whatever is queued right now and stops the
/// instant the queue is empty. Any op enqueued afterward (by a still-open
/// batch's `f()`, or a batch that opens later) is drained by whichever
/// outermost batch-close next observes pending work with no drain in flight:
/// draining hands off at close boundaries rather than one unlucky thread
/// being pinned as the drainer while others keep it from ever terminating.
///
/// Completeness (no op is stranded) holds because the empty-check and the
/// `draining = false` release happen together under the lock: an op enqueued
/// before that release is popped by this loop; an op enqueued after it is
/// seen by the next outermost close (which finds `!draining` and a non-empty
/// queue, and drains). While this runs, `draining` is true, so a popped op's
/// fanout `enqueue`s into this same queue (see [`enqueue`]'s gate) instead of
/// cascading eagerly.
///
/// The lock is dropped around every `run_wave` — a popped op's fanout (or a
/// nested `batch`) re-enters `enqueue`/`batch` and needs the lock. Per-op
/// panics are caught in [`run_wave`] so one buggy callback can't strand other
/// concurrent batches' queued work.
///
/// Every caught panic is reported: logged at error level, and a child domain
/// fails (see [`domain::caught_panic`]). The drain returns the first panic of
/// a wave popped while the queue held only the drainer's own work (see
/// [`SharedTick::foreign`]), for its batch to resume once the drain has
/// completed. A panic in work another thread wrote is not returned: that
/// thread may have returned long ago, and the drainer did not cause it.
///
/// `domain` selects the tick (`None` is root). A root drain that runs dry also
/// distributes the deliveries it produced for child domains, one unit per
/// child, before it releases. Every release wakes the threads waiting in
/// [`quiesce`] for that tick.
fn drain(domain: Option<&Arc<DomainInner>>) -> Option<Box<dyn std::any::Any + Send>> {
    // A drain on this thread can nest inside another's wave (a child domain's
    // drain), so the buffer is taken rather than borrowed.
    let mut wave = WAVE_BUFFER.take();
    let panicked = drain_waves_into(domain, &mut wave);
    WAVE_BUFFER.set(wave);
    panicked
}

thread_local! {
    static WAVE_BUFFER: std::cell::Cell<Wave> = std::cell::Cell::new(Wave::default());
}

fn drain_waves_into(
    domain: Option<&Arc<DomainInner>>,
    wave: &mut Wave,
) -> Option<Box<dyn std::any::Any + Send>> {
    let tick = TickRef::of(domain);
    let _scope = domain::enter_propagation(domain);
    let _suspended = SuspendedBatch::of(tick.id);
    let _wave = InWave::enter(tick.id);
    let mut first_panic: Option<Box<dyn std::any::Any + Send>> = None;
    let mut waves = 0usize;
    loop {
        // Whether the wave about to run holds only the drainer's own work.
        let owned = {
            let mut guard = tick.queue.lock();
            // Bounded rotation: after a stint's worth of waves, hand the drain
            // off *if another batch is still open* (`depth > 0`, so a close is
            // coming to reclaim it). This caps any single `batch()` call's
            // drain time, so a burst of concurrent batchers rotate the drain
            // among themselves instead of pinning the first claimant as the
            // sole drainer for the whole storm. The `depth > 0` check and the
            // release happen under this one lock, so it's strand-free: if the
            // last other batch just closed (`depth == 0`), we don't hand off —
            // there'd be no one to reclaim — and drain to completion instead.
            //
            // The queue must also be non-empty: only a close that finds work
            // claims the drain, and a root drain that released dry without
            // distributing its hand-offs would leave them with nobody to
            // deliver them.
            if waves >= DRAIN_STINT_WAVES && tick.state.any_open(&guard) && !guard.ready.is_empty()
            {
                tick.state.set_draining(&guard, false);
                drop(guard);
                tick.released.notify_all();
                return first_panic;
            }
            if guard.pop_min_height_into(wave) {
                let owned = !guard.foreign;
                drop(guard);
                owned
            } else {
                // Under the lock, so two root drains' units reach each child
                // in drain order.
                let handed_off =
                    (tick.child.is_none() && domain::in_use()).then(domain::flush_root_outbox);
                guard.dry = guard.dry.saturating_add(1);
                tick.state.set_draining(&guard, false);
                drop(guard);
                if let Some(handed_off) = handed_off {
                    handed_off.finish();
                }
                tick.released.notify_all();
                return first_panic;
            }
        };
        for payload in run_wave(wave, tick) {
            domain::caught_panic(domain, "propagation", payload.as_ref());
            if owned && first_panic.is_none() {
                first_panic = Some(payload);
            }
        }
        waves = waves.saturating_add(1);
    }
}

/// How many height-waves one thread drains before handing the drain off to
/// another open batch (see [`drain`]). Large enough that the common
/// single-threaded case (which drains a whole tick in far fewer waves and then
/// finds the queue empty) never hits it, small enough that under a many-thread
/// batch storm no single `batch()` call is pinned draining for long.
const DRAIN_STINT_WAVES: usize = 64;

struct NoCoalesceGuard;

impl Drop for NoCoalesceGuard {
    fn drop(&mut self) {
        NO_COALESCE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Construct cells that opt out of the scheduler's last-write-wins coalescing.
///
/// Every cell created while this scope is on the stack — via [`Cell::new`], and
/// so via operator `materialize` too — is stamped
/// [`Cell::no_coalesce`](crate::Cell::no_coalesce) at birth. Use it to exempt an
/// *event-semantic subgraph* as a unit: the stateful operator (a `scan`,
/// `pairwise`, or a hand-rolled edge-detector `map`) **and the sources feeding
/// it**, because coalescing a source upstream of the operator would drop the
/// intermediates before they ever reach it — tagging only the operator's own
/// cell would still starve it.
///
/// The stamp rides each cell for its lifetime, so it holds when the cell later
/// fires under [`batch`](crate::batch), regardless of where the batch is opened. Nestable;
/// composes with `batch` (you may open a batch inside or outside this scope).
///
/// Only cells *born inside* the closure are affected — a factory registered
/// here but invoked later builds its cells outside the scope and is **not**
/// stamped. Wrap the actual construction, not a deferred builder.
pub fn no_coalesce<R>(f: impl FnOnce() -> R) -> R {
    NO_COALESCE_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
    let _guard = NoCoalesceGuard;
    f()
}

/// Whether a [`no_coalesce`] construction scope is active on this thread. Read
/// by `Cell::new` to stamp a cell's coalescing policy at birth.
pub(crate) fn birth_no_coalesce() -> bool {
    NO_COALESCE_DEPTH.with(|d| d.get() > 0)
}

// `batch` is public only at the crate root; this module keeps it off the
// public `scheduler` path.
pub(crate) mod batching {
    use super::{batch_in, domain};

    /// Run `f` as a single propagation batch.
    ///
    /// Every `set`/`notify` on ANY thread while `f` runs is deferred to the one
    /// shared tick instead of cascading. None of `f`'s own writes drains before
    /// `f` (and any batch nested inside it on this thread) has fully returned.
    /// Draining any earlier would let a diamond join fire on a partial set of
    /// inputs, since the second input might not have arrived yet.
    ///
    /// The batch is atomic to observers: the writes `f` makes on this thread are
    /// staged and reach the tick together when the thread's outermost batch
    /// closes, so no drain on another thread can run some of them while `f` is
    /// still running.
    ///
    /// A row `f` writes to a `CellMap` or `CellSet` is stored at once, so `f`
    /// and every other thread read it back from the map before the batch closes.
    /// Its diff is part of the batch. When another thread's open batch wrote the
    /// same key, the two batches reach the tick together, once both have closed,
    /// with that key's diffs in the order the rows were stored. The one that
    /// closes first returns without waiting, and its writes are delivered when
    /// the other closes.
    ///
    /// Nested `batch` calls — genuinely nested on the same thread's call stack,
    /// or a different thread racing this one — join the same shared tick rather
    /// than opening a second one. Draining is claimed at a thread's *outermost*
    /// batch close, by whichever such close
    /// finds no drain already in flight and pending work; that drain runs the
    /// queue empty in short bursts and hands off (see [`drain`](super::drain)). A same-thread
    /// outermost call still observes full settlement by the time it returns
    /// (single-threaded, it always claims and fully drains its own work). A
    /// genuinely concurrent thread's close may return slightly before another
    /// thread's active drain has processed its contribution — no update is lost
    /// or reordered by this, only the instant "settled" becomes externally
    /// visible is fuzzy under real cross-thread contention that had no
    /// coordination at all before this module existed.
    ///
    /// A panic inside `f` (or a nested `batch` inside it) is caught here; the
    /// close-and-drain still runs to completion — a panic must not strand other
    /// threads' unrelated work already queued alongside this call's — and then
    /// `f`'s panic is resumed to its caller.
    ///
    /// A panic raised while the drain runs a subscriber or operator is resumed
    /// here only when that drain ran this batch's own writes and nothing else:
    /// the tick was empty when this batch committed, and no other thread wrote
    /// to it before the panicking wave began. Any other panic in the drain
    /// belongs to work another thread wrote, which may have returned long ago.
    /// It is logged at error level, fails a child domain (see
    /// [`Domain::failure`](super::Domain::failure)), and the drain carries on
    /// with the rest of the queue, so a broken subscriber never unwinds into an
    /// unrelated caller. The subscription stays registered.
    ///
    /// See the module docs for the deferred semantics.
    ///
    /// The batch opens on the calling thread's ambient [`Domain`](super::Domain): root unless the
    /// call is inside a child's [`Domain::enter`](super::Domain::enter) scope or one of its waves. A
    /// write to a cell of another domain is not part of the batch: it takes
    /// effect on that domain's tick at once.
    pub fn batch<R>(f: impl FnOnce() -> R) -> R {
        match domain::ambient_child() {
            None => batch_in(None, f),
            Some(child) => batch_in(Some(&child), f),
        }
    }
}

/// [`batch`](crate::batch) on `domain`'s tick (`None` is root).
pub(crate) fn batch_in<R>(domain: Option<&Arc<DomainInner>>, f: impl FnOnce() -> R) -> R {
    begin_batch(domain);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    let drain_panic = end_batch(domain);

    match result {
        Ok(value) => {
            if let Some(payload) = drain_panic {
                std::panic::resume_unwind(payload);
            }
            value
        }
        // `f`'s own panic is the caller-relevant one and takes precedence.
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Open one batch of `domain` on this thread.
fn begin_batch(domain: Option<&Arc<DomainInner>>) {
    let tick = TickRef::of(domain);
    // A nested batch adds nothing to the tick: the outermost one is
    // already counted, and its close commits and drains for both.
    if open_batch(tick.id) {
        tick.state.open();
    }
}

/// Close one batch of `domain` on this thread, and drain if this close claims
/// the drain. Returns the first panic a drained op raised.
///
/// A thread's OUTERMOST batch commits everything it staged in one step under
/// the lock, so a drain sees the whole batch or none of it, and then decides
/// whether to drain: only if no drain is already in flight and there is
/// pending work. The empty-check and the `draining = true` claim happen
/// together under the lock, which is what makes the hand-off strand-free. A
/// nested close only counts down the thread's nesting.
///
/// A batch that stored rows another unfinished writer's rows precede or
/// follow belongs to a commit group (see [`order`]). It commits with the
/// group: when it is not the last member to finish it leaves its writes with
/// the group and returns, and the last member puts all of them in the tick in
/// this same step.
fn end_batch(domain: Option<&Arc<DomainInner>>) -> Option<Box<dyn std::any::Any + Send>> {
    let tick = TickRef::of(domain);
    let mut closed = close_batch(tick.id)?;
    let written = closed.staged.len();
    let claimed_drain = {
        let mut guard = tick.queue.lock();
        if let Some(writer) = closed.writer.as_ref() {
            guard
                .groups
                .finish(writer, true, &mut closed.staged, &mut closed.claims);
        }
        // The drain is this batch's own only if the queue was empty and the
        // commit is exactly this batch's writes, none parked with or taken
        // from a commit group.
        let own = guard.ready.is_empty() && closed.staged.len() == written;
        let committed = !closed.staged.is_empty();
        guard.commit(&mut closed.staged);
        let claim = !tick.state.draining(&guard) && !guard.ready.is_empty();
        if claim {
            guard.foreign = !own;
        } else if committed && !in_wave_of(tick.id) {
            guard.foreign = true;
        }
        tick.state.close(&guard, claim);
        drop(guard);
        claim
    };
    // A superseded closure can own a cell whose drop re-enters the
    // scheduler, so the committed list is emptied only now.
    closed.staged.clear();
    if !closed.claims.is_empty() {
        closed.claims.drain(..).for_each(Claim::release);
    }
    if let Some(writer) = closed.writer {
        Writer::retire(writer);
    }
    recycle_lists(closed.staged, closed.claims);

    if claimed_drain { drain(domain) } else { None }
}

/// The deliveries `writer`'s thread made outside a batch have returned, and
/// other writers joined it meanwhile. Leave their group, and when that
/// leaves nobody open, put what the group held in `domain`'s tick and drain
/// it.
fn finish_delivering(domain: Option<&Arc<DomainInner>>, writer: &Arc<Writer>) {
    let tick = TickRef::of(domain);
    let (mut staged, mut claims) = (Vec::new(), Vec::new());
    let claimed_drain = {
        let mut guard = tick.queue.lock();
        guard.groups.finish(writer, false, &mut staged, &mut claims);
        let committed = !staged.is_empty();
        guard.commit(&mut staged);
        let claim = committed && !tick.state.draining(&guard);
        if claim || (committed && !in_wave_of(tick.id)) {
            guard.foreign = true;
        }
        if claim {
            tick.state.set_draining(&guard, true);
        }
        drop(guard);
        claim
    };
    drop(staged);
    claims.into_iter().for_each(Claim::release);
    if claimed_drain {
        // A panic in the drain has been reported; nobody here resumes it.
        drop(drain(domain));
    }
}

/// Block until every write committed to `domain`'s tick before the call has
/// been propagated, draining the tick on this thread whenever nobody else is.
/// Returns early for a closed child domain.
///
/// The wait ends when the tick is found idle and empty, or at the first drain
/// that releases it empty after the call, whichever comes first. It does not
/// wait for writes committed later, so writers that keep the tick busy cannot
/// hold the caller.
fn quiesce(domain: Option<&Arc<DomainInner>>) {
    let tick = TickRef::of(domain);
    let mut guard = tick.queue.lock();
    let propagated_at = guard.dry.saturating_add(1);
    loop {
        if tick.child.is_some_and(|child| child.is_closed()) {
            return;
        }
        if guard.dry >= propagated_at {
            return;
        }
        if tick.state.draining(&guard) {
            tick.released.wait(&mut guard);
            continue;
        }
        if guard.ready.is_empty() {
            return;
        }
        guard.foreign = true;
        tick.state.set_draining(&guard, true);
        drop(guard);
        drop(drain(domain));
        guard = tick.queue.lock();
    }
}

/// Whether the calling thread is delivering a write to subscribers right now.
///
/// True for as long as a subscriber or operator callback runs because of a
/// write, on the thread that runs it:
///
/// - **Inside an eager cascade.** A callback called because a cell, map or
///   [`Source`](crate::Source) was written outside a batch.
/// - **Inside a drain.** A callback called while a batch's writes, or writes
///   deferred to the tick, are propagated, on whichever thread drains, the
///   shared worker pool's threads included.
/// - **Inside a child domain's unit.** Everything a child's worker runs.
///
/// False on a thread that is doing none of that. That includes the closure
/// of a [`batch`](crate::batch) before the batch closes, and the callback a new subscription
/// gets with the current value when it is made outside a delivery.
///
/// This is tracked in every program and needs no child [`Domain`], unlike
/// [`Domain::propagating`], which says which domain and starts tracking with
/// the first child. A thread that is delivering must not wait for propagation:
/// [`settle`] refuses there and [`Domain::flush`] panics.
#[must_use]
pub fn delivering() -> bool {
    ACTIVITY.get() == Activity::Delivering
}

/// Why [`settle`] did not wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleError {
    /// The calling thread is [`delivering`]. The propagation it would wait
    /// for is its own, or one that may be waiting for a lock its delivery
    /// holds.
    Delivering,
    /// The calling thread holds an open root [`batch`](crate::batch). The
    /// writes it made in that batch are propagated only when the batch
    /// closes, which waiting here would never let happen.
    OpenBatch,
}

impl std::fmt::Display for SettleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Delivering => {
                "`settle` cannot wait on a thread that is delivering a write, which it would wait \
                 for"
            }
            Self::OpenBatch => {
                "`settle` cannot wait on a thread that holds an open root batch, whose writes are \
                 propagated only when it closes"
            }
        })
    }
}

impl std::error::Error for SettleError {}

/// Block until every root write that returned before the call has been
/// propagated: its value is stored and every cell derived from it and every
/// subscriber it reaches has been updated.
///
/// A write made outside a [`batch`](crate::batch) returns before it is delivered whenever
/// another thread has a root batch open or is draining root, and that
/// thread's drain delivers it later. A `batch` that closes while another
/// thread drains returns before its writes are delivered in the same way.
/// `settle` is how a thread waits for those writes, its own included, so
/// that what it reads next reflects them.
///
/// The calling thread waits while another thread drains root, and drains
/// root itself when nobody is. It returns at the first moment every write
/// committed before the call has been propagated. Writes other threads make
/// during the call do not extend the wait. When nothing is pending it costs
/// one uncontended lock.
///
/// It needs no child [`Domain`], starts no thread, and costs a program that
/// never calls it nothing.
///
/// # What it does not wait for
///
/// - A write made inside a batch another thread still holds open. It is
///   propagated when that batch closes.
/// - A map or set write that follows another thread's write to the same key.
///   It is not in root's propagation until that thread's batch closes, or
///   its delivery returns when it wrote outside a batch.
/// - Anything a child domain does with a root write. Root hands the write to
///   the child before `settle` returns; [`Domain::flush`] on that child
///   waits for the child to apply it.
/// - Work an operator or subscriber does later or elsewhere: a timer-driven
///   operator such as `debounce` or `delay`, or a callback that sends the
///   value to another thread.
///
/// The caller must not hold a lock that a subscriber or operator callback
/// takes: the drain this waits for, or runs, would block on it.
///
/// # Errors
///
/// Returns without waiting, and without having changed anything:
///
/// - [`SettleError::Delivering`] on a thread that is [`delivering`], whatever
///   domain it delivers for.
/// - [`SettleError::OpenBatch`] on a thread that holds an open root batch.
pub fn settle() -> Result<(), SettleError> {
    if delivering() {
        return Err(SettleError::Delivering);
    }
    if holds_open_batch(domain::ROOT_ID) {
        return Err(SettleError::OpenBatch);
    }
    quiesce(None);
    Ok(())
}
