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
