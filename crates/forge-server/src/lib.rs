//! The archiver's HTTP and WebSocket service, its client for Gitea's API, and
//! the Git hook programs Gitea runs.
#![recursion_limit = "512"]
// Handlers return a ready axum `Response` as their error value by design.
#![allow(clippy::result_large_err)]

mod admission;
pub mod archiver_http;
pub mod args;
pub mod forge_client;
pub mod hook;
pub mod net;
