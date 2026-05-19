; Language injection query for rsl.
;
; The expression inside `{...}` of an f-string is already parsed as part of
; the rsl grammar, so no cross-language injection is needed there — editors
; will syntax-highlight it as rsl naturally.
;
; This file is a placeholder for future injections (e.g. SQL inside a
; `sql!(...)` macro once macros land in M8+).

; Example shape, kept commented for future use:
;
; ((macro_invocation
;   name: (identifier) @_name
;   arguments: (token_tree) @injection.content)
;  (#eq? @_name "sql")
;  (#set! injection.language "sql"))
