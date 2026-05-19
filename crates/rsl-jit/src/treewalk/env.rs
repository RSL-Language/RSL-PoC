//! Lexical environment for the interpreter.
//!
//! Each function call pushes a new `Scope`; nested blocks push child
//! scopes. Lookups walk from innermost outward. Values are stored in
//! `ValueCell`s so that `&mut` references can hold stable pointers and
//! closures can capture aliased state.

use std::collections::HashMap;

use rsl_syntax::SymbolId;

use super::value::{cell, cell_read, cell_write, Value, ValueCell};

#[derive(Default, Clone)]
pub struct Scope {
    bindings: HashMap<SymbolId, ValueCell>,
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
        Self { scopes: vec![Scope { bindings: module }] }
    }

    /// Snapshot the bottom (module) scope — clones the cell Rcs so the
    /// snapshot aliases the same storage. Used after evaluating
    /// top-level statements so subsequent function calls can be primed
    /// with the same module state.
    pub fn module_snapshot(&self) -> HashMap<SymbolId, ValueCell> {
        self.scopes.first().map(|s| s.bindings.clone()).unwrap_or_default()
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

    pub fn pop(&mut self) {
        self.scopes.pop();
        assert!(!self.scopes.is_empty(), "popped global scope");
    }

    pub fn bind(&mut self, name: SymbolId, value: Value) {
        self.scopes
            .last_mut()
            .expect("at least one scope")
            .bindings
            .insert(name, cell(value));
    }

    /// Bind an existing cell directly — used when method dispatch passes
    /// `self` as a `Value::Ref { cell, .. }` and we want the method body
    /// to see the same backing cell, or when pattern destructuring keeps
    /// sub-cells.
    pub fn bind_cell(&mut self, name: SymbolId, cell: ValueCell) {
        self.scopes
            .last_mut()
            .expect("at least one scope")
            .bindings
            .insert(name, cell);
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
}
