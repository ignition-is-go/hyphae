//! `Domain::root().flush()` from a thread that wrote root outside a batch
//! while another thread's root batch was open. An integration test because
//! the root tick is process-wide.

#![allow(clippy::expect_used)]

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
        mpsc::channel,
    },
    thread,
    time::{Duration, Instant},
};

use hyphae::{
    Cell, CellMutable, Gettable, JoinExt, MapExt, Materialize, Mutable, Signal, Watchable, batch,
    scheduler::{Domain, DomainError},
};
use parking_lot::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

/// Holds a root batch open on another thread until dropped. The batch wrote
/// `cell` before it was held.
struct HeldBatch {
    release: Arc<Barrier>,
    holder: Option<thread::JoinHandle<()>>,
}

impl HeldBatch {
    fn hold(cell: &Cell<u32, CellMutable>, value: u32) -> Self {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (in_batch, out_batch, cell) =
            (Arc::clone(&entered), Arc::clone(&release), cell.clone());
        let holder = thread::spawn(move || {
            batch(|| {
                cell.set(value);
                in_batch.wait();
                out_batch.wait();
            });
        });
        entered.wait();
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

/// Run `Domain::root().flush()` on another thread and fail if it has not
/// returned within `limit`.
fn flush_within(limit: Duration) {
    let (done, finished) = channel();
    thread::spawn(move || {
        Domain::root().flush();
        let _ = done.send(());
    });
    assert!(
        finished.recv_timeout(limit).is_ok(),
        "root flush did not return within {limit:?}"
    );
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
        })
        .unwrap_or_default()
}

#[test]
fn root_flush_delivers_a_write_deferred_by_another_threads_open_batch() {
    let _serial = SERIAL.lock();
    let input = Cell::new(1u32);
    let other = Cell::new(10u32);
    let doubled = input.clone().map(|value| value * 2).materialize();
    let joined = input.clone().join(other).materialize();
    let batch_cell = Cell::new(0u32);
    let batch_derived = batch_cell.clone().map(|value| value + 100).materialize();

    let held = HeldBatch::hold(&batch_cell, 1);
    input.set(5);
    assert_eq!(
        doubled.get(),
        2,
        "the write is deferred while another thread's batch is open"
    );

    Domain::root().flush();
    assert_eq!(input.get(), 5, "flush applies the deferred write");
    assert_eq!(doubled.get(), 10, "flush propagates it through a map");
    assert_eq!(joined.get(), (5, 10), "flush propagates it through a join");
    assert_eq!(
        batch_derived.get(),
        100,
        "the open batch stays atomic: none of its writes is visible before it closes"
    );

    drop(held);
    assert_eq!(batch_derived.get(), 101, "the batch's close delivers it");
}

#[test]
fn root_flush_waits_for_a_drain_already_running_the_write() {
    let _serial = SERIAL.lock();
    let trigger = Cell::new(0u32);
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let (in_op, out_op) = (Arc::clone(&entered), Arc::clone(&release));
    let _hold = trigger.subscribe(move |signal| {
        if let Signal::Value(value) = signal
            && **value == 1
        {
            in_op.wait();
            out_op.wait();
        }
    });
    let drainer = thread::spawn(move || batch(|| trigger.set(1)));
    entered.wait();

    let input = Cell::new(1u32);
    let doubled = input.clone().map(|value| value * 2).materialize();
    input.set(4);
    assert_eq!(doubled.get(), 2, "the running drain owns the write");

    let returned = Arc::new(AtomicBool::new(false));
    let flusher = {
        let returned = Arc::clone(&returned);
        thread::spawn(move || {
            Domain::root().flush();
            returned.store(true, Ordering::SeqCst);
            doubled.get()
        })
    };
    thread::sleep(Duration::from_millis(50));
    assert!(
        !returned.load(Ordering::SeqCst),
        "flush waits for the drain that holds the write"
    );
    release.wait();
    assert_eq!(flusher.join().expect("flusher thread"), 8);
    drainer.join().expect("drainer thread");
}

#[test]
fn root_flush_inside_a_root_batch_panics() {
    let _serial = SERIAL.lock();
    let expected = DomainError::WaitInsidePropagation.to_string();
    let payload = catch_unwind(AssertUnwindSafe(|| batch(|| Domain::root().flush())))
        .expect_err("root flush inside the caller's own root batch panics");
    assert!(
        panic_message(payload.as_ref()).contains(&expected),
        "the panic names the error"
    );
}

#[test]
fn root_flush_inside_a_root_drain_panics() {
    let _serial = SERIAL.lock();
    let expected = DomainError::WaitInsidePropagation.to_string();
    let trigger = Cell::new(0u32);
    let (sender, outcomes) = channel();
    let sender = Mutex::new(sender);
    let _probe = trigger.subscribe(move |signal| {
        if let Signal::Value(value) = signal
            && **value == 1
        {
            let outcome = catch_unwind(|| Domain::root().flush())
                .map_err(|payload| panic_message(payload.as_ref()));
            drop(sender.lock().send(outcome));
        }
    });
    batch(|| trigger.set(1));
    let outcome = outcomes
        .recv_timeout(Duration::from_secs(5))
        .expect("the drained subscriber ran");
    let message = outcome.expect_err("root flush inside a root drain panics");
    assert!(message.contains(&expected), "the panic names the error");
}

#[test]
fn root_flush_with_nothing_pending_returns_at_once() {
    let _serial = SERIAL.lock();
    let start = Instant::now();
    for _ in 0..1000 {
        Domain::root().flush();
    }
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "an idle root flush does not wait"
    );
}

/// Threads that write root as fast as they can, half of their writes inside
/// a batch and half outside, each into a chain of `DEPTH` derived cells, until
/// dropped.
struct Writers {
    stop: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl Writers {
    const DEPTH: usize = 32;

    fn start(count: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..count)
            .map(|_| {
                let source = Cell::new(0u64);
                let mut chain = vec![
                    source
                        .clone()
                        .map(|value| value.wrapping_add(1))
                        .materialize(),
                ];
                for _ in 1..Self::DEPTH {
                    let tail = chain.last().expect("chain is not empty").clone();
                    chain.push(tail.map(|value| value.wrapping_add(1)).materialize());
                }
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    let mut value = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        value = value.wrapping_add(1);
                        if value.is_multiple_of(2) {
                            batch(|| source.set(value));
                        } else {
                            source.set(value);
                        }
                    }
                    drop(chain);
                })
            })
            .collect();
        Self { stop, threads }
    }
}

impl Drop for Writers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for writer in self.threads.drain(..) {
            writer.join().expect("writer thread");
        }
    }
}

/// Writers on other threads keep the root tick busy for the whole test. Each
/// flush must return once the writes made before it have propagated, without
/// waiting for the tick to go idle.
#[test]
fn root_flush_returns_under_continuous_writes_from_other_threads() {
    let _serial = SERIAL.lock();
    let _writers = Writers::start(4);
    let input = Cell::new(0u32);
    let doubled = input.clone().map(|value| value * 2).materialize();
    for round in 1..=50u32 {
        input.set(round);
        flush_within(Duration::from_secs(10));
        assert_eq!(doubled.get(), round * 2, "flush covers the write before it");
    }
}

/// Several threads flush at once while writers keep the root tick busy. A
/// flush that starts while another is waiting must still cover its own write.
#[test]
fn concurrent_root_flushes_each_cover_their_own_writes() {
    let _serial = SERIAL.lock();
    let _writers = Writers::start(4);
    let (done, finished) = channel();
    let flushers: Vec<_> = (0..4u32)
        .map(|_| {
            let done = done.clone();
            thread::spawn(move || {
                let input = Cell::new(0u32);
                let doubled = input.clone().map(|value| value * 2).materialize();
                for round in 1..=50u32 {
                    input.set(round);
                    Domain::root().flush();
                    assert_eq!(doubled.get(), round * 2, "flush covers the write before it");
                }
                let _ = done.send(());
            })
        })
        .collect();
    drop(done);
    for _ in 0..flushers.len() {
        assert!(
            finished.recv_timeout(Duration::from_secs(20)).is_ok(),
            "a flushing thread failed or did not finish within 20s"
        );
    }
    for flusher in flushers {
        flusher.join().expect("flusher thread");
    }
}
