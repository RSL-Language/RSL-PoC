//! In-place editor for `package.toml`. Preserves formatting/comments via
//! `toml_edit`. Used by `rsl add` to record a new dependency.

use std::path::Path;

use toml_edit::{value, DocumentMut, Item, Table};

#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed package.toml: {0}")]
    Parse(#[from] toml_edit::TomlError),
}

/// Insert `dep_name = "^version"` (or a table form with `registry`) into
/// the `[dependencies]` section of `path`, creating the section if needed.
/// `local` registry is omitted from the written value.
pub fn add_dependency(
    path: &Path,
    dep_name: &str,
    version: &str,
    registry: &str,
) -> Result<(), EditError> {
    let src = std::fs::read_to_string(path)?;
    let mut doc: DocumentMut = src.parse()?;

    if !doc.contains_key("dependencies") {
        let mut t = Table::new();
        t.set_implicit(false);
        doc["dependencies"] = Item::Table(t);
    }
    let deps = doc["dependencies"].as_table_mut().expect("dependencies table");

    let spec = format!("^{}", version.trim_start_matches('v'));
    if registry == "local" || registry.is_empty() {
        deps[dep_name] = value(spec);
    } else {
        let mut t = toml_edit::InlineTable::new();
        t.insert("version", spec.into());
        t.insert("registry", registry.into());
        deps[dep_name] = Item::Value(toml_edit::Value::InlineTable(t));
    }

    std::fs::write(path, doc.to_string())?;
    Ok(())
}
