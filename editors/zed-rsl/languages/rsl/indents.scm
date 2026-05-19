; Indentation rules.
;
; `@indent` marks a node whose children should be indented one level past
; the node's own column. `@end` re-aligns the closing token to the parent
; level (so `}` lines up under the `{`).

[
  (block)
  (parameter_list)
  (argument_list)
  (struct_definition)
  (struct_literal)
  (if_expression)
] @indent

(_ "}" @end)
(_ ")" @end)
