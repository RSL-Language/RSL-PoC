# tree-sitter-rsl

Tree-sitter grammar for the [rsl](../) scripting language.

Drives editor features (syntax highlighting, code folding, structural
navigation, symbol jumping) in any editor that consumes tree-sitter:
Neovim, Helix, Zed, Emacs (treesit-auto), VS Code (via extensions),
GitHub web UI, and others.

## Build

Install dependencies (including the tree-sitter CLI) with **pnpm**. The
postinstall step that downloads the actual CLI binary is allowlisted via
`package.json`'s `pnpm.onlyBuiltDependencies`, so a plain `pnpm install`
suffices:

```sh
pnpm install --ignore-workspace
```

Then from this directory:

```sh
pnpm exec tree-sitter generate     # writes the C parser to src/parser.c
pnpm exec tree-sitter test         # runs the grammar corpus in test/corpus/
pnpm exec tree-sitter parse examples/showcase.rsl       # see a parse tree
pnpm exec tree-sitter highlight examples/showcase.rsl   # ANSI-color preview
```

Or the npm-script shorthands:

```sh
pnpm build    # generate
pnpm test     # tree-sitter test
pnpm parse examples/showcase.rsl
```

## Editor setup

### Neovim (`nvim-treesitter`)

Add a custom parser entry in your config:

```lua
local parser_config = require('nvim-treesitter.parsers').get_parser_configs()
parser_config.rsl = {
  install_info = {
    url = '/absolute/path/to/tree-sitter-rsl',  -- or a Git URL
    files = { 'src/parser.c' },
    branch = 'main',
    generate_requires_npm = false,
    requires_generate_from_grammar = false,
  },
  filetype = 'rsl',
}
```

then `:TSInstall rsl` and add `vim.filetype.add({ extension = { rsl = 'rsl' } })`.

### Helix

In `languages.toml`:

```toml
[[language]]
name = "rsl"
scope = "source.rsl"
file-types = ["rsl"]
roots = ["rsl.toml"]
comment-tokens = ["//"]
indent = { tab-width = 4, unit = "    " }

[[grammar]]
name = "rsl"
source = { local = { path = "/absolute/path/to/tree-sitter-rsl" } }
```

Then `hx --grammar fetch && hx --grammar build`, and drop the
`queries/` directory contents into `~/.config/helix/runtime/queries/rsl/`.

### Zed

In `~/.config/zed/extensions/rsl/`:

```
rsl/
├── extension.toml
├── grammars/
│   └── rsl.toml          # points at this directory
└── languages/
    └── rsl/
        ├── config.toml
        └── highlights.scm  # symlink or copy of queries/highlights.scm
```

See Zed's [extension docs](https://zed.dev/docs/extensions/languages) for
the full schema.

### Emacs (treesit, built-in 29+)

```elisp
(setq treesit-language-source-alist
      '((rsl "https://example.invalid/tree-sitter-rsl")))   ; or a local path
(treesit-install-language-grammar 'rsl)
(define-derived-mode rsl-mode prog-mode "rsl"
  (when (treesit-ready-p 'rsl) (treesit-major-mode-setup)))
(add-to-list 'auto-mode-alist '("\\.rsl\\'" . rsl-mode))
```

## Files

| File | Role |
|---|---|
| `grammar.js` | Grammar definition consumed by `tree-sitter generate`. |
| `queries/highlights.scm` | Syntax-highlighting captures. |
| `queries/locals.scm` | Scope/definition/reference info for symbol nav. |
| `queries/folds.scm` | Foldable regions. |
| `queries/injections.scm` | Cross-language injections (placeholder). |
| `test/corpus/` | `tree-sitter test` fixtures. |
| `examples/showcase.rsl` | Sample source for eyeballing highlights. |

## Grammar coverage

Tracks the surface grammar in
[`crates/rsl-syntax/src/parser.rs`](../crates/rsl-syntax/src/parser.rs):

- `fn`, `struct`, `let` (with optional `mut`, type annotation), expression
  statements
- top-level statements + `fn main()` co-existing
- block expression, `if`/`else` (chained), parenthesized expression
- binary ops (Pratt levels matching the rsl parser), unary `-`/`!`,
  references `&` / `&mut`, field access `.`, calls `(args)`
- literals: integer, float, bool, plain string, f-string with
  `{expr[:format_spec]}` interpolations and `\` escapes
- types: `Int`/`Float`/`Bool`/`str`/user-defined; `&T`/`&mut T`
- struct literal `Name { field: value, ... }`
- comments `//...` and `/* ... */`

Not yet covered (parser doesn't accept them either): generics, traits,
impl blocks, enums, lifetimes, `unsafe`, macros, imports. These will be
added alongside the corresponding parser support (M3+ work).
