//! What a thread reads back right after an unbatched write that another
//! thread's drain defers. An integration test because the tick is
//! process-wide.

#![allow(clippy::expect_used)]

use std::{
    sync::{
        Arc, Barrier,
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};

use hyphae::{Cell, CellMap, Gettable, MapExt, Materialize, Mutable, Signal, Watchable, batch};
use parking_lot::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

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

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timed out waiting for {what}"
        );
        thread::yield_now();
    }
}

fn values<T: Clone + Send + Sync + 'static>(
    cell: &impl Watchable<T>,
) -> (Receiver<T>, hyphae::SubscriptionGuard) {
    let (send, receive) = channel();
    let guard = cell.subscribe(move |signal| {
        if let Signal::Value(value) = signal {
            drop(send.send((**value).clone()));
        }
    });
    (receive, guard)
}

#[test]
fn a_cell_write_deferred_by_another_threads_drain_is_read_after_it() {
    let _serial = SERIAL.lock();
    let target = Cell::new(0u32);
    let doubled = target.clone().map(|value| value * 2).materialize();
    let (seen, _seen) = values(&doubled);
    assert_eq!(seen.recv().ok(), Some(0));

    let held = HeldDrain::hold();
    let writer = target.clone();
    let read = thread::spawn(move || {
        writer.set(7);
        writer.get()
    })
    .join()
    .expect("writer thread");
    assert_eq!(read, 0, "the drain has not stored the write yet");
    assert_eq!(
        target.get(),
        0,
        "no thread reads the write before the drain"
    );
    assert_eq!(doubled.get(), 0, "dependents wait for the drain");
    assert!(
        seen.try_recv().is_err(),
        "nothing is delivered before the drain"
    );
    drop(held);

    eventually("the dependent", || doubled.get() == 14);
    assert_eq!(seen.recv_timeout(Duration::from_secs(5)).ok(), Some(14));
    assert!(
        seen.try_recv().is_err(),
        "the write is delivered exactly once"
    );
}

#[test]
fn a_map_write_deferred_by_another_threads_drain_stores_its_rows_at_once() {
    let _serial = SERIAL.lock();
    let map = CellMap::<u32, u32>::new();
    let point = map.get(&1).materialize();
    let len = map.len().materialize();
    let (seen, _seen) = values(&point);
    assert_eq!(seen.recv().ok(), Some(None));

    let held = HeldDrain::hold();
    let reads = thread::spawn(move || {
        map.insert(1, 7);
        (
            map.get_value(&1),
            map.contains_key(&1),
            map.get(&1).materialize().get(),
        )
    })
    .join()
    .expect("writer thread");
    assert_eq!(reads, (Some(7), true, None), "rows are stored at once");
    assert_eq!(point.get(), None, "the key's cell waits for the drain");
    assert_eq!(len.get(), 0, "derived cells wait for the drain");
    assert!(
        seen.try_recv().is_err(),
        "nothing is delivered before the drain"
    );
    drop(held);

    eventually("the length", || len.get() == 1);
    assert_eq!(
        seen.recv_timeout(Duration::from_secs(5)).ok(),
        Some(Some(7))
    );
    assert!(
        seen.try_recv().is_err(),
        "the write is delivered exactly once"
    );
}
