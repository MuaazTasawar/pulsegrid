//! PulseGrid load generator: one machine on its own (`loadgen`), or several
//! machines driven together (`loadgen agent` on each, `loadgen conduct` on
//! one). See docs/benchmarks.md.

pub mod agent;
pub mod conductor;
pub mod keys;
pub mod report;
pub mod run;
