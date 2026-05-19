//! Recursive descent parser with Pratt expression precedence.
//!
//! M0 supports: `fn` items, `let` statements, expression statements, blocks,
//! `if`, `while`, calls, identifiers, integer/float/bool/string/f-string
//! literals, binary ops (Pratt), unary `-`/`!`, and assignment. Top-level
//! non-item statements get gathered into a synthetic `fn main()`.

use crate::ast::*;
use crate::diag::Diagnostic;
use crate::interner::{SymbolId, Symbols};
use crate::span::{FileId, Span};
use crate::token::{Token, TokenKind};

pub struct Parser<'a> {
    toks: Vec<Token>,
    pos: usize,
    #[allow(dead_code)]
    file: FileId,
    syms: &'a mut Symbols,
    diags: Vec<Diagnostic>,
    next_node: u32,
}

pub struct ParseResult {
    pub module: Module,
    pub diags: Vec<Diagnostic>,
}

impl<'a> Parser<'a> {
    pub fn new(toks: Vec<Token>, file: FileId, syms: &'a mut Symbols) -> Self {
        Self { toks, pos: 0, file, syms, diags: Vec::new(), next_node: 0 }
    }

    fn alloc_id(&mut self) -> NodeId {
        let n = NodeId(self.next_node);
        self.next_node += 1;
        n
    }

    pub fn parse_module(mut self) -> ParseResult {
        let start_span = self.peek_span();
        let mut items: Vec<Item> = Vec::new();
        let mut top_stmts: Vec<Stmt> = Vec::new();

        while !self.is_eof() {
            // `pub` may prefix items (fn / struct) or top-level `let` bindings.
            // We look one token ahead to decide what's being declared. For
            // `import` / `from` items, `pub` is not accepted — re-exports
            // arrive in a follow-on milestone.
            let saw_pub = self.eat(&TokenKind::KwPub);
            let vis = Visibility { is_pub: saw_pub };

            if self.check(&TokenKind::KwFn) && self.is_fn_item_lookahead() {
                items.push(Item::Fn(self.parse_fn(vis)));
            } else if self.check(&TokenKind::KwStruct) {
                items.push(Item::Struct(self.parse_struct(vis)));
            } else if self.check(&TokenKind::KwEnum) {
                items.push(Item::Enum(self.parse_enum(vis)));
            } else if self.check(&TokenKind::KwTrait) {
                items.push(Item::Trait(self.parse_trait(vis)));
            } else if self.is_type_alias_lookahead() {
                items.push(Item::TypeAlias(self.parse_type_alias(vis)));
            } else if self.check(&TokenKind::KwImpl) {
                if saw_pub {
                    self.error("E0240", "`impl` blocks do not take `pub`", self.peek_span());
                }
                items.push(Item::Impl(self.parse_impl()));
            } else if self.check(&TokenKind::KwImport) {
                if saw_pub {
                    self.error(
                        "E0080",
                        "`pub import` is not yet supported; re-export with `pub use` arrives later",
                        self.peek_span(),
                    );
                }
                items.push(Item::Import(self.parse_import()));
            } else if self.check(&TokenKind::KwFrom) {
                if saw_pub {
                    self.error(
                        "E0080",
                        "`pub from ... import ...` is not yet supported",
                        self.peek_span(),
                    );
                }
                items.push(Item::FromImport(self.parse_from_import()));
            } else if self.check(&TokenKind::KwLet) {
                // `pub let X = ...;` is only meaningful at top level — fall
                // through to `parse_let` and stamp the visibility onto the
                // resulting Stmt::Let.
                let stmt = self.parse_let_with_vis(vis);
                top_stmts.push(stmt);
            } else {
                if saw_pub {
                    self.error(
                        "E0081",
                        "`pub` is only valid in front of fn / struct / let",
                        self.peek_span(),
                    );
                }
                let stmt = self.parse_stmt();
                top_stmts.push(stmt);
            }
        }

        let module_span = start_span.join(self.peek_span());
        let block_id = self.alloc_id();
        let top_level = Block {
            id: block_id,
            stmts: top_stmts,
            trailing: None,
            span: module_span,
        };

        let module = Module { items, top_level, span: module_span };
        ParseResult { module, diags: self.diags }
    }

    // ---- items -------------------------------------------------------------

    fn parse_fn(&mut self, vis: Visibility) -> FnDef {
        let start = self.peek_span();
        self.expect(&TokenKind::KwFn);
        let name = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
        let generics = self.parse_generics_opt();
        self.expect(&TokenKind::LParen);
        let mut params: Vec<Param> = Vec::new();
        let mut saw_default = false;
        while !self.check(&TokenKind::RParen) && !self.is_eof() {
            let p_start = self.peek_span();
            let pname = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
            self.expect(&TokenKind::Colon);
            let ty = self.parse_type();
            // Optional default value: `name: Type = EXPR`.
            let default = if self.eat(&TokenKind::Eq) {
                Some(Box::new(self.parse_expr()))
            } else {
                None
            };
            let p_span = p_start.join(self.prev_span());
            if default.is_some() {
                saw_default = true;
            } else if saw_default {
                self.error(
                    "E0083",
                    "parameter without a default cannot follow a defaulted parameter",
                    p_span,
                );
            }
            let id = self.alloc_id();
            params.push(Param { id, name: pname, ty, default, span: p_span });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen);

        let ret = if self.eat(&TokenKind::Arrow) { Some(self.parse_type()) } else { None };
        // `where` clause sits between the return type and the body.
        let generics = self.parse_where_clause_into(generics);
        let body = self.parse_block();
        let span = start.join(body.span);
        let id = self.alloc_id();
        FnDef { id, vis, name, generics, params, ret, body, span }
    }

    /// Parse `<'a, 'b: 'a, T, U: Trait + 'a>` — empty list if no `<`.
    fn parse_generics_opt(&mut self) -> Option<Generics> {
        if !self.check(&TokenKind::Lt) {
            return None;
        }
        let start = self.peek_span();
        self.expect(&TokenKind::Lt);
        let mut params: Vec<GenericParam> = Vec::new();
        while !self.check(&TokenKind::Gt) && !self.is_eof() {
            let p_start = self.peek_span();
            // Lifetime parameter `'a` (with optional `: 'b + 'c` bounds).
            if let TokenKind::Lifetime(name) = self.peek().kind {
                self.advance();
                let bounds = self.parse_lifetime_param_bounds();
                let span = p_start.join(self.prev_span());
                let id = self.alloc_id();
                params.push(GenericParam {
                    id,
                    kind: GenericParamKind::Lifetime,
                    name,
                    bounds,
                    span,
                });
            } else if let Some(name) = self.eat_ident() {
                // Type parameter with optional trait + lifetime bounds.
                let bounds = self.parse_type_param_bounds();
                let span = p_start.join(self.prev_span());
                let id = self.alloc_id();
                params.push(GenericParam {
                    id,
                    kind: GenericParamKind::Type,
                    name,
                    bounds,
                    span,
                });
            } else {
                self.error("E0230", "expected generic parameter", self.peek_span());
                self.advance();
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        // Consume the closing `>`; type-position `>>` was already split
        // upstream by `eat_gt_split`. Here we just expect a plain `>`.
        self.expect(&TokenKind::Gt);
        let span = start.join(self.prev_span());
        Some(Generics { params, where_clause: None, span })
    }

    fn parse_type_param_bounds(&mut self) -> Vec<TypeBound> {
        let mut out = Vec::new();
        if !self.eat(&TokenKind::Colon) {
            return out;
        }
        loop {
            if let TokenKind::Lifetime(lt) = self.peek().kind {
                self.advance();
                out.push(TypeBound::Lifetime(lt));
            } else {
                // Trait bound is a TypeRef path. Parse leniently: an ident
                // possibly followed by generic args.
                let t = self.parse_type();
                out.push(TypeBound::Trait(t));
            }
            if !self.eat(&TokenKind::Plus) {
                break;
            }
        }
        out
    }

    fn parse_lifetime_param_bounds(&mut self) -> Vec<TypeBound> {
        let mut out = Vec::new();
        if !self.eat(&TokenKind::Colon) {
            return out;
        }
        loop {
            if let TokenKind::Lifetime(lt) = self.peek().kind {
                self.advance();
                out.push(TypeBound::Lifetime(lt));
            } else {
                break;
            }
            if !self.eat(&TokenKind::Plus) {
                break;
            }
        }
        out
    }

    fn parse_where_clause_into(&mut self, generics: Option<Generics>) -> Option<Generics> {
        if !self.check(&TokenKind::KwWhere) {
            return generics;
        }
        let start = self.peek_span();
        self.expect(&TokenKind::KwWhere);
        let mut preds: Vec<WherePredicate> = Vec::new();
        while !self.check(&TokenKind::LBrace) && !self.is_eof() {
            let p_start = self.peek_span();
            if let TokenKind::Lifetime(lt) = self.peek().kind {
                self.advance();
                self.expect(&TokenKind::Colon);
                let mut bounds: Vec<SymbolId> = Vec::new();
                loop {
                    if let TokenKind::Lifetime(b) = self.peek().kind {
                        self.advance();
                        bounds.push(b);
                    } else {
                        break;
                    }
                    if !self.eat(&TokenKind::Plus) {
                        break;
                    }
                }
                let span = p_start.join(self.prev_span());
                preds.push(WherePredicate::Lifetime { lt, bounds, span });
            } else {
                let bounded = self.parse_type();
                self.expect(&TokenKind::Colon);
                let mut bounds = Vec::new();
                loop {
                    if let TokenKind::Lifetime(lt) = self.peek().kind {
                        self.advance();
                        bounds.push(TypeBound::Lifetime(lt));
                    } else {
                        bounds.push(TypeBound::Trait(self.parse_type()));
                    }
                    if !self.eat(&TokenKind::Plus) {
                        break;
                    }
                }
                let span = p_start.join(self.prev_span());
                preds.push(WherePredicate::TypeBound { bounded, bounds, span });
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let span = start.join(self.prev_span());
        let mut g = generics.unwrap_or_else(|| Generics::empty(span));
        g.where_clause = Some(WhereClause { predicates: preds, span });
        Some(g)
    }

    fn parse_struct(&mut self, vis: Visibility) -> StructDef {
        let start = self.peek_span();
        self.expect(&TokenKind::KwStruct);
        let name = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
        let generics = self.parse_generics_opt();
        // Where clause sits before `{`/`(`/`;`.
        let generics = self.parse_where_clause_into(generics);
        // Three shapes:
        //   struct Foo { a: T, b: U }   — record
        //   struct Pair(T, U);          — tuple
        //   struct Marker;              — unit
        let shape = if self.eat(&TokenKind::LBrace) {
            let mut fields: Vec<FieldDef> = Vec::new();
            while !self.check(&TokenKind::RBrace) && !self.is_eof() {
                let f_start = self.peek_span();
                let field_vis = Visibility { is_pub: self.eat(&TokenKind::KwPub) };
                let fname = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
                self.expect(&TokenKind::Colon);
                let ty = self.parse_type();
                let span = f_start.join(self.prev_span());
                let id = self.alloc_id();
                fields.push(FieldDef { id, vis: field_vis, name: fname, ty, span });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RBrace);
            StructShape::Record(fields)
        } else if self.eat(&TokenKind::LParen) {
            let mut tup: Vec<TupleField> = Vec::new();
            while !self.check(&TokenKind::RParen) && !self.is_eof() {
                let f_start = self.peek_span();
                let field_vis = Visibility { is_pub: self.eat(&TokenKind::KwPub) };
                let ty = self.parse_type();
                let span = f_start.join(self.prev_span());
                let id = self.alloc_id();
                tup.push(TupleField { id, vis: field_vis, ty, span });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen);
            self.expect(&TokenKind::Semi);
            StructShape::Tuple(tup)
        } else {
            self.expect(&TokenKind::Semi);
            StructShape::Unit
        };
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        StructDef { id, vis, name, generics, shape, span }
    }

    fn parse_trait(&mut self, vis: Visibility) -> TraitDef {
        let start = self.peek_span();
        self.expect(&TokenKind::KwTrait);
        let name = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
        let generics = self.parse_generics_opt();
        // `: Super + Super2` — optional supertrait list.
        let mut super_traits: Vec<TypeRef> = Vec::new();
        if self.eat(&TokenKind::Colon) {
            loop {
                super_traits.push(self.parse_type());
                if !self.eat(&TokenKind::Plus) {
                    break;
                }
            }
        }
        let generics = self.parse_where_clause_into(generics);
        self.expect(&TokenKind::LBrace);
        let mut items: Vec<TraitItem> = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.is_eof() {
            // Trait item: `fn …` or `type Name [: Bound + …];`.
            let item_start = self.peek_span();
            // Associated type declaration.
            if self.check(&TokenKind::KwLet) {
                // No special handling — fall through to error below.
            }
            if let TokenKind::Ident(maybe_ident) = self.peek().kind {
                if self.syms.resolve(maybe_ident) == "type" {
                    self.advance();
                    let tname = self
                        .expect_ident()
                        .unwrap_or_else(|| self.syms.intern("<error>"));
                    let tgenerics = self.parse_generics_opt();
                    let bounds = self.parse_type_param_bounds();
                    let tgenerics = self.parse_where_clause_into(tgenerics);
                    self.expect(&TokenKind::Semi);
                    let span = item_start.join(self.prev_span());
                    let id = self.alloc_id();
                    items.push(TraitItem::Type {
                        id,
                        name: tname,
                        generics: tgenerics,
                        bounds,
                        span,
                    });
                    continue;
                }
            }
            self.expect(&TokenKind::KwFn);
            let mname = self
                .expect_ident()
                .unwrap_or_else(|| self.syms.intern("<error>"));
            let mgenerics = self.parse_generics_opt();
            self.expect(&TokenKind::LParen);
            let mut params = self.parse_method_params();
            self.expect(&TokenKind::RParen);
            let ret = if self.eat(&TokenKind::Arrow) {
                Some(self.parse_type())
            } else {
                None
            };
            let mgenerics = self.parse_where_clause_into(mgenerics);
            if self.eat(&TokenKind::Semi) {
                let span = item_start.join(self.prev_span());
                let id = self.alloc_id();
                items.push(TraitItem::MethodSig(FnSig {
                    id,
                    name: mname,
                    generics: mgenerics,
                    params: std::mem::take(&mut params),
                    ret,
                    span,
                }));
            } else {
                let body = self.parse_block();
                let span = item_start.join(body.span);
                let id = self.alloc_id();
                items.push(TraitItem::Method(FnDef {
                    id,
                    vis: Visibility::default(),
                    name: mname,
                    generics: mgenerics,
                    params,
                    ret,
                    body,
                    span,
                }));
            }
        }
        self.expect(&TokenKind::RBrace);
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        TraitDef { id, vis, name, generics, super_traits, items, span }
    }

    fn parse_impl(&mut self) -> ImplBlock {
        let start = self.peek_span();
        self.expect(&TokenKind::KwImpl);
        let generics = self.parse_generics_opt();
        // We parse one TypeRef; if `for` follows, that was the trait being
        // implemented and the *next* TypeRef is the self type. Otherwise the
        // first parse is the self type and this is an inherent impl.
        let first = self.parse_type();
        let (trait_ref, self_ty) = if self.eat(&TokenKind::KwFor) {
            let self_ty = self.parse_type();
            (Some(first), self_ty)
        } else {
            (None, first)
        };
        let generics = self.parse_where_clause_into(generics);
        self.expect(&TokenKind::LBrace);
        let mut items: Vec<ImplItem> = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.is_eof() {
            let m_start = self.peek_span();
            // Associated-type binding: `type Item = Concrete;`.
            if let TokenKind::Ident(maybe_ident) = self.peek().kind {
                if self.syms.resolve(maybe_ident) == "type" {
                    self.advance();
                    let tname = self
                        .expect_ident()
                        .unwrap_or_else(|| self.syms.intern("<error>"));
                    let tgenerics = self.parse_generics_opt();
                    self.expect(&TokenKind::Eq);
                    let ty = self.parse_type();
                    self.expect(&TokenKind::Semi);
                    let span = m_start.join(self.prev_span());
                    let id = self.alloc_id();
                    items.push(ImplItem::AssocType {
                        id,
                        name: tname,
                        generics: tgenerics,
                        ty,
                        span,
                    });
                    continue;
                }
            }
            let mvis = if self.eat(&TokenKind::KwPub) {
                Visibility { is_pub: true }
            } else {
                Visibility::default()
            };
            self.expect(&TokenKind::KwFn);
            let mname = self
                .expect_ident()
                .unwrap_or_else(|| self.syms.intern("<error>"));
            let mgenerics = self.parse_generics_opt();
            self.expect(&TokenKind::LParen);
            let params = self.parse_method_params();
            self.expect(&TokenKind::RParen);
            let ret = if self.eat(&TokenKind::Arrow) {
                Some(self.parse_type())
            } else {
                None
            };
            let mgenerics = self.parse_where_clause_into(mgenerics);
            let body = self.parse_block();
            let span = m_start.join(body.span);
            let id = self.alloc_id();
            items.push(ImplItem::Fn(FnDef {
                id,
                vis: mvis,
                name: mname,
                generics: mgenerics,
                params,
                ret,
                body,
                span,
            }));
        }
        self.expect(&TokenKind::RBrace);
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        ImplBlock { id, generics, trait_ref, self_ty, items, span }
    }

    /// Parse the parameter list of a trait method / impl method. Differs
    /// from a free-fn parameter list only by accepting `self`, `&self`,
    /// `&mut self` as the first parameter — synthesized into a `Param`
    /// whose type is `Self` / `&Self` / `&mut Self`.
    fn parse_method_params(&mut self) -> Vec<Param> {
        let mut out: Vec<Param> = Vec::new();
        if self.check(&TokenKind::RParen) {
            return out;
        }
        // First param may be the self receiver.
        let p_start = self.peek_span();
        let self_recv = self.try_parse_self_receiver(p_start);
        let mut first_consumed = false;
        if let Some(p) = self_recv {
            out.push(p);
            first_consumed = true;
            if !self.eat(&TokenKind::Comma) {
                return out;
            }
        }
        if !first_consumed && self.check(&TokenKind::RParen) {
            return out;
        }
        let mut saw_default = false;
        loop {
            let pp_start = self.peek_span();
            let name = self
                .expect_ident()
                .unwrap_or_else(|| self.syms.intern("<error>"));
            self.expect(&TokenKind::Colon);
            let ty = self.parse_type();
            // Optional default value: `name: Type = EXPR`.
            let default = if self.eat(&TokenKind::Eq) {
                Some(Box::new(self.parse_expr()))
            } else {
                None
            };
            let span = pp_start.join(self.prev_span());
            if default.is_some() {
                saw_default = true;
            } else if saw_default {
                self.error(
                    "E0083",
                    "parameter without a default cannot follow a defaulted parameter",
                    span,
                );
            }
            let id = self.alloc_id();
            out.push(Param { id, name, ty, default, span });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        out
    }

    fn try_parse_self_receiver(&mut self, start: Span) -> Option<Param> {
        let self_name = self.syms.intern("self");
        // `self`
        if self.check(&TokenKind::KwSelf) {
            self.advance();
            let ty_id = self.alloc_id();
            let id = self.alloc_id();
            return Some(Param {
                id,
                name: self_name,
                ty: TypeRef { id: ty_id, kind: TypeKind::SelfTy, span: start },
                default: None,
                span: start.join(self.prev_span()),
            });
        }
        // `&self` / `&mut self` / `&'a self` / `&'a mut self`
        if self.check(&TokenKind::Amp) {
            // Peek ahead far enough to decide if this is a self receiver.
            // We accept: `& [lifetime] [mut] self`. Otherwise treat as a
            // normal param.
            let mut probe = self.pos + 1;
            if matches!(self.toks.get(probe).map(|t| t.kind), Some(TokenKind::Lifetime(_))) {
                probe += 1;
            }
            if matches!(self.toks.get(probe).map(|t| t.kind), Some(TokenKind::KwMut)) {
                probe += 1;
            }
            if matches!(self.toks.get(probe).map(|t| t.kind), Some(TokenKind::KwSelf)) {
                self.advance(); // `&`
                let lifetime = if let TokenKind::Lifetime(lt) = self.peek().kind {
                    self.advance();
                    Some(lt)
                } else {
                    None
                };
                let mutable = self.eat(&TokenKind::KwMut);
                self.expect(&TokenKind::KwSelf);
                let inner_id = self.alloc_id();
                let inner = TypeRef { id: inner_id, kind: TypeKind::SelfTy, span: start };
                let ty_id = self.alloc_id();
                let kind = if mutable {
                    TypeKind::RefMut { lifetime, inner: Box::new(inner) }
                } else {
                    TypeKind::Ref { lifetime, inner: Box::new(inner) }
                };
                let id = self.alloc_id();
                return Some(Param {
                    id,
                    name: self_name,
                    ty: TypeRef { id: ty_id, kind, span: start.join(self.prev_span()) },
                    default: None,
                    span: start.join(self.prev_span()),
                });
            }
        }
        None
    }

    fn parse_enum(&mut self, vis: Visibility) -> EnumDef {
        let start = self.peek_span();
        self.expect(&TokenKind::KwEnum);
        let name = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
        let generics = self.parse_generics_opt();
        let generics = self.parse_where_clause_into(generics);
        self.expect(&TokenKind::LBrace);
        let mut variants: Vec<EnumVariant> = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.is_eof() {
            let v_start = self.peek_span();
            let v_name = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
            let shape = if self.eat(&TokenKind::LParen) {
                let mut fs: Vec<TupleField> = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.is_eof() {
                    let f_start = self.peek_span();
                    let ty = self.parse_type();
                    let span = f_start.join(self.prev_span());
                    let id = self.alloc_id();
                    fs.push(TupleField { id, vis: Visibility::default(), ty, span });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen);
                VariantShape::Tuple(fs)
            } else if self.eat(&TokenKind::LBrace) {
                let mut fs: Vec<FieldDef> = Vec::new();
                while !self.check(&TokenKind::RBrace) && !self.is_eof() {
                    let f_start = self.peek_span();
                    let fname = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
                    self.expect(&TokenKind::Colon);
                    let ty = self.parse_type();
                    let span = f_start.join(self.prev_span());
                    let id = self.alloc_id();
                    fs.push(FieldDef { id, vis: Visibility::default(), name: fname, ty, span });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RBrace);
                VariantShape::Record(fs)
            } else {
                VariantShape::Unit
            };
            let span = v_start.join(self.prev_span());
            let id = self.alloc_id();
            variants.push(EnumVariant { id, name: v_name, shape, span });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RBrace);
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        EnumDef { id, vis, name, generics, variants, span }
    }

    // ---- import / from-import ---------------------------------------------

    /// Parse `import .foo[.bar] [as alias]` or `import foo[.bar] [as alias]`.
    fn parse_import(&mut self) -> ImportItem {
        let start = self.peek_span();
        self.expect(&TokenKind::KwImport);
        let path = self.parse_import_path();
        let alias = if self.eat(&TokenKind::KwAs) {
            self.expect_ident()
        } else {
            None
        };
        // `;` is optional after import items (matches expression_statement).
        let _ = self.eat(&TokenKind::Semi);
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        ImportItem { id, path, alias, span }
    }

    /// Parse one of:
    ///   `from .foo import { a, b as bb };`
    ///   `from .foo import { a, b } as group;`
    ///   `from .foo import *;`
    fn parse_from_import(&mut self) -> FromImportItem {
        let start = self.peek_span();
        self.expect(&TokenKind::KwFrom);
        let from = self.parse_import_path();
        self.expect(&TokenKind::KwImport);

        let kind = if self.eat(&TokenKind::Star) {
            FromImportKind::Wildcard
        } else if self.eat(&TokenKind::LBrace) {
            let mut items: Vec<ImportedName> = Vec::new();
            while !self.check(&TokenKind::RBrace) && !self.is_eof() {
                let item_start = self.peek_span();
                let name = match self.expect_ident() {
                    Some(s) => s,
                    None => break,
                };
                let alias = if self.eat(&TokenKind::KwAs) {
                    self.expect_ident()
                } else {
                    None
                };
                let span = item_start.join(self.prev_span());
                let id = self.alloc_id();
                items.push(ImportedName { id, name, alias, span });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RBrace);
            if self.eat(&TokenKind::KwAs) {
                match self.expect_ident() {
                    Some(alias) => FromImportKind::Group { items, alias },
                    None => FromImportKind::Items(items),
                }
            } else {
                FromImportKind::Items(items)
            }
        } else {
            self.error(
                "E0083",
                "expected `{ name, ... }` or `*` after `import`",
                self.peek_span(),
            );
            FromImportKind::Items(Vec::new())
        };
        self.expect(&TokenKind::Semi);
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        FromImportItem { id, from, kind, span }
    }

    /// Parse the segment list of an import path, with a leading `.` flagging
    /// it as relative.
    fn parse_import_path(&mut self) -> ImportPath {
        let start = self.peek_span();
        let kind = if self.eat(&TokenKind::Dot) {
            ImportPathKind::Relative
        } else {
            ImportPathKind::Bare
        };
        let mut segments: Vec<SymbolId> = Vec::new();
        loop {
            match self.expect_ident() {
                Some(s) => segments.push(s),
                None => break,
            }
            if !self.eat(&TokenKind::Dot) {
                break;
            }
        }
        if segments.is_empty() {
            self.error("E0082", "import path must have at least one segment", start);
        }
        let span = start.join(self.prev_span());
        ImportPath { kind, segments, span }
    }

    /// Parse a `let` statement with an explicit visibility decoration. Falls
    /// through to the normal `let` path otherwise.
    fn parse_let_with_vis(&mut self, vis: Visibility) -> Stmt {
        // Reuse parse_let then patch the visibility in.
        let stmt = self.parse_let();
        match stmt {
            Stmt { id, kind: StmtKind::Let { name, mutable, ty, value, .. }, span } => Stmt {
                id,
                kind: StmtKind::Let { vis, name, mutable, ty, value },
                span,
            },
            other => other, // parse_let only produces Let; defensive
        }
    }

    fn parse_type(&mut self) -> TypeRef {
        let start = self.peek_span();
        let id = self.alloc_id();
        // `&'a T` / `&'a mut T` / `&T` / `&mut T`.
        if self.check(&TokenKind::Amp) {
            self.advance();
            // Optional lifetime annotation: `&'a T`.
            let lifetime = if let TokenKind::Lifetime(lt) = self.peek().kind {
                self.advance();
                Some(lt)
            } else {
                None
            };
            let mutable = self.eat(&TokenKind::KwMut);
            let inner = self.parse_type();
            let span = start.join(self.prev_span());
            let kind = if mutable {
                TypeKind::RefMut { lifetime, inner: Box::new(inner) }
            } else {
                TypeKind::Ref { lifetime, inner: Box::new(inner) }
            };
            return TypeRef { id, kind, span };
        }
        // `[T]` slice / `[T; N]` fixed-size array type sugar.
        if self.check(&TokenKind::LBracket) {
            self.advance();
            let elem = self.parse_type();
            let kind = if self.eat(&TokenKind::Semi) {
                let len = self.parse_expr();
                TypeKind::Array { elem: Box::new(elem), len: Box::new(len) }
            } else {
                TypeKind::Slice(Box::new(elem))
            };
            self.expect(&TokenKind::RBracket);
            let span = start.join(self.prev_span());
            return TypeRef { id, kind, span };
        }
        // `(T1, T2, ...)` tuple type / `()` unit type.
        if self.check(&TokenKind::LParen) {
            self.advance();
            let mut elems: Vec<TypeRef> = Vec::new();
            while !self.check(&TokenKind::RParen) && !self.is_eof() {
                elems.push(self.parse_type());
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen);
            let span = start.join(self.prev_span());
            // `(T)` with no comma is plain grouping; `()` and `(T, ...)`
            // are tuples.
            if elems.len() == 1 {
                return elems.into_iter().next().unwrap();
            }
            return TypeRef { id, kind: TypeKind::Tuple(elems), span };
        }
        // `fn(T1, T2) -> R` — function-pointer type.
        if self.check(&TokenKind::KwFn) {
            self.advance();
            self.expect(&TokenKind::LParen);
            let mut params: Vec<TypeRef> = Vec::new();
            while !self.check(&TokenKind::RParen) && !self.is_eof() {
                params.push(self.parse_type());
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen);
            let ret = if self.eat(&TokenKind::Arrow) {
                Some(Box::new(self.parse_type()))
            } else {
                None
            };
            let span = start.join(self.prev_span());
            return TypeRef { id, kind: TypeKind::Fn { params, ret }, span };
        }
        // `Self` — the impl-context self type. May be followed by
        // `.Name` for associated-type projection.
        if self.check(&TokenKind::KwSelfTy) {
            self.advance();
            let mut tref = TypeRef {
                id,
                kind: TypeKind::SelfTy,
                span: start.join(self.prev_span()),
            };
            while self.eat(&TokenKind::Dot) {
                let assoc = self
                    .expect_ident()
                    .unwrap_or_else(|| self.syms.intern("<error>"));
                let assoc_args = if self.check(&TokenKind::Lt) {
                    self.parse_generic_args_type_pos()
                } else {
                    Vec::new()
                };
                let new_id = self.alloc_id();
                let span = start.join(self.prev_span());
                tref = TypeRef {
                    id: new_id,
                    kind: TypeKind::AssocPath {
                        base: Box::new(tref),
                        name: assoc,
                        args: assoc_args,
                    },
                    span,
                };
            }
            return tref;
        }
        // Bare identifier types, optionally with generic args `Vec<T>`,
        // optionally followed by `.AssocName[<args>]` projections.
        if let Some(name) = self.eat_ident() {
            let args = if self.check(&TokenKind::Lt) {
                self.parse_generic_args_type_pos()
            } else {
                Vec::new()
            };
            let span = start.join(self.prev_span());
            let mut tref = TypeRef { id, kind: TypeKind::Path { name, args }, span };
            while self.eat(&TokenKind::Dot) {
                let assoc = self
                    .expect_ident()
                    .unwrap_or_else(|| self.syms.intern("<error>"));
                let assoc_args = if self.check(&TokenKind::Lt) {
                    self.parse_generic_args_type_pos()
                } else {
                    Vec::new()
                };
                let new_id = self.alloc_id();
                let span = start.join(self.prev_span());
                tref = TypeRef {
                    id: new_id,
                    kind: TypeKind::AssocPath {
                        base: Box::new(tref),
                        name: assoc,
                        args: assoc_args,
                    },
                    span,
                };
            }
            return tref;
        }
        self.error("E0030", "expected type", start);
        TypeRef { id, kind: TypeKind::Infer, span: start }
    }

    /// Parse the `< args >` portion of a type-position path. Caller has
    /// already verified `peek == Lt`. Handles the `>>` split for nested
    /// generics by consuming one `>` worth of token per call.
    fn parse_generic_args_type_pos(&mut self) -> Vec<GenericArg> {
        self.expect(&TokenKind::Lt);
        let mut args: Vec<GenericArg> = Vec::new();
        while !self.is_eof() {
            if self.check(&TokenKind::Gt) {
                self.advance();
                return args;
            }
            if let TokenKind::Lifetime(lt) = self.peek().kind {
                self.advance();
                args.push(GenericArg::Lifetime(lt));
            } else {
                args.push(GenericArg::Type(self.parse_type()));
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::Gt);
        args
    }

    // ---- statements --------------------------------------------------------

    fn parse_block(&mut self) -> Block {
        let start = self.peek_span();
        self.expect(&TokenKind::LBrace);
        let mut stmts: Vec<Stmt> = Vec::new();
        let mut trailing: Option<Box<Expr>> = None;
        while !self.check(&TokenKind::RBrace) && !self.is_eof() {
            // `let` is always a Stmt with a required `;`.
            if self.check(&TokenKind::KwLet) {
                let stmt = self.parse_let();
                stmts.push(stmt);
                continue;
            }
            // Otherwise parse an expression. Rust-style block grammar:
            //   * `expr;`         → Stmt::Semi (value discarded)
            //   * `expr` then `}` → block's tail expression
            //   * `expr` (no `;`, not last) → only legal if `expr` ends in
            //     `}` itself (block-form expression). Otherwise we emit
            //     E0072 ("missing `;`").
            let expr = self.parse_expr();
            let span = expr.span;
            let id = self.alloc_id();
            if self.eat(&TokenKind::Semi) {
                stmts.push(Stmt { id, kind: StmtKind::Semi(expr), span });
            } else if self.check(&TokenKind::RBrace) {
                trailing = Some(Box::new(expr));
            } else if is_block_form(&expr) {
                stmts.push(Stmt { id, kind: StmtKind::Expr(expr), span });
            } else {
                self.error("E0072", "expected `;` after expression statement", self.peek_span());
                stmts.push(Stmt { id, kind: StmtKind::Expr(expr), span });
            }
        }
        let end = self.peek_span();
        self.expect(&TokenKind::RBrace);
        let id = self.alloc_id();
        Block { id, stmts, trailing, span: start.join(end) }
    }

    fn parse_stmt(&mut self) -> Stmt {
        if self.check(&TokenKind::KwLet) {
            return self.parse_let();
        }
        let expr = self.parse_expr();
        let span = expr.span;
        let id = self.alloc_id();
        if self.eat(&TokenKind::Semi) {
            Stmt { id, kind: StmtKind::Semi(expr), span }
        } else if is_block_form(&expr) || self.is_eof() {
            // Block-form expressions can stand alone at the top level
            // without `;` (Rust-style). EOF after a bare expression is
            // also accepted so single-line scripts don't need a trailing
            // semicolon. Anything else demands a `;`.
            Stmt { id, kind: StmtKind::Expr(expr), span }
        } else {
            self.error("E0072", "expected `;` after expression statement", self.peek_span());
            Stmt { id, kind: StmtKind::Expr(expr), span }
        }
    }

    fn parse_let(&mut self) -> Stmt {
        let start = self.peek_span();
        // Decide the parse strategy *before* consuming `let`, since the
        // simple-vs-pattern heuristic peeks ahead from the `let` token.
        let simple = self.looks_like_simple_let_binding();
        self.expect(&TokenKind::KwLet);
        // `let mut name = …` and `let name = …` keep the legacy fast path:
        // a simple identifier binding with no refutable structure. Anything
        // more interesting falls into the pattern path which produces either
        // `Let` (when the pattern is a bare binding) or `LetElse` (when the
        // statement ends in `else { … }`).
        if simple {
            let mutable = self.eat(&TokenKind::KwMut);
            let name = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
            let ty = if self.eat(&TokenKind::Colon) { Some(self.parse_type()) } else { None };
            self.expect(&TokenKind::Eq);
            let value = self.parse_expr();
            // `let name = … else { … };` — refutable binding even though the
            // pattern is a bare ident. Treat it as a LetElse with a single
            // binding pattern.
            if self.check(&TokenKind::KwElse) {
                self.advance();
                let diverging = self.parse_block();
                let span = start.join(diverging.span);
                let _ = self.eat(&TokenKind::Semi);
                let id = self.alloc_id();
                let pat_id = self.alloc_id();
                let pat = Pattern {
                    id: pat_id,
                    kind: PatternKind::Binding { mutable, name },
                    span: start,
                };
                return Stmt {
                    id,
                    kind: StmtKind::LetElse { pat, ty, value, diverging },
                    span,
                };
            }
            let span = start.join(value.span);
            self.expect(&TokenKind::Semi);
            let id = self.alloc_id();
            return Stmt {
                id,
                kind: StmtKind::Let { vis: Visibility::default(), name, mutable, ty, value },
                span,
            };
        }
        // Refutable / structural pattern path: `let Pattern [: T] = expr [else {…}];`.
        let pat = self.parse_pattern();
        let ty = if self.eat(&TokenKind::Colon) { Some(self.parse_type()) } else { None };
        self.expect(&TokenKind::Eq);
        let value = self.parse_expr();
        if self.check(&TokenKind::KwElse) {
            self.advance();
            let diverging = self.parse_block();
            let span = start.join(diverging.span);
            let _ = self.eat(&TokenKind::Semi);
            let id = self.alloc_id();
            return Stmt {
                id,
                kind: StmtKind::LetElse { pat, ty, value, diverging },
                span,
            };
        }
        // Irrefutable structural patterns without `else` lower into a
        // LetElse with a fall-through diverging block — but we don't have
        // panic-as-expression syntax in the AST. Use a synthetic
        // `panic("refutable let")` call.
        let panic_sym = self.syms.intern("panic");
        let msg_sym = self.syms.intern("refutable let without `else`");
        let call_id = self.alloc_id();
        let callee_id = self.alloc_id();
        let arg_id = self.alloc_id();
        let panic_call = Expr {
            id: call_id,
            kind: ExprKind::Call {
                callee: Box::new(Expr {
                    id: callee_id,
                    kind: ExprKind::Path(panic_sym),
                    span: start,
                }),
                args: vec![Arg {
                    id: self.alloc_id(),
                    name: None,
                    value: Expr {
                        id: arg_id,
                        kind: ExprKind::Str(msg_sym),
                        span: start,
                    },
                    span: start,
                }],
            },
            span: start,
        };
        let semi_id = self.alloc_id();
        let block_id = self.alloc_id();
        let diverging = Block {
            id: block_id,
            stmts: vec![Stmt {
                id: semi_id,
                kind: StmtKind::Semi(panic_call),
                span: start,
            }],
            trailing: None,
            span: start,
        };
        let span = start.join(value.span);
        self.expect(&TokenKind::Semi);
        let id = self.alloc_id();
        Stmt {
            id,
            kind: StmtKind::LetElse { pat, ty, value, diverging },
            span,
        }
    }

    /// Quick lookahead: does this `let` introduce a simple `mut? IDENT` binding?
    /// We don't yet have access to the full pattern grammar at the binding
    /// site so we peek tokens directly. Caller has already verified `KwLet`.
    fn looks_like_simple_let_binding(&self) -> bool {
        // Cursor is on `KwLet`. After it expect optional `mut`, then `IDENT`,
        // then `Colon` / `Eq`. Anything else (e.g. constructor pattern,
        // tuple pattern, literal pattern) goes through the pattern parser.
        let mut i = self.pos + 1;
        if i >= self.toks.len() {
            return false;
        }
        if matches!(self.toks[i].kind, TokenKind::KwMut) {
            i += 1;
        }
        if i >= self.toks.len() {
            return false;
        }
        if !matches!(self.toks[i].kind, TokenKind::Ident(_)) {
            return false;
        }
        i += 1;
        if i >= self.toks.len() {
            return false;
        }
        // After the ident: a `:` (type annotation) or `=` (value) means this
        // is a plain binding. `(`, `{`, `::`, or `|` mean we're looking at a
        // pattern with structure.
        matches!(self.toks[i].kind, TokenKind::Colon | TokenKind::Eq)
    }

    // ---- patterns ----------------------------------------------------------

    fn parse_pattern(&mut self) -> Pattern {
        // Or-patterns are written infix with `|`. We collect a left-most
        // alternative first, then chain.
        let first = self.parse_pattern_no_or();
        if !self.check(&TokenKind::Pipe) {
            return first;
        }
        let mut alts = vec![first];
        while self.eat(&TokenKind::Pipe) {
            alts.push(self.parse_pattern_no_or());
        }
        let span = alts.first().map(|p| p.span).unwrap_or_else(|| self.peek_span());
        let last_span = alts.last().map(|p| p.span).unwrap_or(span);
        let id = self.alloc_id();
        Pattern { id, kind: PatternKind::Or(alts), span: span.join(last_span) }
    }

    fn parse_pattern_no_or(&mut self) -> Pattern {
        let start = self.peek_span();
        // Literal patterns: int, bool, char, string. Negative integers like
        // `match n { -1 => ... }` come through too — we handle a leading `-`
        // by composing it onto the next Int literal.
        if self.check(&TokenKind::Minus) {
            self.advance();
            if let TokenKind::Int(v) = self.peek().kind {
                self.advance();
                let span = start.join(self.prev_span());
                let id = self.alloc_id();
                return Pattern {
                    id,
                    kind: PatternKind::Literal(LiteralPat::Int(-v)),
                    span,
                };
            }
            self.error("E0207", "expected integer literal after `-` in pattern", start);
        }
        match self.peek().kind {
            TokenKind::Int(v) => {
                self.advance();
                let id = self.alloc_id();
                Pattern { id, kind: PatternKind::Literal(LiteralPat::Int(v)), span: start }
            }
            TokenKind::KwTrue => {
                self.advance();
                let id = self.alloc_id();
                Pattern { id, kind: PatternKind::Literal(LiteralPat::Bool(true)), span: start }
            }
            TokenKind::KwFalse => {
                self.advance();
                let id = self.alloc_id();
                Pattern { id, kind: PatternKind::Literal(LiteralPat::Bool(false)), span: start }
            }
            TokenKind::Char(c) => {
                self.advance();
                let id = self.alloc_id();
                Pattern { id, kind: PatternKind::Literal(LiteralPat::Char(c)), span: start }
            }
            TokenKind::Str(sym) => {
                self.advance();
                let id = self.alloc_id();
                Pattern { id, kind: PatternKind::Literal(LiteralPat::Str(sym)), span: start }
            }
            TokenKind::LParen => {
                self.advance();
                let mut items: Vec<Pattern> = Vec::new();
                while !self.check(&TokenKind::RParen) && !self.is_eof() {
                    items.push(self.parse_pattern());
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen);
                let span = start.join(self.prev_span());
                let id = self.alloc_id();
                Pattern { id, kind: PatternKind::Tuple(items), span }
            }
            TokenKind::LBracket => {
                // List pattern: `[p, p]` / `[head, ..tail]` / `[a, .., z]`.
                self.advance();
                let mut before: Vec<Pattern> = Vec::new();
                let mut after: Vec<Pattern> = Vec::new();
                let mut rest: Option<Option<SymbolId>> = None;
                while !self.check(&TokenKind::RBracket) && !self.is_eof() {
                    if self.check(&TokenKind::DotDot) {
                        self.advance();
                        let name = if let TokenKind::Ident(s) = self.peek().kind {
                            self.advance();
                            Some(s)
                        } else {
                            None
                        };
                        rest = Some(name);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                        continue;
                    }
                    let p = self.parse_pattern();
                    if rest.is_none() {
                        before.push(p);
                    } else {
                        after.push(p);
                    }
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RBracket);
                let span = start.join(self.prev_span());
                let id = self.alloc_id();
                Pattern {
                    id,
                    kind: PatternKind::List { before, rest, after },
                    span,
                }
            }
            TokenKind::LBrace => {
                // Map pattern: `{LIT: pat, ...}`. Keys must be literals.
                self.advance();
                let mut entries: Vec<(LiteralPat, Pattern)> = Vec::new();
                while !self.check(&TokenKind::RBrace) && !self.is_eof() {
                    let key_pat = self.parse_pattern_no_or();
                    let key = match key_pat.kind {
                        PatternKind::Literal(l) => l,
                        _ => {
                            self.error(
                                "E0208",
                                "map pattern keys must be literals",
                                key_pat.span,
                            );
                            LiteralPat::Int(0)
                        }
                    };
                    self.expect(&TokenKind::Colon);
                    let val = self.parse_pattern();
                    entries.push((key, val));
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RBrace);
                let span = start.join(self.prev_span());
                let id = self.alloc_id();
                Pattern { id, kind: PatternKind::Map(entries), span }
            }
            TokenKind::Ident(_) | TokenKind::KwMut => {
                // `mut` here marks a binding mutable; otherwise this is a path
                // or a binding depending on what follows.
                let mutable = self.eat(&TokenKind::KwMut);
                let first = match self.expect_ident() {
                    Some(s) => s,
                    None => return Pattern {
                        id: self.alloc_id(),
                        kind: PatternKind::Wildcard,
                        span: start,
                    },
                };
                // Multi-segment path via `.` — `EnumName.Variant`. We
                // still accept the bare-variant form (`Some(x)`) as the
                // single-segment case.
                let mut segments = vec![first];
                while self.check(&TokenKind::Dot) {
                    // Only consume `.` if followed by an identifier — a
                    // numeric literal would indicate a tuple field access,
                    // which doesn't make sense in pattern position.
                    if !matches!(
                        self.toks.get(self.pos + 1).map(|t| t.kind),
                        Some(TokenKind::Ident(_))
                    ) {
                        break;
                    }
                    self.advance(); // `.`
                    if let Some(s) = self.expect_ident() {
                        segments.push(s);
                    } else {
                        break;
                    }
                }
                // Constructor forms.
                if self.eat(&TokenKind::LParen) {
                    let mut subpats: Vec<Pattern> = Vec::new();
                    while !self.check(&TokenKind::RParen) && !self.is_eof() {
                        subpats.push(self.parse_pattern());
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen);
                    let span = start.join(self.prev_span());
                    let id = self.alloc_id();
                    return Pattern {
                        id,
                        kind: PatternKind::TupleStruct { path: segments, subpats },
                        span,
                    };
                }
                if self.eat(&TokenKind::LBrace) {
                    let mut fields: Vec<FieldPat> = Vec::new();
                    let mut rest = false;
                    while !self.check(&TokenKind::RBrace) && !self.is_eof() {
                        if self.eat(&TokenKind::DotDot) {
                            rest = true;
                            break;
                        }
                        let f_start = self.peek_span();
                        let fname = match self.expect_ident() {
                            Some(s) => s,
                            None => break,
                        };
                        let pat = if self.eat(&TokenKind::Colon) {
                            Some(self.parse_pattern())
                        } else {
                            None
                        };
                        let id = self.alloc_id();
                        fields.push(FieldPat {
                            id,
                            name: fname,
                            pat,
                            span: f_start.join(self.prev_span()),
                        });
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RBrace);
                    let span = start.join(self.prev_span());
                    let id = self.alloc_id();
                    return Pattern {
                        id,
                        kind: PatternKind::Struct { path: segments, fields, rest },
                        span,
                    };
                }
                // Path pattern only when there's more than one segment;
                // otherwise it's a (possibly mutable) binding. The single-
                // segment unit-variant case is resolved later in type-check.
                let span = start.join(self.prev_span());
                let id = self.alloc_id();
                let resolved_name = segments[0];
                let kind = if segments.len() > 1 {
                    PatternKind::Path(segments)
                } else if !mutable && resolved_name == self.syms.intern("_") {
                    PatternKind::Wildcard
                } else {
                    PatternKind::Binding { mutable, name: resolved_name }
                };
                Pattern { id, kind, span }
            }
            _ => {
                self.error("E0200", format!("unexpected token in pattern: {:?}", self.peek().kind), start);
                self.advance();
                Pattern { id: self.alloc_id(), kind: PatternKind::Wildcard, span: start }
            }
        }
    }

    fn parse_match(&mut self) -> Expr {
        let start = self.peek_span();
        self.expect(&TokenKind::KwMatch);
        let scrutinee = self.parse_expr();
        self.expect(&TokenKind::LBrace);
        let mut arms: Vec<MatchArm> = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.is_eof() {
            let arm_start = self.peek_span();
            let pat = self.parse_pattern();
            let guard = if self.eat(&TokenKind::KwIf) {
                Some(self.parse_expr())
            } else {
                None
            };
            self.expect(&TokenKind::FatArrow);
            let body = self.parse_expr();
            let body_is_block = is_block_form(&body);
            let arm_span = arm_start.join(body.span);
            let id = self.alloc_id();
            arms.push(MatchArm { id, pat, guard, body, span: arm_span });
            // Comma is optional after a block-form arm body, required otherwise.
            if !self.eat(&TokenKind::Comma) && !body_is_block {
                break;
            }
        }
        self.expect(&TokenKind::RBrace);
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        Expr {
            id,
            kind: ExprKind::Match { scrutinee: Box::new(scrutinee), arms },
            span,
        }
    }

    /// `if let PAT = e { then } [else { else_b }]` — desugar at parse time to
    /// `match e { PAT => then, _ => else_b }`. Returning an Expr keeps the
    /// rest of the pipeline ignorant of the surface form.
    fn parse_if_let(&mut self) -> Expr {
        let start = self.peek_span();
        // Caller has already consumed `if`. We consume `let`, parse pattern,
        // `=`, scrutinee, then the two blocks.
        self.expect(&TokenKind::KwLet);
        let pat = self.parse_pattern();
        self.expect(&TokenKind::Eq);
        let scrutinee = self.parse_expr();
        let then_branch = self.parse_block();
        let then_span = then_branch.span;
        let then_id = self.alloc_id();
        let then_expr = Expr {
            id: then_id,
            kind: ExprKind::Block(then_branch),
            span: then_span,
        };
        let else_branch = if self.eat(&TokenKind::KwElse) {
            if self.check(&TokenKind::KwIf) {
                Some(self.parse_if())
            } else {
                let b = self.parse_block();
                let span = b.span;
                let id = self.alloc_id();
                Some(Expr { id, kind: ExprKind::Block(b), span })
            }
        } else {
            None
        };
        let wildcard_pat = Pattern {
            id: self.alloc_id(),
            kind: PatternKind::Wildcard,
            span: start,
        };
        let else_expr = else_branch.unwrap_or_else(|| {
            let id = self.alloc_id();
            let block_id = self.alloc_id();
            let b = Block { id: block_id, stmts: Vec::new(), trailing: None, span: start };
            Expr { id, kind: ExprKind::Block(b), span: start }
        });
        let arms = vec![
            MatchArm {
                id: self.alloc_id(),
                pat,
                guard: None,
                body: then_expr,
                span: then_span,
            },
            MatchArm {
                id: self.alloc_id(),
                pat: wildcard_pat,
                guard: None,
                body: else_expr,
                span: start,
            },
        ];
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        Expr {
            id,
            kind: ExprKind::Match { scrutinee: Box::new(scrutinee), arms },
            span,
        }
    }

    /// v3 (P1): `for NAME in START..END { BODY }` or `..=END`.
    /// Desugars at parse time to a counter loop:
    /// ```text
    /// {
    ///     let mut __iter = START;
    ///     let __end = END;
    ///     loop {
    ///         if __iter >=/> __end { break; }
    ///         let NAME = __iter;
    ///         __iter = __iter + 1;
    ///         BODY
    ///     }
    /// }
    /// ```
    /// `>=` for exclusive `..` and `>` for inclusive `..=`. The pattern
    /// must be a bare identifier in v3 — richer patterns arrive when
    /// for-in moves to the convention-based iterator surface in v4.
    fn parse_for_in_range(&mut self, for_span: Span) -> Expr {
        let pat_span = self.peek_span();
        // The loop variable is a full pattern, so `for (k, v) in map { ... }`
        // destructures each yielded item.
        let pat = self.parse_pattern();
        self.expect(&TokenKind::KwIn);
        // v5: the head is any iterator-producing expression and desugars
        // uniformly to a `.next()`-driven loop dispatched via method
        // resolution. `Range` / `RangeInclusive` / `RangeFrom` carry real
        // `Iterator` impls (from `std.iter`), so range literals take the
        // same path as everything else — there is no counter fast-path.
        let iter_expr = self.parse_expr();
        let body = self.parse_block();
        return self.build_iterator_for_loop(
            for_span, pat_span, pat, iter_expr, body,
        );
    }

    /// v4 (F1) — desugar `for NAME in ITER { BODY }` (non-range iter) to:
    ///   `{ let mut __it = ITER;
    ///      loop {
    ///        match __it.next() {
    ///          Some(NAME) => { BODY },
    ///          _          => break,
    ///        }
    ///      } }`
    /// Method resolution dispatches `next()` against whatever trait the
    /// iterator type carries (built-in `Iterator` impl for `Range`,
    /// user-defined impls for everything else).
    fn build_iterator_for_loop(
        &mut self,
        for_span: Span,
        pat_span: Span,
        pat: Pattern,
        iter_expr: Expr,
        body: Block,
    ) -> Expr {
        let body_span = body.span;
        let total_span = for_span.join(body_span);
        let iter_sym = self.syms.intern("__it");
        let next_sym = self.syms.intern("next");
        let into_iter_sym = self.syms.intern("into_iter");
        let some_sym = self.syms.intern("Some");

        // `ITER.into_iter()` — containers (`Vec`/`HashMap`) yield a fresh
        // iterator; values that are already iterators (`Range`, user
        // iterators) return themselves via the identity fallback.
        let iter_expr_span = iter_expr.span;
        let iter_expr = Expr {
            id: self.alloc_id(),
            kind: ExprKind::MethodCall {
                receiver: Box::new(iter_expr),
                method: into_iter_sym,
                args: Vec::new(),
            },
            span: iter_expr_span,
        };

        // `let mut __it = ITER.into_iter();`
        let let_iter = Stmt {
            id: self.alloc_id(),
            kind: StmtKind::Let {
                vis: Visibility::default(),
                name: iter_sym,
                mutable: true,
                ty: None,
                value: iter_expr,
            },
            span: pat_span,
        };
        // `__it.next()`
        let iter_path = Expr {
            id: self.alloc_id(),
            kind: ExprKind::Path(iter_sym),
            span: pat_span,
        };
        let call_next = Expr {
            id: self.alloc_id(),
            kind: ExprKind::MethodCall {
                receiver: Box::new(iter_path),
                method: next_sym,
                args: Vec::new(),
            },
            span: pat_span,
        };
        // `Some(PAT)` pattern — the loop variable pattern destructures the
        // value carried by each `Some`.
        let some_pat = Pattern {
            id: self.alloc_id(),
            kind: PatternKind::TupleStruct {
                path: vec![some_sym],
                subpats: vec![pat],
            },
            span: pat_span,
        };
        let body_expr = Expr {
            id: self.alloc_id(),
            kind: ExprKind::Block(body),
            span: body_span,
        };
        let wildcard_pat = Pattern {
            id: self.alloc_id(),
            kind: PatternKind::Wildcard,
            span: pat_span,
        };
        let break_expr = Expr {
            id: self.alloc_id(),
            kind: ExprKind::Break(None),
            span: pat_span,
        };
        let arms = vec![
            MatchArm {
                id: self.alloc_id(),
                pat: some_pat,
                guard: None,
                body: body_expr,
                span: body_span,
            },
            MatchArm {
                id: self.alloc_id(),
                pat: wildcard_pat,
                guard: None,
                body: break_expr,
                span: pat_span,
            },
        ];
        let match_expr = Expr {
            id: self.alloc_id(),
            kind: ExprKind::Match {
                scrutinee: Box::new(call_next),
                arms,
            },
            span: total_span,
        };
        let loop_body_block = Block {
            id: self.alloc_id(),
            stmts: Vec::new(),
            trailing: Some(Box::new(match_expr)),
            span: total_span,
        };
        let loop_expr = Expr {
            id: self.alloc_id(),
            kind: ExprKind::Loop { body: loop_body_block },
            span: total_span,
        };
        let outer = Block {
            id: self.alloc_id(),
            stmts: vec![
                let_iter,
                Stmt {
                    id: self.alloc_id(),
                    kind: StmtKind::Semi(loop_expr),
                    span: total_span,
                },
            ],
            trailing: None,
            span: total_span,
        };
        Expr {
            id: self.alloc_id(),
            kind: ExprKind::Block(outer),
            span: total_span,
        }
    }

    /// `while let PAT = EXPR <block>` — desugars to
    /// `loop { match EXPR { PAT => <block>, _ => break } }`.
    /// Mirror of `parse_if_let`.
    fn parse_while_let(&mut self, while_span: Span) -> Expr {
        let start = while_span;
        self.expect(&TokenKind::KwLet);
        let pat = self.parse_pattern();
        self.expect(&TokenKind::Eq);
        let scrutinee = self.parse_expr();
        let body_block = self.parse_block();
        let body_span = body_block.span;
        let body_id = self.alloc_id();
        let body_expr = Expr {
            id: body_id,
            kind: ExprKind::Block(body_block),
            span: body_span,
        };
        let break_id = self.alloc_id();
        let break_expr = Expr {
            id: break_id,
            kind: ExprKind::Break(None),
            span: start,
        };
        let wildcard_pat = Pattern {
            id: self.alloc_id(),
            kind: PatternKind::Wildcard,
            span: start,
        };
        let arms = vec![
            MatchArm {
                id: self.alloc_id(),
                pat,
                guard: None,
                body: body_expr,
                span: body_span,
            },
            MatchArm {
                id: self.alloc_id(),
                pat: wildcard_pat,
                guard: None,
                body: break_expr,
                span: start,
            },
        ];
        let match_id = self.alloc_id();
        let match_span = start.join(self.prev_span());
        let match_expr = Expr {
            id: match_id,
            kind: ExprKind::Match { scrutinee: Box::new(scrutinee), arms },
            span: match_span,
        };
        let loop_body_id = self.alloc_id();
        let loop_block = Block {
            id: loop_body_id,
            stmts: Vec::new(),
            trailing: Some(Box::new(match_expr)),
            span: match_span,
        };
        let loop_id = self.alloc_id();
        Expr {
            id: loop_id,
            kind: ExprKind::Loop { body: loop_block },
            span: start.join(self.prev_span()),
        }
    }

    // ---- expressions (Pratt) ----------------------------------------------

    pub fn parse_expr(&mut self) -> Expr {
        self.parse_expr_bp(0)
    }

    /// Whether the upcoming token can begin an expression. Used to decide
    /// if a range like `a..` has a right bound or not.
    fn can_start_expr(&self) -> bool {
        !matches!(
            self.peek().kind,
            TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace
                | TokenKind::LBrace
                | TokenKind::Comma
                | TokenKind::Semi
                | TokenKind::FatArrow
                | TokenKind::Eof
                // f-string framing tokens never begin an expression — a
                // range like `f"{a..:?}"` must stop before the spec.
                | TokenKind::FStrFormatSpec(_)
                | TokenKind::FStrInterpClose
                | TokenKind::FStrClose
                | TokenKind::FStrText(_)
                | TokenKind::FStrInterpOpen
        )
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Expr {
        // Prefix
        let mut lhs = if self.check(&TokenKind::Amp) {
            let start = self.peek_span();
            self.advance();
            let mutable = self.eat(&TokenKind::KwMut);
            let inner = self.parse_expr_bp(110);
            let span = start.join(inner.span);
            let id = self.alloc_id();
            let kind = if mutable {
                ExprKind::RefMut(Box::new(inner))
            } else {
                ExprKind::Ref(Box::new(inner))
            };
            Expr { id, kind, span }
        } else if matches!(
            self.peek().kind,
            TokenKind::DotDot | TokenKind::DotDotEq
        ) {
            // Prefix range: `..b` / `..=b` / `..`.
            let start_span = self.peek_span();
            let inclusive = self.check(&TokenKind::DotDotEq);
            self.advance(); // `..` / `..=`
            let end = if self.can_start_expr() {
                Some(Box::new(self.parse_expr_bp(26)))
            } else {
                None
            };
            let span = match &end {
                Some(e) => start_span.join(e.span),
                None => start_span,
            };
            let id = self.alloc_id();
            Expr {
                id,
                kind: ExprKind::Range { start: None, end, inclusive },
                span,
            }
        } else if let Some((op, r_bp)) = prefix_bp(&self.peek().kind) {
            let start = self.peek_span();
            self.advance();
            let rhs = self.parse_expr_bp(r_bp);
            let span = start.join(rhs.span);
            let id = self.alloc_id();
            Expr { id, kind: ExprKind::Unary { op, expr: Box::new(rhs) }, span }
        } else {
            self.parse_atom()
        };

        // Infix / postfix
        loop {
            // Postfix: try-propagation `expr?` (v3, P2). Tightest postfix
            // binding so `foo.bar?.baz` reads as `((foo.bar)?).baz`.
            if self.check(&TokenKind::Question) {
                let q_span = self.peek_span();
                self.advance();
                let span = lhs.span.join(q_span);
                let id = self.alloc_id();
                lhs = Expr {
                    id,
                    kind: ExprKind::Try(Box::new(lhs)),
                    span,
                };
                continue;
            }
            // Postfix: function call.
            if self.check(&TokenKind::LParen) {
                lhs = self.parse_call(lhs);
                continue;
            }
            // Postfix: field access `.name` / `.0` / method call
            // `.name(args)` / `.name::<TyArgs>(args)`.
            if self.check(&TokenKind::Dot) {
                self.advance();
                let span_end = self.peek_span();
                let name = match self.peek().kind {
                    TokenKind::Ident(sym) => {
                        self.advance();
                        sym
                    }
                    TokenKind::Int(v) if v >= 0 => {
                        self.advance();
                        self.syms.intern(&v.to_string())
                    }
                    _ => {
                        self.error("E0071", "expected field name after `.`", self.peek_span());
                        self.syms.intern("<error>")
                    }
                };
                if self.check(&TokenKind::LParen) {
                    self.advance();
                    let mut args: Vec<Arg> = Vec::new();
                    let mut seen_named = false;
                    while !self.check(&TokenKind::RParen) && !self.is_eof() {
                        let arg = self.parse_arg();
                        if seen_named && arg.name.is_none() {
                            self.error(
                                "E0083",
                                "positional argument cannot follow a named argument",
                                arg.span,
                            );
                        }
                        if arg.name.is_some() {
                            seen_named = true;
                        }
                        args.push(arg);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    let end = self.peek_span();
                    self.expect(&TokenKind::RParen);
                    let span = lhs.span.join(end);
                    let id = self.alloc_id();
                    lhs = Expr {
                        id,
                        kind: ExprKind::MethodCall {
                            receiver: Box::new(lhs),
                            method: name,
                            args,
                        },
                        span,
                    };
                    continue;
                }
                // Bare field/projection.
                let span = lhs.span.join(span_end);
                let id = self.alloc_id();
                lhs = Expr { id, kind: ExprKind::Field { base: Box::new(lhs), name }, span };
                continue;
            }
            // Postfix: container indexing `base[index]`.
            if self.check(&TokenKind::LBracket) {
                self.advance();
                let index = self.parse_expr();
                let end = self.peek_span();
                self.expect(&TokenKind::RBracket);
                let span = lhs.span.join(end);
                let id = self.alloc_id();
                lhs = Expr {
                    id,
                    kind: ExprKind::Index {
                        base: Box::new(lhs),
                        index: Box::new(index),
                    },
                    span,
                };
                continue;
            }
            let Some((l_bp, r_bp, op)) = infix_bp(&self.peek().kind) else { break };
            if l_bp < min_bp {
                break;
            }
            // Assignment is right-associative; handled here as a separate
            // op. The LHS is accepted as an arbitrary expression at parse
            // time — type-check + borrow-check reject non-places later.
            if matches!(op, InfixOp::Assign) {
                let start = lhs.span;
                self.advance(); // consume `=`
                let rhs = self.parse_expr_bp(r_bp);
                let span = start.join(rhs.span);
                let id = self.alloc_id();
                lhs = Expr {
                    id,
                    kind: ExprKind::Assign {
                        target: Box::new(lhs),
                        value: Box::new(rhs),
                    },
                    span,
                };
                continue;
            }
            // Compound assignment: `target <op>= value` desugars to
            // `target = target <op> value` semantically, but eval picks
            // the place once so side-effects in the target don't repeat.
            if let InfixOp::CompoundAssign(bop) = op {
                let start = lhs.span;
                self.advance(); // consume `<op>=`
                let rhs = self.parse_expr_bp(r_bp);
                let span = start.join(rhs.span);
                let id = self.alloc_id();
                lhs = Expr {
                    id,
                    kind: ExprKind::CompoundAssign {
                        op: bop,
                        target: Box::new(lhs),
                        value: Box::new(rhs),
                    },
                    span,
                };
                continue;
            }
            // Range: `a..b` / `a..=b` / `a..` (right bound optional).
            if let InfixOp::Range(inclusive) = op {
                self.advance(); // consume `..` / `..=`
                let end = if self.can_start_expr() {
                    Some(Box::new(self.parse_expr_bp(r_bp)))
                } else {
                    None
                };
                let span = match &end {
                    Some(e) => lhs.span.join(e.span),
                    None => lhs.span,
                };
                let id = self.alloc_id();
                lhs = Expr {
                    id,
                    kind: ExprKind::Range {
                        start: Some(Box::new(lhs)),
                        end,
                        inclusive,
                    },
                    span,
                };
                continue;
            }
            self.advance(); // consume operator
            let rhs = self.parse_expr_bp(r_bp);
            let span = lhs.span.join(rhs.span);
            let id = self.alloc_id();
            let bin = match op {
                InfixOp::Bin(b) => b,
                InfixOp::Assign | InfixOp::CompoundAssign(_) | InfixOp::Range(_) => {
                    unreachable!()
                }
            };
            lhs = Expr { id, kind: ExprKind::Binary { op: bin, lhs: Box::new(lhs), rhs: Box::new(rhs) }, span };
        }
        lhs
    }

    /// Parse a single call argument. If the next two tokens are `IDENT =`
    /// (single `=`, not `==`), produce a named argument
    /// `Arg { name: Some(IDENT), value, .. }`. Otherwise positional with
    /// `name: None`.
    fn parse_arg(&mut self) -> Arg {
        let start = self.peek_span();
        let is_named = matches!(self.peek().kind, TokenKind::Ident(_))
            && matches!(
                self.toks.get(self.pos + 1).map(|t| t.kind),
                Some(TokenKind::Eq)
            );
        let (name, value) = if is_named {
            let TokenKind::Ident(n) = self.peek().kind else { unreachable!() };
            self.advance(); // ident
            self.advance(); // `=`
            (Some(n), self.parse_expr())
        } else {
            (None, self.parse_expr())
        };
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        Arg { id, name, value, span }
    }

    fn parse_call(&mut self, callee: Expr) -> Expr {
        let start = callee.span;
        self.expect(&TokenKind::LParen);
        let mut args: Vec<Arg> = Vec::new();
        let mut seen_named = false;
        while !self.check(&TokenKind::RParen) && !self.is_eof() {
            let arg = self.parse_arg();
            if seen_named && arg.name.is_none() {
                self.error(
                    "E0083",
                    "positional argument cannot follow a named argument",
                    arg.span,
                );
            }
            if arg.name.is_some() {
                seen_named = true;
            }
            args.push(arg);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let end = self.peek_span();
        self.expect(&TokenKind::RParen);
        let span = start.join(end);
        let id = self.alloc_id();
        Expr { id, kind: ExprKind::Call { callee: Box::new(callee), args }, span }
    }

    /// `true` when the current `fn` token starts a named fn item rather than
    /// an anonymous-fn expression. Item form: `fn IDENT (...)`. Expression
    /// form: `fn (...)`.
    fn is_fn_item_lookahead(&self) -> bool {
        if self.pos + 1 >= self.toks.len() {
            return false;
        }
        matches!(self.toks[self.pos + 1].kind, TokenKind::Ident(_))
    }

    /// `type` is a contextual keyword. At item level it introduces a free
    /// alias (`type Name<...> = TypeRef;`), but only when the next token
    /// is an identifier — otherwise `type` is an ordinary identifier.
    fn is_type_alias_lookahead(&self) -> bool {
        let TokenKind::Ident(sym) = self.peek().kind else {
            return false;
        };
        if self.syms.resolve(sym) != "type" {
            return false;
        }
        if self.pos + 1 >= self.toks.len() {
            return false;
        }
        matches!(self.toks[self.pos + 1].kind, TokenKind::Ident(_))
    }

    /// `pub? type Name [<Gens>] = TypeRef;` — free type alias.
    fn parse_type_alias(&mut self, vis: Visibility) -> TypeAliasDef {
        let start = self.peek_span();
        // Consume the `type` ident (we've already pre-validated via
        // `is_type_alias_lookahead`).
        self.advance();
        let name = self
            .expect_ident()
            .unwrap_or_else(|| self.syms.intern("<error>"));
        let generics = self.parse_generics_opt();
        self.expect(&TokenKind::Eq);
        let target = self.parse_type();
        let _ = self.eat(&TokenKind::Semi);
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        TypeAliasDef { id, vis, name, generics, target, span }
    }

    fn parse_atom(&mut self) -> Expr {
        let span = self.peek_span();
        // Closure / anonymous-fn expressions are atoms. Only `move` may
        // prefix the closure — `mut` on a binding stays on the `let` itself
        // (`let mut f = |x| ...;`), matching Rust.
        if self.check(&TokenKind::KwMove)
            || self.check(&TokenKind::Pipe)
            || self.check(&TokenKind::PipePipe)
        {
            let captures = CaptureMode {
                takes_ownership: self.eat(&TokenKind::KwMove),
            };
            if self.check(&TokenKind::KwFn) {
                return self.parse_fn_expr(captures);
            }
            return self.parse_pipe_closure(captures);
        }
        if self.check(&TokenKind::KwFn) {
            return self.parse_fn_expr(CaptureMode::default());
        }
        match self.peek().kind {
            TokenKind::Int(v) => {
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Int(v), span }
            }
            TokenKind::Float(v) => {
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Float(v), span }
            }
            TokenKind::KwTrue => {
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Bool(true), span }
            }
            TokenKind::KwFalse => {
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Bool(false), span }
            }
            TokenKind::Char(c) => {
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Char(c), span }
            }
            TokenKind::Str(sym) => {
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Str(sym), span }
            }
            TokenKind::FStrOpen => self.parse_fstring(),
            TokenKind::Ident(sym) => {
                self.advance();
                // Struct literal disambiguation: `Name { field :` is a struct
                // literal. Otherwise it's a path that may be followed by a
                // block in some other context (e.g. `if cond { ... }`).
                if self.check(&TokenKind::LBrace) && self.looks_like_struct_lit_body() {
                    return self.parse_struct_lit(sym, span);
                }
                Expr { id: self.alloc_id(), kind: ExprKind::Path(sym), span }
            }
            TokenKind::KwSelf => {
                self.advance();
                let sym = self.syms.intern("self");
                Expr { id: self.alloc_id(), kind: ExprKind::Path(sym), span }
            }
            TokenKind::LParen => {
                self.advance();
                if self.eat(&TokenKind::RParen) {
                    // `()` — the unit value, modelled as a zero-element tuple.
                    let span = span.join(self.prev_span());
                    Expr { id: self.alloc_id(), kind: ExprKind::Tuple(Vec::new()), span }
                } else {
                    let first = self.parse_expr();
                    if self.check(&TokenKind::Comma) {
                        // `(a, b, ...)` — anonymous tuple.
                        let mut elems = vec![first];
                        while self.eat(&TokenKind::Comma) {
                            if self.check(&TokenKind::RParen) {
                                break;
                            }
                            elems.push(self.parse_expr());
                        }
                        let end = self.peek_span();
                        self.expect(&TokenKind::RParen);
                        let span = span.join(end);
                        Expr { id: self.alloc_id(), kind: ExprKind::Tuple(elems), span }
                    } else {
                        // `(e)` — plain grouping.
                        self.expect(&TokenKind::RParen);
                        first
                    }
                }
            }
            TokenKind::LBracket => self.parse_list_lit(span),
            TokenKind::LBrace => {
                if self.looks_like_map_lit() {
                    return self.parse_map_lit(span);
                }
                let block = self.parse_block();
                let span = block.span;
                Expr { id: self.alloc_id(), kind: ExprKind::Block(block), span }
            }
            TokenKind::KwIf => self.parse_if(),
            TokenKind::KwMatch => self.parse_match(),
            TokenKind::KwLoop => {
                self.advance();
                let body = self.parse_block();
                let span = span.join(body.span);
                Expr { id: self.alloc_id(), kind: ExprKind::Loop { body }, span }
            }
            TokenKind::KwFor => {
                // v3 (P1): `for x in start..end { body }`. Only the range
                // form is desugared in this iteration; iterator-driven
                // `for x in collection.iter()` arrives in v4 once the
                // FFI shim grows non-primitive support and `next()` is
                // wired through the convention table.
                self.advance();
                return self.parse_for_in_range(span);
            }
            TokenKind::KwWhile => {
                self.advance();
                // `while let PAT = EXPR { BODY }` (v3, P7) desugars to
                // `loop { match EXPR { PAT => BODY, _ => break } }`.
                if self.check(&TokenKind::KwLet) {
                    return self.parse_while_let(span);
                }
                let cond = self.parse_expr();
                let body = self.parse_block();
                let span = span.join(body.span);
                Expr {
                    id: self.alloc_id(),
                    kind: ExprKind::While { cond: Box::new(cond), body },
                    span,
                }
            }
            TokenKind::KwBreak => {
                self.advance();
                // `break;` or `break expr;` — the value is optional.
                let value = if self.check(&TokenKind::Semi)
                    || self.check(&TokenKind::RBrace)
                    || self.check(&TokenKind::Comma)
                {
                    None
                } else {
                    Some(Box::new(self.parse_expr()))
                };
                let span = span.join(self.prev_span());
                Expr { id: self.alloc_id(), kind: ExprKind::Break(value), span }
            }
            TokenKind::KwContinue => {
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Continue, span }
            }
            TokenKind::KwReturn => {
                self.advance();
                let value = if self.check(&TokenKind::Semi)
                    || self.check(&TokenKind::RBrace)
                    || self.check(&TokenKind::Comma)
                {
                    None
                } else {
                    Some(Box::new(self.parse_expr()))
                };
                let span = span.join(self.prev_span());
                Expr { id: self.alloc_id(), kind: ExprKind::Return(value), span }
            }
            _ => {
                self.error("E0050", format!("unexpected token in expression: {:?}", self.peek().kind), span);
                self.advance();
                Expr { id: self.alloc_id(), kind: ExprKind::Int(0), span }
            }
        }
    }

    fn parse_if(&mut self) -> Expr {
        let start = self.peek_span();
        self.expect(&TokenKind::KwIf);
        // `if let PAT = e { … }` is desugared into a `match` expression so
        // downstream passes never see a separate if-let form.
        if self.check(&TokenKind::KwLet) {
            // `parse_if_let` re-uses the just-consumed `if` token by treating
            // the cursor as positioned on `let`.
            let _ = start;
            return self.parse_if_let();
        }
        let cond = self.parse_expr();
        let then_branch = self.parse_block();
        let else_branch = if self.eat(&TokenKind::KwElse) {
            if self.check(&TokenKind::KwIf) {
                // `else if` -> wrap as `else { if ... }`.
                let nested = self.parse_if();
                let id = self.alloc_id();
                let span = nested.span;
                let stmts = vec![];
                Some(Block { id, stmts, trailing: Some(Box::new(nested)), span })
            } else {
                Some(self.parse_block())
            }
        } else {
            None
        };
        let end_span = else_branch.as_ref().map(|b| b.span).unwrap_or(then_branch.span);
        let span = start.join(end_span);
        let id = self.alloc_id();
        Expr {
            id,
            kind: ExprKind::If { cond: Box::new(cond), then_branch, else_branch },
            span,
        }
    }

    /// Peek `{ IDENT :` (the start of a struct literal body). The cursor
    /// must currently be on the `{`. We restore position before returning.
    fn looks_like_struct_lit_body(&self) -> bool {
        // Cursor at `{`. Check pos+1 is ident, pos+2 is `:`.
        if self.pos + 2 >= self.toks.len() {
            return false;
        }
        let t1 = &self.toks[self.pos + 1].kind;
        let t2 = &self.toks[self.pos + 2].kind;
        matches!(t1, TokenKind::Ident(_)) && matches!(t2, TokenKind::Colon)
    }

    /// Decide whether a `{` at the cursor opens a map literal or a block.
    /// `{}` is an empty map. A non-empty brace is a map iff it has a
    /// brace-depth-0 `:` before any `;` or its closing `}`. A leading
    /// `let` (whose type annotation carries a `:`) forces a block.
    fn looks_like_map_lit(&self) -> bool {
        let mut i = self.pos + 1;
        if i < self.toks.len() && matches!(self.toks[i].kind, TokenKind::RBrace) {
            return true; // `{}` — empty map.
        }
        if i < self.toks.len() && matches!(self.toks[i].kind, TokenKind::KwLet) {
            return false; // `{ let x: T = ...; }` — block.
        }
        let mut depth = 0i32;
        let mut in_pipe = false;
        while i < self.toks.len() {
            match &self.toks[i].kind {
                TokenKind::LBrace | TokenKind::LParen | TokenKind::LBracket => depth += 1,
                TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                    if depth == 0 {
                        return false; // reached closing `}` — non-empty block.
                    }
                    depth -= 1;
                }
                // Closure parameter lists `|x: T|` carry a `:` that must not
                // be mistaken for a map key/value separator.
                TokenKind::Pipe if depth == 0 => in_pipe = !in_pipe,
                TokenKind::Colon if depth == 0 && !in_pipe => return true,
                TokenKind::Semi if depth == 0 => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn parse_list_lit(&mut self, start_span: Span) -> Expr {
        self.expect(&TokenKind::LBracket);
        let mut elements: Vec<Expr> = Vec::new();
        while !self.check(&TokenKind::RBracket) && !self.is_eof() {
            elements.push(self.parse_expr());
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let end = self.peek_span();
        self.expect(&TokenKind::RBracket);
        let span = start_span.join(end);
        Expr { id: self.alloc_id(), kind: ExprKind::ListLit { elements }, span }
    }

    fn parse_map_lit(&mut self, start_span: Span) -> Expr {
        self.expect(&TokenKind::LBrace);
        let mut entries: Vec<(Expr, Expr)> = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.is_eof() {
            let key = self.parse_expr();
            self.expect(&TokenKind::Colon);
            let value = self.parse_expr();
            entries.push((key, value));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let end = self.peek_span();
        self.expect(&TokenKind::RBrace);
        let span = start_span.join(end);
        Expr { id: self.alloc_id(), kind: ExprKind::MapLit { entries }, span }
    }

    fn parse_struct_lit(&mut self, name: SymbolId, start_span: Span) -> Expr {
        self.expect(&TokenKind::LBrace);
        let mut fields: Vec<FieldInit> = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.is_eof() {
            let f_start = self.peek_span();
            let fname = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
            self.expect(&TokenKind::Colon);
            let value = self.parse_expr();
            let span = f_start.join(value.span);
            let id = self.alloc_id();
            fields.push(FieldInit { id, name: fname, value, span });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let end = self.peek_span();
        self.expect(&TokenKind::RBrace);
        let span = start_span.join(end);
        let id = self.alloc_id();
        Expr { id, kind: ExprKind::StructLit { name, fields }, span }
    }

    /// Parse `|x, y: Ty| [-> Ret] body` or `|| body`. The body is one
    /// expression — typically a block `{ ... }` but any expression is fine.
    fn parse_pipe_closure(&mut self, captures: CaptureMode) -> Expr {
        let start = self.peek_span();
        let mut params: Vec<ClosureParam> = Vec::new();
        if self.eat(&TokenKind::PipePipe) {
            // Empty parameter list.
        } else {
            self.expect(&TokenKind::Pipe);
            while !self.check(&TokenKind::Pipe) && !self.is_eof() {
                params.push(self.parse_closure_param());
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::Pipe);
        }
        let ret = if self.eat(&TokenKind::Arrow) { Some(self.parse_type()) } else { None };
        let body = self.parse_expr();
        let span = start.join(body.span);
        let id = self.alloc_id();
        Expr {
            id,
            kind: ExprKind::Closure { name: None, captures, params, ret, body: Box::new(body) },
            span,
        }
    }

    /// Parse `fn [name] (params) [-> Ret] { ... }` as an expression.
    fn parse_fn_expr(&mut self, captures: CaptureMode) -> Expr {
        let start = self.peek_span();
        self.expect(&TokenKind::KwFn);
        let name = self.eat_ident();
        self.expect(&TokenKind::LParen);
        let mut params: Vec<ClosureParam> = Vec::new();
        while !self.check(&TokenKind::RParen) && !self.is_eof() {
            params.push(self.parse_closure_param());
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen);
        let ret = if self.eat(&TokenKind::Arrow) { Some(self.parse_type()) } else { None };
        let body_block = self.parse_block();
        let body_span = body_block.span;
        let body_id = self.alloc_id();
        let body = Expr {
            id: body_id,
            kind: ExprKind::Block(body_block),
            span: body_span,
        };
        let span = start.join(body.span);
        let id = self.alloc_id();
        Expr {
            id,
            kind: ExprKind::Closure { name, captures, params, ret, body: Box::new(body) },
            span,
        }
    }

    /// A closure parameter: `name` or `name: Type`.
    fn parse_closure_param(&mut self) -> ClosureParam {
        let start = self.peek_span();
        let name = self.expect_ident().unwrap_or_else(|| self.syms.intern("<error>"));
        let ty = if self.eat(&TokenKind::Colon) { Some(self.parse_type()) } else { None };
        let span = start.join(self.prev_span());
        let id = self.alloc_id();
        ClosureParam { id, name, ty, span }
    }

    /// Parse an f-string and desugar it, at parse time, into a `format(...)`
    /// call (v5). `f"a={x} b={y:?}"` becomes
    /// `format("a={} b={:?}", x, y)` — there is no dedicated `FString` AST
    /// node; an f-string is exactly equivalent to the `format()` call it
    /// expands to. Text segments contribute literal template text (with
    /// format's own `{` / `}` metacharacters escaped to `{{` / `}}`);
    /// interpolations contribute a `{}` / `{:spec}` placeholder plus one
    /// positional argument.
    fn parse_fstring(&mut self) -> Expr {
        let start = self.peek_span();
        self.expect(&TokenKind::FStrOpen);
        let mut template = String::new();
        let mut interp_args: Vec<Arg> = Vec::new();
        loop {
            match self.peek().kind {
                TokenKind::FStrText(sym) => {
                    self.advance();
                    let text = self.syms.resolve(sym).to_string();
                    for ch in text.chars() {
                        match ch {
                            '{' => template.push_str("{{"),
                            '}' => template.push_str("}}"),
                            c => template.push(c),
                        }
                    }
                }
                TokenKind::FStrInterpOpen => {
                    self.advance();
                    let expr = self.parse_expr();
                    // Optional `:spec` format specifier between the
                    // expression and the closing `}`. The lexer emits a
                    // single `FStrFormatSpec(sym)` token (spec text only,
                    // without the leading colon).
                    let format_spec = if let TokenKind::FStrFormatSpec(s) =
                        self.peek().kind
                    {
                        self.advance();
                        Some(s)
                    } else {
                        None
                    };
                    self.expect(&TokenKind::FStrInterpClose);
                    template.push('{');
                    if let Some(s) = format_spec {
                        template.push(':');
                        template.push_str(self.syms.resolve(s));
                    }
                    template.push('}');
                    let span = expr.span;
                    let id = self.alloc_id();
                    interp_args.push(Arg { id, name: None, value: expr, span });
                }
                TokenKind::FStrClose => {
                    let close_span = self.peek_span();
                    self.advance();
                    let span = start.join(close_span);
                    // Build `format(<template>, <interp args...>)`.
                    let template_sym = self.syms.intern(&template);
                    let str_id = self.alloc_id();
                    let str_expr = Expr {
                        id: str_id,
                        kind: ExprKind::Str(template_sym),
                        span,
                    };
                    let template_arg_id = self.alloc_id();
                    let mut args = vec![Arg {
                        id: template_arg_id,
                        name: None,
                        value: str_expr,
                        span,
                    }];
                    args.extend(interp_args);
                    let format_sym = self.syms.intern("format");
                    let callee_id = self.alloc_id();
                    let callee = Expr {
                        id: callee_id,
                        kind: ExprKind::Path(format_sym),
                        span,
                    };
                    let id = self.alloc_id();
                    return Expr {
                        id,
                        kind: ExprKind::Call {
                            callee: Box::new(callee),
                            args,
                        },
                        span,
                    };
                }
                other => {
                    self.error("E0060", format!("unexpected token in f-string: {:?}", other), self.peek_span());
                    self.advance();
                }
            }
        }
    }

    // ---- token helpers -----------------------------------------------------

    fn peek(&self) -> &Token {
        &self.toks[self.pos]
    }
    fn peek_span(&self) -> Span {
        self.peek().span
    }
    fn prev_span(&self) -> Span {
        if self.pos == 0 { self.peek_span() } else { self.toks[self.pos - 1].span }
    }
    fn is_eof(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }
    fn advance(&mut self) {
        if !self.is_eof() {
            self.pos += 1;
        }
    }
    fn check(&self, k: &TokenKind) -> bool {
        std::mem::discriminant(&self.peek().kind) == std::mem::discriminant(k)
    }
    fn eat(&mut self, k: &TokenKind) -> bool {
        if self.check(k) {
            self.advance();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, k: &TokenKind) {
        if !self.eat(k) {
            self.error("E0070", format!("expected {:?}, got {:?}", k, self.peek().kind), self.peek_span());
        }
    }
    fn expect_ident(&mut self) -> Option<SymbolId> {
        match self.peek().kind {
            TokenKind::Ident(sym) => {
                self.advance();
                Some(sym)
            }
            _ => {
                self.error("E0071", "expected identifier", self.peek_span());
                None
            }
        }
    }
    fn eat_ident(&mut self) -> Option<SymbolId> {
        if let TokenKind::Ident(sym) = self.peek().kind {
            self.advance();
            Some(sym)
        } else {
            None
        }
    }
    fn error(&mut self, code: &'static str, msg: impl Into<String>, span: Span) {
        self.diags.push(Diagnostic::error(code, msg, span));
    }
}

#[derive(Debug, Clone, Copy)]
enum InfixOp {
    Bin(BinOp),
    Assign,
    /// `target <op>= value` — compound assignment (P5). Carries the
    /// bin-op to apply between target and value.
    CompoundAssign(BinOp),
    /// `start..end` / `start..=end` — range expression (v4 F2). The bool
    /// is `true` for inclusive (`..=`).
    Range(bool),
}

fn prefix_bp(t: &TokenKind) -> Option<(UnOp, u8)> {
    match t {
        TokenKind::Minus => Some((UnOp::Neg, 110)),
        TokenKind::Bang => Some((UnOp::Not, 110)),
        // `*expr` — explicit dereference (P4). Same precedence as the
        // other unary prefix operators.
        TokenKind::Star => Some((UnOp::Deref, 110)),
        _ => None,
    }
}

fn infix_bp(t: &TokenKind) -> Option<(u8, u8, InfixOp)> {
    // (left_bp, right_bp, op). Higher = tighter binding.
    Some(match t {
        TokenKind::Eq => (10, 9, InfixOp::Assign), // right-assoc
        // Compound assignments share the precedence of `=` and right-assoc.
        TokenKind::PlusEq => (10, 9, InfixOp::CompoundAssign(BinOp::Add)),
        TokenKind::MinusEq => (10, 9, InfixOp::CompoundAssign(BinOp::Sub)),
        TokenKind::StarEq => (10, 9, InfixOp::CompoundAssign(BinOp::Mul)),
        TokenKind::SlashEq => (10, 9, InfixOp::CompoundAssign(BinOp::Div)),
        TokenKind::PercentEq => (10, 9, InfixOp::CompoundAssign(BinOp::Mod)),
        TokenKind::AmpEq => (10, 9, InfixOp::CompoundAssign(BinOp::BitAnd)),
        TokenKind::PipeEq => (10, 9, InfixOp::CompoundAssign(BinOp::BitOr)),
        TokenKind::CaretEq => (10, 9, InfixOp::CompoundAssign(BinOp::BitXor)),
        TokenKind::LtLtEq => (10, 9, InfixOp::CompoundAssign(BinOp::Shl)),
        TokenKind::GtGtEq => (10, 9, InfixOp::CompoundAssign(BinOp::Shr)),
        TokenKind::PipePipe => (20, 21, InfixOp::Bin(BinOp::Or)),
        // Range operators sit between `||` and `&&`, mirroring Rust's
        // "below comparison" precedence so `a..b < c` parses as
        // `(a..b) < c` not `a..(b < c)`.
        TokenKind::DotDot => (25, 26, InfixOp::Range(false)),
        TokenKind::DotDotEq => (25, 26, InfixOp::Range(true)),
        TokenKind::AmpAmp => (30, 31, InfixOp::Bin(BinOp::And)),
        // Bitwise binary ops sit between `&&` and equality, mirroring Rust.
        TokenKind::Pipe => (32, 33, InfixOp::Bin(BinOp::BitOr)),
        TokenKind::Caret => (34, 35, InfixOp::Bin(BinOp::BitXor)),
        TokenKind::Amp => (36, 37, InfixOp::Bin(BinOp::BitAnd)),
        TokenKind::EqEq => (40, 41, InfixOp::Bin(BinOp::Eq)),
        TokenKind::Neq => (40, 41, InfixOp::Bin(BinOp::Ne)),
        TokenKind::Lt => (40, 41, InfixOp::Bin(BinOp::Lt)),
        TokenKind::Le => (40, 41, InfixOp::Bin(BinOp::Le)),
        TokenKind::Gt => (40, 41, InfixOp::Bin(BinOp::Gt)),
        TokenKind::Ge => (40, 41, InfixOp::Bin(BinOp::Ge)),
        TokenKind::LtLt => (45, 46, InfixOp::Bin(BinOp::Shl)),
        TokenKind::GtGt => (45, 46, InfixOp::Bin(BinOp::Shr)),
        TokenKind::Plus => (50, 51, InfixOp::Bin(BinOp::Add)),
        TokenKind::Minus => (50, 51, InfixOp::Bin(BinOp::Sub)),
        TokenKind::Star => (60, 61, InfixOp::Bin(BinOp::Mul)),
        TokenKind::Slash => (60, 61, InfixOp::Bin(BinOp::Div)),
        TokenKind::Percent => (60, 61, InfixOp::Bin(BinOp::Mod)),
        _ => return None,
    })
}

/// Expressions whose syntactic form ends in `}` and therefore can stand as
/// a statement without a trailing `;`. Mirrors Rust's "block-like" rule.
fn is_block_form(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::Block(_)
            | ExprKind::If { .. }
            | ExprKind::Match { .. }
            | ExprKind::Loop { .. }
            | ExprKind::While { .. },
    )
}
