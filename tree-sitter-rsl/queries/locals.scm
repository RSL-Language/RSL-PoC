; Locals query for rsl — drives editor symbol jumping ("go to definition",
; rename, find references). Scopes wrap regions where a definition is
; visible; definitions create bindings; references resolve to the nearest
; enclosing definition of the same name.

; ---- scopes ---------------------------------------------------------------

(source_file) @local.scope
(fn_definition) @local.scope
(block) @local.scope
(if_expression) @local.scope

; ---- definitions ----------------------------------------------------------

(fn_definition
  name: (identifier) @local.definition.function)

(parameter
  name: (identifier) @local.definition.parameter)

(let_statement
  name: (identifier) @local.definition.var)

(struct_definition
  name: (identifier) @local.definition.type)

(field_definition
  name: (identifier) @local.definition.field)

; ---- references -----------------------------------------------------------

(identifier) @local.reference
