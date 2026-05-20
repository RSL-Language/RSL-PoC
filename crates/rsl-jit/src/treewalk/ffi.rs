//! Dylib FFI shim (ABI v3).
//!
//! Bridges the tree-walking interpreter's `Value` to the uniform v3 cdylib
//! calling convention: every exported symbol is
//! `extern "C" fn(SVec<SValue>) -> SValue`. Arguments and the return value
//! are marshalled through `rsl_abi::SValue`, so arbitrary (including
//! generic) ADTs cross the boundary — no fixed signature set.

use rsl_abi::{SAdt, SAdtField, SAdtShape, SValue, SVec};
use rsl_syntax::{SymbolId, Symbols};

use crate::treewalk::value::{vstr, EnumPayload, Value};

/// Receiver kind for a dylib method — mirrors `rsl_abi::self_kind`.
pub mod self_kind {
    pub const NONE: u8 = 0;
    pub const VALUE: u8 = 1;
    pub const SHARED: u8 = 2;
    pub const MUT: u8 = 3;
}

/// Static handle stored in `ModuleSlot.dylib_fns` / `dylib_methods`.
///
/// `sym_ptr` is the raw function pointer obtained from the dylib's
/// `libloading::Symbol`, cast to `usize`. The underlying library is kept
/// loaded for the session by the `ModuleGraph.dylibs` map. `recv_kind` is
/// `self_kind::NONE` for free functions and associated functions, else the
/// method's receiver kind.
#[derive(Debug, Clone, Copy)]
pub struct DylibFnEntry {
    pub sym_ptr: usize,
    pub recv_kind: u8,
}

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
pub fn value_to_svalue(v: &Value, syms: &Symbols) -> Result<SValue, FfiError> {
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
                out.push((syms.resolve(*k).to_string(), value_to_svalue(val, syms)?));
            }
            SValue::adt(SAdt::new(syms.resolve(*type_name), "", SAdtShape::Record, out))
        }
        Value::TupleStruct { type_name, fields } => {
            let mut out = Vec::with_capacity(fields.len());
            for (i, val) in fields.iter().enumerate() {
                out.push((i.to_string(), value_to_svalue(val, syms)?));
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
                        out.push((i.to_string(), value_to_svalue(val, syms)?));
                    }
                    SValue::adt(SAdt::new(ty, var, SAdtShape::EnumTuple, out))
                }
                EnumPayload::Struct(fields) => {
                    let mut out = Vec::with_capacity(fields.len());
                    for (k, val) in fields.iter() {
                        out.push((
                            syms.resolve(*k).to_string(),
                            value_to_svalue(val, syms)?,
                        ));
                    }
                    SValue::adt(SAdt::new(ty, var, SAdtShape::EnumStruct, out))
                }
            }
        }
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(value_to_svalue(it, syms)?);
            }
            SValue::list(out)
        }
        Value::Tuple(items) => {
            // Anonymous tuple → ADT with an empty type name + tuple shape.
            let mut out = Vec::with_capacity(items.len());
            for (i, val) in items.iter().enumerate() {
                out.push((i.to_string(), value_to_svalue(val, syms)?));
            }
            SValue::adt(SAdt::new("", "", SAdtShape::Tuple, out))
        }
        Value::Map(m) => {
            let mut out = Vec::with_capacity(m.len());
            for (k, val) in m.iter() {
                out.push((
                    value_to_svalue(&k.key, syms)?,
                    value_to_svalue(val, syms)?,
                ));
            }
            SValue::map(out)
        }
        Value::Ref { .. } => value_to_svalue(&v.deref_clone(), syms)?,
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
pub fn svalue_to_value(sv: SValue, syms: &Symbols) -> Result<Value, FfiError> {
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
                out.push(svalue_to_value(it, syms)?);
            }
            Value::List(out)
        }
        SValue::Map(entries) => {
            let mut m: indexmap::IndexMap<
                crate::treewalk::value::HashedKey,
                Value,
            > = indexmap::IndexMap::new();
            for e in entries.take_all() {
                let rsl_abi::SMapEntry { key, val } = e;
                let k = svalue_to_value(key, syms)?;
                let v = svalue_to_value(val, syms)?;
                let code = fallback_hash(&k);
                m.insert(
                    crate::treewalk::value::HashedKey { code, key: Box::new(k) },
                    v,
                );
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
                    items.push(svalue_to_value(f.value, syms)?);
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
                    let mut map: Vec<(SymbolId, Value)> =
                        Vec::with_capacity(field_vec.len());
                    for f in field_vec {
                        let SAdtField { name, value } = f;
                        let k = intern_existing(name.as_str(), syms)?;
                        map.push((k, svalue_to_value(value, syms)?));
                    }
                    Value::Struct { type_name: ty, fields: Box::new(map) }
                }
                SAdtShape::Tuple => {
                    let mut items = Vec::with_capacity(field_vec.len());
                    for f in field_vec {
                        items.push(svalue_to_value(f.value, syms)?);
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
                        items.push(svalue_to_value(f.value, syms)?);
                    }
                    Value::EnumVariant {
                        enum_name: ty,
                        variant: intern_existing(variant.as_str(), syms)?,
                        payload: EnumPayload::Tuple(items),
                    }
                }
                SAdtShape::EnumStruct => {
                    let mut map: Vec<(SymbolId, Value)> =
                        Vec::with_capacity(field_vec.len());
                    for f in field_vec {
                        let SAdtField { name, value } = f;
                        let k = intern_existing(name.as_str(), syms)?;
                        map.push((k, svalue_to_value(value, syms)?));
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

// ---- invoke -----------------------------------------------------------

/// Invoke a v3 dylib function: marshal `args` to `SValue`, pack into an
/// `SVec`, call the `extern "C" fn(SVec<SValue>) -> SValue` symbol, and
/// marshal the returned `SValue` back to a `Value`.
///
/// Safety: relies on the symbol truly being a v3 marshalling wrapper
/// (emitted by `#[rsl_extern]`), validated upstream at dylib-load time.
pub fn invoke(
    entry: DylibFnEntry,
    args: Vec<Value>,
    syms: &Symbols,
) -> Result<Value, FfiError> {
    let mut wire: Vec<SValue> = Vec::with_capacity(args.len());
    for a in &args {
        wire.push(value_to_svalue(a, syms)?);
    }
    let sargs: SVec<SValue> = SVec::from_vec(wire);

    // SAFETY: `sym_ptr` was obtained from a validated v3 dylib whose
    // `#[rsl_extern]` wrappers all have exactly this signature.
    let ret: SValue = unsafe {
        let f: extern "C" fn(SVec<SValue>) -> SValue =
            core::mem::transmute(entry.sym_ptr);
        f(sargs)
    };
    svalue_to_value(ret, syms)
}

/// Raw `SValue`-level invoke: marshal args, call, return the raw `SValue`
/// without converting to `Value`. Used by the method path so a
/// `&mut self` method's `[new_self, result]` list can be unpacked.
fn invoke_raw(
    sym_ptr: usize,
    args: Vec<SValue>,
) -> SValue {
    let sargs: SVec<SValue> = SVec::from_vec(args);
    // SAFETY: see `invoke`.
    unsafe {
        let f: extern "C" fn(SVec<SValue>) -> SValue =
            core::mem::transmute(sym_ptr);
        f(sargs)
    }
}

/// Invoke a v3 dylib *method*. `receiver` is the method's `self` value;
/// `args` are the explicit arguments. Returns `(maybe_new_receiver,
/// result)` — for a `&mut self` method the dylib returns a 2-element
/// `SValue::List([new_self, result])` and `maybe_new_receiver` is `Some`,
/// so the caller can write the advanced receiver back through the ref.
pub fn invoke_method(
    entry: DylibFnEntry,
    receiver: Value,
    args: Vec<Value>,
    syms: &Symbols,
) -> Result<(Option<Value>, Value), FfiError> {
    let mut wire: Vec<SValue> = Vec::with_capacity(args.len() + 1);
    wire.push(value_to_svalue(&receiver, syms)?);
    for a in &args {
        wire.push(value_to_svalue(a, syms)?);
    }
    let ret = invoke_raw(entry.sym_ptr, wire);
    if entry.recv_kind == self_kind::MUT {
        // Expect `List([new_self, result])`.
        match ret {
            SValue::List(items) => {
                let mut v = items.take_all();
                if v.len() == 2 {
                    let result = svalue_to_value(v.remove(1), syms)?;
                    let new_self = svalue_to_value(v.remove(0), syms)?;
                    Ok((Some(new_self), result))
                } else {
                    Err(FfiError::NotMarshalable(
                        "&mut self method must return [new_self, result]",
                    ))
                }
            }
            _ => Err(FfiError::NotMarshalable(
                "&mut self method must return a 2-element list",
            )),
        }
    } else {
        Ok((None, svalue_to_value(ret, syms)?))
    }
}
