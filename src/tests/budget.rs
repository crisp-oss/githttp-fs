// githttp-fs
//
// Git-based Content Management System
// Copyright: 2026, Valerian Saliou <valerian@valeriansaliou.name>
// License: Mozilla Public License v2.0 (MPL v2.0)

//! The read budget's deadline scoping (`budget.rs`).

use std::time::{Duration, Instant};

use crate::budget;
use crate::error::AppError;

#[test]
fn outside_a_scope_there_is_no_deadline() {
    // Writes, replication and maintenance run outside any scope, which is
    // what keeps the budget off them.
    assert!(budget::deadline().is_none());
    assert!(budget::check().is_ok());
    assert!(!budget::expired());
}

#[test]
fn a_spent_deadline_fails_the_check_with_its_budget() {
    let spent = Some((Instant::now(), Duration::from_millis(1234)));

    budget::within(spent, || {
        assert!(budget::expired());
        assert!(matches!(
            budget::check(),
            Err(AppError::ReadTimedOut { budget_ms: 1234 })
        ));
    });
}

#[test]
fn a_future_deadline_passes_the_check() {
    let ahead = Some((
        Instant::now() + Duration::from_secs(60),
        Duration::from_secs(60),
    ));

    budget::within(ahead, || {
        assert!(budget::check().is_ok());
        assert!(budget::deadline().is_some());
    });
}

#[test]
fn a_scope_restores_the_previous_deadline_even_on_panic() {
    // Blocking-pool threads are reused: a read that panics must not leave
    // its deadline to the next task on the thread.
    let spent = Some((Instant::now(), Duration::from_millis(1)));

    let outcome = std::panic::catch_unwind(|| budget::within(spent, || panic!("read failed")));

    assert!(outcome.is_err());
    assert!(budget::deadline().is_none());
}

// --- The history gate -----------------------------------------------------

fn gate() -> crate::state::HistoryGate {
    std::sync::Arc::new(tokio::sync::Semaphore::new(1))
}

#[tokio::test]
async fn a_history_walk_that_spends_its_budget_waiting_for_the_gate_never_starts() {
    // Waiting for the tenant's gate counts against the read budget, the same
    // as waiting for a blocking thread does: the read answers `504` without
    // having run at all.
    let gate = gate();
    let _held = gate.clone().acquire_owned().await.unwrap();

    let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran_in_task = ran.clone();

    let outcome = crate::util::run_tenant_read(
        std::path::Path::new("/nonexistent"),
        "acme",
        Some(Duration::from_millis(50)),
        Some(gate.clone()),
        move || {
            ran_in_task.store(true, std::sync::atomic::Ordering::SeqCst);

            Ok(())
        },
    )
    .await;

    assert!(matches!(
        outcome,
        Err(AppError::ReadTimedOut { budget_ms: 50 })
    ));
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn history_walks_of_one_tenant_run_one_at_a_time() {
    // The second walk starts only once the first has finished — and the
    // permit is released by the walk itself, not by the request awaiting it.
    let gate = gate();
    let running = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let overlapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let walk = |running: std::sync::Arc<std::sync::atomic::AtomicUsize>,
                overlapped: std::sync::Arc<std::sync::atomic::AtomicBool>| {
        move || {
            if running.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                overlapped.store(true, std::sync::atomic::Ordering::SeqCst);
            }

            std::thread::sleep(Duration::from_millis(30));
            running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);

            Ok(())
        }
    };

    let walks: Vec<_> = (0..4)
        .map(|_| {
            tokio::spawn(crate::util::run_tenant_read(
                std::path::Path::new("/nonexistent"),
                "acme",
                Some(Duration::from_secs(10)),
                Some(gate.clone()),
                walk(running.clone(), overlapped.clone()),
            ))
        })
        .collect();

    for walk in walks {
        assert!(walk.await.unwrap().is_ok());
    }

    assert!(!overlapped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(gate.available_permits(), 1);
}
