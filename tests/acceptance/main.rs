//! Locked Phase 1.5 acceptance test suite for PinyinInput.
//!
//! Targets the public crate boundaries, signatures, input validation rules,
//! output invariants (`INV-01`–`INV-12`), and closed error taxonomy (`E-01`–`E-12`)
//! defined in `design.md` Section A.
//!
//! Smoke E2E tests (`J-01`–`J-05`) live separately in `tests/acceptance/smoke/main.rs`
//! and run only in Phase 4.

mod c01_tsf;
mod c02_ipc;
mod c03_engine;
mod c04_store;
mod c05_config;
mod c06_ctl;
mod c07_lexicon;
mod errors_and_invariants;
mod fixtures;
