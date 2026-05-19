//! ABI-stable dynamic value (`SValue`) — the v3 wire form for arbitrary rsl
//! values crossing the cdylib boundary.
//!
//! rsl is tree-walked, not monomorphized, so a generic ADT instance crossing
//! FFI cannot be a fixed `#[repr(C)]` struct. Instead every value travels as
//! a tagged, boxed `SValue`: scalars inline, owning forms (`Str`, `List`,
//! `Adt`) through allocator-vtable-carrying owned types so cross-allocator
//! `Drop` stays correct.
//!
//! The rsl runtime (`rsl-jit`) marshals its native `Value` to/from `SValue`
//! at the FFI shim; the dylib's Rust code receives/returns `SValue` directly.

use crate::boxed::SBox;
use crate::collections::SVec;
use crate::string::SString;

/// Shape tag for an `SAdt` — mirrors the rsl-side struct/enum-variant shape
/// so the runtime reconstructs the right `Value` variant.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SAdtShape {
    /// Record struct: named fields.
    Record = 0,
    /// Tuple struct: positional fields named `"0"`, `"1"`, …
    Tuple = 1,
    /// Unit struct: no fields.
    Unit = 2,
    /// Enum unit variant: `variant` set, no fields.
    EnumUnit = 3,
    /// Enum tuple variant: `variant` set, positional fields.
    EnumTuple = 4,
    /// Enum record variant: `variant` set, named fields.
    EnumStruct = 5,
}

/// One field of an `SAdt`. For tuple shapes the `name` is the decimal index.
#[repr(C)]
pub struct SAdtField {
    pub name: SString,
    pub value: SValue,
}

/// One key/value pair of an `SValue::Map`. The map crosses FFI as a flat
/// entry array (`SVec<SMapEntry>`); the hash table itself is rebuilt on the
/// receiving side.
#[repr(C)]
pub struct SMapEntry {
    pub key: SValue,
    pub val: SValue,
}

/// ABI-stable algebraic-data-type instance. Covers both structs and enum
/// variants — `shape` disambiguates and `variant` is empty for structs.
#[repr(C)]
pub struct SAdt {
    /// Nominal type name, e.g. `"Range"`, `"Option"`.
    pub type_name: SString,
    /// Enum variant name (`"Some"`, `"Continue"`); empty `SString` for structs.
    pub variant: SString,
    pub shape: SAdtShape,
    pub fields: SVec<SAdtField>,
}

/// ABI-stable dynamic value. `#[repr(C, u8)]` so the discriminant + payload
/// layout is fixed across the FFI boundary.
#[repr(C, u8)]
pub enum SValue {
    /// `()`.
    Unit,
    /// 64-bit signed integer (rsl `Int`).
    Int(i64),
    /// 64-bit float (rsl `Float`).
    Float(f64),
    /// Boolean.
    Bool(bool),
    /// Unicode scalar value (rsl `char`), as a `u32` codepoint.
    Char(u32),
    /// Owned heap string (rsl `str`).
    Str(SString),
    /// Owned homogeneous-ish list of values (tuples, vec-likes).
    List(SVec<SValue>),
    /// Boxed ADT instance (struct or enum variant). Boxed so the enum stays
    /// small and the recursive type has finite size.
    Adt(SBox<SAdt>),
    /// Owned key/value map (rsl `HashMap`). Travels as a flat entry array;
    /// the receiver rebuilds its own hash table.
    Map(SVec<SMapEntry>),
}

unsafe impl Send for SValue {}
unsafe impl Sync for SValue {}
unsafe impl Send for SAdt {}
unsafe impl Sync for SAdt {}
unsafe impl Send for SAdtField {}
unsafe impl Sync for SAdtField {}
unsafe impl Send for SMapEntry {}
unsafe impl Sync for SMapEntry {}

impl SValue {
    /// Construct an `SValue::Str` from a Rust `String`.
    pub fn str(s: String) -> Self {
        SValue::Str(SString::from_string(s))
    }

    /// Construct an `SValue::List` from a Rust `Vec<SValue>`.
    pub fn list(items: Vec<SValue>) -> Self {
        SValue::List(SVec::from_vec(items))
    }

    /// Construct an `SValue::Map` from Rust `(key, value)` pairs.
    pub fn map(entries: Vec<(SValue, SValue)>) -> Self {
        let entries: Vec<SMapEntry> = entries
            .into_iter()
            .map(|(key, val)| SMapEntry { key, val })
            .collect();
        SValue::Map(SVec::from_vec(entries))
    }

    /// Construct an `SValue::Adt` from a fully-built `SAdt`.
    pub fn adt(adt: SAdt) -> Self {
        SValue::Adt(SBox::new(adt))
    }

    /// Build an enum unit-variant value (`None`, `ControlFlow.Break`-less…).
    pub fn enum_unit(type_name: &str, variant: &str) -> Self {
        SValue::adt(SAdt::new(type_name, variant, SAdtShape::EnumUnit, Vec::new()))
    }

    /// Build an enum tuple-variant value (`Some(x)`, `Continue(c)`, …).
    pub fn enum_tuple(type_name: &str, variant: &str, items: Vec<SValue>) -> Self {
        let fields = items
            .into_iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect();
        SValue::adt(SAdt::new(type_name, variant, SAdtShape::EnumTuple, fields))
    }

    /// Borrow as an ADT, if it is one.
    pub fn as_adt(&self) -> Option<&SAdt> {
        match self {
            SValue::Adt(b) => Some(b.as_ref()),
            _ => None,
        }
    }

    /// Consume into the owned `SAdt`, if it is one.
    pub fn into_adt(self) -> Option<SAdt> {
        match self {
            SValue::Adt(b) => Some(b.into_inner()),
            _ => None,
        }
    }
}

impl SAdt {
    /// The enum variant name (empty for structs).
    pub fn variant_name(&self) -> &str {
        self.variant.as_str()
    }

    /// The nominal type name.
    pub fn type_name_str(&self) -> &str {
        self.type_name.as_str()
    }

    /// Consume the ADT into `(name, value)` field pairs in wire order.
    pub fn into_fields(self) -> Vec<(String, SValue)> {
        self.fields
            .take_all()
            .into_iter()
            .map(|f| (f.name.as_str().to_string(), f.value))
            .collect()
    }
}

impl SAdt {
    /// Build an `SAdt` from Rust-native parts. Field names are owned strings.
    pub fn new(
        type_name: &str,
        variant: &str,
        shape: SAdtShape,
        fields: Vec<(String, SValue)>,
    ) -> Self {
        let fields: Vec<SAdtField> = fields
            .into_iter()
            .map(|(name, value)| SAdtField {
                name: SString::from_string(name),
                value,
            })
            .collect();
        SAdt {
            type_name: SString::from_string(type_name.to_string()),
            variant: SString::from_string(variant.to_string()),
            shape,
            fields: SVec::from_vec(fields),
        }
    }
}

// ---- scalar marshalling: Rust value ⇄ SValue --------------------------
//
// `#[rsl_extern]`-generated wrappers use these so a dylib fn may be
// written with ordinary Rust scalar parameters; the wrapper unmarshals
// each incoming `SValue` and marshals the result back. `SValue` itself
// has an identity impl so std functions can also work with raw `SValue`.

/// Convert an `SValue` (consumed) into a Rust value. Panics on a tag
/// mismatch — the rsl type checker guarantees the shape before the call.
pub trait FromSValue: Sized {
    fn from_svalue(v: SValue) -> Self;
}

/// Convert a Rust value into an `SValue`.
pub trait ToSValue {
    fn to_svalue(self) -> SValue;
}

impl FromSValue for SValue {
    fn from_svalue(v: SValue) -> Self {
        v
    }
}
impl ToSValue for SValue {
    fn to_svalue(self) -> SValue {
        self
    }
}

impl FromSValue for () {
    fn from_svalue(_: SValue) -> Self {}
}
impl ToSValue for () {
    fn to_svalue(self) -> SValue {
        SValue::Unit
    }
}

impl FromSValue for i64 {
    fn from_svalue(v: SValue) -> Self {
        match v {
            SValue::Int(n) => n,
            _ => panic!("rsl FFI: expected Int"),
        }
    }
}
impl ToSValue for i64 {
    fn to_svalue(self) -> SValue {
        SValue::Int(self)
    }
}

impl FromSValue for f64 {
    fn from_svalue(v: SValue) -> Self {
        match v {
            SValue::Float(x) => x,
            _ => panic!("rsl FFI: expected Float"),
        }
    }
}
impl ToSValue for f64 {
    fn to_svalue(self) -> SValue {
        SValue::Float(self)
    }
}

impl FromSValue for bool {
    fn from_svalue(v: SValue) -> Self {
        match v {
            SValue::Bool(b) => b,
            _ => panic!("rsl FFI: expected Bool"),
        }
    }
}
impl ToSValue for bool {
    fn to_svalue(self) -> SValue {
        SValue::Bool(self)
    }
}

impl FromSValue for char {
    fn from_svalue(v: SValue) -> Self {
        match v {
            SValue::Char(c) => char::from_u32(c).unwrap_or('\u{fffd}'),
            _ => panic!("rsl FFI: expected Char"),
        }
    }
}
impl ToSValue for char {
    fn to_svalue(self) -> SValue {
        SValue::Char(self as u32)
    }
}

impl FromSValue for String {
    fn from_svalue(v: SValue) -> Self {
        match v {
            SValue::Str(s) => s.as_str().to_string(),
            _ => panic!("rsl FFI: expected Str"),
        }
    }
}
impl ToSValue for String {
    fn to_svalue(self) -> SValue {
        SValue::str(self)
    }
}
