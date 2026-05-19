//! Lifetime outlives inference.
//!
//! Builds a directed graph of "longer-outlives-shorter" edges among
//! `Region`s. After type-check accumulates edges (from declared
//! `where 'a: 'b` clauses and from `subtype` on reference types), the
//! function-call boundary asks whether each declared outlives
//! relationship is in the transitive closure. Unsatisfied → E0623.
//!
//! The model is intentionally simple and works on `Region` directly —
//! no MIR or Polonius datalog. For RSL's surface (no closures returning
//! `&'a` from outer scopes), this captures the same set of bugs Rust
//! catches with NLL on the same syntactic surface.

use std::collections::{HashMap, HashSet};

use crate::ty::Region;

/// Directed graph: `edges[a] = { b, c, … }` means `a outlives b` (and
/// `a outlives c`, etc.). `'static` is treated specially as an implicit
/// longer-than-anything node.
#[derive(Debug, Default, Clone)]
pub struct OutlivesEnv {
    edges: HashMap<Region, HashSet<Region>>,
}

impl OutlivesEnv {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `longer: shorter` — `longer` is guaranteed to outlive
    /// `shorter`. Both `Erased` and unification with `Erased` is
    /// silently ignored — Erased participates as if it were universal.
    pub fn add(&mut self, longer: Region, shorter: Region) {
        if matches!(longer, Region::Erased) || matches!(shorter, Region::Erased) {
            return;
        }
        if longer == shorter {
            return;
        }
        self.edges.entry(longer).or_default().insert(shorter);
    }

    /// Test whether `longer` outlives `shorter` via the transitive
    /// closure. `'static` outlives every region; any region outlives
    /// itself; `Erased` participates permissively; `Region::Var`
    /// (a fresh inference variable allocated at call instantiation)
    /// is permissive too — the region inference layer would bind it
    /// to whatever satisfies the obligation, so we trust it.
    pub fn holds(&self, longer: Region, shorter: Region) -> bool {
        if matches!(longer, Region::Erased) || matches!(shorter, Region::Erased) {
            return true;
        }
        if matches!(longer, Region::Var(_)) || matches!(shorter, Region::Var(_)) {
            return true;
        }
        if longer == shorter {
            return true;
        }
        if matches!(longer, Region::Static) {
            return true;
        }
        // DFS from `longer` looking for `shorter`.
        let mut stack = vec![longer];
        let mut seen: HashSet<Region> = HashSet::new();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            if let Some(succs) = self.edges.get(&node) {
                if succs.contains(&shorter) {
                    return true;
                }
                for s in succs {
                    stack.push(*s);
                }
            }
        }
        false
    }
}
