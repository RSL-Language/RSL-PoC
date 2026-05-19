# zed-rsl

[Zed editor](https://zed.dev) extension for the rsl scripting language.

Provides syntax highlighting, bracket matching, code folding, smart
indentation, and an outline view powered by the
[`tree-sitter-rsl`](../../tree-sitter-rsl) grammar.

## Install (development)

Zed loads "dev extensions" from a local directory, but it still installs
the grammar by `git clone`. The setup script below initialises the
sibling `tree-sitter-rsl` directory as a local git repo and points
`extension.toml` at a `file://` URL so Zed clones from disk.

1. Install the tree-sitter CLI (only needed the first time):

   ```sh
   cd ../../tree-sitter-rsl
   pnpm install --ignore-workspace
   ```

2. From this directory, run:

   ```sh
   ./scripts/sync-grammar.sh
   ```

   It does: `git init` (if missing) → `tree-sitter generate` →
   commit pending changes → rewrite the `commit = "..."` field in
   `extension.toml` to point at the new HEAD → wipe Zed's stale checkout
   under `grammars/rsl/`.

3. In Zed, open the command palette (`Cmd-Shift-P`) and run
   **`zed: install dev extension`**, then pick this directory
   (`editors/zed-rsl`). Zed clones the local `file://` URL, compiles the
   parser via its bundled wasi-sdk, and loads the queries.

4. Open `tree-sitter-rsl/examples/showcase.rsl` (or any `.rsl` file) to
   see the highlights take effect.

Whenever you edit `grammar.js`, just re-run `./scripts/sync-grammar.sh`
and re-run `zed: install dev extension`.

## Install (from a registry)

Once `tree-sitter-rsl` is published to a public Git host and this
extension is registered with the Zed extension marketplace, users can
install it via the **Extensions** view (`Cmd-Shift-X`) and search for
"rsl".

The `[grammars.rsl]` block in `extension.toml` will need a real
`repository` URL and a pinned `commit` before publishing.

## Files

| Path | Role |
|---|---|
| `extension.toml` | Manifest: id, version, grammar pointer. |
| `languages/rsl/config.toml` | File-type binding, comment markers, brackets. |
| `languages/rsl/highlights.scm` | Syntax highlighting captures. |
| `languages/rsl/brackets.scm` | Bracket-pair info for matching/jumping. |
| `languages/rsl/indents.scm` | Indentation rules. |
| `languages/rsl/outline.scm` | Symbols in the outline view. |
| `languages/rsl/injections.scm` | Cross-language injections (placeholder). |
| `scripts/sync-grammar.sh` | Commit grammar, pin its hash in `extension.toml`. |

## What's highlighted

- Keywords: `fn`, `let`, `if`/`else`, `struct`, `mut`, `pub`.
- Built-in types (`Int`, `Float`, `Bool`, `str`, `Unit`, `Never`) get a
  distinct colour from user-defined types.
- Built-in functions (`print`, `eprint`, `dbg`, `panic`, `assert`) get a
  distinct colour from user-defined functions.
- f-strings: surrounding string body coloured as `@string`, the `{...}`
  markers as `@punctuation.special`, the interpolated expression
  inherits its own syntactic colours, format specs as `@string.special`.
- Operators (Pratt levels), punctuation, comments — standard.

## Coverage and limitations

Tracks the surface grammar in
[`crates/rsl-syntax/src/parser.rs`](../../crates/rsl-syntax/src/parser.rs):
`fn`/`struct`/`let` (with optional `mut`, type annotation), block
expressions, `if`/`else`, calls, field access, struct literals,
references, integer/float/bool/string literals, f-string interpolation.

Not yet (parser doesn't accept these either): generics, traits, impl
blocks, enums, lifetimes, `unsafe`, macros, imports. These will be added
to the grammar alongside the parser as M3+ milestones complete.

A language server (`rsl-ls`) is planned for M9 — once it exists, the
extension will declare it under `[language_servers]` in `extension.toml`
and Zed users will get diagnostics, hover, and go-to-definition.
