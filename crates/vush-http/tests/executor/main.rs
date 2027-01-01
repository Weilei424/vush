//! `vush_http::Executor` against servers inside the test process, on
//! 127.0.0.1 only.
//!
//! One test crate, so every fixture in `common` is used by some test.

mod arrivals;
mod closed;
mod common;
mod compression;
mod contract;
mod cookies;
mod coordinator;
mod diagnostics;
mod failures;
mod flows;
mod hooks;
mod http1;
mod pools;
mod redirects;
mod retries;
mod scale;
mod scenarios;
mod send;
mod streams;
mod tls;
mod wire;
