//! Core engine for Vush.
//!
//! This crate owns the immutable `WorkloadPlan` (see [`plan`]), the
//! protocol boundary (see [`protocol`]), the request driver and the scenario
//! runner (see [`runner`]), and will own the workload coordinator, the
//! scheduler and the VU manager. It
//! must stay protocol-agnostic: a protocol adapter such as `vush-http`
//! implements the boundary's executor trait, and this crate never depends
//! on one.

pub mod plan;
pub mod protocol;
pub mod runner;
