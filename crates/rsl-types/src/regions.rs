//! Region table — the region/lifetime data the borrow checker
//! (`rsl-borrow`) consumes to build Polonius input facts.
//!
//! The type checker already discovers outlives relationships through
//! `unify::collect_region_constraints` (variance-aware) and verifies them
//! against an `OutlivesEnv`. This module persists those discoveries — plus
//! the region assigned to every borrow expression — so the flow-sensitive
//! Polonius pass can reconstruct `subset_base` / `placeholder` facts.

use std::collections::HashMap;

use rsl_syntax::ast::NodeId;

use crate::ty::Region;

/// One region relationship discovered during inference.
#[derive(Debug, Clone)]
pub enum RegionConstraint {
    /// `longer` must outlive `shorter` — Polonius subset: `shorter ⊆ longer`.
    Outlives { longer: Region, shorter: Region },
    /// `a` and `b` must denote the same region — invariant `&mut`
    /// unification. Lowers to subset edges in both directions.
    Eq(Region, Region),
}

/// Per-function placeholder regions plus declared `where`-clause
/// obligations. Keyed in `RegionTable.fn_regions` by the function's
/// `FnDef` `NodeId`.
#[derive(Debug, Clone, Default)]
pub struct FnRegionInfo {
    /// Lifetime parameters declared on the signature (`fn f<'a>`), valid
    /// as placeholder universal regions inside the body.
    pub placeholders: Vec<Region>,
    /// Declared `where 'a: 'b` / `<'a: 'b>` pairs — `(longer, shorter)`.
    pub declared: Vec<(Region, Region)>,
}

/// Region information produced by the type checker for one module, handed
/// to the borrow checker alongside the `TyTable`.
#[derive(Debug, Default)]
pub struct RegionTable {
    /// Region assigned to each reference-producing AST node (`&e`/`&mut e`).
    pub node_regions: HashMap<NodeId, Region>,
    /// Every region constraint collected during inference.
    pub constraints: Vec<RegionConstraint>,
    /// Per-function placeholder / declared-outlives info, keyed by the
    /// `FnDef` node id.
    pub fn_regions: HashMap<NodeId, FnRegionInfo>,
    /// One past the highest `RegionId` the checker allocated — lets the
    /// borrow checker mint fresh origins without colliding.
    pub region_high_water: u32,
}

impl RegionTable {
    /// Record the region of a borrow expression.
    pub fn set_node_region(&mut self, node: NodeId, region: Region) {
        self.node_regions.insert(node, region);
    }

    /// Region of a borrow node, if recorded.
    pub fn node_region(&self, node: NodeId) -> Option<Region> {
        self.node_regions.get(&node).copied()
    }

    /// Push an `Outlives` constraint (`longer` outlives `shorter`).
    pub fn outlives(&mut self, longer: Region, shorter: Region) {
        self.constraints
            .push(RegionConstraint::Outlives { longer, shorter });
    }

    /// Push an `Eq` constraint.
    pub fn equate(&mut self, a: Region, b: Region) {
        self.constraints.push(RegionConstraint::Eq(a, b));
    }
}
