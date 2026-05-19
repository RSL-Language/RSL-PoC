//! `std.iter` — `Iterator` / `IntoIterator` / `DoubleEndedIterator` trait
//! contracts plus the `Iterator` impls for the integer Range types.
//!
//! `next(&mut self)` mutates the iterator. Because FFI passes values by
//! `SValue`, a `&mut self` dylib method returns a 2-element
//! `SValue::List([new_self, result])`; the rsl FFI shim writes element 0
//! back through the receiver reference and yields element 1.

#![allow(dead_code)]

use rsl_abi::{SAdt, SAdtShape, SValue};
use rsl_abi_derive::{rsl_impl, rsl_trait};

// ---- runtime helpers -----------------------------------------------------

fn field_int(fields: &[(String, SValue)], name: &str) -> i64 {
    for (n, v) in fields {
        if n == name {
            if let SValue::Int(i) = v {
                return *i;
            }
        }
    }
    0
}

fn make_range(type_name: &str, start: i64, end: Option<i64>) -> SValue {
    let mut fs: Vec<(String, SValue)> = vec![("start".to_string(), SValue::Int(start))];
    if let Some(e) = end {
        fs.push(("end".to_string(), SValue::Int(e)));
    }
    SValue::adt(SAdt::new(type_name, "", SAdtShape::Record, fs))
}

fn some(v: SValue) -> SValue {
    SValue::enum_tuple("Option", "Some", vec![v])
}
fn none() -> SValue {
    SValue::enum_unit("Option", "None")
}

/// `Iterator::next` for the integer Range types. `&mut self` convention:
/// returns `List([new_self, Option<Int>])`. Plain crate helper — the three
/// `#[rsl_impl]` blocks below each call it.
fn range_next(r: SValue) -> SValue {
    let adt = match r.into_adt() {
        Some(a) => a,
        None => return SValue::list(vec![SValue::Unit, none()]),
    };
    let ty = adt.type_name_str().to_string();
    let fields = adt.into_fields();
    let start = field_int(&fields, "start");
    match ty.as_str() {
        "Range" => {
            let end = field_int(&fields, "end");
            if start < end {
                SValue::list(vec![
                    make_range("Range", start + 1, Some(end)),
                    some(SValue::Int(start)),
                ])
            } else {
                SValue::list(vec![make_range("Range", start, Some(end)), none()])
            }
        }
        "RangeInclusive" => {
            let end = field_int(&fields, "end");
            if start <= end {
                SValue::list(vec![
                    make_range("RangeInclusive", start + 1, Some(end)),
                    some(SValue::Int(start)),
                ])
            } else {
                SValue::list(vec![
                    make_range("RangeInclusive", start, Some(end)),
                    none(),
                ])
            }
        }
        "RangeFrom" => SValue::list(vec![
            make_range("RangeFrom", start + 1, None),
            some(SValue::Int(start)),
        ]),
        // RangeTo / RangeToInclusive / RangeFull are not iterable.
        _ => SValue::list(vec![SValue::Unit, none()]),
    }
}

// ---- trait contracts -----------------------------------------------------
//
// Registered via `#[rsl_trait]`. The Rust `trait`s are consumed (not
// re-emitted) — `Option<Self::Item>` names an rsl ADT defined in
// `std.option`, so they are pure contracts, never type-checked as Rust.

#[rsl_trait]
trait Iterator {
    type Item;
    fn next(&mut self) -> Option<Self::Item>;
}

#[rsl_trait]
trait IntoIterator {
    type Item;
    type Iter;
    fn into_iter(self) -> Self::Iter;
}

#[rsl_trait]
trait DoubleEndedIterator: Iterator {
    fn next_back(&mut self) -> Option<Self::Item>;
}

// ---- impl Iterator for Range<Int> / RangeInclusive<Int> / RangeFrom<Int> -
//
// Three `#[rsl_impl]` blocks, one per iterable Range type. `next(&mut self)`
// → `self_kind::MUT`: the body returns `List([new_self, result])` and the
// rsl FFI shim writes element 0 back through the receiver. All three
// delegate to the shared `range_next` helper.

#[rsl_impl]
impl Iterator for Range<Int> {
    type Item = Int;
    fn next(&mut self) -> Option<Int> {
        range_next(self)
    }
}

#[rsl_impl]
impl Iterator for RangeInclusive<Int> {
    type Item = Int;
    fn next(&mut self) -> Option<Int> {
        range_next(self)
    }
}

#[rsl_impl]
impl Iterator for RangeFrom<Int> {
    type Item = Int;
    fn next(&mut self) -> Option<Int> {
        range_next(self)
    }
}

rsl_abi::declare_root!(
    crate_name = "std-iter",
    crate_version = env!("CARGO_PKG_VERSION"),
    imports = ["std.ops", "std.option"],
);
