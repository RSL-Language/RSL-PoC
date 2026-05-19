//! Hand-written lexer. Produces a flat `Vec<Token>` including EOF.
//!
//! F-strings are segmented at lex time so the parser can build a structural
//! `FString` AST node without re-scanning. Inside a `{ ... }` interpolation we
//! recursively lex normal tokens until the matching `}`.

use crate::diag::Diagnostic;
use crate::interner::Symbols;
use crate::span::{FileId, Span};
use crate::token::{Token, TokenKind};

pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    file: FileId,
    syms: &'a mut Symbols,
    tokens: Vec<Token>,
    diags: Vec<Diagnostic>,
}

pub struct LexResult {
    pub tokens: Vec<Token>,
    pub diags: Vec<Diagnostic>,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str, file: FileId, syms: &'a mut Symbols) -> Self {
        Self {
            src: src.as_bytes(),
            pos: 0,
            file,
            syms,
            tokens: Vec::new(),
            diags: Vec::new(),
        }
    }

    pub fn run(mut self) -> LexResult {
        self.lex_tokens();
        let span = self.span_at(self.pos);
        self.tokens.push(Token { kind: TokenKind::Eof, span });
        LexResult { tokens: self.tokens, diags: self.diags }
    }

    fn lex_tokens(&mut self) {
        while self.pos < self.src.len() {
            self.skip_trivia();
            if self.pos >= self.src.len() {
                break;
            }
            let start = self.pos;
            let b = self.src[self.pos];
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.lex_ident_or_keyword(start),
                b'0'..=b'9' => self.lex_number(start),
                b'"' => self.lex_plain_string(start),
                b'\'' => self.lex_char(start),
                _ => self.lex_punct_or_error(start),
            }
        }
    }

    fn lex_char(&mut self, start: usize) {
        // Disambiguate char literal vs lifetime token. A char literal looks
        // like `'X'` (escape allowed). A lifetime is `'name` not followed by
        // a closing quote.
        //
        // Rules (matches rustc):
        //   * `'` followed by an escape sequence (`\n`, `\\`, etc.) ⇒ char.
        //   * `'` followed by ASCII letter/underscore + closing `'` (with
        //     exactly one char between) ⇒ char.
        //   * `'` followed by an identifier-start char and no closing
        //     `'` immediately after the identifier ⇒ lifetime.
        if self.looks_like_lifetime() {
            self.lex_lifetime(start);
            return;
        }
        self.pos += 1; // skip opening `'`
        let mut buf = String::with_capacity(2);
        while self.pos < self.src.len() && self.src[self.pos] != b'\'' {
            if self.src[self.pos] == b'\\' && self.pos + 1 < self.src.len() {
                let c = match self.src[self.pos + 1] {
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'\\' => '\\',
                    b'\'' => '\'',
                    b'"' => '"',
                    b'0' => '\0',
                    other => other as char,
                };
                buf.push(c);
                self.pos += 2;
            } else {
                buf.push(self.src[self.pos] as char);
                self.pos += 1;
            }
        }
        if self.pos < self.src.len() {
            self.pos += 1; // skip closing `'`
        } else {
            self.diag_error("E0023", "unterminated char literal", start);
        }
        let mut chars = buf.chars();
        let c = chars.next().unwrap_or('\0');
        if chars.next().is_some() {
            self.diag_error(
                "E0024",
                "char literal must contain exactly one character",
                start,
            );
        }
        self.push(TokenKind::Char(c), start);
    }

    /// Three-character lookahead from the `'` cursor. Char literal forms
    /// always close within a small window — if we find `[A-Za-z_]+` without
    /// a closing `'` immediately after, this is a lifetime.
    fn looks_like_lifetime(&self) -> bool {
        // self.src[self.pos] == b'\''
        let next = self.src.get(self.pos + 1).copied();
        let Some(c1) = next else { return false };
        if !(c1.is_ascii_alphabetic() || c1 == b'_') {
            return false;
        }
        // Find the end of the identifier starting at pos+1.
        let mut end = self.pos + 1;
        while end < self.src.len()
            && (self.src[end].is_ascii_alphanumeric() || self.src[end] == b'_')
        {
            end += 1;
        }
        // If a closing `'` immediately follows AND the identifier is exactly
        // one char wide, it's a char literal (`'x'`). Otherwise it's a
        // lifetime.
        if end - (self.pos + 1) == 1 && self.src.get(end).copied() == Some(b'\'') {
            return false;
        }
        true
    }

    fn lex_lifetime(&mut self, start: usize) {
        self.pos += 1; // skip leading `'`
        let id_start = self.pos;
        while self.pos < self.src.len()
            && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_')
        {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.src[id_start..self.pos]).expect("ascii ident");
        let sym = self.syms.intern(text);
        self.push(TokenKind::Lifetime(sym), start);
    }

    fn skip_trivia(&mut self) {
        loop {
            // Whitespace
            while self.pos < self.src.len() {
                let c = self.src[self.pos];
                if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            // Line comment
            if self.pos + 1 < self.src.len() && self.src[self.pos] == b'/' && self.src[self.pos + 1] == b'/' {
                while self.pos < self.src.len() && self.src[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            // Block comment (non-nesting for M0)
            if self.pos + 1 < self.src.len() && self.src[self.pos] == b'/' && self.src[self.pos + 1] == b'*' {
                self.pos += 2;
                while self.pos + 1 < self.src.len()
                    && !(self.src[self.pos] == b'*' && self.src[self.pos + 1] == b'/')
                {
                    self.pos += 1;
                }
                if self.pos + 1 < self.src.len() {
                    self.pos += 2;
                }
                continue;
            }
            break;
        }
    }

    fn lex_ident_or_keyword(&mut self, start: usize) {
        while self.pos < self.src.len() && is_ident_continue(self.src[self.pos]) {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.src[start..self.pos]).expect("ascii source");

        // f"..." prefix.
        if text == "f" && self.pos < self.src.len() && self.src[self.pos] == b'"' {
            self.lex_fstring(start);
            return;
        }

        let kind = match text {
            "fn" => TokenKind::KwFn,
            "let" => TokenKind::KwLet,
            "mut" => TokenKind::KwMut,
            "return" => TokenKind::KwReturn,
            "if" => TokenKind::KwIf,
            "else" => TokenKind::KwElse,
            "while" => TokenKind::KwWhile,
            "loop" => TokenKind::KwLoop,
            "break" => TokenKind::KwBreak,
            "continue" => TokenKind::KwContinue,
            "true" => TokenKind::KwTrue,
            "false" => TokenKind::KwFalse,
            "import" => TokenKind::KwImport,
            "from" => TokenKind::KwFrom,
            "as" => TokenKind::KwAs,
            "pub" => TokenKind::KwPub,
            "struct" => TokenKind::KwStruct,
            "enum" => TokenKind::KwEnum,
            "trait" => TokenKind::KwTrait,
            "impl" => TokenKind::KwImpl,
            "match" => TokenKind::KwMatch,
            "in" => TokenKind::KwIn,
            "for" => TokenKind::KwFor,
            "move" => TokenKind::KwMove,
            "where" => TokenKind::KwWhere,
            "self" => TokenKind::KwSelf,
            "Self" => TokenKind::KwSelfTy,
            _ => TokenKind::Ident(self.syms.intern(text)),
        };
        self.push(kind, start);
    }

    fn lex_number(&mut self, start: usize) {
        // Decimal int / float, plus `0x` / `0b` / `0o` radix-prefixed
        // integers. `_` is accepted anywhere among the digits as a visual
        // separator and stripped before parsing. No exponent notation.

        // Radix-prefixed integer literals: `0x..` / `0b..` / `0o..`.
        if self.src[self.pos] == b'0' && self.pos + 1 < self.src.len() {
            let radix: u32 = match self.src[self.pos + 1] {
                b'x' | b'X' => 16,
                b'o' | b'O' => 8,
                b'b' | b'B' => 2,
                _ => 0,
            };
            if radix != 0 {
                self.pos += 2; // consume `0x` / `0o` / `0b`
                let digits_start = self.pos;
                let mut saw_digit = false;
                while self.pos < self.src.len() {
                    let c = self.src[self.pos];
                    if c == b'_' {
                        self.pos += 1;
                        continue;
                    }
                    let valid = match radix {
                        16 => c.is_ascii_hexdigit(),
                        8 => (b'0'..=b'7').contains(&c),
                        2 => c == b'0' || c == b'1',
                        _ => unreachable!(),
                    };
                    if !valid {
                        break;
                    }
                    saw_digit = true;
                    self.pos += 1;
                }
                let raw = std::str::from_utf8(&self.src[digits_start..self.pos])
                    .expect("ascii digits");
                let cleaned: String = raw.chars().filter(|c| *c != '_').collect();
                let kind = if !saw_digit {
                    self.diag_error("E0011", "integer literal has no digits", start);
                    TokenKind::Int(0)
                } else {
                    match i128::from_str_radix(&cleaned, radix) {
                        Ok(v) => TokenKind::Int(v),
                        Err(_) => {
                            self.diag_error("E0011", "invalid integer literal", start);
                            TokenKind::Int(0)
                        }
                    }
                };
                self.push(kind, start);
                return;
            }
        }

        // Decimal integer / float.
        let mut is_float = false;
        while self.pos < self.src.len()
            && (self.src[self.pos].is_ascii_digit() || self.src[self.pos] == b'_')
        {
            self.pos += 1;
        }
        if self.pos + 1 < self.src.len()
            && self.src[self.pos] == b'.'
            && self.src[self.pos + 1].is_ascii_digit()
        {
            is_float = true;
            self.pos += 1;
            while self.pos < self.src.len()
                && (self.src[self.pos].is_ascii_digit() || self.src[self.pos] == b'_')
            {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.src[start..self.pos]).expect("ascii digits");
        let cleaned: String = text.chars().filter(|c| *c != '_').collect();
        let kind = if is_float {
            match cleaned.parse::<f64>() {
                Ok(v) => TokenKind::Float(v),
                Err(_) => {
                    self.diag_error("E0010", "invalid float literal", start);
                    TokenKind::Float(0.0)
                }
            }
        } else {
            match cleaned.parse::<i128>() {
                Ok(v) => TokenKind::Int(v),
                Err(_) => {
                    self.diag_error("E0011", "invalid integer literal", start);
                    TokenKind::Int(0)
                }
            }
        };
        self.push(kind, start);
    }

    fn lex_plain_string(&mut self, start: usize) {
        self.pos += 1; // skip opening "
        let body_start = self.pos;
        while self.pos < self.src.len() && self.src[self.pos] != b'"' {
            if self.src[self.pos] == b'\\' && self.pos + 1 < self.src.len() {
                self.pos += 2;
            } else {
                self.pos += 1;
            }
        }
        let body = &self.src[body_start..self.pos];
        let decoded = decode_string_escapes(body);
        if self.pos >= self.src.len() {
            self.diag_error("E0020", "unterminated string literal", start);
        } else {
            self.pos += 1; // skip closing "
        }
        let sym = self.syms.intern(&decoded);
        self.push(TokenKind::Str(sym), start);
    }

    fn lex_fstring(&mut self, start: usize) {
        // We've consumed `f`; now the `"` opens the f-string.
        self.push(TokenKind::FStrOpen, start);
        self.pos += 1; // skip opening "

        let mut text_buf = String::new();
        let mut text_start = self.pos;

        while self.pos < self.src.len() {
            let c = self.src[self.pos];
            if c == b'"' {
                if !text_buf.is_empty() || text_start != self.pos {
                    let slice = &self.src[text_start..self.pos];
                    text_buf.push_str(&decode_string_escapes(slice));
                    if !text_buf.is_empty() {
                        let sym = self.syms.intern(&text_buf);
                        self.push(TokenKind::FStrText(sym), text_start);
                    }
                }
                self.pos += 1;
                let close_span = self.span_at(self.pos);
                self.tokens.push(Token { kind: TokenKind::FStrClose, span: close_span });
                return;
            }
            if c == b'{' {
                // `{{` -> literal `{`.
                if self.pos + 1 < self.src.len() && self.src[self.pos + 1] == b'{' {
                    text_buf.push_str(&decode_string_escapes(&self.src[text_start..self.pos]));
                    text_buf.push('{');
                    self.pos += 2;
                    text_start = self.pos;
                    continue;
                }
                // Flush any accumulated text.
                let slice = &self.src[text_start..self.pos];
                text_buf.push_str(&decode_string_escapes(slice));
                if !text_buf.is_empty() {
                    let sym = self.syms.intern(&text_buf);
                    self.push(TokenKind::FStrText(sym), text_start);
                    text_buf.clear();
                }
                let open_span = self.span_at(self.pos);
                self.tokens.push(Token { kind: TokenKind::FStrInterpOpen, span: open_span });
                self.pos += 1;
                // Recursively lex normal tokens until matching `}`. M0 supports
                // a single non-nested expression inside the braces.
                self.lex_interp_body();
                text_start = self.pos;
                continue;
            }
            if c == b'\\' && self.pos + 1 < self.src.len() {
                self.pos += 2;
                continue;
            }
            self.pos += 1;
        }

        self.diag_error("E0021", "unterminated f-string", start);
    }

    fn lex_interp_body(&mut self) {
        let mut depth: u32 = 0;
        while self.pos < self.src.len() {
            self.skip_trivia();
            if self.pos >= self.src.len() {
                break;
            }
            let c = self.src[self.pos];
            if c == b'}' && depth == 0 {
                let span = self.span_at(self.pos);
                self.tokens.push(Token { kind: TokenKind::FStrInterpClose, span });
                self.pos += 1;
                return;
            }
            // v4 (F4): a `:` at the top level of an interpolation body
            // begins a format spec. Capture everything until the matching
            // `}` verbatim and emit a single `FStrFormatSpec` token; the
            // runtime parses the spec text (`?`, `.N`, empty → Display).
            if c == b':' && depth == 0 {
                let colon_at = self.pos;
                self.pos += 1; // consume `:`
                let spec_start = self.pos;
                while self.pos < self.src.len() && self.src[self.pos] != b'}' {
                    self.pos += 1;
                }
                let spec_text = std::str::from_utf8(&self.src[spec_start..self.pos])
                    .unwrap_or("")
                    .trim();
                let spec_sym = self.syms.intern(spec_text);
                let span = self.span_at(colon_at);
                self.tokens.push(Token {
                    kind: TokenKind::FStrFormatSpec(spec_sym),
                    span,
                });
                // Emit the closing brace token too — the spec capture
                // already consumed up to `}`, so the next iteration of
                // the outer loop sees it and exits.
                continue;
            }
            if c == b'{' {
                depth += 1;
            }
            if c == b'}' {
                depth -= 1;
            }
            let start = self.pos;
            let b = self.src[self.pos];
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.lex_ident_or_keyword(start),
                b'0'..=b'9' => self.lex_number(start),
                b'"' => self.lex_plain_string(start),
                _ => self.lex_punct_or_error(start),
            }
        }
        self.diag_error("E0022", "unterminated f-string interpolation", self.pos);
    }

    fn lex_punct_or_error(&mut self, start: usize) {
        let b = self.src[self.pos];
        // 3-char punctuation (`..=`, `<<=`, `>>=`) first so they don't
        // get partially consumed by the 2-char step below.
        let three = if self.pos + 2 < self.src.len() {
            Some((b, self.src[self.pos + 1], self.src[self.pos + 2]))
        } else {
            None
        };
        if let Some(triple) = three {
            let three_kind = match triple {
                (b'.', b'.', b'=') => Some(TokenKind::DotDotEq),
                (b'<', b'<', b'=') => Some(TokenKind::LtLtEq),
                (b'>', b'>', b'=') => Some(TokenKind::GtGtEq),
                _ => None,
            };
            if let Some(kind) = three_kind {
                self.pos += 3;
                self.push(kind, start);
                return;
            }
        }
        let two = if self.pos + 1 < self.src.len() {
            Some((b, self.src[self.pos + 1]))
        } else {
            None
        };
        if let Some(pair) = two {
            let (k, len) = match pair {
                (b'=', b'=') => (Some(TokenKind::EqEq), 2),
                (b'!', b'=') => (Some(TokenKind::Neq), 2),
                (b'<', b'=') => (Some(TokenKind::Le), 2),
                (b'>', b'=') => (Some(TokenKind::Ge), 2),
                (b'&', b'&') => (Some(TokenKind::AmpAmp), 2),
                (b'|', b'|') => (Some(TokenKind::PipePipe), 2),
                (b'-', b'>') => (Some(TokenKind::Arrow), 2),
                (b'=', b'>') => (Some(TokenKind::FatArrow), 2),
                (b'.', b'.') => (Some(TokenKind::DotDot), 2),
                // v3 (P5) compound-assignment + shift tokens.
                (b'+', b'=') => (Some(TokenKind::PlusEq), 2),
                (b'-', b'=') => (Some(TokenKind::MinusEq), 2),
                (b'*', b'=') => (Some(TokenKind::StarEq), 2),
                (b'/', b'=') => (Some(TokenKind::SlashEq), 2),
                (b'%', b'=') => (Some(TokenKind::PercentEq), 2),
                (b'&', b'=') => (Some(TokenKind::AmpEq), 2),
                (b'|', b'=') => (Some(TokenKind::PipeEq), 2),
                (b'^', b'=') => (Some(TokenKind::CaretEq), 2),
                (b'<', b'<') => (Some(TokenKind::LtLt), 2),
                (b'>', b'>') => (Some(TokenKind::GtGt), 2),
                _ => (None, 0),
            };
            if let Some(kind) = k {
                self.pos += len;
                self.push(kind, start);
                return;
            }
        }
        let kind = match b {
            b'(' => TokenKind::LParen,
            b')' => TokenKind::RParen,
            b'{' => TokenKind::LBrace,
            b'}' => TokenKind::RBrace,
            b'[' => TokenKind::LBracket,
            b']' => TokenKind::RBracket,
            b',' => TokenKind::Comma,
            b';' => TokenKind::Semi,
            b':' => TokenKind::Colon,
            b'.' => TokenKind::Dot,
            b'=' => TokenKind::Eq,
            b'<' => TokenKind::Lt,
            b'>' => TokenKind::Gt,
            b'+' => TokenKind::Plus,
            b'-' => TokenKind::Minus,
            b'*' => TokenKind::Star,
            b'/' => TokenKind::Slash,
            b'%' => TokenKind::Percent,
            b'&' => TokenKind::Amp,
            b'|' => TokenKind::Pipe,
            b'!' => TokenKind::Bang,
            b'^' => TokenKind::Caret,
            b'?' => TokenKind::Question,
            b'@' => TokenKind::At,
            _ => {
                self.diag_error("E0001", format!("unexpected character {:?}", b as char), start);
                self.pos += 1;
                return;
            }
        };
        self.pos += 1;
        self.push(kind, start);
    }

    fn push(&mut self, kind: TokenKind, start: usize) {
        let span = Span::new(self.file, start as u32, self.pos as u32);
        self.tokens.push(Token { kind, span });
    }

    fn span_at(&self, pos: usize) -> Span {
        Span::new(self.file, pos as u32, pos as u32)
    }

    fn diag_error(&mut self, code: &'static str, msg: impl Into<String>, at: usize) {
        let end = (at + 1).min(self.src.len());
        let span = Span::new(self.file, at as u32, end as u32);
        self.diags.push(Diagnostic::error(code, msg, span));
    }
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn decode_string_escapes(body: &[u8]) -> String {
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        if body[i] == b'\\' && i + 1 < body.len() {
            let c = match body[i + 1] {
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'\\' => '\\',
                b'"' => '"',
                b'{' => '{',
                b'}' => '}',
                b'0' => '\0',
                other => other as char,
            };
            out.push(c);
            i += 2;
        } else {
            // Bytewise UTF-8 passthrough — source is assumed valid UTF-8.
            let start = i;
            while i < body.len() && body[i] != b'\\' {
                i += 1;
            }
            out.push_str(std::str::from_utf8(&body[start..i]).expect("valid utf-8"));
        }
    }
    out
}
