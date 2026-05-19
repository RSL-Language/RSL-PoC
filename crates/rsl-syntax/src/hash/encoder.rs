//! Canonical AST encoder. Emits deterministic bytes to a `blake3::Hasher` in
//! a fixed visiting order.

use blake3::Hasher;

use crate::ast::{
    BinOp, Block, Expr, ExprKind, FieldPat, FnDef, FromImportItem, FromImportKind,
    ImplBlock, ImportItem, ImportPathKind, ImportedName, Item, LiteralPat, MatchArm, Module,
    Pattern, PatternKind, Stmt, StmtKind, StructDef, StructShape, TraitDef, TraitItem, TypeKind,
    TypeRef, UnOp, Visibility,
};
use crate::interner::SymbolId;
use crate::interner::Symbols;

pub struct Encoder<'a> {
    syms: &'a Symbols,
    h: &'a mut Hasher,
}

impl<'a> Encoder<'a> {
    pub fn new(syms: &'a Symbols, h: &'a mut Hasher) -> Self {
        Self { syms, h }
    }

    fn tag(&mut self, tag: u8) {
        self.h.update(&[tag]);
    }

    fn u32(&mut self, v: u32) {
        self.h.update(&v.to_le_bytes());
    }

    fn i128(&mut self, v: i128) {
        self.h.update(&v.to_le_bytes());
    }

    fn f64_canon(&mut self, v: f64) {
        // Collapse all NaN bit patterns to a single canonical NaN.
        let bits = if v.is_nan() { 0x7ff8_0000_0000_0000u64 } else { v.to_bits() };
        self.h.update(&bits.to_le_bytes());
    }

    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.h.update(s.as_bytes());
    }

    fn sym(&mut self, s: crate::interner::SymbolId) {
        self.str(self.syms.resolve(s));
    }

    // ---- top-level --------------------------------------------------------

    pub fn encode_module(&mut self, m: &Module) {
        self.tag(0x10); // module

        // 1) Top-level statements are positional (execution order matters).
        self.encode_block(&m.top_level);

        // 2) Imports come next, sorted by canonical path string. This makes
        //    re-ordering import statements at the source level invisible to
        //    the hash, but adding/removing any import is visible.
        let mut imports: Vec<(String, &Item)> = m
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Import(i) => Some((self.canonical_import_path(&i.path), it)),
                Item::FromImport(i) => Some((self.canonical_import_path(&i.from), it)),
                _ => None,
            })
            .collect();
        imports.sort_by(|a, b| a.0.cmp(&b.0));
        self.u32(imports.len() as u32);
        for (_, it) in imports {
            self.encode_item(it);
        }

        // 3) Definitions (fn / struct / enum / trait / impl) sorted by
        //    (kind_rank, name).
        let mut defs: Vec<&Item> = m
            .items
            .iter()
            .filter(|it| {
                matches!(
                    it,
                    Item::Fn(_) | Item::Struct(_) | Item::Enum(_) | Item::Trait(_)
                        | Item::Impl(_) | Item::TypeAlias(_)
                )
            })
            .collect();
        defs.sort_by(|a, b| {
            let (ra, na) = item_key(a, self.syms);
            let (rb, nb) = item_key(b, self.syms);
            (ra, na).cmp(&(rb, nb))
        });
        self.u32(defs.len() as u32);
        for it in defs {
            self.encode_item(it);
        }
    }

    fn encode_item(&mut self, it: &Item) {
        match it {
            Item::Fn(f) => self.encode_fn(f),
            Item::Struct(s) => self.encode_struct(s),
            Item::Enum(e) => self.encode_enum(e),
            Item::Trait(t) => self.encode_trait(t),
            Item::Impl(i) => self.encode_impl(i),
            Item::Import(i) => self.encode_import(i),
            Item::FromImport(i) => self.encode_from_import(i),
            Item::TypeAlias(t) => {
                // tag 0x28 — distinct from struct (0x21) / enum (0x22) /
                // trait (0x23) / impl (0x24) so renaming a struct to an
                // alias actually changes the hash.
                self.tag(0x28);
                self.encode_vis(t.vis);
                self.sym(t.name);
                self.encode_generics(&t.generics);
                self.encode_ty_ref(&t.target);
            }
        }
    }

    fn encode_trait(&mut self, t: &TraitDef) {
        self.tag(0x23);
        self.encode_vis(t.vis);
        self.sym(t.name);
        self.encode_generics(&t.generics);
        self.u32(t.super_traits.len() as u32);
        for s in &t.super_traits {
            self.encode_ty_ref(s);
        }
        self.u32(t.items.len() as u32);
        for it in &t.items {
            match it {
                TraitItem::MethodSig(sig) => {
                    self.tag(0x01);
                    self.sym(sig.name);
                    self.encode_generics(&sig.generics);
                    self.u32(sig.params.len() as u32);
                    for p in &sig.params {
                        self.sym(p.name);
                        self.encode_ty_ref(&p.ty);
                        match &p.default {
                            Some(d) => {
                                self.tag(0x01);
                                self.encode_expr(d);
                            }
                            None => self.tag(0x00),
                        }
                    }
                    match &sig.ret {
                        Some(r) => {
                            self.tag(0x01);
                            self.encode_ty_ref(r);
                        }
                        None => self.tag(0x00),
                    }
                }
                TraitItem::Method(f) => {
                    self.tag(0x02);
                    self.encode_fn(f);
                }
                TraitItem::Type { name, generics, bounds, .. } => {
                    self.tag(0x03);
                    self.sym(*name);
                    self.encode_generics(generics);
                    self.u32(bounds.len() as u32);
                    for b in bounds {
                        self.encode_type_bound(b);
                    }
                }
            }
        }
    }

    fn encode_impl(&mut self, i: &ImplBlock) {
        self.tag(0x24);
        self.encode_generics(&i.generics);
        match &i.trait_ref {
            Some(t) => {
                self.tag(0x01);
                self.encode_ty_ref(t);
            }
            None => self.tag(0x00),
        }
        self.encode_ty_ref(&i.self_ty);
        // Methods are canonically sorted by name; assoc-type bindings
        // come after, also sorted. Encoding-order shouldn't depend on
        // source order.
        let mut fns: Vec<&FnDef> = Vec::new();
        let mut tys: Vec<(SymbolId, &Option<crate::ast::Generics>, &TypeRef)> = Vec::new();
        for item in &i.items {
            match item {
                crate::ast::ImplItem::Fn(f) => fns.push(f),
                crate::ast::ImplItem::AssocType { name, generics, ty, .. } => {
                    tys.push((*name, generics, ty));
                }
            }
        }
        fns.sort_by(|a, b| self.syms.resolve(a.name).cmp(self.syms.resolve(b.name)));
        tys.sort_by(|a, b| self.syms.resolve(a.0).cmp(self.syms.resolve(b.0)));
        self.u32(fns.len() as u32);
        for f in fns {
            self.encode_fn(f);
        }
        self.u32(tys.len() as u32);
        for (name, generics, ty) in tys {
            self.sym(name);
            self.encode_generics(generics);
            self.encode_ty_ref(ty);
        }
    }

    fn encode_vis(&mut self, v: Visibility) {
        self.tag(if v.is_pub { 1 } else { 0 });
    }

    fn canonical_import_path(&self, p: &crate::ast::ImportPath) -> String {
        // "Relative" paths sort under a key that always precedes "Bare" ones,
        // so ordering is deterministic regardless of source layout.
        let prefix = match p.kind {
            ImportPathKind::Relative => "0:.",
            ImportPathKind::Bare => "1:",
        };
        let segs: Vec<&str> = p.segments.iter().map(|s| self.syms.resolve(*s)).collect();
        format!("{}{}", prefix, segs.join("."))
    }

    fn encode_import_path(&mut self, p: &crate::ast::ImportPath) {
        self.tag(match p.kind {
            ImportPathKind::Relative => 0x80,
            ImportPathKind::Bare => 0x81,
        });
        self.u32(p.segments.len() as u32);
        for seg in &p.segments {
            self.sym(*seg);
        }
    }

    fn encode_import(&mut self, i: &ImportItem) {
        self.tag(0x90);
        self.encode_import_path(&i.path);
        match i.alias {
            Some(a) => {
                self.tag(0x01);
                self.sym(a);
            }
            None => self.tag(0x00),
        }
    }

    fn encode_from_import(&mut self, i: &FromImportItem) {
        self.tag(0x91);
        self.encode_import_path(&i.from);
        match &i.kind {
            FromImportKind::Items(items) => {
                self.tag(0xa0);
                self.encode_imported_names(items);
            }
            FromImportKind::Group { items, alias } => {
                self.tag(0xa1);
                self.sym(*alias);
                self.encode_imported_names(items);
            }
            FromImportKind::Wildcard => {
                self.tag(0xa2);
            }
        }
    }

    fn encode_imported_names(&mut self, items: &[ImportedName]) {
        // Sorted by (original_name, alias) for stability.
        let mut names: Vec<&ImportedName> = items.iter().collect();
        names.sort_by(|a, b| {
            let an = self.syms.resolve(a.name);
            let bn = self.syms.resolve(b.name);
            let aa = a.alias.map(|s| self.syms.resolve(s)).unwrap_or("");
            let ba = b.alias.map(|s| self.syms.resolve(s)).unwrap_or("");
            an.cmp(bn).then(aa.cmp(ba))
        });
        self.u32(names.len() as u32);
        for n in names {
            self.sym(n.name);
            match n.alias {
                Some(a) => {
                    self.tag(0x01);
                    self.sym(a);
                }
                None => self.tag(0x00),
            }
        }
    }

    fn encode_fn(&mut self, f: &FnDef) {
        self.tag(0x20);
        self.encode_vis(f.vis);
        self.sym(f.name);
        self.encode_generics(&f.generics);
        self.u32(f.params.len() as u32);
        for p in &f.params {
            self.sym(p.name);
            self.encode_ty_ref(&p.ty);
            match &p.default {
                Some(d) => {
                    self.tag(0x01);
                    self.encode_expr(d);
                }
                None => self.tag(0x00),
            }
        }
        match &f.ret {
            Some(t) => {
                self.tag(0x01);
                self.encode_ty_ref(t);
            }
            None => self.tag(0x00),
        }
        self.encode_block(&f.body);
    }

    fn encode_struct(&mut self, s: &StructDef) {
        self.tag(0x21);
        self.encode_vis(s.vis);
        self.sym(s.name);
        self.encode_generics(&s.generics);
        match &s.shape {
            StructShape::Record(fields) => {
                self.tag(0x01);
                self.u32(fields.len() as u32);
                for fld in fields {
                    self.encode_vis(fld.vis);
                    self.sym(fld.name);
                    self.encode_ty_ref(&fld.ty);
                }
            }
            StructShape::Tuple(fields) => {
                self.tag(0x02);
                self.u32(fields.len() as u32);
                for fld in fields {
                    self.encode_vis(fld.vis);
                    self.encode_ty_ref(&fld.ty);
                }
            }
            StructShape::Unit => self.tag(0x03),
        }
    }

    fn encode_enum(&mut self, e: &crate::ast::EnumDef) {
        self.tag(0x22);
        self.encode_vis(e.vis);
        self.sym(e.name);
        self.encode_generics(&e.generics);
        self.u32(e.variants.len() as u32);
        for v in &e.variants {
            self.sym(v.name);
            match &v.shape {
                crate::ast::VariantShape::Unit => self.tag(0x03),
                crate::ast::VariantShape::Tuple(fs) => {
                    self.tag(0x02);
                    self.u32(fs.len() as u32);
                    for f in fs {
                        self.encode_ty_ref(&f.ty);
                    }
                }
                crate::ast::VariantShape::Record(fs) => {
                    self.tag(0x01);
                    self.u32(fs.len() as u32);
                    for f in fs {
                        self.sym(f.name);
                        self.encode_ty_ref(&f.ty);
                    }
                }
            }
        }
    }

    fn encode_ty_ref(&mut self, t: &TypeRef) {
        match &t.kind {
            TypeKind::Infer => self.tag(0x30),
            TypeKind::SelfTy => self.tag(0x35),
            TypeKind::AssocPath { base, name, args } => {
                self.tag(0x39);
                self.encode_ty_ref(base);
                self.sym(*name);
                self.u32(args.len() as u32);
                for a in args {
                    self.encode_generic_arg(a);
                }
            }
            TypeKind::Path { name, args } => {
                self.tag(0x31);
                self.sym(*name);
                self.u32(args.len() as u32);
                for a in args {
                    self.encode_generic_arg(a);
                }
            }
            TypeKind::Ref { lifetime, inner } => {
                self.tag(0x32);
                self.encode_opt_sym(lifetime);
                self.encode_ty_ref(inner);
            }
            TypeKind::RefMut { lifetime, inner } => {
                self.tag(0x33);
                self.encode_opt_sym(lifetime);
                self.encode_ty_ref(inner);
            }
            TypeKind::Fn { params, ret } => {
                self.tag(0x34);
                self.u32(params.len() as u32);
                for p in params {
                    self.encode_ty_ref(p);
                }
                match ret {
                    Some(r) => {
                        self.tag(0x01);
                        self.encode_ty_ref(r);
                    }
                    None => self.tag(0x00),
                }
            }
            TypeKind::Tuple(elems) => {
                self.tag(0x3a);
                self.u32(elems.len() as u32);
                for e in elems {
                    self.encode_ty_ref(e);
                }
            }
            TypeKind::Slice(inner) => {
                self.tag(0x3b);
                self.encode_ty_ref(inner);
            }
            TypeKind::Array { elem, len } => {
                self.tag(0x3c);
                self.encode_ty_ref(elem);
                self.encode_expr(len);
            }
        }
    }

    fn encode_generic_arg(&mut self, a: &crate::ast::GenericArg) {
        match a {
            crate::ast::GenericArg::Type(t) => {
                self.tag(0x36);
                self.encode_ty_ref(t);
            }
            crate::ast::GenericArg::Lifetime(s) => {
                self.tag(0x37);
                self.sym(*s);
            }
        }
    }

    fn encode_opt_sym(&mut self, s: &Option<SymbolId>) {
        match s {
            Some(sym) => {
                self.tag(0x01);
                self.sym(*sym);
            }
            None => self.tag(0x00),
        }
    }

    fn encode_generics(&mut self, g: &Option<crate::ast::Generics>) {
        match g {
            Some(generics) => {
                self.tag(0x38);
                self.u32(generics.params.len() as u32);
                for p in &generics.params {
                    self.tag(match p.kind {
                        crate::ast::GenericParamKind::Lifetime => 0x01,
                        crate::ast::GenericParamKind::Type => 0x02,
                    });
                    self.sym(p.name);
                    self.u32(p.bounds.len() as u32);
                    for b in &p.bounds {
                        self.encode_type_bound(b);
                    }
                }
                match &generics.where_clause {
                    Some(wc) => {
                        self.tag(0x01);
                        self.u32(wc.predicates.len() as u32);
                        for pred in &wc.predicates {
                            self.encode_where_pred(pred);
                        }
                    }
                    None => self.tag(0x00),
                }
            }
            None => self.tag(0x00),
        }
    }

    fn encode_type_bound(&mut self, b: &crate::ast::TypeBound) {
        match b {
            crate::ast::TypeBound::Trait(t) => {
                self.tag(0x01);
                self.encode_ty_ref(t);
            }
            crate::ast::TypeBound::Lifetime(s) => {
                self.tag(0x02);
                self.sym(*s);
            }
        }
    }

    fn encode_where_pred(&mut self, p: &crate::ast::WherePredicate) {
        match p {
            crate::ast::WherePredicate::TypeBound { bounded, bounds, .. } => {
                self.tag(0x01);
                self.encode_ty_ref(bounded);
                self.u32(bounds.len() as u32);
                for b in bounds {
                    self.encode_type_bound(b);
                }
            }
            crate::ast::WherePredicate::Lifetime { lt, bounds, .. } => {
                self.tag(0x02);
                self.sym(*lt);
                self.u32(bounds.len() as u32);
                for b in bounds {
                    self.sym(*b);
                }
            }
        }
    }

    // ---- statements / blocks / exprs --------------------------------------

    fn encode_block(&mut self, b: &Block) {
        self.tag(0x40);
        self.u32(b.stmts.len() as u32);
        for s in &b.stmts {
            self.encode_stmt(s);
        }
        match &b.trailing {
            Some(e) => {
                self.tag(0x01);
                self.encode_expr(e);
            }
            None => self.tag(0x00),
        }
    }

    fn encode_stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Let { vis, name, mutable, ty, value } => {
                self.tag(0x50);
                self.encode_vis(*vis);
                self.sym(*name);
                self.tag(*mutable as u8);
                match ty {
                    Some(t) => {
                        self.tag(0x01);
                        self.encode_ty_ref(t);
                    }
                    None => self.tag(0x00),
                }
                self.encode_expr(value);
            }
            StmtKind::LetElse { pat, ty, value, diverging } => {
                self.tag(0x53);
                self.encode_pattern(pat);
                match ty {
                    Some(t) => {
                        self.tag(0x01);
                        self.encode_ty_ref(t);
                    }
                    None => self.tag(0x00),
                }
                self.encode_expr(value);
                self.encode_block(diverging);
            }
            StmtKind::Expr(e) => {
                self.tag(0x51);
                self.encode_expr(e);
            }
            StmtKind::Semi(e) => {
                self.tag(0x52);
                self.encode_expr(e);
            }
        }
    }

    fn encode_pattern(&mut self, p: &Pattern) {
        match &p.kind {
            PatternKind::Wildcard => self.tag(0xb0),
            PatternKind::Literal(lit) => {
                self.tag(0xb1);
                match lit {
                    LiteralPat::Int(v) => {
                        self.tag(0x01);
                        self.i128(*v);
                    }
                    LiteralPat::Bool(b) => {
                        self.tag(0x02);
                        self.tag(*b as u8);
                    }
                    LiteralPat::Char(c) => {
                        self.tag(0x03);
                        self.u32(*c as u32);
                    }
                    LiteralPat::Str(s) => {
                        self.tag(0x04);
                        self.sym(*s);
                    }
                }
            }
            PatternKind::Binding { mutable, name } => {
                self.tag(0xb2);
                self.tag(*mutable as u8);
                self.sym(*name);
            }
            PatternKind::Path(segs) => {
                self.tag(0xb3);
                self.u32(segs.len() as u32);
                for s in segs {
                    self.sym(*s);
                }
            }
            PatternKind::TupleStruct { path, subpats } => {
                self.tag(0xb4);
                self.u32(path.len() as u32);
                for s in path {
                    self.sym(*s);
                }
                self.u32(subpats.len() as u32);
                for sub in subpats {
                    self.encode_pattern(sub);
                }
            }
            PatternKind::Struct { path, fields, rest } => {
                self.tag(0xb5);
                self.u32(path.len() as u32);
                for s in path {
                    self.sym(*s);
                }
                self.tag(*rest as u8);
                // Field patterns canonically sort by name.
                let mut sorted: Vec<&FieldPat> = fields.iter().collect();
                sorted.sort_by(|a, b| self.syms.resolve(a.name).cmp(self.syms.resolve(b.name)));
                self.u32(sorted.len() as u32);
                for fp in sorted {
                    self.sym(fp.name);
                    match &fp.pat {
                        Some(p) => {
                            self.tag(0x01);
                            self.encode_pattern(p);
                        }
                        None => self.tag(0x00),
                    }
                }
            }
            PatternKind::Tuple(subpats) => {
                self.tag(0xb6);
                self.u32(subpats.len() as u32);
                for sub in subpats {
                    self.encode_pattern(sub);
                }
            }
            PatternKind::List { before, rest, after } => {
                self.tag(0xb9);
                self.u32(before.len() as u32);
                for sub in before {
                    self.encode_pattern(sub);
                }
                match rest {
                    None => self.tag(0x00),
                    Some(None) => self.tag(0x01),
                    Some(Some(name)) => {
                        self.tag(0x02);
                        self.sym(*name);
                    }
                }
                self.u32(after.len() as u32);
                for sub in after {
                    self.encode_pattern(sub);
                }
            }
            PatternKind::Map(entries) => {
                self.tag(0xba);
                self.u32(entries.len() as u32);
                for (key, val) in entries {
                    match key {
                        LiteralPat::Int(v) => {
                            self.tag(0x01);
                            self.i128(*v);
                        }
                        LiteralPat::Bool(b) => {
                            self.tag(0x02);
                            self.tag(*b as u8);
                        }
                        LiteralPat::Char(c) => {
                            self.tag(0x03);
                            self.u32(*c as u32);
                        }
                        LiteralPat::Str(s) => {
                            self.tag(0x04);
                            self.sym(*s);
                        }
                    }
                    self.encode_pattern(val);
                }
            }
            PatternKind::Or(alts) => {
                self.tag(0xb7);
                // Or-pattern alternatives are commutative; canonicalize by
                // hashing each alternative individually and sorting by its
                // resulting digest before re-feeding.
                let mut child_digests: Vec<[u8; 32]> = Vec::with_capacity(alts.len());
                for alt in alts {
                    let mut inner = blake3::Hasher::new();
                    let mut sub = Encoder::new(self.syms, &mut inner);
                    sub.encode_pattern(alt);
                    child_digests.push(*inner.finalize().as_bytes());
                }
                child_digests.sort();
                self.u32(child_digests.len() as u32);
                for d in child_digests {
                    self.h.update(&d);
                }
            }
        }
        // Drain unused locals to keep clippy quiet — the digest above
        // already wrote the alt bodies into the hash stream.
        let _: Option<SymbolId> = None;
    }

    fn encode_match_arm(&mut self, a: &MatchArm) {
        self.tag(0xb8);
        self.encode_pattern(&a.pat);
        match &a.guard {
            Some(g) => {
                self.tag(0x01);
                self.encode_expr(g);
            }
            None => self.tag(0x00),
        }
        self.encode_expr(&a.body);
    }

    fn encode_expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Int(v) => {
                self.tag(0x60);
                self.i128(*v);
            }
            ExprKind::Float(v) => {
                self.tag(0x61);
                self.f64_canon(*v);
            }
            ExprKind::Bool(v) => {
                self.tag(0x62);
                self.tag(*v as u8);
            }
            ExprKind::Char(c) => {
                self.tag(0x73);
                self.u32(*c as u32);
            }
            ExprKind::Str(s) => {
                self.tag(0x63);
                self.sym(*s);
            }
            ExprKind::Path(name) => {
                self.tag(0x65);
                self.sym(*name);
            }
            ExprKind::Call { callee, args } => {
                self.tag(0x66);
                self.encode_expr(callee);
                self.u32(args.len() as u32);
                for a in args {
                    match a.name {
                        Some(n) => {
                            self.tag(0x01);
                            self.sym(n);
                        }
                        None => self.tag(0x00),
                    }
                    self.encode_expr(&a.value);
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                self.tag(0x67);
                self.tag(binop_tag(*op));
                self.encode_expr(lhs);
                self.encode_expr(rhs);
            }
            ExprKind::Unary { op, expr } => {
                self.tag(0x68);
                self.tag(match op {
                    UnOp::Neg => 1,
                    UnOp::Not => 2,
                    UnOp::Deref => 3,
                });
                self.encode_expr(expr);
            }
            ExprKind::If { cond, then_branch, else_branch } => {
                self.tag(0x69);
                self.encode_expr(cond);
                self.encode_block(then_branch);
                match else_branch {
                    Some(b) => {
                        self.tag(0x01);
                        self.encode_block(b);
                    }
                    None => self.tag(0x00),
                }
            }
            ExprKind::Block(b) => {
                self.tag(0x6a);
                self.encode_block(b);
            }
            ExprKind::Assign { target, value } => {
                self.tag(0x6b);
                self.encode_expr(target);
                self.encode_expr(value);
            }
            ExprKind::CompoundAssign { op, target, value } => {
                self.tag(0xA1);
                self.tag(binop_tag(*op));
                self.encode_expr(target);
                self.encode_expr(value);
            }
            ExprKind::Try(inner) => {
                self.tag(0xA3);
                self.encode_expr(inner);
            }
            ExprKind::Ref(inner) => {
                self.tag(0x6c);
                self.encode_expr(inner);
            }
            ExprKind::RefMut(inner) => {
                self.tag(0x6d);
                self.encode_expr(inner);
            }
            ExprKind::StructLit { name, fields } => {
                self.tag(0x6e);
                self.sym(*name);
                // Fields canonically sorted by name — order in source doesn't
                // affect the resulting value.
                let mut sorted: Vec<&_> = fields.iter().collect();
                sorted.sort_by(|a, b| self.syms.resolve(a.name).cmp(self.syms.resolve(b.name)));
                self.u32(sorted.len() as u32);
                for fi in sorted {
                    self.sym(fi.name);
                    self.encode_expr(&fi.value);
                }
            }
            ExprKind::Field { base, name } => {
                self.tag(0x6f);
                self.encode_expr(base);
                self.sym(*name);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.tag(0x74);
                self.encode_expr(scrutinee);
                self.u32(arms.len() as u32);
                // Arms are positional (order is observable — first match
                // wins) so we encode in declaration order.
                for arm in arms {
                    self.encode_match_arm(arm);
                }
            }
            ExprKind::MethodCall { receiver, method, args } => {
                self.tag(0x75);
                self.encode_expr(receiver);
                self.sym(*method);
                self.u32(args.len() as u32);
                for a in args {
                    match a.name {
                        Some(n) => {
                            self.tag(0x01);
                            self.sym(n);
                        }
                        None => self.tag(0x00),
                    }
                    self.encode_expr(&a.value);
                }
            }
            ExprKind::Loop { body } => {
                self.tag(0x76);
                self.encode_block(body);
            }
            ExprKind::While { cond, body } => {
                self.tag(0x77);
                self.encode_expr(cond);
                self.encode_block(body);
            }
            ExprKind::Break(value) => {
                self.tag(0x78);
                match value {
                    Some(e) => {
                        self.tag(0x01);
                        self.encode_expr(e);
                    }
                    None => self.tag(0x00),
                }
            }
            ExprKind::Continue => self.tag(0x79),
            ExprKind::Return(value) => {
                self.tag(0x7a);
                match value {
                    Some(e) => {
                        self.tag(0x01);
                        self.encode_expr(e);
                    }
                    None => self.tag(0x00),
                }
            }
            ExprKind::Range { start, end, inclusive } => {
                self.tag(0xA4);
                self.tag(*inclusive as u8);
                match start {
                    Some(e) => {
                        self.tag(0x01);
                        self.encode_expr(e);
                    }
                    None => self.tag(0x00),
                }
                match end {
                    Some(e) => {
                        self.tag(0x01);
                        self.encode_expr(e);
                    }
                    None => self.tag(0x00),
                }
            }
            ExprKind::Closure { name, captures, params, ret, body } => {
                self.tag(0x72);
                // Only `move` is a syntactic capture modifier.
                self.tag(captures.takes_ownership as u8);
                // Closure name is decorative; we still hash it because two
                // closures that differ only in their `fn name(...)` label
                // are observably different in stack traces / debug output.
                match name {
                    Some(n) => {
                        self.tag(0x01);
                        self.sym(*n);
                    }
                    None => self.tag(0x00),
                }
                self.u32(params.len() as u32);
                for p in params {
                    self.sym(p.name);
                    match &p.ty {
                        Some(t) => {
                            self.tag(0x01);
                            self.encode_ty_ref(t);
                        }
                        None => self.tag(0x00),
                    }
                }
                match ret {
                    Some(t) => {
                        self.tag(0x01);
                        self.encode_ty_ref(t);
                    }
                    None => self.tag(0x00),
                }
                self.encode_expr(body);
            }
            ExprKind::ListLit { elements } => {
                self.tag(0xA5);
                self.u32(elements.len() as u32);
                for el in elements {
                    self.encode_expr(el);
                }
            }
            ExprKind::MapLit { entries } => {
                self.tag(0xA6);
                self.u32(entries.len() as u32);
                for (k, v) in entries {
                    self.encode_expr(k);
                    self.encode_expr(v);
                }
            }
            ExprKind::Index { base, index } => {
                self.tag(0xA7);
                self.encode_expr(base);
                self.encode_expr(index);
            }
            ExprKind::Tuple(elements) => {
                self.tag(0xA8);
                self.u32(elements.len() as u32);
                for el in elements {
                    self.encode_expr(el);
                }
            }
        }
    }

}

fn item_key(item: &Item, syms: &Symbols) -> (u8, String) {
    match item {
        Item::Fn(f) => (4, syms.resolve(f.name).to_string()),
        Item::Struct(s) => (0, syms.resolve(s.name).to_string()),
        Item::Enum(e) => (1, syms.resolve(e.name).to_string()),
        Item::Trait(t) => (2, syms.resolve(t.name).to_string()),
        // Impls don't have a single name; canonical-sort them by self-ty path
        // form. Use a slightly heavier key that includes the trait reference
        // when present so two `impl Foo for X` and `impl Bar for X` don't
        // collapse to the same key.
        Item::Impl(i) => {
            let trait_part = match &i.trait_ref {
                Some(t) => format!("{:?}", t.kind),
                None => String::from("inherent"),
            };
            let ty_part = format!("{:?}", i.self_ty.kind);
            (3, format!("{}@{}", trait_part, ty_part))
        }
        Item::Import(_) | Item::FromImport(_) => (u8::MAX, String::new()),
        Item::TypeAlias(t) => (5, syms.resolve(t.name).to_string()),
    }
}

fn binop_tag(op: BinOp) -> u8 {
    match op {
        BinOp::Add => 1,
        BinOp::Sub => 2,
        BinOp::Mul => 3,
        BinOp::Div => 4,
        BinOp::Mod => 5,
        BinOp::Eq => 6,
        BinOp::Ne => 7,
        BinOp::Lt => 8,
        BinOp::Le => 9,
        BinOp::Gt => 10,
        BinOp::Ge => 11,
        BinOp::And => 12,
        BinOp::Or => 13,
        BinOp::BitAnd => 14,
        BinOp::BitOr => 15,
        BinOp::BitXor => 16,
        BinOp::Shl => 17,
        BinOp::Shr => 18,
    }
}
