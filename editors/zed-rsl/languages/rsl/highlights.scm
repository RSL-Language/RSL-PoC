; Syntax highlighting for rsl in Zed.
;
; Zed's highlight vocabulary follows the standard tree-sitter conventions
; (`@keyword`, `@function`, `@string`, ...). Captures are matched
; bottom-up — later, more-specific captures override earlier ones, so the
; generic `(identifier) @variable` fallback at the bottom is fine.

; ---- keywords -------------------------------------------------------------

[
  "fn"
  "let"
  "if"
  "else"
  "struct"
] @keyword

(mutable) @keyword.storage.modifier
(visibility) @keyword.modifier

; ---- literals -------------------------------------------------------------

(integer_literal) @number
(float_literal) @number.float
(bool_literal) @boolean

(string_literal) @string
(escape_sequence) @string.escape
(string_content) @string

; f-strings render as a string with the `{...}` interpolation markers
; receiving their own colour so the expression inside stands out.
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

; Built-in primitives get a brighter colour so user types stand apart.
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

; ---- variables ------------------------------------------------------------

(identifier) @variable

; Built-in functions get a brighter colour than user identifiers.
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
