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
