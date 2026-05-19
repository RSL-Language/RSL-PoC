//! Symbol interner. `SymbolId` is a 32-bit index into a string-interner table.

use string_interner::{DefaultBackend, StringInterner, symbol::SymbolU32};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SymbolId(pub SymbolU32);

#[derive(Debug, Default)]
pub struct Symbols {
    inner: StringInterner<DefaultBackend>,
}

impl Symbols {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern(&mut self, s: &str) -> SymbolId {
        SymbolId(self.inner.get_or_intern(s))
    }

    /// Read-only lookup. Returns `None` when the symbol has never been
    /// interned, which is the common case for keywords that come from
    /// fixed-string comparisons (e.g. `"self"`) on modules that don't use
    /// them.
    pub fn lookup(&self, s: &str) -> Option<SymbolId> {
        self.inner.get(s).map(SymbolId)
    }

    pub fn resolve(&self, sym: SymbolId) -> &str {
        self.inner.resolve(sym.0).expect("symbol must be interned in this table")
    }
}
