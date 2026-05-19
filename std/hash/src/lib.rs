//! `std.hash` — the `Hash` trait contract.
//!
//! `Hash` is the bound a type must satisfy to be used as a `HashMap` key.
//! Scalars (`Int` / `Str` / `Bool` / `Char`) and tuples of hashable types
//! are intrinsically hashable — the type checker accepts them without an
//! `impl`. User structs / enums become valid keys by implementing this
//! trait; the runtime then dispatches `hash` to compute their key code.
//!
//! `hash(&self) -> Int` returns an integer hash code. rsl has no `Hasher`
//! abstraction, so the contract is deliberately flat.

#![allow(dead_code)]

use rsl_abi_derive::rsl_trait;

#[rsl_trait]
trait Hash {
    fn hash(&self) -> Int;
}

rsl_abi::declare_root!(
    crate_name = "std-hash",
    crate_version = env!("CARGO_PKG_VERSION"),
);
