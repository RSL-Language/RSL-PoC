//! Lexer tokens.

use crate::interner::SymbolId;
use crate::span::Span;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TokenKind {
    // Literals
    Ident(SymbolId),
    Int(i128),
    Float(f64),
    Char(char),
    Str(SymbolId),
    /// `'name` lifetime token. The lexer disambiguates between `'x'` (char)
    /// and `'name` (lifetime) via a three-character lookahead.
    Lifetime(SymbolId),

    // F-string framing — the lexer emits these around interpolated text.
    //   f"hello {name}!"  =>
    //     FStrOpen, FStrText("hello "), FStrInterpOpen,
    //       Ident("name"),
    //     FStrInterpClose, FStrText("!"), FStrClose
    FStrOpen,
    FStrText(SymbolId),
    FStrInterpOpen,
    FStrInterpClose,
    /// `:spec` between an f-string interpolation's expression and the
    /// closing brace. The lexer captures the raw spec text verbatim — the
    /// runtime parses it (`?` for Debug, `.N` for float precision, empty
    /// for Display). v4 (F4).
    FStrFormatSpec(SymbolId),
    FStrClose,

    // Keywords
    KwFn,
    KwLet,
    KwMut,
    KwReturn,
    KwIf,
    KwElse,
    KwWhile,
    KwLoop,
    KwBreak,
    KwContinue,
    KwTrue,
    KwFalse,
    KwImport,
    KwFrom,
    KwAs,
    KwPub,
    KwStruct,
    KwEnum,
    KwTrait,
    KwImpl,
    KwMatch,
    KwIn,
    KwFor,
    KwMove,
    KwWhere,
    KwSelf,
    KwSelfTy,

    // Punctuation
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Colon,
    Dot,
    DotDot,
    Arrow,
    FatArrow,
    Eq,
    EqEq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Amp,
    AmpAmp,
    Pipe,
    PipePipe,
    Bang,
    Caret,
    Question,
    At,

    // Compound-assignment operators (v3, P5).
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    AmpEq,
    PipeEq,
    CaretEq,
    LtLt,
    LtLtEq,
    GtGt,
    GtGtEq,

    // Inclusive-range operator (v3, P3). Exclusive `..` is `DotDot` above.
    DotDotEq,

    Eof,
}
