//! rsl-types: type system, inference (M1), trait solver (M1 MVP / M3 full).

#![forbid(unsafe_code)]

pub mod conventions;
pub mod defs;
pub mod env;
pub mod infer;
pub mod method_resolve;
pub mod outlives;
pub mod place;
pub mod regions;
pub mod ty;
pub mod variance;

pub use conventions::{convention_for, convention_for_operator, Convention, CONVENTIONS};
pub use defs::{DefId, DefInfo, DefKind, DefMap, StructInfo, StructShapeKind};
pub use infer::{check_module, check_module_with_imports, CheckOutcome, ImportInfo, TyTable};
pub use regions::{FnRegionInfo, RegionConstraint, RegionTable};
pub use ty::{
    FloatKind, GenericTyArg, IntKind, IntegerOrFloat, Mutability, ParamId, Region, RegionId, Ty,
    TyVar,
};
