//! Restart-on-panic supervision for long-lived background loops.
//!
//! A panic inside a plain `tokio::spawn` task ends only that task: the panic
//! hook prints it to the log, and the loop (alert checks, scheduled backups,
//! session GC, …) is then gone until Pier restarts, with nothing else noticing.
//! Long-lived loops are started through [`spawn`] instead: a panic is logged
//! with the task's name and the loop is started again from the top.
//!
//! The wait before a restart doubles after each panic (1 s up to 60 s) and goes
//! back to 1 s once a run has lasted a minute. A task that keeps panicking soon
//! after each start is reported by [`crash_looping`], which turns
//! `/api/v1/health` to `degraded`. A loop that returns normally is not restarted.

use std::collections::BTreeMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::FutureExt;

/// Restart timing. A run that lasts `stable_run` counts as recovered.
#[derive(Clone, Copy)]
struct Timing {
    min_backoff: Duration,
    max_backoff: Duration,
    stable_run: Duration,
}

const TIMING: Timing = Timing {
    min_backoff: Duration::from_secs(1),
    max_backoff: Duration::from_secs(60),
    stable_run: Duration::from_secs(60),
};

/// Panics in a row, each soon after a start, that make a task crash-looping.
const CRASH_LOOP: u32 = 5;

#[derive(Clone, Copy)]
struct Stats {
    in_a_row: u32,
    last_panic: Instant,
}

static STATS: Mutex<BTreeMap<&'static str, Stats>> = Mutex::new(BTreeMap::new());

fn stats() -> MutexGuard<'static, BTreeMap<&'static str, Stats>> {
    // Nothing panics while holding this lock; recover anyway rather than
    // let the supervisor itself fail.
    STATS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run a long-lived loop, restarting it after a panic.
///
/// `make` builds the loop's future; it is called again for every restart, so
/// it clones whatever the loop needs.
pub fn spawn<F, Fut>(name: &'static str, make: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(run(name, make, TIMING));
}

async fn run<F, Fut>(name: &'static str, make: F, timing: Timing)
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut backoff = timing.min_backoff;
    loop {
        let started = Instant::now();
        let Err(payload) = AssertUnwindSafe(make()).catch_unwind().await else {
            tracing::debug!(task = name, "background task finished");
            return;
        };
        let recovered = started.elapsed() >= timing.stable_run;
        if recovered {
            backoff = timing.min_backoff;
        }
        let in_a_row = record_panic(name, recovered);
        tracing::error!(
            task = name,
            panics_in_a_row = in_a_row,
            restart_in_ms = backoff.as_millis() as u64,
            "background task panicked: {}; restarting",
            panic_text(payload.as_ref()),
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(timing.max_backoff);
    }
}

/// Count a panic of `name`; returns how many came in a row.
fn record_panic(name: &'static str, recovered: bool) -> u32 {
    let mut map = stats();
    let s = map.entry(name).or_insert(Stats {
        in_a_row: 0,
        last_panic: Instant::now(),
    });
    s.in_a_row = if recovered { 1 } else { s.in_a_row + 1 };
    s.last_panic = Instant::now();
    s.in_a_row
}

/// Tasks that panicked [`CRASH_LOOP`] times in a row and have not since run
/// long enough to count as recovered.
pub fn crash_looping() -> Vec<&'static str> {
    crash_looping_with(TIMING)
}

fn crash_looping_with(timing: Timing) -> Vec<&'static str> {
    // After the last panic the task waits at most `max_backoff`, then has to
    // run for `stable_run` without panicking to count as recovered.
    let quiet = timing.max_backoff + timing.stable_run;
    stats()
        .iter()
        .filter(|(_, s)| s.in_a_row >= CRASH_LOOP && s.last_panic.elapsed() < quiet)
        .map(|(name, _)| *name)
        .collect()
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    const FAST: Timing = Timing {
        min_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(4),
        stable_run: Duration::from_secs(3600),
    };

    #[tokio::test]
    async fn restarts_after_panic_until_the_loop_returns() {
        let starts = Arc::new(AtomicU32::new(0));
        let s = starts.clone();
        run(
            "test_restarts",
            move || {
                let s = s.clone();
                async move {
                    if s.fetch_add(1, Ordering::SeqCst) < 2 {
                        panic!("boom");
                    }
                }
            },
            FAST,
        )
        .await;
        assert_eq!(starts.load(Ordering::SeqCst), 3);
        assert_eq!(stats()["test_restarts"].in_a_row, 2);
    }

    #[tokio::test]
    async fn a_loop_that_returns_is_not_restarted() {
        let starts = Arc::new(AtomicU32::new(0));
        let s = starts.clone();
        run(
            "test_returns",
            move || {
                let s = s.clone();
                async move {
                    s.fetch_add(1, Ordering::SeqCst);
                }
            },
            FAST,
        )
        .await;
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(!stats().contains_key("test_returns"));
    }

    #[tokio::test]
    async fn repeated_quick_panics_are_a_crash_loop() {
        let starts = Arc::new(AtomicU32::new(0));
        let s = starts.clone();
        run(
            "test_crash_loop",
            move || {
                let s = s.clone();
                async move {
                    if s.fetch_add(1, Ordering::SeqCst) < CRASH_LOOP {
                        panic!("{}", String::from("boom"));
                    }
                }
            },
            FAST,
        )
        .await;
        assert!(crash_looping_with(FAST).contains(&"test_crash_loop"));
    }

    #[tokio::test]
    async fn a_run_that_lasted_counts_as_recovered() {
        let quick = Timing {
            stable_run: Duration::ZERO,
            ..FAST
        };
        let starts = Arc::new(AtomicU32::new(0));
        let s = starts.clone();
        run(
            "test_recovered",
            move || {
                let s = s.clone();
                async move {
                    if s.fetch_add(1, Ordering::SeqCst) < CRASH_LOOP {
                        panic!("boom");
                    }
                }
            },
            quick,
        )
        .await;
        assert_eq!(stats()["test_recovered"].in_a_row, 1);
        assert!(!crash_looping_with(quick).contains(&"test_recovered"));
    }

    #[test]
    fn panic_text_reads_str_and_string_payloads() {
        let a: Box<dyn std::any::Any + Send> = Box::new("static");
        let b: Box<dyn std::any::Any + Send> = Box::new(String::from("owned"));
        let c: Box<dyn std::any::Any + Send> = Box::new(42u8);
        assert_eq!(panic_text(a.as_ref()), "static");
        assert_eq!(panic_text(b.as_ref()), "owned");
        assert_eq!(panic_text(c.as_ref()), "non-string panic payload");
    }
}
