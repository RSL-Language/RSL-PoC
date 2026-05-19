; Code-folding query for rsl. Each capture creates a foldable region in
; editors that drive folds off tree-sitter (Neovim, Helix, ...).

[
  (fn_definition)
  (struct_definition)
  (block)
  (parameter_list)
  (argument_list)
] @fold

(block_comment) @fold
