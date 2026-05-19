//! Types in the rsl type system.

use std::fmt;

/// Inference variable. `Substitution` maps these to concrete `Ty`s as
/// unification proceeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TyVar(pub u32);

/// Category for a literal-class inference variable. Used to default integer
/// and float literals to `i64` / `f64` when no other constraint pins them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegerOrFloat {
    Integer,
    Float,
}

/// Unique id for a user-defined type definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AdtId(pub u32);

/// Unique id for a generic type parameter. Scope is per-definition; the
/// param-id namespace is local to the fn/struct/enum/impl that introduced
/// it. Lifetime parameters are tracked separately via `RegionId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParamId(pub u32);

/// Unique id for a generic lifetime parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegionId(pub u32);

/// Lifetime region. Carried through unification + checked at function
/// boundaries by `OutlivesEnv`. References inside generic fns get fresh
/// `Var` ids; user-written `'a` parameters become `Free` placeholders
/// inside their declaring fn body and get re-`Var`'d at each call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    /// `'static` — outlives everything.
    Static,
    /// A lifetime parameter bound in a generic-param list (surface).
    Bound(RegionId),
    /// Free placeholder introduced by a function signature for its
    /// own declared `'a` params, valid inside the fn body.
    Free(RegionId),
    /// Inference variable allocated at instantiation or borrow site.
    Var(RegionId),
    /// No region tracked (interior values, top-level reads).
    Erased,
}

/// Concrete integer width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntKind {
    I8, I16, I32, I64, I128, ISize,
    U8, U16, U32, U64, U128, USize,
    /// Default `Int`. Resolves to `I64` at IR-lowering / interpret time.
    Default,
}

/// Concrete float width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatKind {
    F32, F64,
    /// Default `Float`. Resolves to `F64`.
    Default,
}

/// Reference mutability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability {
    Shared,
    Mutable,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    /// Integer with a specific width / signedness.
    Int(IntKind),
    /// Float with a specific width.
    Float(FloatKind),
    /// `Bool`.
    Bool,
    /// `char` — a 32-bit Unicode scalar value.
    Char,
    /// Heap-owned string.
    Str,
    /// `()` — the unit type.
    Unit,
    /// `!` — the never type.
    Never,
    /// Function type: `fn(args) -> ret`.
    Fn { params: Vec<Ty>, ret: Box<Ty> },
    /// `&'a T` or `&'a mut T`. Region is `Erased` outside of explicit
    /// Polonius enforcement.
    Ref { mutable: Mutability, region: Region, inner: Box<Ty> },
    /// Tuple of types.
    Tuple(Vec<Ty>),
    /// User-defined struct/enum (nominal). Carries the unique `AdtId`, a
    /// resolved symbol for the type's name, and the per-parameter argument
    /// list (empty for non-generic ADTs).
    Adt { id: AdtId, name: rsl_syntax::SymbolId, args: Vec<GenericTyArg> },
    /// Rigid generic type parameter introduced by `fn f<T>` or
    /// `struct S<T>`. Substituted to a concrete `Ty` at instantiation time.
    Param(ParamId),
    /// `Self` — placeholder inside trait / impl bodies. Replaced with the
    /// impl's self type during method resolution.
    SelfTy,
    /// Unresolved associated-type projection — surface form
    /// `Base.Item` or `Base.Item<'a>` for GAT. Replaced with the impl's
    /// bound concrete type at unify time after instantiating any GAT
    /// generic args. If no impl provides the binding → E0220.
    Projection {
        base: Box<Ty>,
        name: rsl_syntax::SymbolId,
        args: Vec<GenericTyArg>,
    },
    /// Inference variable awaiting unification.
    Infer(TyVar),
}

/// Generic-argument slot on a `Ty::Adt`. Mirrors `ast::GenericArg`.
#[derive(Debug, Clone, PartialEq)]
pub enum GenericTyArg {
    Ty(Ty),
    Region(Region),
}

impl fmt::Display for IntKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            IntKind::I8 => "i8",
            IntKind::I16 => "i16",
            IntKind::I32 => "i32",
            IntKind::I64 => "i64",
            IntKind::I128 => "i128",
            IntKind::ISize => "isize",
            IntKind::U8 => "u8",
            IntKind::U16 => "u16",
            IntKind::U32 => "u32",
            IntKind::U64 => "u64",
            IntKind::U128 => "u128",
            IntKind::USize => "usize",
            IntKind::Default => "Int",
        };
        f.write_str(s)
    }
}

impl fmt::Display for FloatKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            FloatKind::F32 => "f32",
            FloatKind::F64 => "f64",
            FloatKind::Default => "Float",
        };
        f.write_str(s)
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ty::Int(k) => write!(f, "{}", k),
            Ty::Float(k) => write!(f, "{}", k),
            Ty::Bool => f.write_str("Bool"),
            Ty::Char => f.write_str("char"),
            Ty::Str => f.write_str("str"),
            Ty::Unit => f.write_str("()"),
            Ty::Never => f.write_str("!"),
            Ty::Fn { params, ret } => {
                f.write_str("fn(")?;
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", p)?;
                }
                write!(f, ") -> {}", ret)
            }
            Ty::Ref { mutable, inner, .. } => match mutable {
                Mutability::Shared => write!(f, "&{}", inner),
                Mutability::Mutable => write!(f, "&mut {}", inner),
            },
            Ty::Tuple(elems) => {
                f.write_str("(")?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", e)?;
                }
                if elems.len() == 1 {
                    f.write_str(",")?;
                }
                f.write_str(")")
            }
            Ty::Adt { id, args, .. } => {
                // Resolving the name back to a string requires the interner,
                // which Display can't access. Print a short stable form.
                if args.is_empty() {
                    write!(f, "adt#{}", id.0)
                } else {
                    write!(f, "adt#{}<", id.0)?;
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        match a {
                            GenericTyArg::Ty(t) => write!(f, "{}", t)?,
                            GenericTyArg::Region(_) => f.write_str("'_")?,
                        }
                    }
                    f.write_str(">")
                }
            }
            Ty::Param(p) => write!(f, "T#{}", p.0),
            Ty::SelfTy => f.write_str("Self"),
            Ty::Projection { base, .. } => write!(f, "{}.<assoc>", base),
            Ty::Infer(v) => write!(f, "?{}", v.0),
        }
    }
}
