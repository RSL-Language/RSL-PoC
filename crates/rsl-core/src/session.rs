//! Session state shared across compilation phases.

use rsl_syntax::{Diagnostic, SourceMap, Symbols};

#[derive(Debug, Clone, Copy, Default)]
pub enum TrustLevel {
    /// Verify compiler signature only.
    #[default]
    Local,
    /// Verify compiler + publisher signatures (M4+).
    Signed,
    /// Verify both signatures + transparency log inclusion (M7+).
    Strict,
}

pub struct Session {
    pub syms: Symbols,
    pub sources: SourceMap,
    pub diags: Vec<Diagnostic>,
    pub trust: TrustLevel,
}

impl Session {
    pub fn new(trust: TrustLevel) -> Self {
        Self {
            syms: Symbols::new(),
            sources: SourceMap::new(),
            diags: Vec::new(),
            trust,
        }
    }
}

/// Immutable per-run configuration. Set once from `RunOptions` + the entry
/// path, never mutated as the pipeline runs.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub entry: std::path::PathBuf,
    pub trust: TrustLevel,
    pub args: Vec<String>,
    pub no_sign: bool,
    /// Stop after the static checks (`rsl check`).
    pub check_only: bool,
    pub target_triple: Option<String>,
    pub no_prelude: bool,
}

/// Mutable artifacts produced as the pipeline advances. Each stage reads
/// upstream artifacts and writes its own.
pub struct Artifacts {
    pub syms: Symbols,
    pub sources: SourceMap,
    pub diags: Vec<Diagnostic>,
    /// Populated by `LoadStage`; every later stage assumes `Some`.
    pub graph: Option<crate::module_loader::ModuleGraph>,
}

impl Artifacts {
    pub fn new() -> Self {
        Self {
            syms: Symbols::new(),
            sources: SourceMap::new(),
            diags: Vec::new(),
            graph: None,
        }
    }
}

impl Default for Artifacts {
    fn default() -> Self {
        Self::new()
    }
}
