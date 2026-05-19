//! `std.cmp` — the `Ordering` enum plus the `Ord` / `PartialOrd` trait
//! contracts.
//!
//! `Ord::cmp` returns an `Ordering` (`Less` / `Equal` / `Greater`) — a real
//! three-variant enum, so it destructures in `match`. The runtime uses it
//! for `Vec.sort()` / `sort_by` / iterator `min` / `max`: scalars compare
//! natively, user ADTs dispatch their `cmp` method.

#![allow(dead_code)]

use rsl_abi_derive::{rsl_trait, RSLExtern};

/// Result of a three-way comparison.
#[derive(RSLExtern)]
#[repr(u8)]
pub enum Ordering {
    Less,
    Equal,
    Greater,
}

#[rsl_trait]
trait Ord {
    fn cmp(&self, other: Self) -> Ordering;
}

#[rsl_trait]
trait PartialOrd {
    fn lt(&self, other: Self) -> Bool;
    fn le(&self, other: Self) -> Bool;
    fn gt(&self, other: Self) -> Bool;
    fn ge(&self, other: Self) -> Bool;
}

rsl_abi::declare_root!(
    crate_name = "std-cmp",
    crate_version = env!("CARGO_PKG_VERSION"),
);
