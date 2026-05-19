; Tree-sitter highlight query for rsl.
;
; Capture names follow the standard tree-sitter highlight vocabulary
; (`@keyword`, `@function`, `@string`, ...). Most editors with tree-sitter
; integration (Neovim, Helix, Zed, Emacs treesit) recognize these directly.

; ---- keywords -------------------------------------------------------------
;
; Only keywords that appear as anonymous tokens in the grammar are listed
; here. As the parser gains support for more language features (return,
; while, match, ...) the corresponding tokens will become available.

[
  "fn"
  "let"
  "if"
  "else"
  "struct"
  "import"
  "from"
  "as"
] @keyword

"*" @keyword.import

(mutable) @keyword.storage.modifier
(visibility) @keyword.modifier

; ---- imports --------------------------------------------------------------

(import_path) @namespace
(import_item alias: (identifier) @namespace)
(from_import_item group: (identifier) @namespace)
(imported_name name: (identifier) @function)
(imported_name alias: (identifier) @function)

; ---- literals -------------------------------------------------------------

(integer_literal) @number
(float_literal) @number.float
(bool_literal) @boolean

(string_literal) @string
(escape_sequence) @string.escape
(string_content) @string

; ---- f-strings ------------------------------------------------------------

(f_string) @string
(f_string_text) @string
(f_string_interpolation
  "{" @punctuation.special
  "}" @punctuation.special)
(f_string_format_spec) @string.special

; ---- comments -------------------------------------------------------------

(line_comment) @comment
(block_comment) @comment

; ---- definitions ----------------------------------------------------------

(fn_definition
  name: (identifier) @function)

(parameter
  name: (identifier) @variable.parameter)

(struct_definition
  name: (identifier) @type)

(field_definition
  name: (identifier) @property)

; ---- types ----------------------------------------------------------------

(type_path) @type
(reference_type "&" @operator)

; Built-in primitive type names get a brighter color.
((type_path) @type.builtin
  (#match? @type.builtin "^(Int|Float|Bool|str|Unit|Never)$"))

; ---- expressions ----------------------------------------------------------

(call_expression
  callee: (identifier) @function.call)

(call_expression
  callee: (field_expression
    field: (identifier) @function.method.call))

(field_expression
  field: (identifier) @property)

(struct_literal
  type: (identifier) @type)

(field_initializer
  name: (identifier) @property)

; ---- variables (fallback) -------------------------------------------------
;
; This must come last; earlier, more-specific captures win at runtime.

(identifier) @variable

; Common built-in functions get @function.builtin.
((identifier) @function.builtin
  (#match? @function.builtin "^(print|eprint|dbg|panic|assert)$"))

; ---- operators / punctuation ---------------------------------------------

[
  "+" "-" "*" "/" "%"
  "==" "!=" "<" "<=" ">" ">="
  "<<" ">>"
  "&&" "||" "!"
  "|" "^"
  "=" "->"
] @operator

[
  "(" ")"
  "{" "}"
] @punctuation.bracket

[
  ","
  ";"
  ":"
  "."
] @punctuation.delimiter
