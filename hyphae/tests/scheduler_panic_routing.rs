//! Where a subscriber's panic surfaces when root propagation is deferred.
//!
//! A write made while another thread's batch is open is queued on the shared
//! root tick and drained by whichever batch close claims the drain. The panic
//! of a subscriber run in that drain belongs to the write that queued it, not
//! to the thread that happened to drain it: it is logged at error level and
//! the drain goes on. A batch still sees the panics of a drain that ran only
//! its own writes, and an unbatched write still sees those of its own
//! synchronous cascade.

#![allow(clippy::panic, clippy::expect_used)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
        mpsc,
    },
    thread,
};

use hyphae::{Cell, Mutable, Signal, Watchable, batch, scheduler::set_wave_threshold};
use parking_lot::Mutex;

static ROOT_TICK_SERIAL: Mutex<()> = Mutex::new(());

/// Every error-level record hyphae logs while a test runs.
static ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct ErrorLog;

impl log::Log for ErrorLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            ERRORS.lock().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

static LOGGER: ErrorLog = ErrorLog;

fn serial() -> parking_lot::MutexGuard<'static, ()> {
    let serial = ROOT_TICK_SERIAL.lock();
    // Another test of this binary installed it first.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Error);
    ERRORS.lock().clear();
    serial
}

fn logged(fragment: &str) -> bool {
    ERRORS.lock().iter().any(|line| line.contains(fragment))
}

fn panics(run: impl FnOnce()) -> Option<String> {
    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).err()?;
    Some(
        payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default(),
    )
}

/// Thread `culprit` writes a cell whose subscriber panics while thread
/// `victim` holds an open batch, so the write is queued, and `victim`'s close
/// drains it. Returns what each thread's call raised, and the culprit cell.
fn culprit_write_drained_by_victim() -> (Option<String>, Option<String>) {
    let culprit_cell = Cell::new(0_i64);
    let _culprit_guard = culprit_cell.subscribe(|signal| {
        if let Signal::Value(value) = signal {
            assert!(**value != 1, "culprit subscriber broke");
        }
    });
    let victim_cell = Cell::new(0_i64);
    let victim_seen = Arc::new(AtomicI64::new(0));
    let sink = Arc::clone(&victim_seen);
    let _victim_guard = victim_cell.subscribe(move |signal| {
        if let Signal::Value(value) = signal {
            sink.store(**value, Ordering::SeqCst);
        }
    });

    let (opened_tx, opened_rx) = mpsc::channel();
    let (written_tx, written_rx) = mpsc::channel::<()>();
    let victim = thread::spawn(move || {
        panics(|| {
            batch(|| {
                victim_cell.set(5);
                opened_tx.send(()).expect("main thread is waiting");
                written_rx.recv().expect("culprit has written");
            });
        })
    });
    opened_rx.recv().expect("victim opened its batch");
    let culprit = panics(|| culprit_cell.set(1));
    written_tx.send(()).expect("victim is waiting");
    let victim = victim.join().expect("victim thread joins");
    assert_eq!(
        victim_seen.load(Ordering::SeqCst),
        5,
        "the victim's own write is delivered"
    );
    (culprit, victim)
}

#[test]
fn an_unrelated_writer_never_sees_another_subscribers_panic() {
    let _serial = serial();
    let (culprit, victim) = culprit_write_drained_by_victim();
    assert_eq!(culprit, None, "the culprit's write was queued, not run");
    assert_eq!(
        victim, None,
        "the batch that drained the culprit's write returns normally"
    );
    assert!(
        logged("culprit subscriber broke"),
        "the contained panic is logged at error level"
    );
}

#[test]
fn a_contained_panic_on_the_worker_pool_never_reaches_the_drainer() {
    let _serial = serial();
    set_wave_threshold(1);
    let (culprit, victim) = culprit_write_drained_by_victim();
    set_wave_threshold(256);
    assert_eq!(culprit, None);
    assert_eq!(victim, None, "a parallel wave's panic is contained too");
    assert!(logged("culprit subscriber broke"));
}

#[test]
fn a_batch_still_sees_the_panic_of_its_own_writes() {
    let _serial = serial();
    let cell = Cell::new(0_i64);
    let _guard = cell.subscribe(|signal| {
        if let Signal::Value(value) = signal {
            assert!(**value != 1, "own subscriber broke");
        }
    });
    assert_eq!(
        panics(|| batch(|| cell.set(1))).as_deref(),
        Some("own subscriber broke"),
        "a drain of only this batch's writes resumes their panic"
    );
    assert_eq!(
        panics(|| cell.set(1)).as_deref(),
        Some("own subscriber broke"),
        "an unbatched write's synchronous cascade panics in the writer"
    );
}

#[test]
fn the_subscription_that_panicked_keeps_receiving() {
    let _serial = serial();
    let cell = Cell::new(0_i64);
    let seen = Arc::new(AtomicI64::new(0));
    let sink = Arc::clone(&seen);
    let _guard = cell.subscribe(move |signal| {
        if let Signal::Value(value) = signal {
            sink.store(**value, Ordering::SeqCst);
            assert!(**value != 1, "transient failure");
        }
    });
    assert!(panics(|| batch(|| cell.set(1))).is_some());
    batch(|| cell.set(2));
    assert_eq!(seen.load(Ordering::SeqCst), 2, "the next write arrives");
}
