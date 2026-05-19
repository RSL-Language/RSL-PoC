//! Descriptor-driven AST synthesis for dylib modules.
//!
//! The compiler ground-truth for a dylib's API is the binary `RootModule`
//! table (validated and hash-checked in `loader.rs`). The `.rsi` text
//! embedded in the dylib is a human-readable mirror of the same information,
//! consumed by editors and emitted as a sidecar file — the compiler relies
//! on the descriptors, not the text.
//!
//! `synthesize_rsl_source` renders the descriptors back to a small synthetic
//! `.rsl` source string that the regular `rsl_syntax::parse_module` accepts.
//! Function bodies are stub `panic("__rsl_extern_stub__")` calls so the
//! type checker is happy with any declared return type (`panic` is typed
//! `Never`, which unifies with everything). The driver later overrides
//! evaluation to route calls through the FFI shim rather than executing the
//! stub.

use rsl_abi::{
    scalar, self_kind, FnDesc, ImplDesc, MethodDesc, RootModule, SShape, SStr, STypeRef,
    TraitDesc, TypeDesc,
};

/// Marker string inserted into stub fn bodies. Used as a sanity check by
/// the runtime: an `Item::Fn` whose body is this exact panic call must
/// never be executed directly — the FFI shim must intercept first.
pub const EXTERN_STUB_MARKER: &str = "__rsl_extern_stub__";

/// Render every type/fn in `root` to an `.rsl` source string. The output is
/// always parseable; type-reference strings (`TyRef.name`) are emitted
/// verbatim — they are produced by `rsl_abi_derive` (M6) using the same
/// surface syntax `rsl_syntax::parse_type` accepts.
pub fn synthesize_rsl_source(root: &RootModule) -> String {
    let mut out = String::new();

    // Anchoring comment so dump-the-source debugging is easier to spot.
    out.push_str("// synthesized from rsl dylib RootModule\n");

    // Re-emit the crate's declared imports so a dylib that depends on a
    // non-prelude module (e.g. `std.fs` → `std.io`) can name that module's
    // types/traits when its own synthesized source is type-checked.
    for imp in root.imports.as_slice() {
        out.push_str("import ");
        out.push_str(imp.as_str());
        out.push_str(";\n");
    }

    for td in root.types.as_slice() {
        render_type(&mut out, td);
    }
    for tr in root.traits.as_slice() {
        render_trait(&mut out, tr);
    }
    for fd in root.fns.as_slice() {
        // Skip internal FFI shim functions — an `#[rsl_extern]` fn that
        // takes/returns the raw `SValue` wire type is a method/impl shim,
        // referenced by an `ImplDesc.export_symbol`, not an rsl-surface
        // free function. Rendering it would leak `SValue` as a type name.
        if fn_is_internal_shim(fd) {
            continue;
        }
        render_fn(&mut out, fd);
    }
    for im in root.impls.as_slice() {
        render_impl(&mut out, im);
    }

    out
}

/// True if any parameter or the return type references the raw `SValue`
/// wire type — marks a fn as an internal FFI shim, not an rsl-surface fn.
fn fn_is_internal_shim(fd: &FnDesc) -> bool {
    fn mentions_svalue(t: &STypeRef) -> bool {
        match t {
            STypeRef::AdtRef(name, args) => {
                name.as_str() == "SValue"
                    || args.as_slice().iter().any(mentions_svalue)
            }
            STypeRef::Ref(_, inner) | STypeRef::Projection(inner, _) => {
                mentions_svalue(inner)
            }
            _ => false,
        }
    }
    fd.params.as_slice().iter().any(|p| mentions_svalue(&p.ty))
        || mentions_svalue(&fd.ret)
}

/// Render an `STypeRef` to rsl surface syntax.
fn styperef_to_str(ty: &STypeRef) -> String {
    match ty {
        STypeRef::Scalar(code) => match *code {
            scalar::UNIT => "()".to_string(),
            scalar::INT => "Int".to_string(),
            scalar::FLOAT => "Float".to_string(),
            scalar::BOOL => "Bool".to_string(),
            scalar::CHAR => "char".to_string(),
            scalar::STR => "str".to_string(),
            scalar::NEVER => "Never".to_string(),
            _ => "()".to_string(),
        },
        STypeRef::AdtRef(name, args) => {
            let mut s = name.as_str().to_string();
            let arg_slice = args.as_slice();
            if !arg_slice.is_empty() {
                s.push('<');
                for (i, a) in arg_slice.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&styperef_to_str(a));
                }
                s.push('>');
            }
            s
        }
        STypeRef::Param(name) => name.as_str().to_string(),
        STypeRef::SelfTy => "Self".to_string(),
        STypeRef::Projection(base, name) => {
            format!("{}.{}", styperef_to_str(base), name.as_str())
        }
        STypeRef::Ref(mutable, inner) => {
            if *mutable {
                format!("&mut {}", styperef_to_str(inner))
            } else {
                format!("&{}", styperef_to_str(inner))
            }
        }
    }
}

/// Render one method signature `fn name(receiver, params) -> ret`. The
/// `receiver` prefix is derived from `self_kind`.
fn render_method_sig(out: &mut String, m: &MethodDesc) {
    out.push_str("fn ");
    out.push_str(m.rsl_name.as_str());
    out.push('(');
    let mut first = true;
    match m.self_kind {
        self_kind::VALUE => {
            out.push_str("self");
            first = false;
        }
        self_kind::SHARED => {
            out.push_str("&self");
            first = false;
        }
        self_kind::MUT => {
            out.push_str("&mut self");
            first = false;
        }
        _ => {} // NONE — associated function, no receiver
    }
    for (i, p) in m.params.as_slice().iter().enumerate() {
        if !first {
            out.push_str(", ");
        }
        first = false;
        // Synthetic parameter names; the dylib shim binds positionally.
        out.push_str(&format!("__p{}: {}", i, styperef_to_str(p)));
    }
    out.push_str(") -> ");
    out.push_str(&styperef_to_str(&m.ret));
}

/// Render a `<G1, G2>` generic-parameter list, or nothing if empty.
fn render_generics(out: &mut String, names: &[SStr<'static>]) {
    if names.is_empty() {
        return;
    }
    out.push('<');
    for (i, g) in names.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(g.as_str());
    }
    out.push('>');
}

fn render_trait(out: &mut String, tr: &TraitDesc) {
    out.push_str("pub trait ");
    out.push_str(tr.name.as_str());
    render_generics(out, tr.generics.as_slice());
    let supers = tr.super_traits.as_slice();
    if !supers.is_empty() {
        out.push_str(": ");
        for (i, s) in supers.iter().enumerate() {
            if i > 0 {
                out.push_str(" + ");
            }
            out.push_str(s.as_str());
        }
    }
    out.push_str(" {\n");
    for at in tr.assoc_types.as_slice() {
        out.push_str("    type ");
        out.push_str(at.as_str());
        out.push_str(";\n");
    }
    for m in tr.methods.as_slice() {
        out.push_str("    ");
        render_method_sig(out, m);
        out.push_str(";\n");
    }
    out.push_str("}\n");
}

fn render_impl(out: &mut String, im: &ImplDesc) {
    let trait_name = im.trait_name.as_str();
    out.push_str("impl");
    render_generics(out, im.generics.as_slice());
    out.push(' ');
    if !trait_name.is_empty() {
        out.push_str(trait_name);
        out.push_str(" for ");
    }
    out.push_str(&styperef_to_str(&im.self_ty));
    out.push_str(" {\n");
    for ab in im.assoc_bindings.as_slice() {
        out.push_str("    type ");
        out.push_str(ab.name.as_str());
        out.push_str(" = ");
        out.push_str(&styperef_to_str(&ab.ty));
        out.push_str(";\n");
    }
    for m in im.methods.as_slice() {
        out.push_str("    ");
        render_method_sig(out, m);
        out.push_str(" { return ");
        out.push_str(default_literal(&styperef_to_str(&m.ret)));
        out.push_str(" }\n");
    }
    out.push_str("}\n");
}

fn render_type(out: &mut String, td: &TypeDesc) {
    let name = td.name.as_str();
    match &td.shape {
        SShape::Record { fields } => {
            out.push_str("pub struct ");
            out.push_str(name);
            render_generics(out, td.generics.as_slice());
            out.push_str(" {\n");
            for f in fields.as_slice() {
                out.push_str("    ");
                out.push_str(f.name.as_str());
                out.push_str(": ");
                out.push_str(&styperef_to_str(&f.ty));
                out.push_str(",\n");
            }
            out.push_str("}\n");
        }
        SShape::Tuple { fields } => {
            out.push_str("pub struct ");
            out.push_str(name);
            render_generics(out, td.generics.as_slice());
            out.push('(');
            for (i, f) in fields.as_slice().iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&styperef_to_str(&f.ty));
            }
            out.push_str(");\n");
        }
        SShape::Unit => {
            out.push_str("pub struct ");
            out.push_str(name);
            render_generics(out, td.generics.as_slice());
            out.push_str(";\n");
        }
        SShape::Enum { variants } => {
            out.push_str("pub enum ");
            out.push_str(name);
            render_generics(out, td.generics.as_slice());
            out.push_str(" {\n");
            for v in variants.as_slice() {
                let vname = v.name.as_str();
                let fields = v.fields.as_slice();
                out.push_str("    ");
                out.push_str(vname);
                if fields.is_empty() {
                    out.push_str(",\n");
                    continue;
                }
                // Variant fields are record-style if any field has a
                // non-numeric name; otherwise tuple-style. The derive macro
                // (M6) names tuple variant fields "0", "1", ... by convention.
                let is_record = fields.iter().any(|f| !is_all_digits(f.name.as_str()));
                if is_record {
                    out.push_str(" { ");
                    for (i, f) in fields.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(f.name.as_str());
                        out.push_str(": ");
                        out.push_str(&styperef_to_str(&f.ty));
                    }
                    out.push_str(" },\n");
                } else {
                    out.push('(');
                    for (i, f) in fields.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(&styperef_to_str(&f.ty));
                    }
                    out.push_str("),\n");
                }
            }
            out.push_str("}\n");
        }
        SShape::Alias { target } => {
            // Type aliases aren't expressible as rsl-syntax `Item`s today;
            // emit a comment so they're visible if dumped, but the compiler
            // won't see them as items. (v2 work — see plan.)
            out.push_str("// type ");
            out.push_str(name);
            out.push_str(" = ");
            out.push_str(target.name.as_str());
            out.push_str(";\n");
        }
    }
}

fn render_fn(out: &mut String, fd: &FnDesc) {
    out.push_str("pub fn ");
    out.push_str(fd.name.as_str());
    out.push('(');
    for (i, p) in fd.params.as_slice().iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(p.name.as_str());
        out.push_str(": ");
        out.push_str(&styperef_to_str(&p.ty));
    }
    let ret_str = styperef_to_str(&fd.ret);
    out.push_str(") -> ");
    out.push_str(&ret_str);
    // Body is `{ return DEFAULT_LITERAL }`. `return _` has type `Never`,
    // which unifies with any declared return type — so the type checker
    // accepts every supported signature without a per-shape special case.
    // The FFI shim intercepts at call time (via `ModuleSlot.dylib_fns`),
    // so this body is never actually executed.
    out.push_str(" { return ");
    out.push_str(default_literal(&ret_str));
    out.push_str(" }\n");
}

/// Best-effort default literal of the named type. Falls back to `()` —
/// which still works because `return ()` has type `Never`, but only
/// type-checks when the literal slot is parseable. The supported
/// primitive set lines up with `rsl_jit::PrimTy::from_rsi_name`.
fn default_literal(name: &str) -> &'static str {
    match name {
        "i64" | "Int" | "i32" | "i16" | "i8" | "i128" | "isize" | "u64" | "u32" | "u16"
        | "u8" | "u128" | "usize" => "0",
        "f64" | "Float" | "f32" => "0.0",
        "bool" | "Bool" => "false",
        "char" => "'\\0'",
        // Strings and user types — `panic` is `Ty::Unit` in the builtin
        // table, so wrapping it in `return` still produces a Never-typed
        // expression that unifies with any declared return.
        _ => "panic(\"__rsl_extern_stub__\")",
    }
}

fn is_all_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsl_abi::{
        FieldDesc, FnDesc, ParamDesc, RootModule, SFnAbi, SLayout, SShape, SSlice, SStr,
        STypeRef, TypeDesc, TypeKind, RSL_ABI_VERSION, RSL_ROOT_MAGIC, VariantDesc,
    };

    /// A name-only `STypeRef` — renders the name verbatim, so existing
    /// scalar-name assertions (`i32`, `f64`, …) hold under ABI v3.
    #[allow(dead_code)]
    fn ty_ref(name: &'static str) -> STypeRef {
        STypeRef::AdtRef(SStr::from_str(name), SSlice::empty())
    }

    fn empty_root() -> RootModule {
        RootModule {
            magic: RSL_ROOT_MAGIC,
            abi_version: RSL_ABI_VERSION,
            rslc_version: SStr::from_str("rslc/0.1.0"),
            target_triple: SStr::from_str("dummy"),
            crate_name: SStr::from_str("test"),
            crate_version: SStr::from_str("0.0.0"),
            rsi_blob: SStr::from_str(""),
            rsi_hash: [0u8; 32],
            types: SSlice::empty(),
            fns: SSlice::empty(),
            trait_impls: SSlice::empty(),
            traits: SSlice::empty(),
            impls: SSlice::empty(),
            imports: SSlice::empty(),
        }
    }

    #[test]
    fn empty_module_renders_to_empty_body() {
        let root = empty_root();
        let s = synthesize_rsl_source(&root);
        // Just the comment line.
        assert!(s.contains("synthesized from rsl dylib"));
        assert!(!s.contains("pub struct"));
        assert!(!s.contains("pub fn"));
    }

    #[test]
    fn record_struct_renders() {
        static FIELDS: [FieldDesc; 2] = [
            FieldDesc {
                name: SStr::from_str("x"),
                ty: STypeRef::AdtRef(SStr::from_str("i32"), SSlice::empty()),
                offset: 0,
            },
            FieldDesc {
                name: SStr::from_str("y"),
                ty: STypeRef::AdtRef(SStr::from_str("i32"), SSlice::empty()),
                offset: 4,
            },
        ];
        static TYPES_POINT: &TypeDesc = &TypeDesc {
            kind: TypeKind::Struct,
            name: SStr::from_str("Point"),
            layout: SLayout { size: 8, align: 4 },
            shape: SShape::Record { fields: SSlice::from_slice(&FIELDS) },
            drop_fn: None,
            generics: SSlice::empty(),
        };
        static TYPES: [&TypeDesc; 1] = [TYPES_POINT];

        let mut root = empty_root();
        root.types = SSlice::from_slice(&TYPES);

        let s = synthesize_rsl_source(&root);
        assert!(s.contains("pub struct Point {"), "got: {}", s);
        assert!(s.contains("x: i32,"), "got: {}", s);
        assert!(s.contains("y: i32,"), "got: {}", s);
    }

    #[test]
    fn enum_with_unit_and_payload_variants() {
        static FIELDS_CIRCLE: [FieldDesc; 1] = [FieldDesc {
            name: SStr::from_str("0"),
            ty: STypeRef::AdtRef(SStr::from_str("f64"), SSlice::empty()),
            offset: 0,
        }];
        static FIELDS_RECT: [FieldDesc; 2] = [
            FieldDesc {
                name: SStr::from_str("w"),
                ty: STypeRef::AdtRef(SStr::from_str("f64"), SSlice::empty()),
                offset: 0,
            },
            FieldDesc {
                name: SStr::from_str("h"),
                ty: STypeRef::AdtRef(SStr::from_str("f64"), SSlice::empty()),
                offset: 8,
            },
        ];
        static VARIANTS: [VariantDesc; 3] = [
            VariantDesc {
                name: SStr::from_str("None"),
                discriminant: 0,
                fields: SSlice::empty(),
            },
            VariantDesc {
                name: SStr::from_str("Circle"),
                discriminant: 1,
                fields: SSlice::from_slice(&FIELDS_CIRCLE),
            },
            VariantDesc {
                name: SStr::from_str("Rect"),
                discriminant: 2,
                fields: SSlice::from_slice(&FIELDS_RECT),
            },
        ];
        static SHAPE_DESC: &TypeDesc = &TypeDesc {
            kind: TypeKind::Enum,
            name: SStr::from_str("Shape"),
            layout: SLayout { size: 24, align: 8 },
            shape: SShape::Enum { variants: SSlice::from_slice(&VARIANTS) },
            drop_fn: None,
            generics: SSlice::empty(),
        };
        static TYPES: [&TypeDesc; 1] = [SHAPE_DESC];

        let mut root = empty_root();
        root.types = SSlice::from_slice(&TYPES);

        let s = synthesize_rsl_source(&root);
        assert!(s.contains("pub enum Shape"), "got: {}", s);
        assert!(s.contains("None,"), "got: {}", s);
        assert!(s.contains("Circle(f64),"), "got: {}", s);
        assert!(s.contains("Rect { w: f64, h: f64 }"), "got: {}", s);
    }

    #[test]
    fn synthesized_source_parses_through_rsl_syntax() {
        // A non-trivial RootModule: one struct, one enum, one fn. The
        // synthesised source must parse with zero diagnostics — that's the
        // integration contract with downstream phases.
        static FIELDS_POINT: [FieldDesc; 2] = [
            FieldDesc {
                name: SStr::from_str("x"),
                ty: STypeRef::AdtRef(SStr::from_str("i32"), SSlice::empty()),
                offset: 0,
            },
            FieldDesc {
                name: SStr::from_str("y"),
                ty: STypeRef::AdtRef(SStr::from_str("i32"), SSlice::empty()),
                offset: 4,
            },
        ];
        static POINT: &TypeDesc = &TypeDesc {
            kind: TypeKind::Struct,
            name: SStr::from_str("Point"),
            layout: SLayout { size: 8, align: 4 },
            shape: SShape::Record { fields: SSlice::from_slice(&FIELDS_POINT) },
            drop_fn: None,
            generics: SSlice::empty(),
        };
        static VARIANTS_OPT: [VariantDesc; 2] = [
            VariantDesc {
                name: SStr::from_str("None"),
                discriminant: 0,
                fields: SSlice::empty(),
            },
            VariantDesc {
                name: SStr::from_str("Some"),
                discriminant: 1,
                fields: SSlice::from_slice(&FIELDS_OPT_SOME),
            },
        ];
        static FIELDS_OPT_SOME: [FieldDesc; 1] = [FieldDesc {
            name: SStr::from_str("0"),
            ty: STypeRef::AdtRef(SStr::from_str("i32"), SSlice::empty()),
            offset: 0,
        }];
        static MAYBE: &TypeDesc = &TypeDesc {
            kind: TypeKind::Enum,
            name: SStr::from_str("Maybe"),
            layout: SLayout { size: 8, align: 4 },
            shape: SShape::Enum { variants: SSlice::from_slice(&VARIANTS_OPT) },
            drop_fn: None,
            generics: SSlice::empty(),
        };
        static TYPES: [&TypeDesc; 2] = [POINT, MAYBE];

        static PARAMS_DIST: [ParamDesc; 2] = [
            ParamDesc {
                name: SStr::from_str("a"),
                ty: STypeRef::AdtRef(SStr::from_str("Point"), SSlice::empty()),
            },
            ParamDesc {
                name: SStr::from_str("b"),
                ty: STypeRef::AdtRef(SStr::from_str("Point"), SSlice::empty()),
            },
        ];
        static DIST: &FnDesc = &FnDesc {
            name: SStr::from_str("distance"),
            symbol: SStr::from_str("__rsl_fn__test__distance"),
            params: SSlice::from_slice(&PARAMS_DIST),
            ret: STypeRef::AdtRef(SStr::from_str("f64"), SSlice::empty()),
            abi: SFnAbi::CExternRsl,
        };
        static FNS: [&FnDesc; 1] = [DIST];

        let mut root = empty_root();
        root.types = SSlice::from_slice(&TYPES);
        root.fns = SSlice::from_slice(&FNS);

        let src = synthesize_rsl_source(&root);
        let mut syms = rsl_syntax::Symbols::new();
        let outcome = rsl_syntax::parse_module(&src, rsl_syntax::FileId(u32::MAX - 1), &mut syms);
        assert!(
            outcome.diags.is_empty(),
            "synthesised source did not parse cleanly: {:?}\n--- source ---\n{}",
            outcome.diags,
            src
        );
        // Sanity check the parsed structure.
        let items = &outcome.module.items;
        assert_eq!(items.len(), 3); // Point, Maybe, distance
    }

    #[test]
    fn function_renders_with_return_stub() {
        // Primitive return: emits `{ return 0 }`.
        static PARAMS: [ParamDesc; 2] = [
            ParamDesc {
                name: SStr::from_str("a"),
                ty: STypeRef::AdtRef(SStr::from_str("i64"), SSlice::empty()),
            },
            ParamDesc {
                name: SStr::from_str("b"),
                ty: STypeRef::AdtRef(SStr::from_str("i64"), SSlice::empty()),
            },
        ];
        static ADD: &FnDesc = &FnDesc {
            name: SStr::from_str("add"),
            symbol: SStr::from_str("__rsl_fn__test__add"),
            params: SSlice::from_slice(&PARAMS),
            ret: STypeRef::AdtRef(SStr::from_str("i64"), SSlice::empty()),
            abi: SFnAbi::CExternRsl,
        };
        static FNS: [&FnDesc; 1] = [ADD];

        let mut root = empty_root();
        root.fns = SSlice::from_slice(&FNS);

        let s = synthesize_rsl_source(&root);
        assert!(s.contains("pub fn add(a: i64, b: i64) -> i64"), "got: {}", s);
        assert!(s.contains("return 0"), "expected return-stub body: {}", s);
    }

    #[test]
    fn non_primitive_return_falls_back_to_panic_marker() {
        // Unknown type — falls back to `panic(...)` marker so future FFI
        // expansion can still detect / classify dylib stubs.
        static OPAQUE: &FnDesc = &FnDesc {
            name: SStr::from_str("make"),
            symbol: SStr::from_str("__rsl_fn__test__make"),
            params: SSlice::empty(),
            ret: STypeRef::AdtRef(SStr::from_str("Widget"), SSlice::empty()),
            abi: SFnAbi::CExternRsl,
        };
        static FNS: [&FnDesc; 1] = [OPAQUE];

        let mut root = empty_root();
        root.fns = SSlice::from_slice(&FNS);

        let s = synthesize_rsl_source(&root);
        assert!(s.contains(EXTERN_STUB_MARKER), "stub marker missing: {}", s);
    }

    // Suppress unused-import warning for ty_ref helper (used in future tests).
    #[allow(dead_code)]
    fn _silence_unused() {
        let _ = ty_ref("");
    }
}
