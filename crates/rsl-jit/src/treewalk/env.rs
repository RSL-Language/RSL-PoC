//! Lexical environment for the interpreter.
//!
//! Each function call pushes a new `Scope`; nested blocks push child
//! scopes. Lookups walk from innermost outward. Values are stored in
//! `ValueCell`s so that `&mut` references can hold stable pointers and
//! closures can capture aliased state.

use std::collections::HashMap;

use indexmap::IndexMap;
use rsl_syntax::SymbolId;

use super::value::{cell, cell_read, cell_write, recycle_cell, Value, ValueCell};

/// A lexical scope. Bindings are kept in insertion order (`IndexMap`) so
/// scope-exit drop-glue can run destructors in reverse declaration order.
#[derive(Default, Clone)]
pub struct Scope {
    bindings: IndexMap<SymbolId, ValueCell>,
}

pub struct Env {
    scopes: Vec<Scope>,
}

impl Env {
    pub fn new() -> Self {
        Self { scopes: vec![Scope::default()] }
    }

    /// Construct an env whose bottom scope is the module's already-
    /// evaluated top-level bindings. Functions called with this env can
    /// read those bindings transparently.
    pub fn with_module(module: HashMap<SymbolId, ValueCell>) -> Self {
        Self { scopes: vec![Scope { bindings: module.into_iter().collect() }] }
    }

    /// Snapshot the bottom (module) scope — clones the cell Rcs so the
    /// snapshot aliases the same storage. Used after evaluating
    /// top-level statements so subsequent function calls can be primed
    /// with the same module state.
    pub fn module_snapshot(&self) -> HashMap<SymbolId, ValueCell> {
        self.scopes
            .first()
            .map(|s| s.bindings.iter().map(|(k, v)| (*k, v.clone())).collect())
            .unwrap_or_default()
    }

    /// Flatten every scope into a single bindings map (Rc-aliased). Used
    /// by closure expressions to capture their lexical environment by
    /// reference; the closure analyzer in stage 7 will refine this with
    /// per-name move/borrow decisions.
    pub fn snapshot_all(&self) -> HashMap<SymbolId, ValueCell> {
        let mut out = HashMap::new();
        for scope in &self.scopes {
            for (k, v) in &scope.bindings {
                out.insert(*k, v.clone());
            }
        }
        out
    }

    pub fn push(&mut self) {
        self.scopes.push(Scope::default());
    }

    /// Pop the innermost scope, offering each binding's cell to the
    /// free list. Used as the scope-exit path when the program defines
    /// no `Drop` types — no destructors to run, but the cells are still
    /// worth reclaiming. Allocates nothing (unlike `drain_scope`).
    pub fn pop_recycle(&mut self) {
        let scope = self.scopes.pop().expect("at least one scope");
        assert!(!self.scopes.is_empty(), "popped global scope");
        for (_, c) in scope.bindings {
            recycle_cell(c);
        }
    }

    /// Pop the innermost scope and return its bindings in **reverse**
    /// insertion order — the order destructors must run in. Used by the
    /// scope-exit drop-glue.
    pub fn drain_scope(&mut self) -> Vec<(SymbolId, ValueCell)> {
        let scope = self.scopes.pop().expect("at least one scope");
        assert!(!self.scopes.is_empty(), "popped global scope");
        let mut pairs: Vec<(SymbolId, ValueCell)> = scope.bindings.into_iter().collect();
        pairs.reverse();
        pairs
    }

    /// Bind `name` to a fresh cell. Returns the cell it displaced if
    /// `name` was already bound in the innermost scope (a `let` shadow) —
    /// the caller runs drop-glue on it.
    pub fn bind(&mut self, name: SymbolId, value: Value) -> Option<ValueCell> {
        self.bind_cell(name, cell(value))
    }

    /// Bind an existing cell directly — used when method dispatch passes
    /// `self` as a `Value::Ref { cell, .. }` and we want the method body
    /// to see the same backing cell, or when pattern destructuring keeps
    /// sub-cells.
    pub fn bind_cell(&mut self, name: SymbolId, cell: ValueCell) -> Option<ValueCell> {
        let bindings = &mut self
            .scopes
            .last_mut()
            .expect("at least one scope")
            .bindings;
        // Shadowing within the same scope: move the name to the end so it
        // drops in its new declaration position, not the original one.
        let displaced = bindings.shift_remove(&name);
        bindings.insert(name, cell);
        displaced
    }

    /// Read the value at `name`, cloning out of its cell.
    pub fn get(&self, name: SymbolId) -> Option<Value> {
        for scope in self.scopes.iter().rev() {
            if let Some(c) = scope.bindings.get(&name) {
                return Some(cell_read(c));
            }
        }
        None
    }

    /// Look up the cell holding `name`, for `&mut` borrow capture.
    pub fn get_cell(&self, name: SymbolId) -> Option<ValueCell> {
        for scope in self.scopes.iter().rev() {
            if let Some(c) = scope.bindings.get(&name) {
                return Some(c.clone());
            }
        }
        None
    }

    /// Write through the existing cell if `name` is bound; returns false
    /// if no such binding. Existing references to the same cell stay
    /// valid (this is the whole point of the indirection).
    pub fn assign(&mut self, name: SymbolId, value: Value) -> bool {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(c) = scope.bindings.get(&name) {
                cell_write(c, value);
                return true;
            }
        }
        false
    }

    /// Overwrite `name`'s innermost binding with the `Moved` tombstone.
    /// Called after an affine value is moved out of `name` so scope-exit
    /// drop-glue skips it — the destructor runs on the new owner instead.
    pub fn tombstone(&mut self, name: SymbolId) {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(c) = scope.bindings.get(&name) {
                cell_write(c, Value::Moved);
                return;
            }
        }
    }
}
