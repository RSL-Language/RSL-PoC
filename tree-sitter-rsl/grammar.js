/**
 * tree-sitter grammar for rsl.
 *
 * Mirrors the surface grammar accepted by the hand-written parser in
 * `crates/rsl-syntax/src/parser.rs`. Editor features (syntax highlighting,
 * folding, symbol navigation, structural selection) are driven entirely
 * off the parse tree this grammar produces — they are *not* required to
 * agree with the type/borrow checker, so type-level constructs (lifetimes,
 * trait bounds, …) parse loosely.
 *
 * To regenerate the C parser: `tree-sitter generate`.
 * To run the test corpus: `tree-sitter test`.
 */

const PREC = {
  assign: 1,
  range: 2,
  logical_or: 3,
  logical_and: 4,
  compare: 5,
  bitor: 6,
  bitxor: 7,
  bitand: 8,
  shift: 9,
  add: 10,
  mul: 11,
  cast: 12,
  unary: 13,
  call: 14,
  field: 15,
};

module.exports = grammar({
  name: 'rsl',

  word: $ => $.identifier,

  extras: $ => [
    /[ \t\r\n]/,
    $.line_comment,
    $.block_comment,
  ],

  conflicts: $ => [
    // Block expression at statement position vs callee of a call.
    [$._expression, $._block_form_expression],
    // `fn name(params) { body }` at module scope is a fn_definition, but
    // the same shape is also a fn_expression. The contexts that reach
    // each rule disambiguate at the top level.
    [$.fn_definition, $.fn_expression],
  ],

  rules: {
    // ---- top level ------------------------------------------------------

    source_file: $ => repeat($._top_item),

    _top_item: $ => choice(
      $.import_item,
      $.from_import_item,
      $.fn_definition,
      $.struct_definition,
      $._statement,
    ),

    // ---- imports --------------------------------------------------------

    // `import [.]foo[.bar] [as alias]` — relative paths start with a dot.
    import_item: $ => seq(
      'import',
      field('path', $.import_path),
      optional(seq('as', field('alias', $.identifier))),
      optional(';'),
    ),

    // `from [.]foo[.bar] import { name [as a], ... } [as group];`
    // `from [.]foo[.bar] import *;`
    from_import_item: $ => seq(
      'from',
      field('from', $.import_path),
      'import',
      choice(
        seq(
          '{',
          commaSep($.imported_name),
          optional(','),
          '}',
          optional(seq('as', field('group', $.identifier))),
        ),
        '*',
      ),
      ';',
    ),

    import_path: $ => seq(
      optional('.'),
      sepBy1($.identifier, '.'),
    ),

    imported_name: $ => seq(
      field('name', $.identifier),
      optional(seq('as', field('alias', $.identifier))),
    ),

    // ---- items ----------------------------------------------------------

    fn_definition: $ => seq(
      optional($.visibility),
      'fn',
      field('name', $.identifier),
      field('parameters', $.parameter_list),
      optional(seq('->', field('return_type', $._type))),
      field('body', $.block),
    ),

    visibility: _ => 'pub',

    parameter_list: $ => seq(
      '(',
      commaSep($.parameter),
      optional(','),
      ')',
    ),

    parameter: $ => seq(
      field('name', $.identifier),
      ':',
      field('type', $._type),
    ),

    struct_definition: $ => seq(
      optional($.visibility),
      'struct',
      field('name', $.identifier),
      '{',
      commaSep($.field_definition),
      optional(','),
      '}',
    ),

    field_definition: $ => seq(
      optional($.visibility),
      field('name', $.identifier),
      ':',
      field('type', $._type),
    ),

    // ---- types ----------------------------------------------------------

    _type: $ => choice(
      $.type_path,
      $.reference_type,
    ),

    type_path: $ => $.identifier,

    reference_type: $ => seq(
      '&',
      optional($.mutable),
      $._type,
    ),

    mutable: _ => 'mut',

    // ---- statements -----------------------------------------------------

    _statement: $ => choice(
      $.let_statement,
      $.expression_statement,
    ),

    let_statement: $ => seq(
      // `pub` is meaningful only at module top level (it gates exports);
      // the parser accepts it on inner lets too and ignores it there.
      optional($.visibility),
      'let',
      optional($.mutable),
      field('name', $.identifier),
      optional(seq(':', field('type', $._type))),
      '=',
      field('value', $._expression),
      ';',
    ),

    // Statements now require `;` after non-block-form expressions
    // (Rust-style). Block-form expressions (if/block) may stand alone.
    expression_statement: $ => choice(
      seq($._expression, ';'),
      prec(1, $._block_form_expression),
    ),

    _block_form_expression: $ => choice(
      $.if_expression,
      $.block_expression,
    ),

    // ---- blocks ---------------------------------------------------------

    // Block contents are statements (each ending in `;` or block-form),
    // optionally followed by a trailing expression that becomes the block's
    // value (Rust-style).
    block: $ => seq(
      '{',
      repeat($._statement),
      optional(field('trailing', $._expression)),
      '}',
    ),

    block_expression: $ => $.block,

    // ---- expressions ----------------------------------------------------
    //
    // We carry two alternates:
    //   `_expression`            — full grammar, allows struct literals.
    //   `_expression_no_struct`  — same but excludes `struct_literal`,
    //                              used in positions where `Name { ... }`
    //                              would be ambiguous with a following
    //                              block (if/while/match conditions, etc).

    _expression: $ => choice(
      $.integer_literal,
      $.float_literal,
      $.bool_literal,
      $.string_literal,
      $.f_string,
      $.struct_literal,
      $.identifier,
      $.parenthesized_expression,
      $.unary_expression,
      $.reference_expression,
      $.binary_expression,
      $.call_expression,
      $.field_expression,
      $.assignment_expression,
      $.if_expression,
      $.block_expression,
      $.closure_expression,
      $.fn_expression,
    ),

    _expression_no_struct: $ => choice(
      $.integer_literal,
      $.float_literal,
      $.bool_literal,
      $.string_literal,
      $.f_string,
      // No struct_literal here.
      $.identifier,
      $.parenthesized_expression,
      $.unary_expression,
      $.reference_expression,
      $.binary_expression,
      $.call_expression,
      $.field_expression,
      $.assignment_expression,
      $.if_expression,
      $.closure_expression,
      $.fn_expression,
      // block_expression intentionally absent: in condition position the
      // block belongs to the surrounding `if`/`while`/`match`.
    ),

    parenthesized_expression: $ => seq('(', $._expression, ')'),

    unary_expression: $ => prec(PREC.unary, seq(
      choice('-', '!'),
      $._expression,
    )),

    reference_expression: $ => prec(PREC.unary, seq(
      '&',
      optional($.mutable),
      $._expression,
    )),

    binary_expression: $ => {
      const operators = [
        [PREC.mul,         'left',  choice('*', '/', '%')],
        [PREC.add,         'left',  choice('+', '-')],
        [PREC.shift,       'left',  choice('<<', '>>')],
        [PREC.bitand,      'left',  '&'],
        [PREC.bitxor,      'left',  '^'],
        [PREC.bitor,       'left',  '|'],
        [PREC.compare,     'left',  choice('==', '!=', '<', '<=', '>', '>=')],
        [PREC.logical_and, 'left',  '&&'],
        [PREC.logical_or,  'left',  '||'],
      ];
      return choice(...operators.map(([precedence, assoc, op]) =>
        prec[assoc](precedence, seq(
          field('left', $._expression),
          field('operator', op),
          field('right', $._expression),
        ))
      ));
    },

    assignment_expression: $ => prec.right(PREC.assign, seq(
      field('target', $.identifier),
      '=',
      field('value', $._expression),
    )),

    call_expression: $ => prec(PREC.call, seq(
      field('callee', $._expression),
      field('arguments', $.argument_list),
    )),

    argument_list: $ => seq(
      '(',
      commaSep($._expression),
      optional(','),
      ')',
    ),

    field_expression: $ => prec(PREC.field, seq(
      field('value', $._expression),
      '.',
      field('field', $.identifier),
    )),

    if_expression: $ => prec.right(seq(
      'if',
      field('condition', $._expression_no_struct),
      field('consequence', $.block),
      optional(seq(
        'else',
        field('alternative', choice($.block, $.if_expression)),
      )),
    )),

    // `|x| expr`, `|x, y: Ty| -> Ret { ... }`, `|| body`.
    closure_expression: $ => seq(
      field('parameters', $.closure_parameters),
      optional(seq('->', field('return_type', $._type))),
      field('body', $._expression),
    ),

    closure_parameters: $ => choice(
      '||',
      seq(
        '|',
        commaSep($.closure_parameter),
        optional(','),
        '|',
      ),
    ),

    closure_parameter: $ => seq(
      field('name', $.identifier),
      optional(seq(':', field('type', $._type))),
    ),

    // `fn [name] (params) [-> Ret] { ... }` — anonymous-fn expression.
    // The optional `name` is decorative.
    fn_expression: $ => seq(
      'fn',
      optional(field('name', $.identifier)),
      field('parameters', $.parameter_list),
      optional(seq('->', field('return_type', $._type))),
      field('body', $.block),
    ),

    struct_literal: $ => prec(PREC.call, seq(
      field('type', $.identifier),
      '{',
      commaSep($.field_initializer),
      optional(','),
      '}',
    )),

    field_initializer: $ => seq(
      field('name', $.identifier),
      ':',
      field('value', $._expression),
    ),

    // ---- literals -------------------------------------------------------

    integer_literal: _ => token(seq(
      /[0-9]/,
      /[0-9_]*/,
      optional(/[iuIU](8|16|32|64|128|size)/),
    )),

    float_literal: _ => token(seq(
      /[0-9]/, /[0-9_]*/,
      '.',
      /[0-9]/, /[0-9_]*/,
      optional(/[fF](32|64)/),
    )),

    bool_literal: _ => choice('true', 'false'),

    string_literal: $ => seq(
      '"',
      repeat(choice(
        $.string_content,
        $.escape_sequence,
      )),
      token.immediate('"'),
    ),

    string_content: _ => token.immediate(prec(1, /[^"\\]+/)),
    escape_sequence: _ => token.immediate(seq('\\', choice(
      /[nrt"\\0{}]/,
      seq('x', /[0-9a-fA-F]{2}/),
      seq('u', '{', /[0-9a-fA-F]{1,6}/, '}'),
    ))),

    // F-strings: `f"prefix {expr} suffix"`. Interpolations contain an
    // arbitrary expression and an optional format spec after `:`.
    f_string: $ => seq(
      'f"',
      repeat(choice(
        $.f_string_text,
        $.escape_sequence,
        $.f_string_interpolation,
      )),
      token.immediate('"'),
    ),

    f_string_text: _ => token.immediate(prec(1, /[^"\\{}]+/)),

    f_string_interpolation: $ => seq(
      '{',
      field('expression', $._expression),
      optional(seq(':', field('format_spec', $.f_string_format_spec))),
      '}',
    ),

    f_string_format_spec: _ => /[^}]+/,

    // ---- identifiers ----------------------------------------------------

    identifier: _ => /[a-zA-Z_][a-zA-Z0-9_]*/,

    // ---- comments -------------------------------------------------------

    line_comment: _ => token(seq('//', /[^\n]*/)),
    block_comment: _ => token(seq('/*', /[^*]*\*+([^/*][^*]*\*+)*/, '/')),
  },
});

function commaSep(rule) {
  return optional(commaSep1(rule));
}

function commaSep1(rule) {
  return seq(rule, repeat(seq(',', rule)));
}

function sepBy1(rule, sep) {
  return seq(rule, repeat(seq(sep, rule)));
}
