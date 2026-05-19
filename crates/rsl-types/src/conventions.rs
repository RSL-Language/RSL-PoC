//! Reserved method-name → trait mapping.
//!
//! rsl follows a JS-`toString` discipline for trait satisfaction: when a
//! method's *name* matches one of the entries below, defining it
//! implicitly implements the named trait for the receiver type. There
//! is no `#[override]` marker and no Python-style `__method__`
//! reservation; the convention is the contract.
//!
//! For v2 the table is used by:
//!
//! 1. The runtime operator-dispatch path in `rsl-jit/src/treewalk/eval.rs`
//!    (`binop_method_name`). When `==` / `+` / `<` … is evaluated on
//!    operands whose type has a method by the corresponding name, the
//!    operator desugars to that method call.
//! 2. `print` / `dbg` value-formatting, which falls back to a
//!    user-defined `debug` method when present.
//! 3. The dylib trait-FFI surface — the names below correspond 1:1 to
//!    the `STraitId` constants in `rsl_abi::traits::*`.
//!
//! N7 (compile-time auto-derive) and N8 (full convention-aware operator
//! dispatch for dylib types) will consult this table to synthesise
//! default impls and route operator calls to vtables; those passes
//! aren't shipped in v2 — runtime fallback covers `==` and `print` for
//! rsl-source ADTs.

/// One entry in the reserved-name table.
#[derive(Debug, Clone, Copy)]
pub struct Convention {
    /// rsl method name (the user-facing identifier).
    pub method: &'static str,
    /// Rust trait that this method satisfies, for cross-language docs.
    pub rust_trait: &'static str,
    /// Built-in operator (if any) that desugars to this method.
    pub operator: Option<&'static str>,
}

/// Canonical list of reserved method names. Kept ordered by trait so
/// readers can scan related conventions together.
pub const CONVENTIONS: &[Convention] = &[
    // Lifecycle.
    Convention { method: "clone",     rust_trait: "Clone",     operator: None },
    Convention { method: "default",   rust_trait: "Default",   operator: None },
    Convention { method: "drop",      rust_trait: "Drop",      operator: None },

    // Equality + ordering.
    Convention { method: "eq",        rust_trait: "PartialEq", operator: Some("==") },
    Convention { method: "ne",        rust_trait: "PartialEq", operator: Some("!=") },
    Convention { method: "cmp",       rust_trait: "Ord",       operator: Some("<=>") },
    Convention { method: "lt",        rust_trait: "PartialOrd",operator: Some("<") },
    Convention { method: "le",        rust_trait: "PartialOrd",operator: Some("<=") },
    Convention { method: "gt",        rust_trait: "PartialOrd",operator: Some(">") },
    Convention { method: "ge",        rust_trait: "PartialOrd",operator: Some(">=") },
    Convention { method: "hash",      rust_trait: "Hash",      operator: None },

    // Formatting.
    Convention { method: "debug",     rust_trait: "Debug",     operator: None },
    Convention { method: "to_string", rust_trait: "Display",   operator: None },

    // Conversion.
    Convention { method: "from",      rust_trait: "From",      operator: None },
    Convention { method: "into",      rust_trait: "Into",      operator: None },
    Convention { method: "try_from",  rust_trait: "TryFrom",   operator: None },
    Convention { method: "try_into",  rust_trait: "TryInto",   operator: None },
    Convention { method: "as_ref",    rust_trait: "AsRef",     operator: None },
    Convention { method: "as_mut",    rust_trait: "AsMut",     operator: None },
    Convention { method: "to_owned",  rust_trait: "ToOwned",   operator: None },

    // Iteration.
    Convention { method: "iter",      rust_trait: "IntoIterator", operator: None },
    Convention { method: "into_iter", rust_trait: "IntoIterator", operator: None },
    Convention { method: "next",      rust_trait: "Iterator",     operator: None },

    // Arithmetic + bitwise.
    Convention { method: "add",       rust_trait: "Add",       operator: Some("+") },
    Convention { method: "sub",       rust_trait: "Sub",       operator: Some("-") },
    Convention { method: "mul",       rust_trait: "Mul",       operator: Some("*") },
    Convention { method: "div",       rust_trait: "Div",       operator: Some("/") },
    Convention { method: "rem",       rust_trait: "Rem",       operator: Some("%") },
    Convention { method: "neg",       rust_trait: "Neg",       operator: Some("-(unary)") },
    Convention { method: "bitand",    rust_trait: "BitAnd",    operator: Some("&") },
    Convention { method: "bitor",     rust_trait: "BitOr",     operator: Some("|") },
    Convention { method: "bitxor",    rust_trait: "BitXor",    operator: Some("^") },
    Convention { method: "shl",       rust_trait: "Shl",       operator: Some("<<") },
    Convention { method: "shr",       rust_trait: "Shr",       operator: Some(">>") },
    Convention { method: "not",       rust_trait: "Not",       operator: Some("!") },

    // Function-call.
    Convention { method: "call",      rust_trait: "Fn",        operator: Some("(...)") },
];

/// Lookup by method name. `None` if the name is not reserved.
pub fn convention_for(method: &str) -> Option<&'static Convention> {
    CONVENTIONS.iter().find(|c| c.method == method)
}

/// Lookup by operator string. `None` if the operator is not reserved.
pub fn convention_for_operator(op: &str) -> Option<&'static Convention> {
    CONVENTIONS
        .iter()
        .find(|c| c.operator.is_some_and(|o| o == op))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_conventions_are_present() {
        assert!(convention_for("clone").is_some());
        assert!(convention_for("eq").is_some());
        assert!(convention_for("debug").is_some());
        assert!(convention_for("default").is_some());
        assert!(convention_for("hash").is_some());
        assert!(convention_for("add").is_some());
    }

    #[test]
    fn operator_lookup() {
        assert_eq!(convention_for_operator("+").unwrap().method, "add");
        assert_eq!(convention_for_operator("==").unwrap().method, "eq");
        assert!(convention_for_operator("not-an-op").is_none());
    }

    #[test]
    fn unknown_method_not_reserved() {
        assert!(convention_for("frobnicate").is_none());
    }
}
