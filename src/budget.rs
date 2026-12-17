// githttp-fs
//
// Git-based Content Management System
// Copyright: 2026, Valerian Saliou <valerian@valeriansaliou.name>
// License: Mozilla Public License v2.0 (MPL v2.0)

//! The execution budget of one tenant read (`limits.read_maximum_ms`).
//!
//! A read runs on one blocking-pool thread from start to finish (see
//! `util::run_tenant_read`), so its deadline lives in a thread-local rather
//! than travelling as an argument through every `git.rs` function a read can
//! reach. The git layer calls [`check`] at each unit of work whose count is
//! bounded by history or content rather than by the request — a commit of a
//! history walk, a file of a commit diff — and the read stops there with
//! [`AppError::ReadTimedOut`]. A thread can only stop itself, so this is the
//! one way to actually reclaim the CPU: a timeout on the awaiting side would
//! answer the client and leave the walk running.
//!
//! Outside a [`within`] scope there is no deadline and [`check`] is a no-op,
//! which is what keeps writes, replication and maintenance — which share the
//! same git helpers — out of it: none of them run inside a scope.

use std::cell::Cell;
use std::time::{Duration, Instant};

use crate::error::AppError;

thread_local! {
    static DEADLINE: Cell<Option<(Instant, Duration)>> = const { Cell::new(None) };
}

/// Restores the thread's previous deadline on drop — blocking-pool threads
/// are reused, and a panic must not leave the next task holding this one's
/// deadline.
struct Scope(Option<(Instant, Duration)>);

impl Drop for Scope {
    fn drop(&mut self) {
        DEADLINE.with(|deadline| deadline.set(self.0));
    }
}

/// Runs `operation` with `deadline` (and the budget it was computed from, for
/// the error message) as this thread's read deadline.
pub fn within<T>(deadline: Option<(Instant, Duration)>, operation: impl FnOnce() -> T) -> T {
    let _scope = Scope(DEADLINE.with(|current| current.replace(deadline)));

    operation()
}

/// The current read deadline, if any — for a walk that would rather stop
/// early and answer partially than fail (the date filter).
pub fn deadline() -> Option<Instant> {
    DEADLINE.with(|deadline| deadline.get()).map(|(at, _)| at)
}

/// Fails with [`AppError::ReadTimedOut`] once the current read deadline has
/// passed; a no-op outside a [`within`] scope.
pub fn check() -> Result<(), AppError> {
    match DEADLINE.with(|deadline| deadline.get()) {
        Some((at, budget)) if Instant::now() >= at => {
            tracing::warn!(
                budget_ms = budget.as_millis() as u64,
                "read exceeded its execution budget, stopping"
            );

            Err(AppError::ReadTimedOut {
                budget_ms: budget.as_millis() as u64,
            })
        }
        _ => Ok(()),
    }
}

/// [`check`] as a boolean, for libgit2 callbacks that abort by returning
/// `false`; the caller then calls [`check`] to turn the abort into the error.
pub fn expired() -> bool {
    deadline().is_some_and(|at| Instant::now() >= at)
}
