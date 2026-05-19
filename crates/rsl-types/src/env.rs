//! Type environment and unification state.

use std::collections::HashMap;

use rsl_syntax::SymbolId;

use crate::ty::{IntegerOrFloat, Ty, TyVar};

#[derive(Default)]
pub struct Subst {
    /// Bindings for `?n`. A `?n` may map to another `Infer(?m)`; we follow the
    /// chain in `resolve_shallow`.
    map: HashMap<TyVar, Ty>,
    /// Literal-class for fresh literal vars (Int/Float). Used for defaulting.
    literal_class: HashMap<TyVar, IntegerOrFloat>,
}

impl Subst {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, v: TyVar, ty: Ty) {
        self.map.insert(v, ty);
    }

    pub fn note_literal(&mut self, v: TyVar, class: IntegerOrFloat) {
        self.literal_class.insert(v, class);
    }

    /// The numeric-literal class of `v`, if it is a literal inference var.
    pub fn literal_class_of(&self, v: TyVar) -> Option<IntegerOrFloat> {
        self.literal_class.get(&v).copied()
    }

    /// Fully resolve a `Ty` by following inference variable indirections.
    pub fn resolve(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::Infer(v) => {
                if let Some(t) = self.map.get(v) {
                    self.resolve(t)
                } else {
                    Ty::Infer(*v)
                }
            }
            Ty::Fn { params, ret } => Ty::Fn {
                params: params.iter().map(|p| self.resolve(p)).collect(),
                ret: Box::new(self.resolve(ret)),
            },
            Ty::Ref { mutable, region, inner } => Ty::Ref {
                mutable: *mutable,
                region: *region,
                inner: Box::new(self.resolve(inner)),
            },
            Ty::Tuple(elems) => Ty::Tuple(elems.iter().map(|e| self.resolve(e)).collect()),
            Ty::Adt { id, name, args } => Ty::Adt {
                id: *id,
                name: *name,
                args: args
                    .iter()
                    .map(|a| match a {
                        crate::ty::GenericTyArg::Ty(t) => {
                            crate::ty::GenericTyArg::Ty(self.resolve(t))
                        }
                        crate::ty::GenericTyArg::Region(r) => {
                            crate::ty::GenericTyArg::Region(*r)
                        }
                    })
                    .collect(),
            },
            Ty::Projection { base, name, args } => Ty::Projection {
                base: Box::new(self.resolve(base)),
                name: *name,
                args: args
                    .iter()
                    .map(|a| match a {
                        crate::ty::GenericTyArg::Ty(t) => {
                            crate::ty::GenericTyArg::Ty(self.resolve(t))
                        }
                        crate::ty::GenericTyArg::Region(r) => {
                            crate::ty::GenericTyArg::Region(*r)
                        }
                    })
                    .collect(),
            },
            other => other.clone(),
        }
    }

    /// If `ty` resolves to a still-free inference variable that shares its
    /// equivalence class with a numeric literal var, return that literal's
    /// canonical concrete type (`Int` / `Float`). Lets builtin-method
    /// dispatch act on a literal whose type hasn't been pinned yet — e.g.
    /// `5.cmp(3)` before `5`'s `Int` default is applied.
    pub fn literal_default_of(&self, ty: &Ty) -> Option<Ty> {
        let Ty::Infer(v) = self.resolve(ty) else {
            return None;
        };
        for (lv, class) in &self.literal_class {
            if let Ty::Infer(rep) = self.resolve(&Ty::Infer(*lv)) {
                if rep == v {
                    return Some(match class {
                        IntegerOrFloat::Integer => Ty::Int(crate::ty::IntKind::Default),
                        IntegerOrFloat::Float => Ty::Float(crate::ty::FloatKind::Default),
                    });
                }
            }
        }
        None
    }

    /// After inference, default any still-free literal-class variables to
    /// their canonical concrete type.
    pub fn finalize_defaults(&mut self) {
        let pending: Vec<(TyVar, IntegerOrFloat)> = self.literal_class.iter().map(|(k, v)| (*k, *v)).collect();
        for (v, class) in pending {
            // Resolve once; only default if still free.
            let resolved = self.resolve(&Ty::Infer(v));
            if matches!(resolved, Ty::Infer(_)) {
                let target = match class {
                    IntegerOrFloat::Integer => Ty::Int(crate::ty::IntKind::Default),
                    IntegerOrFloat::Float => Ty::Float(crate::ty::FloatKind::Default),
                };
                self.insert(v, target);
            }
        }
    }
}

/// Lexical scope of `let`-bound variables for the current function body.
///
/// The bottom scope (`scopes[0]`) is the *module* scope when the env was
/// constructed via `with_module(...)`. Module-scope reads are always
/// successful — functions see module-level lets without explicit imports.
#[derive(Default)]
pub struct TyEnv {
    scopes: Vec<HashMap<SymbolId, Ty>>,
}

impl TyEnv {
    pub fn new() -> Self {
        Self { scopes: vec![HashMap::new()] }
    }

    /// Build an env whose bottom scope is pre-populated with the module's
    /// top-level bindings. Use this to type-check function bodies once the
    /// top-level inference pass has finished.
    pub fn with_module(module: HashMap<SymbolId, Ty>) -> Self {
        Self { scopes: vec![module] }
    }

    /// Snapshot the bottom (module) scope.
    pub fn module_snapshot(&self) -> HashMap<SymbolId, Ty> {
        self.scopes.first().cloned().unwrap_or_default()
    }

    pub fn push(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub fn pop(&mut self) {
        self.scopes.pop();
        assert!(!self.scopes.is_empty(), "popped function-root scope");
    }

    pub fn bind(&mut self, name: SymbolId, ty: Ty) {
        self.scopes.last_mut().unwrap().insert(name, ty);
    }

    pub fn lookup(&self, name: SymbolId) -> Option<&Ty> {
        for scope in self.scopes.iter().rev() {
            if let Some(t) = scope.get(&name) {
                return Some(t);
            }
        }
        None
    }
}
