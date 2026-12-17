// githttp-fs
//
// Git-based Content Management System
// Copyright: 2026, Valerian Saliou <valerian@valeriansaliou.name>
// License: Mozilla Public License v2.0 (MPL v2.0)

//! Background repository maintenance scheduling.
//!
//! Why maintenance is needed at all: every commit made through the write
//! path stores its new objects (blob, trees, commit) as individual *loose*
//! files under `.git/objects/`, every commit appends reflog entries, and
//! failed writes can orphan unreachable blobs. A busy tenant accumulates
//! thousands of tiny files, which slows down object lookups and wastes
//! disk. Git normally solves this with `git gc`; githttp-fs does the
//! equivalent in-process (see `GitMaintenance` in `git.rs`) — repacking
//! everything into a single consolidated packfile and expiring reflogs,
//! plus pruning unreachable objects when `destructive_prune` is enabled
//! (off by default: with it off, maintenance can never destroy data) —
//! with no dependency on a `git` binary.
//!
//! Why the scheduler works the way it does:
//!
//! - **One-shot timer armed by the first write** — repos that receive no
//!   writes are never touched (no wasted wake-ups scanning idle tenants),
//!   and repos that write constantly are packed at most once per
//!   `delay_secs`, not after every burst.
//! - **An opt-in pack-count trigger (`maximum_packs`)** short-circuits that
//!   delay when a repository already holds too many packs. It exists for
//!   replicas, where every replicated delta lands as one more packfile and
//!   object lookups slow down with each one; a master's writes are loose
//!   objects, so on a master it simply never fires.
//! - **In-memory only, doesn't survive restarts** — losing a pending timer
//!   is harmless: the next write simply re-arms it. Persisting the schedule
//!   would add state for no correctness benefit.
//! - **Runs under the tenant write lock** — packing must see a frozen
//!   object store; taking the same mutex as writers is the simplest way to
//!   guarantee that, and readers remain unaffected throughout.

use dashmap::DashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::time::{sleep, Duration};

use crate::config::Config;
use crate::git::GitMaintenance;
use crate::state::RepoLock;
use crate::util::run_blocking;

/// Schedules background maintenance for tenant repositories.
///
/// The first write to a repository arms a one-shot timer; writes that land
/// while a timer is already armed do not reschedule it, so maintenance runs a
/// fixed delay after the *first* write following the previous pass. Inactive
/// repositories never trigger maintenance. The schedule is in-memory only and
/// intentionally does not survive a restart.
pub struct MaintenanceScheduler {
    config: Arc<Config>,
    /// Tenants with a maintenance pass currently armed or running. The handle
    /// is `None` only for the instant between arming and task registration.
    pending: Arc<DashMap<String, Option<tokio::task::JoinHandle<()>>>>,
    /// Raised by `cancel` for a pass building its pack outside the write
    /// lock, which aborting the task cannot stop once the build runs.
    aborts: Arc<DashMap<String, Arc<AtomicBool>>>,
}

impl MaintenanceScheduler {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            pending: Arc::new(DashMap::new()),
            aborts: Arc::new(DashMap::new()),
        }
    }

    /// Arms maintenance for a tenant repository after a successful write.
    pub fn schedule(&self, tenant_key: &str, repo_path: PathBuf, repo_lock: RepoLock) {
        if !self.config.maintenance.enabled {
            return;
        }

        // Only arm when no pass is already pending for this tenant. The
        // entry API makes check-and-insert atomic — two concurrent writers
        // cannot both arm a timer (only one sees the vacant slot). The slot
        // is first claimed with `None` and the JoinHandle is filled in
        // below, after the task exists.
        match self.pending.entry(tenant_key.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(_) => return,
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                vacant.insert(None);
            }
        }

        let delay_secs = self.config.maintenance.delay_secs;
        let destructive_prune = self.config.maintenance.destructive_prune;
        let checkout_files = self.config.server.checkout_files;
        let maximum_packs = self.config.maintenance.maximum_packs;
        let pending = self.pending.clone();
        let task_tenant_key = tenant_key.to_string();
        let abort = Arc::new(AtomicBool::new(false));

        self.aborts.insert(tenant_key.to_string(), abort.clone());

        let aborts = self.aborts.clone();

        tracing::debug!(tenant = %task_tenant_key, delay_secs = delay_secs, "maintenance scheduled");

        let task = tokio::spawn(async move {
            loop {
                // The pack-count trigger is checked inside the task rather than
                // by the caller, so the directory read never sits on a write
                // handler's path. A repository at or over the threshold runs its
                // pass now; a failing pass re-arms on the next write and runs
                // again at once, which is loud (one error per write) by design.
                let delay = match maximum_packs {
                    Some(maximum_packs) => {
                        let count_path = repo_path.clone();

                        let packs =
                            run_blocking(move || Ok(GitMaintenance::pack_count(&count_path)))
                                .await
                                .unwrap_or(0);

                        if packs >= maximum_packs {
                            tracing::info!(
                                tenant = %task_tenant_key,
                                packs = packs,
                                maximum_packs = maximum_packs,
                                "pack count reached maximum, running maintenance now"
                            );

                            Duration::ZERO
                        } else {
                            Duration::from_secs(delay_secs)
                        }
                    }
                    None => Duration::from_secs(delay_secs),
                };

                sleep(delay).await;

                // A destructive prune runs under the tenant write lock from start
                // to finish: what it drops is decided from reachability, which
                // holds only while no write is half-way through. A pack of every
                // object needs the lock only to list what it will supersede and
                // to swap it in, so the build in between — the long part, tens of
                // seconds on a long history — leaves writes free to go on.
                let outcome = if destructive_prune {
                    let _lock_guard = repo_lock.lock().await;
                    let repo_path_for_task = repo_path.clone();

                    let outcome = run_blocking(move || {
                        GitMaintenance::run(&repo_path_for_task, true, checkout_files)
                    })
                    .await;

                    (outcome, Some(_lock_guard))
                } else {
                    let repo_path_for_task = repo_path.clone();
                    let lock_guard = repo_lock.lock().await;

                    let plan = run_blocking(move || {
                        GitMaintenance::prepare(&repo_path_for_task, checkout_files)
                    })
                    .await;

                    drop(lock_guard);

                    match plan {
                        Ok(Some(mut plan)) => {
                            let build_abort = abort.clone();

                            let built = run_blocking(move || {
                                GitMaintenance::build(&mut plan, &build_abort).map(|()| plan)
                            })
                            .await;

                            let lock_guard = repo_lock.lock().await;

                            let outcome = match built {
                                Ok(plan) => {
                                    run_blocking(move || {
                                        GitMaintenance::finish(plan, checkout_files)
                                    })
                                    .await
                                }
                                Err(err) => Err(err),
                            };

                            (outcome, Some(lock_guard))
                        }
                        Ok(None) => (
                            Ok(crate::git::MaintenanceReport::default()),
                            Some(repo_lock.lock().await),
                        ),
                        Err(err) => (Err(err), Some(repo_lock.lock().await)),
                    }
                };

                let (outcome, _lock_guard) = outcome;

                let rerun = matches!(&outcome, Ok(report) if report.written_meanwhile);

                match outcome {
                    Ok(report) => {
                        tracing::info!(
                            tenant = %task_tenant_key,
                            packed_objects = report.packed_objects,
                            loose_objects_removed = report.loose_objects_removed,
                            old_packs_removed = report.old_packs_removed,
                            "maintenance complete"
                        );
                    }
                    Err(err) if abort.load(Ordering::Relaxed) => {
                        tracing::debug!(tenant = %task_tenant_key, err = %err, "maintenance aborted by cancel");
                    }
                    Err(err) => {
                        tracing::error!(tenant = %task_tenant_key, err = %err, "maintenance failed");
                    }
                }

                // Writes that landed while the pack was building outside the
                // lock found this pass armed, so they armed nothing of their
                // own; going round again leaves none of their objects loose
                // for longer than the delay, as when they used to wait on the
                // lock and arm the next pass themselves.
                if rerun {
                    tracing::debug!(tenant = %task_tenant_key, "writes landed while repacking, maintenance runs again");

                    continue;
                }

                // Clear the slot while still holding the write lock, so the
                // very next write reliably re-arms the timer.
                pending.remove(&task_tenant_key);

                break;
            }

            // Only this pass's flag: a pass armed after a cancel holds a new one.
            aborts.remove_if(&task_tenant_key, |_, flag| Arc::ptr_eq(flag, &abort));
        });

        // Register the handle so `cancel` can abort the timer. If the tenant
        // was cancelled in the instant since arming, abort immediately.
        match self.pending.get_mut(tenant_key) {
            Some(mut slot) => *slot = Some(task),
            None => task.abort(),
        }
    }

    /// Disarms any pending maintenance pass for a tenant. Called on tenant
    /// deletion so the timer task does not linger for up to `delay_secs`
    /// (and so a re-created tenant can arm a fresh timer right away).
    ///
    /// A pass under the write lock cannot be running: the deletion handler
    /// holds that lock while calling this. A pass building its pack outside
    /// the lock is told to stop through its abort flag; its `finish` would
    /// find the repository gone or replaced and install nothing anyway, and
    /// its staging directory is removed with its plan.
    pub fn cancel(&self, tenant_key: &str) {
        if let Some((_, abort)) = self.aborts.remove(tenant_key) {
            abort.store(true, Ordering::Relaxed);
        }

        if let Some((_, task)) = self.pending.remove(tenant_key) {
            if let Some(task) = task {
                task.abort();
            }

            tracing::debug!(tenant = %tenant_key, "maintenance canceled");
        }
    }
}
