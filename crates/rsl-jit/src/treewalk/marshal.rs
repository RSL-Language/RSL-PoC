//! Value ⇄ SValue marshalling (ABI v3).
//!
//! The single home for converting the tree-walking interpreter's `Value`
//! to/from the `rsl_abi::SValue` wire form. Both directions live here so the
//! variant set is described once — the two conversions can't drift apart —
//! and so the interpreter never has to match on `SValue` itself. This module
//! is pure data conversion: it contains **no** `unsafe`; the actual dylib
//! call boundary lives in [`super::ffi`].

use rsl_abi::{SAdt, SAdtField, SAdtShape, SMapEntry, SValue};
use rsl_syntax::{SymbolId, Symbols};

use crate::treewalk::value::{vstr, EnumPayload, HashedKey, Value};

/// Errors that can occur during FFI marshalling.
#[derive(Debug)]
pub enum FfiError {
    /// A `Value` that has no `SValue` wire form (module / fn / closure).
    NotMarshalable(&'static str),
    /// An ADT type / field name in an FFI return value was never interned
    /// (the compiler never saw that type).
    UnknownName(String),
}

impl core::fmt::Display for FfiError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FfiError::NotMarshalable(k) => {
                write!(f, "FFI: value of type `{}` cannot cross the dylib boundary", k)
            }
            FfiError::UnknownName(n) => {
                write!(f, "FFI: type/field name `{}` is not interned", n)
            }
        }
    }
}

// ---- Value → SValue ---------------------------------------------------

/// Marshal a runtime `Value` into its `SValue` wire form.
pub fn marshal(v: &Value, syms: &Symbols) -> Result<SValue, FfiError> {
    Ok(match v {
        Value::Unit => SValue::Unit,
        Value::Int(n) => SValue::Int(*n),
        Value::Float(x) => SValue::Float(*x),
        Value::Bool(b) => SValue::Bool(*b),
        Value::Char(c) => SValue::Char(*c as u32),
        Value::Str(s) => SValue::str(s.to_string()),
        Value::Struct { type_name, fields } => {
            // Declaration-order fields — the runtime stores them in the
            // order they were declared, so the wire form is stable as-is
            // without a name-based sort.
            let mut out = Vec::with_capacity(fields.len());
            for (k, val) in fields.iter() {
                out.push((syms.resolve(*k).to_string(), marshal(val, syms)?));
            }
            SValue::adt(SAdt::new(syms.resolve(*type_name), "", SAdtShape::Record, out))
        }
        Value::TupleStruct { type_name, fields } => {
            let mut out = Vec::with_capacity(fields.len());
            for (i, val) in fields.iter().enumerate() {
                out.push((i.to_string(), marshal(val, syms)?));
            }
            SValue::adt(SAdt::new(syms.resolve(*type_name), "", SAdtShape::Tuple, out))
        }
        Value::UnitStruct { type_name } => SValue::adt(SAdt::new(
            syms.resolve(*type_name),
            "",
            SAdtShape::Unit,
            Vec::new(),
        )),
        Value::EnumVariant { enum_name, variant, payload } => {
            let ty = syms.resolve(*enum_name);
            let var = syms.resolve(*variant);
            match payload {
                EnumPayload::Unit => {
                    SValue::adt(SAdt::new(ty, var, SAdtShape::EnumUnit, Vec::new()))
                }
                EnumPayload::Tuple(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for (i, val) in items.iter().enumerate() {
                        out.push((i.to_string(), marshal(val, syms)?));
                    }
                    SValue::adt(SAdt::new(ty, var, SAdtShape::EnumTuple, out))
                }
                EnumPayload::Struct(fields) => {
                    let mut out = Vec::with_capacity(fields.len());
                    for (k, val) in fields.iter() {
                        out.push((syms.resolve(*k).to_string(), marshal(val, syms)?));
                    }
                    SValue::adt(SAdt::new(ty, var, SAdtShape::EnumStruct, out))
                }
            }
        }
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(marshal(it, syms)?);
            }
            SValue::list(out)
        }
        Value::Tuple(items) => {
            // Anonymous tuple → ADT with an empty type name + tuple shape.
            let mut out = Vec::with_capacity(items.len());
            for (i, val) in items.iter().enumerate() {
                out.push((i.to_string(), marshal(val, syms)?));
            }
            SValue::adt(SAdt::new("", "", SAdtShape::Tuple, out))
        }
        Value::Map(m) => {
            let mut out = Vec::with_capacity(m.len());
            for (k, val) in m.iter() {
                out.push((marshal(&k.key, syms)?, marshal(val, syms)?));
            }
            SValue::map(out)
        }
        Value::Ref { .. } => marshal(&v.deref_clone(), syms)?,
        Value::Iter(_) => return Err(FfiError::NotMarshalable("iterator")),
        Value::Module { .. } => return Err(FfiError::NotMarshalable("module")),
        Value::Fn { .. } => return Err(FfiError::NotMarshalable("fn")),
        Value::Closure(_) => return Err(FfiError::NotMarshalable("closure")),
        Value::Moved => return Err(FfiError::NotMarshalable("moved value")),
    })
}

/// Structural hash code for a marshalled-in value. Mirrors the
/// interpreter's `hash_key` for scalars; ADT keys crossing FFI fall back
/// to a structural digest (which may differ from a natively-dispatched
/// `Hash::hash`, so ADT-keyed maps shouldn't round-trip through dylibs).
fn fallback_hash(v: &Value) -> i64 {
    use std::hash::{Hash, Hasher};
    match v {
        Value::Int(n) => *n,
        Value::Bool(b) => *b as i64,
        Value::Char(c) => *c as i64,
        Value::Unit => 0,
        Value::Str(s) => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            s.hash(&mut h);
            h.finish() as i64
        }
        Value::List(items) | Value::Tuple(items) => {
            let mut acc: i64 = -3750763034362895579;
            for it in items {
                acc = acc.wrapping_mul(1099511628211).wrapping_add(fallback_hash(it));
            }
            acc
        }
        other => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            format!("{}", other).hash(&mut h);
            h.finish() as i64
        }
    }
}

// ---- SValue → Value ---------------------------------------------------

fn intern_existing(name: &str, syms: &Symbols) -> Result<SymbolId, FfiError> {
    syms.lookup(name)
        .ok_or_else(|| FfiError::UnknownName(name.to_string()))
}

/// Marshal an `SValue` (consumed) back into a runtime `Value`. ADT type
/// and field names are resolved against the existing interner — every
/// dylib type is interned when its synthesized module is parsed.
pub fn unmarshal(sv: SValue, syms: &Symbols) -> Result<Value, FfiError> {
    Ok(match sv {
        SValue::Unit => Value::Unit,
        SValue::Int(n) => Value::Int(n),
        SValue::Float(x) => Value::Float(x),
        SValue::Bool(b) => Value::Bool(b),
        SValue::Char(c) => Value::Char(char::from_u32(c).unwrap_or('\u{fffd}')),
        SValue::Str(s) => vstr(s.as_str()),
        SValue::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items.take_all() {
                out.push(unmarshal(it, syms)?);
            }
            Value::List(out)
        }
        SValue::Map(entries) => {
            let mut m: indexmap::IndexMap<HashedKey, Value> = indexmap::IndexMap::new();
            for e in entries.take_all() {
                let SMapEntry { key, val } = e;
                let k = unmarshal(key, syms)?;
                let v = unmarshal(val, syms)?;
                let code = fallback_hash(&k);
                m.insert(HashedKey { code, key: Box::new(k) }, v);
            }
            Value::Map(Box::new(m))
        }
        SValue::Adt(boxed) => {
            // Move the SAdt out of the box.
            let adt: SAdt = boxed.into_inner();
            let SAdt { type_name, variant, shape, fields } = adt;
            // An empty type name + tuple shape is an anonymous tuple.
            if shape == SAdtShape::Tuple && type_name.as_str().is_empty() {
                let mut items = Vec::new();
                for f in fields.take_all() {
                    items.push(unmarshal(f.value, syms)?);
                }
                return Ok(Value::Tuple(items));
            }
            let ty = intern_existing(type_name.as_str(), syms)?;
            let field_vec = fields.take_all();
            match shape {
                SAdtShape::Record => {
                    // SValue carries fields in producer order (declaration
                    // order, per derive macro) — preserve that on the way
                    // back so `RExprKind::Field.offset` stays valid.
                    let mut map: Vec<(SymbolId, Value)> = Vec::with_capacity(field_vec.len());
                    for f in field_vec {
                        let SAdtField { name, value } = f;
                        let k = intern_existing(name.as_str(), syms)?;
                        map.push((k, unmarshal(value, syms)?));
                    }
                    Value::Struct { type_name: ty, fields: Box::new(map) }
                }
                SAdtShape::Tuple => {
                    let mut items = Vec::with_capacity(field_vec.len());
                    for f in field_vec {
                        items.push(unmarshal(f.value, syms)?);
                    }
                    Value::TupleStruct { type_name: ty, fields: items }
                }
                SAdtShape::Unit => Value::UnitStruct { type_name: ty },
                SAdtShape::EnumUnit => Value::EnumVariant {
                    enum_name: ty,
                    variant: intern_existing(variant.as_str(), syms)?,
                    payload: EnumPayload::Unit,
                },
                SAdtShape::EnumTuple => {
                    let mut items = Vec::with_capacity(field_vec.len());
                    for f in field_vec {
                        items.push(unmarshal(f.value, syms)?);
                    }
                    Value::EnumVariant {
                        enum_name: ty,
                        variant: intern_existing(variant.as_str(), syms)?,
                        payload: EnumPayload::Tuple(items),
                    }
                }
                SAdtShape::EnumStruct => {
                    let mut map: Vec<(SymbolId, Value)> = Vec::with_capacity(field_vec.len());
                    for f in field_vec {
                        let SAdtField { name, value } = f;
                        let k = intern_existing(name.as_str(), syms)?;
                        map.push((k, unmarshal(value, syms)?));
                    }
                    Value::EnumVariant {
                        enum_name: ty,
                        variant: intern_existing(variant.as_str(), syms)?,
                        payload: EnumPayload::Struct(Box::new(map)),
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::treewalk::value::cell;
    use rsl_syntax::ModuleId;

    /// marshal → unmarshal and hand back the result.
    fn round(v: &Value, syms: &Symbols) -> Value {
        unmarshal(marshal(v, syms).expect("marshal"), syms).expect("unmarshal")
    }

    #[test]
    fn roundtrip_scalars() {
        let syms = Symbols::new();
        assert!(matches!(round(&Value::Unit, &syms), Value::Unit));
        assert!(matches!(round(&Value::Int(42), &syms), Value::Int(42)));
        assert!(matches!(round(&Value::Bool(true), &syms), Value::Bool(true)));
        assert!(matches!(round(&Value::Char('z'), &syms), Value::Char('z')));
        match round(&Value::Float(1.5), &syms) {
            Value::Float(x) => assert_eq!(x, 1.5),
            other => panic!("{:?}", other),
        }
        match round(&vstr("hi"), &syms) {
            Value::Str(s) => assert_eq!(&*s, "hi"),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn roundtrip_list_and_tuple() {
        let syms = Symbols::new();
        match round(&Value::List(vec![Value::Int(1), Value::Int(2)]), &syms) {
            Value::List(items) => assert_eq!(items.len(), 2),
            other => panic!("{:?}", other),
        }
        match round(&Value::Tuple(vec![Value::Int(1), vstr("x")]), &syms) {
            Value::Tuple(items) => {
                assert_eq!(items.len(), 2);
                assert!(matches!(items[0], Value::Int(1)));
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn roundtrip_record_struct() {
        let mut syms = Symbols::new();
        let pt = syms.intern("Pt");
        let fx = syms.intern("x");
        let v = Value::Struct {
            type_name: pt,
            fields: Box::new(vec![(fx, Value::Int(7))]),
        };
        match round(&v, &syms) {
            Value::Struct { type_name, fields } => {
                assert_eq!(type_name, pt);
                assert_eq!(fields.len(), 1);
                assert_eq!(fields[0].0, fx);
                assert!(matches!(fields[0].1, Value::Int(7)));
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn roundtrip_tuple_and_unit_struct() {
        let mut syms = Symbols::new();
        let pair = syms.intern("Pair");
        let v = Value::TupleStruct {
            type_name: pair,
            fields: vec![Value::Int(1), Value::Int(2)],
        };
        match round(&v, &syms) {
            Value::TupleStruct { type_name, fields } => {
                assert_eq!(type_name, pair);
                assert_eq!(fields.len(), 2);
            }
            other => panic!("{:?}", other),
        }
        let marker = syms.intern("Marker");
        match round(&Value::UnitStruct { type_name: marker }, &syms) {
            Value::UnitStruct { type_name } => assert_eq!(type_name, marker),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn roundtrip_enum_variants() {
        let mut syms = Symbols::new();
        let e = syms.intern("E");
        let a = syms.intern("A");
        let b = syms.intern("B");
        // unit variant
        let v = Value::EnumVariant {
            enum_name: e,
            variant: a,
            payload: EnumPayload::Unit,
        };
        assert!(matches!(
            round(&v, &syms),
            Value::EnumVariant { payload: EnumPayload::Unit, .. }
        ));
        // tuple variant
        let v = Value::EnumVariant {
            enum_name: e,
            variant: b,
            payload: EnumPayload::Tuple(vec![Value::Int(9)]),
        };
        match round(&v, &syms) {
            Value::EnumVariant { variant, payload: EnumPayload::Tuple(items), .. } => {
                assert_eq!(variant, b);
                assert!(matches!(items[0], Value::Int(9)));
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn roundtrip_map() {
        let syms = Symbols::new();
        let key = vstr("k");
        let code = fallback_hash(&key);
        let mut m: indexmap::IndexMap<HashedKey, Value> = indexmap::IndexMap::new();
        m.insert(HashedKey { code, key: Box::new(key) }, Value::Int(1));
        match round(&Value::Map(Box::new(m)), &syms) {
            Value::Map(back) => {
                assert_eq!(back.len(), 1);
                assert!(back.values().any(|v| matches!(v, Value::Int(1))));
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn ref_marshals_as_its_target() {
        let syms = Symbols::new();
        let r = Value::Ref {
            mutable: false,
            cell: cell(Value::Int(7)),
            projections: Vec::new(),
        };
        assert!(matches!(marshal(&r, &syms).unwrap(), SValue::Int(7)));
    }

    #[test]
    fn non_marshalable_values_error() {
        let mut syms = Symbols::new();
        assert!(marshal(&Value::Moved, &syms).is_err());
        assert!(marshal(&Value::Iter(vec![]), &syms).is_err());
        let f = Value::Fn { home: ModuleId(0), name: syms.intern("f") };
        assert!(marshal(&f, &syms).is_err());
    }

    #[test]
    fn unmarshal_unknown_adt_name_errors() {
        // A type name the interner never saw must surface UnknownName rather
        // than silently fabricating a symbol.
        let syms = Symbols::new();
        let sv = SValue::adt(SAdt::new("NeverInterned", "", SAdtShape::Unit, Vec::new()));
        assert!(matches!(
            unmarshal(sv, &syms),
            Err(FfiError::UnknownName(_))
        ));
    }
}
