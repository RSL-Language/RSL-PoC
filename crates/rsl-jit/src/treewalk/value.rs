//! Runtime values for the tree-walk interpreter.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use indexmap::IndexMap;
use rsl_syntax::{ModuleId, SymbolId};

/// Interior-mutable cell for a runtime value. Env entries are stored as
/// `ValueCell` so that:
/// - `&mut x` can capture a stable pointer that the borrowing code can
///   write through;
/// - `let mut x = …; x = e;` re-uses the same cell so existing references
///   remain valid;
/// - closures that capture by alias share the outer scope's cell.
///
/// The borrow checker remains the authority on aliasing — `RefCell` borrow
/// panics would indicate a borrow-check bug, never legal user code.
pub type ValueCell = Rc<RefCell<Value>>;

thread_local! {
    /// Free list of uniquely-owned `ValueCell`s, refilled at scope exit.
    /// Reusing a cell turns a `let` / parameter binding into a `RefCell`
    /// overwrite instead of an `Rc` heap allocation — the bulk of the
    /// per-call allocation traffic in recursion-heavy code.
    static CELL_POOL: RefCell<Vec<ValueCell>> = const { RefCell::new(Vec::new()) };
}

/// Allocate a cell wrapping `v` — reuses a recycled cell when the
/// thread-local free list is non-empty, else heap-allocates.
pub fn cell(v: Value) -> ValueCell {
    CELL_POOL.with(|p| match p.borrow_mut().pop() {
        Some(c) => {
            *c.borrow_mut() = v;
            c
        }
        None => Rc::new(RefCell::new(v)),
    })
}

/// Offer a cell back to the free list. Only a *uniquely owned* cell
/// (`strong_count == 1`) is kept: one still aliased by a `Value::Ref` or
/// a closure capture is left untouched, so recycling can never disturb
/// live state. Safe to call on any cell.
pub fn recycle_cell(c: ValueCell) {
    if Rc::strong_count(&c) == 1 {
        // Drop the old contents now; the pooled cell holds only `Unit`.
        *c.borrow_mut() = Value::Unit;
        CELL_POOL.with(|p| {
            let mut pool = p.borrow_mut();
            if pool.len() < 8192 {
                pool.push(c);
            }
        });
    }
}

thread_local! {
    /// Free list of `Vec<Value>` buffers — reused by the bytecode VM for
    /// its per-call `slots` and `stack`. fib's 400k VM frames each
    /// allocate two `Vec`s without this pool; with it the frames reuse.
    static VEC_POOL: RefCell<Vec<Vec<Value>>> = const { RefCell::new(Vec::new()) };
}

/// Pull a `Vec<Value>` out of the free list, or allocate one with at
/// least `cap` capacity.
pub fn vec_acquire(cap: usize) -> Vec<Value> {
    VEC_POOL.with(|p| match p.borrow_mut().pop() {
        Some(mut v) => {
            v.clear();
            if v.capacity() < cap {
                v.reserve(cap - v.capacity());
            }
            v
        }
        None => Vec::with_capacity(cap),
    })
}

/// Return a `Vec<Value>` to the free list, dropping any leftover values.
pub fn vec_recycle(mut v: Vec<Value>) {
    v.clear();
    VEC_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < 1024 {
            pool.push(v);
        }
    });
}

/// Read the cell's current value (cloned).
pub fn cell_read(c: &ValueCell) -> Value {
    c.borrow().clone()
}

/// Write a new value to the cell.
pub fn cell_write(c: &ValueCell, v: Value) {
    *c.borrow_mut() = v;
}

/// Build a `Value::Str` from anything string-like. Accepts `String`,
/// `&str`, `Box<str>`, or an existing `Rc<str>` (the last is a refcount
/// bump — no copy).
pub fn vstr(s: impl Into<Rc<str>>) -> Value {
    Value::Str(s.into())
}

/// A `HashMap` key paired with its precomputed hash code. The code is
/// produced by the interpreter (`hash_key`) before insertion — native for
/// scalars, dispatched through the user's `Hash::hash` for ADTs — so the
/// `std::hash::Hash` impl below is a trivial passthrough.
#[derive(Debug, Clone)]
pub struct HashedKey {
    pub code: i64,
    pub key: Box<Value>,
}

impl PartialEq for HashedKey {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code && values_equal(&self.key, &other.key)
    }
}
impl Eq for HashedKey {}
impl std::hash::Hash for HashedKey {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.code.hash(h);
    }
}

/// Structural value equality — used for `==`, `HashMap` key lookup, and
/// `contains`. Symbols compare by id, strings by content. Functions /
/// closures / modules / refs are compared shallowly and conservatively.
pub fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Unit, Value::Unit) => true,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Char(x), Value::Char(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::List(x), Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_equal(p, q))
        }
        (Value::Tuple(x), Value::Tuple(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_equal(p, q))
        }
        (Value::Map(x), Value::Map(y)) => {
            x.len() == y.len()
                && x.iter().all(|(k, v)| {
                    y.get(k).map(|w| values_equal(v, w)).unwrap_or(false)
                })
        }
        (
            Value::Struct { type_name: tn, fields: fa },
            Value::Struct { type_name: tn2, fields: fb },
        ) => {
            tn == tn2
                && fa.len() == fb.len()
                && fa.iter().all(|(k, v)| {
                    field_get(fb, *k).map(|w| values_equal(v, w)).unwrap_or(false)
                })
        }
        (
            Value::TupleStruct { type_name: tn, fields: fa },
            Value::TupleStruct { type_name: tn2, fields: fb },
        ) => {
            tn == tn2
                && fa.len() == fb.len()
                && fa.iter().zip(fb).all(|(p, q)| values_equal(p, q))
        }
        (Value::UnitStruct { type_name: x }, Value::UnitStruct { type_name: y }) => x == y,
        (
            Value::EnumVariant { enum_name: en, variant: va, payload: pa },
            Value::EnumVariant { enum_name: en2, variant: vb, payload: pb },
        ) => en == en2 && va == vb && payloads_equal(pa, pb),
        (Value::Ref { cell, projections, .. }, _) => {
            values_equal(&resolve_projections(&cell_read(cell), projections), b)
        }
        (_, Value::Ref { cell, projections, .. }) => {
            values_equal(a, &resolve_projections(&cell_read(cell), projections))
        }
        _ => false,
    }
}

fn payloads_equal(a: &EnumPayload, b: &EnumPayload) -> bool {
    match (a, b) {
        (EnumPayload::Unit, EnumPayload::Unit) => true,
        (EnumPayload::Tuple(x), EnumPayload::Tuple(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_equal(p, q))
        }
        (EnumPayload::Struct(x), EnumPayload::Struct(y)) => {
            x.len() == y.len()
                && x.iter().all(|(k, v)| {
                    field_get(y, *k).map(|w| values_equal(v, w)).unwrap_or(false)
                })
        }
        _ => false,
    }
}

/// A projection step taken from a root cell — used by `Value::Ref` to
/// remember which sub-field of the cell's value the reference points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Projection {
    /// `.field` on a record struct or `.0`/`.1`/… on a tuple struct (the
    /// index is the synthetic symbol `"0"` / `"1"` /…).
    Field(SymbolId),
    /// `list[i]` — element of a `Value::List` or `Value::Tuple`.
    Index(usize),
    /// `map[k]` — element of a `Value::Map`.
    Key(HashedKey),
}

#[derive(Debug, Clone)]
pub enum Value {
    Unit,
    Int(i64),
    Float(f64),
    Bool(bool),
    Char(char),
    /// Heap string, shared by `Rc` so cloning a string `Value` — and
    /// re-evaluating a string literal — is a refcount bump rather than a
    /// fresh allocation. Borrow check remains the authority on aliasing;
    /// the runtime never mutates a `str` through the `Rc`, so the sharing
    /// is unobservable.
    Str(Rc<str>),
    Struct {
        type_name: SymbolId,
        /// Declaration-order `(name, value)` pairs. Field access by
        /// static offset (`RExprKind::Field.offset`) is a direct index;
        /// the dynamic-fallback path scans by name (typical N < 8). Boxed
        /// to keep the outer `Value` compact regardless of field count.
        fields: Box<Vec<(SymbolId, Value)>>,
    },
    /// Tuple-struct values (positional fields, indexed `.0`/`.1`/…).
    TupleStruct {
        type_name: SymbolId,
        fields: Vec<Value>,
    },
    /// Unit-struct values (`struct Marker;`).
    UnitStruct {
        type_name: SymbolId,
    },
    /// Enum variant: tag + payload kind (unit / tuple / struct fields).
    EnumVariant {
        enum_name: SymbolId,
        variant: SymbolId,
        payload: EnumPayload,
    },
    /// Reference (`&T` or `&mut T`). Holds a stable pointer at a root
    /// `ValueCell` (an env entry or a struct field's enclosing cell) plus
    /// a path of projections from that cell to the actual referent. Reads
    /// walk the projection chain and clone; writes through `&mut`
    /// modify the leaf in place.
    Ref {
        mutable: bool,
        cell: ValueCell,
        projections: Vec<Projection>,
    },
    /// A module reference: `import .foo as f` binds `f` to one of these,
    /// and `f.x` is field access on `exports`. Constructed by the runtime
    /// after the target module's `top_level` has finished.
    Module {
        id: ModuleId,
        exports: Rc<HashMap<SymbolId, Value>>,
    },
    /// A function reference. `home` is the module that defines the body so
    /// that calls from any importer thread through the callee's module env,
    /// not the caller's. Plan §9.2.
    Fn {
        home: ModuleId,
        name: SymbolId,
    },
    /// Anonymous function or closure with captured environment. The body
    /// runs in `home` (where the literal was written), and `captured` takes
    /// precedence over the module's env for any name the closure closes
    /// over.
    Closure(Rc<ClosureValue>),
    /// Dynamic list — the runtime form of `Vec<T>`. Value semantics: a
    /// move/clone duplicates the elements.
    List(Vec<Value>),
    /// Dynamic key/value map — the runtime form of `HashMap<K, V>`. Keys
    /// carry a precomputed hash code; iteration follows insertion order.
    /// Boxed: an `IndexMap` is ~72 bytes, so storing it inline would make
    /// every `Value` (moved on every `eval_expr`) that wide — the box
    /// keeps the enum compact.
    Map(Box<IndexMap<HashedKey, Value>>),
    /// Anonymous tuple — `(a, b, …)`. Positional, indexed `.0`/`.1`/…
    Tuple(Vec<Value>),
    /// Iterator cursor. Holds the not-yet-yielded items in *reverse* order
    /// so `next()` is a cheap `pop()`.
    Iter(Vec<Value>),
    /// Tombstone left in a binding's cell after its affine value was moved
    /// out. The borrow checker proves a moved binding is never read again,
    /// so this is only ever observed by scope-exit drop-glue, which skips
    /// it — the destructor runs on the new owner instead.
    Moved,
}

/// Heap payload behind `Value::Closure`. Kept behind an `Rc` so cloning a
/// closure value is a refcount bump.
#[derive(Debug)]
pub struct ClosureValue {
    pub home: ModuleId,
    pub params: Vec<SymbolId>,
    pub body: rsl_syntax::ast::Expr,
    /// Captured environment as cells. Non-`move` captures alias the outer
    /// scope's cell so mutations are visible after the closure exits;
    /// `move` captures hold freshly-allocated cells with copied values.
    pub captured: HashMap<SymbolId, ValueCell>,
    /// `move` annotation: captures are consumed from their source scope.
    pub takes_ownership: bool,
    /// Phase 2 RIR body. When `Some`, the closure runs through
    /// `eval_rexpr` on a flat frame instead of `eval_expr` on the AST;
    /// `r_captures` is indexed by `CaptureIdx`. The AST `body`/`captured`
    /// fields are placeholders in that path.
    pub r_body: Option<Rc<rsl_ir::resolved::RExpr>>,
    /// Flat frame size for the RIR body (params + locals).
    pub r_frame_size: u32,
    /// Capture cells, one per `CaptureSource` recorded at lowering time.
    pub r_captures: Vec<ValueCell>,
    /// Arity for the RIR path (the AST `params` vec is not populated for
    /// RIR closures so `params.len()` would lie).
    pub r_param_count: u32,
}

/// Enum-variant runtime payload.
#[derive(Debug, Clone)]
pub enum EnumPayload {
    /// Unit variant: `enum E { A }` → `E::A`.
    Unit,
    /// Tuple variant: `E::B(1, "x")`.
    Tuple(Vec<Value>),
    /// Struct variant: `E::C { x: 1 }`. Boxed, as for `Value::Struct`.
    Struct(Box<Vec<(SymbolId, Value)>>),
}

/// Linear-scan field lookup keyed by symbol — matches the dynamic
/// `HashMap` semantics callers expected, but operates on the dense
/// declaration-order vector. Typical structs carry < 8 fields, so the
/// scan beats a hash on both wall-clock and locality. Static-offset
/// accesses bypass this entirely (`fields[offset].1`).
#[inline]
pub fn field_get<'a>(
    fields: &'a [(SymbolId, Value)],
    name: SymbolId,
) -> Option<&'a Value> {
    fields.iter().find(|(n, _)| *n == name).map(|(_, v)| v)
}

#[inline]
pub fn field_get_mut<'a>(
    fields: &'a mut [(SymbolId, Value)],
    name: SymbolId,
) -> Option<&'a mut Value> {
    fields.iter_mut().find(|(n, _)| *n == name).map(|(_, v)| v)
}

/// Insert-or-replace by name — mirrors the previous `HashMap::insert`
/// return semantics (the old value is discarded). Used by builders that
/// don't have a declaration-order layout yet (mostly FFI conversions).
#[inline]
pub fn field_upsert(
    fields: &mut Vec<(SymbolId, Value)>,
    name: SymbolId,
    value: Value,
) {
    if let Some(slot) = field_get_mut(fields, name) {
        *slot = value;
    } else {
        fields.push((name, value));
    }
}

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Unit => "()",
            Value::Int(_) => "Int",
            Value::Float(_) => "Float",
            Value::Bool(_) => "Bool",
            Value::Char(_) => "char",
            Value::Str(_) => "str",
            Value::Struct { .. } => "struct",
            Value::TupleStruct { .. } => "tuple struct",
            Value::UnitStruct { .. } => "unit struct",
            Value::EnumVariant { .. } => "enum",
            Value::Ref { .. } => "ref",
            Value::Module { .. } => "module",
            Value::Fn { .. } => "fn",
            Value::Closure(_) => "closure",
            Value::List(_) => "Vec",
            Value::Map(_) => "HashMap",
            Value::Tuple(_) => "tuple",
            Value::Iter(_) => "iterator",
            Value::Moved => "<moved>",
        }
    }

    /// Resolve a reference to a fresh owned value (clones through the
    /// cell + projection chain). Non-reference values pass through.
    pub fn deref_clone(&self) -> Value {
        match self {
            Value::Ref { cell, projections, .. } => {
                let root = cell_read(cell);
                resolve_projections(&root, projections)
            }
            other => other.clone(),
        }
    }
}

/// Read the leaf of `(cell, projections)` with one clone in the empty
/// case. Equivalent to `resolve_projections(&cell_read(cell), projections)`
/// but avoids the extra `Value::clone` `resolve_projections` would do on
/// the root before walking. Hot path for receiver materialization in the
/// RIR walker (`v.push(...)` and friends).
#[inline]
pub fn read_place(cell: &ValueCell, projections: &[Projection]) -> Value {
    if projections.is_empty() {
        cell_read(cell)
    } else {
        resolve_projections(&cell_read(cell), projections)
    }
}

/// Walk projections on a value, returning a cloned leaf.
pub fn resolve_projections(root: &Value, projections: &[Projection]) -> Value {
    let mut current = root.clone();
    for p in projections {
        match p {
            Projection::Field(name) => {
                current = match &current {
                    Value::Struct { fields, .. } => field_get(fields, *name)
                        .cloned()
                        .unwrap_or(Value::Unit),
                    Value::TupleStruct { fields, .. } => {
                        // Synthetic field name "0" / "1" / …
                        // Lookup via the symbol id requires interner — we
                        // can't resolve here without it. The caller (eval)
                        // handles tuple-index access directly, so this
                        // branch is reachable only for record fields whose
                        // synthetic name happens to match. Fall back to
                        // Unit conservatively.
                        let _ = fields;
                        Value::Unit
                    }
                    Value::EnumVariant {
                        payload: EnumPayload::Struct(fs),
                        ..
                    } => field_get(fs, *name).cloned().unwrap_or(Value::Unit),
                    Value::Ref { cell, projections: inner, .. } => {
                        let mut chain: Vec<Projection> = inner.clone();
                        chain.push(Projection::Field(*name));
                        resolve_projections(&cell_read(cell), &chain)
                    }
                    _ => Value::Unit,
                };
            }
            Projection::Index(i) => {
                current = match &current {
                    Value::List(items) | Value::Tuple(items) => {
                        items.get(*i).cloned().unwrap_or(Value::Unit)
                    }
                    Value::Ref { cell, projections: inner, .. } => {
                        let mut chain: Vec<Projection> = inner.clone();
                        chain.push(Projection::Index(*i));
                        resolve_projections(&cell_read(cell), &chain)
                    }
                    _ => Value::Unit,
                };
            }
            Projection::Key(hk) => {
                current = match &current {
                    Value::Map(m) => m.get(hk).cloned().unwrap_or(Value::Unit),
                    Value::Ref { cell, projections: inner, .. } => {
                        let mut chain: Vec<Projection> = inner.clone();
                        chain.push(Projection::Key(hk.clone()));
                        resolve_projections(&cell_read(cell), &chain)
                    }
                    _ => Value::Unit,
                };
            }
        }
    }
    current
}

/// Write `new_value` to the leaf of `(root_cell, projections)`. Mutates
/// the root cell in place.
pub fn write_through_projections(
    root_cell: &ValueCell,
    projections: &[Projection],
    new_value: Value,
) {
    if projections.is_empty() {
        cell_write(root_cell, new_value);
        return;
    }
    // Read-modify-write on the root cell's value.
    let mut current = cell_read(root_cell);
    write_in_value(&mut current, projections, new_value);
    cell_write(root_cell, current);
}

fn write_in_value(current: &mut Value, projections: &[Projection], new_value: Value) {
    let (first, rest) = projections.split_first().expect("non-empty");
    match (first, current) {
        (Projection::Field(name), Value::Struct { fields, .. }) => {
            if rest.is_empty() {
                field_upsert(fields, *name, new_value);
            } else if let Some(sub) = field_get_mut(fields, *name) {
                write_in_value(sub, rest, new_value);
            }
        }
        (Projection::Field(name), Value::EnumVariant {
            payload: EnumPayload::Struct(fs),
            ..
        }) => {
            if rest.is_empty() {
                field_upsert(fs, *name, new_value);
            } else if let Some(sub) = field_get_mut(fs, *name) {
                write_in_value(sub, rest, new_value);
            }
        }
        (Projection::Index(i), Value::List(items))
        | (Projection::Index(i), Value::Tuple(items)) => {
            if let Some(slot) = items.get_mut(*i) {
                if rest.is_empty() {
                    *slot = new_value;
                } else {
                    write_in_value(slot, rest, new_value);
                }
            }
        }
        (Projection::Key(hk), Value::Map(m)) => {
            if rest.is_empty() {
                m.insert(hk.clone(), new_value);
            } else if let Some(slot) = m.get_mut(hk) {
                write_in_value(slot, rest, new_value);
            } else {
                // Writing through a nested projection of a missing key has
                // nothing to land on; insert the leaf directly.
                m.insert(hk.clone(), new_value);
            }
        }
        (Projection::Field(_), _)
        | (Projection::Index(_), _)
        | (Projection::Key(_), _) => {
            // Type checker should have caught this; silently no-op in
            // release. We could panic in debug.
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Unit => f.write_str("()"),
            Value::Int(v) => write!(f, "{}", v),
            Value::Float(v) => {
                if v.fract() == 0.0 && v.is_finite() {
                    write!(f, "{}.0", v)
                } else {
                    write!(f, "{}", v)
                }
            }
            Value::Bool(v) => write!(f, "{}", v),
            Value::Char(c) => write!(f, "{}", c),
            Value::Str(s) => f.write_str(s),
            Value::Struct { fields, .. } => {
                write!(f, "<struct with {} fields>", fields.len())
            }
            Value::TupleStruct { fields, .. } => {
                write!(f, "<tuple struct({})>", fields.len())
            }
            Value::UnitStruct { .. } => write!(f, "()"),
            Value::EnumVariant { variant, payload, .. } => match payload {
                EnumPayload::Unit => write!(f, "{:?}", variant),
                EnumPayload::Tuple(vs) => {
                    write!(f, "{:?}(", variant)?;
                    for (i, v) in vs.iter().enumerate() {
                        if i > 0 { f.write_str(", ")?; }
                        write!(f, "{}", v)?;
                    }
                    f.write_str(")")
                }
                EnumPayload::Struct(fs) => write!(f, "{:?} {{ {} fields }}", variant, fs.len()),
            },
            Value::Ref { mutable, cell, projections } => {
                if *mutable { f.write_str("&mut ")?; } else { f.write_str("&")?; }
                let resolved = resolve_projections(&cell_read(cell), projections);
                write!(f, "{}", resolved)
            }
            Value::Module { id, exports } => {
                write!(f, "<module #{} with {} exports>", id.0, exports.len())
            }
            Value::Fn { home, .. } => write!(f, "<fn from module #{}>", home.0),
            Value::Closure(c) => write!(f, "<closure with {} params from module #{}>", c.params.len(), c.home.0),
            Value::List(items) => {
                f.write_str("[")?;
                for (i, v) in items.iter().enumerate() {
                    if i > 0 { f.write_str(", ")?; }
                    write!(f, "{}", v)?;
                }
                f.write_str("]")
            }
            Value::Map(m) => {
                f.write_str("{")?;
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 { f.write_str(", ")?; }
                    write!(f, "{}: {}", k.key, v)?;
                }
                f.write_str("}")
            }
            Value::Tuple(items) => {
                f.write_str("(")?;
                for (i, v) in items.iter().enumerate() {
                    if i > 0 { f.write_str(", ")?; }
                    write!(f, "{}", v)?;
                }
                if items.len() == 1 { f.write_str(",")?; }
                f.write_str(")")
            }
            Value::Iter(items) => write!(f, "<iterator, {} remaining>", items.len()),
            Value::Moved => f.write_str("<moved>"),
        }
    }
}

#[cfg(test)]
mod size_tests {
    use super::Value;

    /// Pins the in-memory size of the runtime value. The tree-walker and
    /// the bytecode VM both move `Value` by value constantly, so its width
    /// is a hot constant. Phase 7 boxed the wide variants (`Map`,
    /// `Struct.fields`, `EnumPayload::Struct`), bringing it from 72 down to
    /// 40 bytes. Update deliberately, never by reflex.
    #[test]
    fn value_size_is_pinned() {
        let sz = std::mem::size_of::<Value>();
        eprintln!("size_of::<Value>() = {sz}");
        assert!(sz <= 40, "Value grew to {sz} bytes");
    }
}
