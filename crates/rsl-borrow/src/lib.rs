//! rsl-borrow: flow-sensitive NLL + Polonius borrow checker.
//!
//! The module's AST is lowered to a basic-block MIR ([`mir`] / [`lower`]),
//! from which Polonius input facts are generated ([`facts`]) and run
//! through `polonius_engine`. The engine's loan / move / subset errors are
//! mapped back to rsl diagnostics ([`diags`]).
//!
//! Non-lexical: a borrow is live only between its creation and its last
//! use, so `let r = &x; use(r); x = …;` is accepted. Inter-procedural:
//! declared `'a` lifetimes and `where 'a: 'b` bounds are enforced via
//! `subset` facts, surfacing lifetime mismatches as E0623.

#![forbid(unsafe_code)]

mod captures;
mod diags;
mod facts;
mod lower;
mod mir;

pub use diags::{check, BorrowDiagnostic};
