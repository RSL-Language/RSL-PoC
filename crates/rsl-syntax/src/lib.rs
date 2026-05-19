//! rsl-syntax: lexer, parser, AST, diagnostics.
//!
//! M0 entry point: `parse_module(src, file_id, &mut syms)` returns an AST and
//! collected diagnostics. AST hashing arrives in M1/M4.

#![forbid(unsafe_code)]

pub mod ast;
pub mod diag;
pub mod hash;
pub mod interner;
pub mod lexer;
pub mod parser;
pub mod span;
pub mod token;

pub use ast::*;
pub use diag::{Diagnostic, Label};
pub use hash::{ast_hash, AstHashBytes, CANONICAL_SCHEMA_VERSION};
pub use interner::{SymbolId, Symbols};
pub use span::{FileId, ModuleId, SourceMap, Span};
pub use token::{Token, TokenKind};

pub struct ParseOutcome {
    pub module: Module,
    pub diags: Vec<Diagnostic>,
}

pub fn parse_module(src: &str, file: FileId, syms: &mut Symbols) -> ParseOutcome {
    let lex = lexer::Lexer::new(src, file, syms).run();
    let mut diags = lex.diags;
    let parse = parser::Parser::new(lex.tokens, file, syms).parse_module();
    diags.extend(parse.diags);
    ParseOutcome { module: parse.module, diags }
}
