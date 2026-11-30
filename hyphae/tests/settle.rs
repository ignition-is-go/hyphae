//! `settle`: waiting for root writes that returned before they were
//! delivered, in a program that never creates a child domain.
//!
//! An integration test because the tick is process-wide. No test in this file
//! may create a child domain: the last one checks that none exists.

#![allow(clippy::expect_used)]

use std::{
    sync::{
        Arc, Barrier,
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread,
    time::Duration,
};

use hyphae::{
    Cell, CellMap, Gettable, MapExt, Materialize, Mutable, Signal, Source, Watchable, batch,
    scheduler::{Domain, SettleError, delivering, settle},
};
use parking_lot::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

/// Long enough for a thread that is going to return to have returned.
const STILL_WAITING: Duration = Duration::from_millis(100);
const HUNG: Duration = Duration::from_secs(10);

/// Holds a root drain on another thread until dropped.
struct HeldDrain {
    release: Arc<Barrier>,
    drainer: Option<thread::JoinHandle<()>>,
    _guard: hyphae::SubscriptionGuard,
}

impl HeldDrain {
    /// Start a drain on a new thread whose one op blocks until the returned
    /// value is dropped. Returns once that op is running.
    fn hold() -> Self {
        let trigger = Cell::new(0u32);
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (in_op, out_op) = (Arc::clone(&entered), Arc::clone(&release));
        let guard = trigger.subscribe(move |signal| {
            if let Signal::Value(value) = signal
                && **value == 1
            {
                in_op.wait();
                out_op.wait();
            }
        });
        let drainer = thread::spawn(move || batch(|| trigger.set(1)));
        entered.wait();
        Self {
            release,
            drainer: Some(drainer),
            _guard: guard,
        }
    }
}

impl Drop for HeldDrain {
    fn drop(&mut self) {
        self.release.wait();
        if let Some(drainer) = self.drainer.take() {
            drainer.join().expect("drainer thread");
        }
    }
}

/// Holds a root batch open on another thread, with no drain running, until
/// dropped.
struct HeldBatch {
    release: Arc<Barrier>,
    holder: Option<thread::JoinHandle<()>>,
}

impl HeldBatch {
    fn hold() -> Self {
        let opened = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (in_batch, out_batch) = (Arc::clone(&opened), Arc::clone(&release));
        let holder = thread::spawn(move || {
            batch(|| {
                in_batch.wait();
                out_batch.wait();
            });
        });
        opened.wait();
        Self {
            release,
            holder: Some(holder),
        }
    }
}

impl Drop for HeldBatch {
    fn drop(&mut self) {
        self.release.wait();
        if let Some(holder) = self.holder.take() {
            holder.join().expect("batch holder thread");
        }
    }
}

/// Run `work` on a new thread and hand back what it returns.
fn on_a_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (send, receive) = channel();
    thread::spawn(move || drop(send.send(work())));
    receive
}

fn count_values<T: Send + Sync + 'static>(
    cell: &impl Watchable<T>,
) -> (Arc<Mutex<u32>>, hyphae::SubscriptionGuard) {
    let count = Arc::new(Mutex::new(0u32));
    let counted = Arc::clone(&count);
    let guard = cell.subscribe(move |signal| {
        if matches!(signal, Signal::Value(_)) {
            let mut count = counted.lock();
            *count = count.saturating_add(1);
        }
    });
    (count, guard)
}

#[test]
fn settle_returns_at_once_when_nothing_is_pending() {
    let _serial = SERIAL.lock();
    let cell = Cell::new(0u32);
    cell.set(1);
    assert_eq!(settle(), Ok(()));
    assert!(!delivering(), "an idle thread delivers nothing");
}

#[test]
fn settle_waits_for_a_cell_write_another_threads_drain_deferred() {
    let _serial = SERIAL.lock();
    let target = Cell::new(0u32);
    let doubled = target.clone().map(|value| value * 2).materialize();
    let (delivered, _guard) = count_values(&doubled);
    assert_eq!(*delivered.lock(), 1, "the subscription's seed");

    let held = HeldDrain::hold();
    let seen = Arc::clone(&delivered);
    let read = on_a_thread(move || {
        target.set(7);
        let before = (target.get(), doubled.get());
        let settled = settle();
        (before, settled, target.get(), doubled.get(), *seen.lock())
    });
    assert_eq!(
        read.recv_timeout(STILL_WAITING).err(),
        Some(RecvTimeoutError::Timeout),
        "settle waits while the drain that holds the write is running"
    );
    drop(held);

    assert_eq!(
        read.recv_timeout(HUNG).ok(),
        Some(((0, 0), Ok(()), 7, 14, 2)),
        "the write is stored, its dependent updated and its subscriber told"
    );
}

#[test]
fn settle_waits_for_a_map_write_another_threads_drain_deferred() {
    let _serial = SERIAL.lock();
    let map = CellMap::<u32, u32>::new();
    let point = map.get(&1).materialize();
    let len = map.len().materialize();
    let (delivered, _guard) = count_values(&point);

    let held = HeldDrain::hold();
    let seen = Arc::clone(&delivered);
    let read = on_a_thread(move || {
        map.insert(1, 7);
        let before = (point.get(), len.get());
        let settled = settle();
        (before, settled, point.get(), len.get(), *seen.lock())
    });
    assert_eq!(
        read.recv_timeout(STILL_WAITING).err(),
        Some(RecvTimeoutError::Timeout),
        "settle waits while the drain that holds the diff is running"
    );
    drop(held);

    assert_eq!(
        read.recv_timeout(HUNG).ok(),
        Some(((None, 0), Ok(()), Some(7), 1, 2)),
        "the key's cell and the derived length follow the stored row"
    );
}

#[test]
fn settle_drains_on_the_calling_thread_when_nobody_else_is() {
    let _serial = SERIAL.lock();
    let target = Cell::new(0u32);
    let doubled = target.clone().map(|value| value * 2).materialize();

    let held = HeldBatch::hold();
    let dependent = doubled.clone();
    let read = on_a_thread(move || {
        target.set(7);
        let before = dependent.get();
        let settled = settle();
        (before, settled, dependent.get())
    });
    assert_eq!(
        read.recv_timeout(HUNG)
            .expect("settle returns while the other thread's batch is still open"),
        (0, Ok(()), 14),
        "the open batch deferred the write and settle propagated it"
    );
    drop(held);
    assert_eq!(doubled.get(), 14);
}

#[test]
fn settle_is_refused_inside_a_drain() {
    let _serial = SERIAL.lock();
    let cell = Cell::new(0u32);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let _guard = cell.subscribe(move |_| record.lock().push((delivering(), settle())));

    on_a_thread(move || batch(|| cell.set(1)))
        .recv_timeout(HUNG)
        .expect("a refused settle does not wait for its own drain");

    assert_eq!(
        *seen.lock(),
        [(false, Ok(())), (true, Err(SettleError::Delivering))],
        "the subscription's seed, then the drain's delivery"
    );
}

#[test]
fn settle_is_refused_inside_an_eager_cascade_another_thread_would_block() {
    let _serial = SERIAL.lock();
    let cell = Cell::new(0u32);
    let in_cascade = Arc::new(Barrier::new(2));
    let drain_held = Arc::new(Barrier::new(2));
    let (entered, proceed) = (Arc::clone(&in_cascade), Arc::clone(&drain_held));
    let (send, refused) = channel();
    let send = Mutex::new(send);
    let _guard = cell.subscribe(move |signal| {
        if let Signal::Value(value) = signal
            && **value == 1
        {
            entered.wait();
            proceed.wait();
            let _ = send.lock().send((delivering(), settle()));
        }
    });

    let cascade = thread::spawn(move || cell.set(1));
    in_cascade.wait();
    // The cascade began with the tick idle, so it runs on the writing thread
    // and no child domain exists to have recorded it.
    let held = HeldDrain::hold();
    drain_held.wait();

    assert_eq!(
        refused.recv_timeout(HUNG).ok(),
        Some((true, Err(SettleError::Delivering))),
        "a cascade's callback is refused instead of waiting for the held drain"
    );
    drop(held);
    cascade.join().expect("cascading thread");
}

#[test]
fn settle_is_refused_inside_a_source_and_a_map_delivery() {
    let _serial = SERIAL.lock();
    let seen = Arc::new(Mutex::new(Vec::new()));

    let source = Source::<u32>::new();
    let record = Arc::clone(&seen);
    let _source_guard = source.subscribe(move |signal| {
        if matches!(signal, Signal::Value(_)) {
            record.lock().push(settle());
        }
    });
    let map = CellMap::<u32, u32>::new();
    let point = map.get(&1).materialize();
    let record = Arc::clone(&seen);
    let _map_guard = point.subscribe(move |signal| {
        if let Signal::Value(value) = signal
            && value.is_some()
        {
            record.lock().push(settle());
        }
    });

    on_a_thread(move || {
        source.emit(1);
        map.insert(1, 7);
    })
    .recv_timeout(HUNG)
    .expect("refused settles do not wait");

    assert_eq!(*seen.lock(), [Err(SettleError::Delivering); 2]);
}

#[test]
fn settle_is_refused_inside_the_callers_own_batch() {
    let _serial = SERIAL.lock();
    let cell = Cell::new(0u32);
    let writer = cell.clone();
    let refused = on_a_thread(move || {
        batch(|| {
            writer.set(1);
            (delivering(), settle(), writer.get())
        })
    })
    .recv_timeout(HUNG)
    .expect("a refused settle does not wait for the batch it is inside");

    assert_eq!(
        refused,
        (false, Err(SettleError::OpenBatch), 0),
        "the batch's write is still staged, so nothing could have settled it"
    );
    assert_eq!(cell.get(), 1);
    assert_eq!(settle(), Ok(()), "the batch has closed");
}

#[test]
fn settle_needs_no_child_domain_and_starts_no_thread() {
    let _serial = SERIAL.lock();
    let target = Cell::new(0u32);
    let tracked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&tracked);
    let _guard = target.subscribe(move |_| record.lock().push(Domain::propagating()));

    let held = HeldBatch::hold();
    target.set(1);
    assert_eq!(settle(), Ok(()));
    drop(held);
    target.set(2);

    assert_eq!(
        *tracked.lock(),
        [None, None, None],
        "hyphae records which domain propagates only once a child domain exists"
    );
    #[cfg(target_os = "linux")]
    {
        let workers: Vec<String> = std::fs::read_dir("/proc/self/task")
            .expect("this process's threads")
            .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
            .filter(|name| name.starts_with("hyphae-domain"))
            .collect();
        assert_eq!(workers, Vec::<String>::new(), "no domain worker thread");
    }
}
