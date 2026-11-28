//! Git-side building blocks of the archiver: a scrubbed `git` runner, deterministic
//! fixtures, mirrors, segment (bundle) building, restore and graph inventories.
//! Everything here is synchronous and store-agnostic; callers move bytes to and
//! from Autonomi between the steps.

pub mod fixtures;
pub mod git;
pub mod inventory;
pub mod mirror;
pub mod pipeline;
pub mod restore;
pub mod scratch;
