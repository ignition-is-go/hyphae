//! `CellMap::subscribe_diffs` delivers each row once: in its `Initial`, or as
//! a later diff, never both.
//!
//! A row is stored when the write is made and its diff is delivered later:
//! when another thread's drain reaches it, or when the batch that made it
//! commits. A subscriber that reads such a row in its `Initial` must not be
//! given the row's diff as well.
//!
//! `batch` joins one process-wide tick, and [`HeldDrain`] holds that tick's
//! drain open, so these tests hold `SERIAL`.

#![allow(clippy::expect_used)]

use std::{
    sync::{Arc, mpsc},
    thread,
};

use hyphae::{
    Cell, CellMap, MapDiff, MapQuery, Mutable, SelectExt, Signal, SubscriptionGuard, Watchable,
    batch,
};
use parking_lot::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

/// Holds a drain of the root tick open on another thread until dropped.
struct HeldDrain {
    release: Option<mpsc::Sender<()>>,
    drainer: Option<thread::JoinHandle<()>>,
    _subscription: SubscriptionGuard,
}

impl HeldDrain {
    fn start() -> Self {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let blocker = Cell::new(0u32);
        let subscription = blocker.subscribe(move |signal| {
            if matches!(signal, Signal::Value(v) if **v == 1) {
                entered_tx.send(()).expect("the test waits for the drain");
                let _ = release_rx.lock().recv();
            }
        });
        let drainer = thread::spawn(move || batch(|| blocker.set(1)));
        entered_rx.recv().expect("the drain starts");
        Self {
            release: Some(release_tx),
            drainer: Some(drainer),
            _subscription: subscription,
        }
    }
}

impl Drop for HeldDrain {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(drainer) = self.drainer.take() {
            drainer.join().expect("the drainer finishes");
        }
    }
}

type Seen = Arc<Mutex<Vec<MapDiff<String, i32>>>>;

fn record<M: Send + Sync + 'static>(map: &CellMap<String, i32, M>) -> (Seen, SubscriptionGuard) {
    let seen = Seen::default();
    let sink = seen.clone();
    let guard = map.subscribe_diffs(move |diff| sink.lock().push(diff.clone()));
    (seen, guard)
}

fn initial(key: &str, value: i32) -> MapDiff<String, i32> {
    MapDiff::Initial {
        entries: vec![(key.to_owned(), value)],
    }
}

fn insert(key: &str, value: i32) -> MapDiff<String, i32> {
    MapDiff::Insert {
        key: key.to_owned(),
        value,
    }
}

#[test]
fn subscribe_during_another_threads_drain_delivers_each_row_once() {
    let _serial = SERIAL.lock();
    let map = CellMap::<String, i32>::new();
    let drain = HeldDrain::start();
    map.insert("k".to_owned(), 1);
    // A materialized map stores its first rows from an `Initial` diff, which
    // is delivered late in the same way.
    let materialized = map.clone().select(|_| true).materialize();
    let (seen, _guard) = record(&map);
    let (seen_materialized, _guard_materialized) = record(&materialized);
    drop(drain);
    map.insert("j".to_owned(), 2);
    assert_eq!(*seen.lock(), vec![initial("k", 1), insert("j", 2)]);
    assert_eq!(
        *seen_materialized.lock(),
        vec![initial("k", 1), insert("j", 2)]
    );
}

#[test]
fn subscribe_while_another_threads_batch_is_open_delivers_each_row_once() {
    let _serial = SERIAL.lock();
    let map = CellMap::<String, i32>::new();
    let (stored_tx, stored_rx) = mpsc::channel();
    let (commit_tx, commit_rx) = mpsc::channel::<()>();
    let writer = {
        let map = map.clone();
        thread::spawn(move || {
            batch(|| {
                map.insert("k".to_owned(), 1);
                stored_tx.send(()).expect("the test waits for the row");
                commit_rx.recv().expect("the test releases the batch");
            });
        })
    };
    stored_rx.recv().expect("the batch stores its row");
    let (seen, _guard) = record(&map);
    commit_tx.send(()).expect("the batch waits for release");
    writer.join().expect("the writer finishes");
    map.insert("j".to_owned(), 2);
    assert_eq!(*seen.lock(), vec![initial("k", 1), insert("j", 2)]);
}

#[test]
fn subscribe_inside_a_batch_delivers_its_rows_once() {
    let _serial = SERIAL.lock();
    let map = CellMap::<String, i32>::new();
    let (seen, _guard) = batch(|| {
        map.insert("k".to_owned(), 1);
        let recorded = record(&map);
        assert_eq!(
            *recorded.0.lock(),
            vec![initial("k", 1)],
            "the Initial is delivered before subscribe_diffs returns"
        );
        recorded
    });
    map.insert("j".to_owned(), 2);
    assert_eq!(*seen.lock(), vec![initial("k", 1), insert("j", 2)]);
}
