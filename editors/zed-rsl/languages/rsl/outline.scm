; Outline view — populates the symbol picker (Cmd-Shift-O in Zed).
;
; `@item` is the row in the outline. `@name` is the displayed label.
; `@context` is a small prefix (e.g. `fn`) rendered before the name.

(fn_definition
  "fn" @context
  name: (identifier) @name) @item

(struct_definition
  "struct" @context
  name: (identifier) @name) @item

(field_definition
  name: (identifier) @name) @item

; Surface module-level lets so users can jump to module constants.
(source_file
  (let_statement
    name: (identifier) @name) @item)
