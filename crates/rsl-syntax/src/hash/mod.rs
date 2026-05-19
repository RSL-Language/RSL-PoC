//! AST hashing.
//!
//! `ast_hash(&Module, &Symbols) -> AstHash`. The hash is a blake3 digest of a
//! canonical, deterministic byte stream produced by walking the AST in a
//! fixed order and normalizing literals. Spans, NodeIds, and comments do not
//! contribute to the hash — re-formatting a file therefore preserves it.
//!
//! See plan §1 for the canonicalization rules.

mod encoder;

use crate::ast::Module;
use crate::interner::Symbols;

/// 32-byte blake3 digest.
pub type AstHashBytes = [u8; 32];

/// Bump this whenever the canonical form changes (new AST variants, reordered
/// fields, literal normalization changes). Mixed into the hash input so old
/// caches with a different schema cannot collide.
///
/// v2 (2026-05-13): `Module` no longer synthesizes a `fn main` from top-level
/// statements. Top-level lives in `Module::top_level` and hashes separately.
///
/// v3 (2026-05-13): `Item` gains `Import` / `FromImport` variants;
/// `FnDef`/`StructDef`/`FieldDef`/`Stmt::Let` gain a `Visibility` field.
/// Encoder now hashes a (sorted) imports section between top_level and
/// definitions, and writes the visibility byte for each definition.
///
/// v4 (2026-05-14): `ExprKind::Closure` added; semicolons are now
/// mandatory after non-block-form expression statements.
///
/// v5 (2026-05-14): primitive width types (iN/uN/fN/char), real
/// `Ty::Ref`, tuple/unit struct shapes, enum variants, fn-pointer types,
/// closure capture modifiers.
///
/// v6 (2026-05-14): `match` expressions and refutable patterns. The
/// canonical form orders or-pattern alternatives lexicographically and
/// encodes `LetElse` separately from plain `Let`.
///
/// v7 (2026-05-14): generic parameter lists, where clauses, lifetime
/// annotations, generic argument lists on type-paths.
///
/// v8 (2026-05-14): `trait` and `impl` items, `Self` type, method-call
/// expression (`.name::<TyArgs>(args)`).
///
/// v9 (2026-05-14): `loop` / `while` / `break` / `continue` / `return`
/// expressions; removed `::` syntax (turbofish no longer encoded on
/// method calls); pattern paths are single-segment.
///
/// v10 (2026-05-14): `Assign.target` widened from `SymbolId` to
/// `Box<Expr>` so field / deref / tuple-index lvalues parse cleanly.
///
/// v11 (2026-05-14): associated types — `TraitItem::Type`, `ImplItem`
/// with `AssocType`, `TypeKind::AssocPath` for `Self.Item` / `T.Item`.
///
/// v12 (2026-05-14): GAT — `TraitItem::Type` / `ImplItem::AssocType`
/// gain `generics: Option<Generics>`; `TypeKind::AssocPath` gains
/// `args: Vec<GenericArg>`; `Ty::Projection` carries `args`.
pub const CANONICAL_SCHEMA_VERSION: u32 = 12;

/// Compute the canonical AST hash. The interner is needed so that string and
/// identifier `SymbolId`s can be expanded to their canonical UTF-8 bytes.
pub fn ast_hash(module: &Module, syms: &Symbols) -> AstHashBytes {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rsl-ast-hash:v");
    hasher.update(&CANONICAL_SCHEMA_VERSION.to_le_bytes());

    let mut enc = encoder::Encoder::new(syms, &mut hasher);
    enc.encode_module(module);

    let out = hasher.finalize();
    *out.as_bytes()
}
