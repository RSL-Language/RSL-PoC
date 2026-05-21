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

    /// Wrap as a completeness-checked view, to hand to the borrow checker.
    ///
    /// Call **only** after a clean type check (no diagnostics) for the
    /// module: the borrow checker runs solely on cleanly-typed modules, so
    /// every reference-producing node is then guaranteed to carry a region
    /// and [`CheckedRegions::required_region`] can treat a miss as a bug.
    pub fn checked(&self) -> CheckedRegions<'_> {
        CheckedRegions { table: self }
    }
}

/// A completeness-checked view over a [`RegionTable`] for a cleanly-typed
/// module. Makes the type→borrow seam contract explicit: a borrow node's
/// region is *required* to exist, so a miss is a loud internal error rather
/// than a silent `Region::Erased` default that could mask a real violation.
///
/// A trivial `Copy` wrapper around one reference, so it threads through the
/// borrow-check pipeline by value without lifetime ceremony.
#[derive(Clone, Copy)]
pub struct CheckedRegions<'a> {
    table: &'a RegionTable,
}

impl<'a> CheckedRegions<'a> {
    /// Region of a reference-producing node (`&e` / `&mut e`) the type
    /// checker is guaranteed to have recorded. A missing entry is a
    /// type-checker completeness bug, not a runtime condition.
    pub fn required_region(&self, node: NodeId) -> Region {
        self.table.node_region(node).unwrap_or_else(|| {
            panic!(
                "internal: borrow checker queried borrow node {node:?} with no \
                 recorded region; the type checker must record a region for \
                 every reference-producing node it accepts"
            )
        })
    }

    /// Region of a node that may legitimately have none — e.g. a closure
    /// node whose by-reference captures are tracked as separate regions.
    pub fn node_region(&self, node: NodeId) -> Option<Region> {
        self.table.node_region(node)
    }

    /// All region constraints discovered during inference.
    pub fn constraints(&self) -> &[RegionConstraint] {
        &self.table.constraints
    }

    /// Per-function placeholder / declared-outlives info.
    pub fn fn_regions(&self) -> &HashMap<NodeId, FnRegionInfo> {
        &self.table.fn_regions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_region_returns_recorded() {
        let mut rt = RegionTable::default();
        rt.set_node_region(NodeId(1), Region::Static);
        let checked = rt.checked();
        assert_eq!(checked.required_region(NodeId(1)), Region::Static);
    }

    #[test]
    fn node_region_is_none_when_absent() {
        let rt = RegionTable::default();
        assert_eq!(rt.checked().node_region(NodeId(7)), None);
    }

    #[test]
    #[should_panic(expected = "no recorded region")]
    fn required_region_panics_when_absent() {
        // A borrow node the checker failed to record is an internal bug,
        // surfaced loudly rather than silently defaulting to `Erased`.
        let rt = RegionTable::default();
        let _ = rt.checked().required_region(NodeId(42));
    }
}
