//! rsl-borrow: ownership + Polonius borrow check.
//!
//! M2 baseline: a flow-insensitive ownership tracker on the AST. It catches
//! the most common ownership bug — *use after move* — for heap-owned values
//! (currently just `str`). It tracks which bindings have been moved out and
//! flags any subsequent read.
//!
//! Limitations of the baseline:
//!   - No region inference, no `'a` lifetimes, no aliasing rules — that arrives
//!     when we wire in `polonius-engine` after the surface language gains
//!     references in M3.
//!   - Conditional moves (one branch moves, another doesn't) are merged
//!     pessimistically: any branch moving is considered moved at the join.
//!
//! The M2 production path will be: build a MIR-like CFG in `mir.rs`, lower
//! `CheckedModule -> Mir` in `lower.rs`, produce loan / region / variable-use
//! facts in `facts.rs`, run `polonius_engine::Output::compute`, and reverse-map
//! errors to spans. The current `check` is sufficient for the surface
//! language M0-M3 expresses, and the spec acceptance corpus comes online
//! in M3 alongside the references it relies on.

#![forbid(unsafe_code)]

mod captures;
mod ownership;

pub use ownership::{check, BorrowDiagnostic};
