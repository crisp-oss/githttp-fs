// githttp-fs
//
// Git-based Content Management System
// Copyright: 2026, Valerian Saliou <valerian@valeriansaliou.name>
// License: Mozilla Public License v2.0 (MPL v2.0)

//! The test suite.
//!
//! It is split the way the codebase is: modules that are pure functions of
//! their input are tested directly ([`validate`], [`seek`], [`order_index`],
//! [`config`], [`traverse`]), and everything whose contract is an HTTP
//! contract is tested through a real server on a real socket (see
//! [`harness`]).
//! One module tests no code at all: [`opencollection`] checks that the API
//! client collection in `dev/opencollection/` still mirrors the router.
//!
//! The behaviour asserted here is the behaviour documented in `API.md`.
//! Where a test's expectation looks surprising, the documented rule it comes
//! from is quoted in a comment above it — so a future change that breaks a
//! test can be judged against what the API promised, not just against what
//! the code used to do.

pub mod harness;

mod auth;
mod budget;
mod commits;
mod config;
mod dates;
mod files;
mod fixture;
mod hooks;
mod maintenance;
mod opencollection;
mod order_index;
mod order_routes;
mod prefix_path;
mod replication;
mod seek;
mod staging;
mod traverse;
mod util;
mod validate;
mod working_tree;
