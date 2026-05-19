//! Format subsystem — full Rust-style format-spec grammar, the template
//! parser, scalar rendering, and field padding.
//!
//! Grammar implemented:
//! `[[fill]align][sign]['#']['0'][width]['.' precision][type]`
//!
//! f-strings and the `format()` builtin both lower to this engine: an
//! f-string `f"a={x:?}"` is evaluated exactly as `format("a={:?}", x)`.

/// Field alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    None,
    Left,
    Right,
    Center,
}

/// The `type` letter of a format spec — selects the rendering trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecType {
    /// empty — `Display`
    Display,
    /// `?` — `Debug`
    Debug,
    /// `x` — `LowerHex`
    LowerHex,
    /// `X` — `UpperHex`
    UpperHex,
    /// `b` — `Binary`
    Binary,
    /// `o` — `Octal`
    Octal,
    /// `e` — `LowerExp`
    LowerExp,
    /// `E` — `UpperExp`
    UpperExp,
    /// `p` — `Pointer`
    Pointer,
}

impl SpecType {
    /// The reserved rsl method name a user type implements for this spec.
    pub fn method_name(self) -> &'static str {
        match self {
            SpecType::Display => "to_string",
            SpecType::Debug => "debug",
            SpecType::LowerHex => "lower_hex",
            SpecType::UpperHex => "upper_hex",
            SpecType::Binary => "binary",
            SpecType::Octal => "octal",
            SpecType::LowerExp => "lower_exp",
            SpecType::UpperExp => "upper_exp",
            SpecType::Pointer => "pointer",
        }
    }
}

/// A fully-parsed format specifier.
#[derive(Debug, Clone)]
pub struct FormatSpec {
    pub fill: char,
    pub align: Align,
    pub sign_plus: bool,
    pub alternate: bool,
    pub zero_pad: bool,
    pub width: Option<usize>,
    pub precision: Option<usize>,
    pub ty: SpecType,
}

impl Default for FormatSpec {
    fn default() -> Self {
        FormatSpec {
            fill: ' ',
            align: Align::None,
            sign_plus: false,
            alternate: false,
            zero_pad: false,
            width: None,
            precision: None,
            ty: SpecType::Display,
        }
    }
}

/// Parse a spec body (the text after the `:` in `{expr:spec}`).
///
/// `[[fill]align][sign]['#']['0'][width]['.' precision][type]`
pub fn parse_spec(spec: &str) -> Result<FormatSpec, String> {
    let mut out = FormatSpec::default();
    let chars: Vec<char> = spec.chars().collect();
    let mut i = 0;

    // [[fill]align] — if the 2nd char is an align glyph, the 1st is fill;
    // else if the 1st char is an align glyph, there is no fill.
    let is_align = |c: char| matches!(c, '<' | '>' | '^');
    if chars.len() >= 2 && is_align(chars[1]) {
        out.fill = chars[0];
        out.align = align_of(chars[1]);
        i = 2;
    } else if !chars.is_empty() && is_align(chars[0]) {
        out.align = align_of(chars[0]);
        i = 1;
    }

    // [sign]
    if i < chars.len() && chars[i] == '+' {
        out.sign_plus = true;
        i += 1;
    }
    // ['#']
    if i < chars.len() && chars[i] == '#' {
        out.alternate = true;
        i += 1;
    }
    // ['0'] — zero-pad (only when not already consumed as a width digit).
    if i < chars.len() && chars[i] == '0' {
        out.zero_pad = true;
        i += 1;
    }
    // [width]
    let mut width = 0usize;
    let mut saw_width = false;
    while i < chars.len() && chars[i].is_ascii_digit() {
        width = width * 10 + (chars[i] as usize - '0' as usize);
        saw_width = true;
        i += 1;
    }
    if saw_width {
        out.width = Some(width);
    }
    // ['.' precision]
    if i < chars.len() && chars[i] == '.' {
        i += 1;
        let mut prec = 0usize;
        let mut saw = false;
        while i < chars.len() && chars[i].is_ascii_digit() {
            prec = prec * 10 + (chars[i] as usize - '0' as usize);
            saw = true;
            i += 1;
        }
        if !saw {
            return Err(format!("format spec `{}`: precision after `.` is empty", spec));
        }
        out.precision = Some(prec);
    }
    // [type]
    if i < chars.len() {
        out.ty = match chars[i] {
            '?' => SpecType::Debug,
            'x' => SpecType::LowerHex,
            'X' => SpecType::UpperHex,
            'b' => SpecType::Binary,
            'o' => SpecType::Octal,
            'e' => SpecType::LowerExp,
            'E' => SpecType::UpperExp,
            'p' => SpecType::Pointer,
            other => {
                return Err(format!(
                    "format spec `{}`: unknown type character `{}`",
                    spec, other
                ))
            }
        };
        i += 1;
    }
    if i != chars.len() {
        return Err(format!("format spec `{}`: trailing characters", spec));
    }
    Ok(out)
}

fn align_of(c: char) -> Align {
    match c {
        '<' => Align::Left,
        '>' => Align::Right,
        '^' => Align::Center,
        _ => Align::None,
    }
}

/// Which argument a `{…}` hole refers to.
#[derive(Debug, Clone)]
pub enum ArgRef {
    /// `{}` — next positional argument.
    Auto,
    /// `{3}` — explicit index.
    Index(usize),
    /// `{name}` — named argument (currently unused by f-strings).
    Name(String),
}

/// One piece of a parsed template string.
#[derive(Debug, Clone)]
pub enum TemplateSeg {
    /// Literal text (with `{{`/`}}` already un-doubled).
    Lit(String),
    /// A `{…}` interpolation hole.
    Hole { arg: ArgRef, spec: FormatSpec },
}

/// Parse a template string into literal/hole segments. `{{` / `}}` are
/// literal braces.
pub fn parse_template(tpl: &str) -> Result<Vec<TemplateSeg>, String> {
    let mut segs: Vec<TemplateSeg> = Vec::new();
    let mut lit = String::new();
    let chars: Vec<char> = tpl.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '{' if i + 1 < chars.len() && chars[i + 1] == '{' => {
                lit.push('{');
                i += 2;
            }
            '}' if i + 1 < chars.len() && chars[i + 1] == '}' => {
                lit.push('}');
                i += 2;
            }
            '}' => {
                return Err("format template: unmatched `}`".to_string());
            }
            '{' => {
                if !lit.is_empty() {
                    segs.push(TemplateSeg::Lit(std::mem::take(&mut lit)));
                }
                // Collect up to the matching `}`.
                let mut body = String::new();
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '}' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    body.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err("format template: unmatched `{`".to_string());
                }
                // body = `argref[:spec]`
                let (arg_part, spec_part) = match body.split_once(':') {
                    Some((a, s)) => (a, Some(s)),
                    None => (body.as_str(), None),
                };
                let arg = if arg_part.is_empty() {
                    ArgRef::Auto
                } else if arg_part.chars().all(|c| c.is_ascii_digit()) {
                    ArgRef::Index(arg_part.parse().unwrap_or(0))
                } else {
                    ArgRef::Name(arg_part.to_string())
                };
                let spec = match spec_part {
                    Some(s) => parse_spec(s)?,
                    None => FormatSpec::default(),
                };
                segs.push(TemplateSeg::Hole { arg, spec });
            }
            c => {
                lit.push(c);
                i += 1;
            }
        }
    }
    if !lit.is_empty() {
        segs.push(TemplateSeg::Lit(lit));
    }
    Ok(segs)
}

/// Apply sign / alternate-prefix / precision-irrelevant numeric rendering
/// for an integer at a given radix. Returns the body digits + a prefix.
pub fn render_int(n: i64, spec: &FormatSpec) -> (String, String) {
    let (digits, prefix) = match spec.ty {
        SpecType::LowerHex => (format!("{:x}", n.unsigned_abs()), "0x"),
        SpecType::UpperHex => (format!("{:X}", n.unsigned_abs()), "0x"),
        SpecType::Binary => (format!("{:b}", n.unsigned_abs()), "0b"),
        SpecType::Octal => (format!("{:o}", n.unsigned_abs()), "0o"),
        _ => (n.unsigned_abs().to_string(), ""),
    };
    let mut sign = String::new();
    if n < 0 {
        sign.push('-');
    } else if spec.sign_plus {
        sign.push('+');
    }
    let pfx = if spec.alternate && !prefix.is_empty() {
        prefix.to_string()
    } else {
        String::new()
    };
    (digits, format!("{}{}", sign, pfx))
}

/// Render a float to a string per the spec (precision, exponent forms).
pub fn render_float(x: f64, spec: &FormatSpec) -> String {
    let body = match (spec.ty, spec.precision) {
        (SpecType::LowerExp, Some(p)) => format!("{:.*e}", p, x),
        (SpecType::LowerExp, None) => format!("{:e}", x),
        (SpecType::UpperExp, Some(p)) => format!("{:.*E}", p, x),
        (SpecType::UpperExp, None) => format!("{:E}", x),
        (_, Some(p)) => format!("{:.*}", p, x.abs()),
        (_, None) => {
            if x.abs().fract() == 0.0 && x.is_finite() {
                format!("{}.0", x.abs())
            } else {
                format!("{}", x.abs())
            }
        }
    };
    // For exp forms Rust already includes the sign; only prefix a sign for
    // plain/precision forms where we rendered the absolute value.
    if matches!(spec.ty, SpecType::LowerExp | SpecType::UpperExp) {
        let mut s = body;
        if spec.sign_plus && !s.starts_with('-') {
            s.insert(0, '+');
        }
        return s;
    }
    let mut sign = String::new();
    if x.is_sign_negative() && x != 0.0 {
        sign.push('-');
    } else if spec.sign_plus {
        sign.push('+');
    }
    format!("{}{}", sign, body)
}

/// Apply fill / alignment / width / zero-padding to a rendered field.
/// `numeric_prefix_len` is the length of a leading sign/`0x` that zero-pad
/// must insert digits *after* (so `{:#06x}` of 255 is `0x00ff`).
pub fn apply_padding(rendered: &str, spec: &FormatSpec, numeric_prefix_len: usize) -> String {
    let Some(width) = spec.width else {
        return rendered.to_string();
    };
    let cur = rendered.chars().count();
    if cur >= width {
        return rendered.to_string();
    }
    let pad = width - cur;

    // Zero-padding: insert `0`s right after any sign / radix prefix.
    if spec.zero_pad && spec.align == Align::None {
        let chars: Vec<char> = rendered.chars().collect();
        let (head, tail) = chars.split_at(numeric_prefix_len.min(chars.len()));
        let mut s: String = head.iter().collect();
        for _ in 0..pad {
            s.push('0');
        }
        s.extend(tail.iter());
        return s;
    }

    let align = match spec.align {
        Align::None => Align::Left,
        a => a,
    };
    let fill: String = std::iter::repeat(spec.fill).take(pad).collect();
    match align {
        Align::Left => format!("{}{}", rendered, fill),
        Align::Right => format!("{}{}", fill, rendered),
        Align::Center => {
            let left = pad / 2;
            let right = pad - left;
            let lf: String = std::iter::repeat(spec.fill).take(left).collect();
            let rf: String = std::iter::repeat(spec.fill).take(right).collect();
            format!("{}{}{}", lf, rendered, rf)
        }
        Align::None => unreachable!(),
    }
}

/// Truncate a string to `precision` characters (string-precision rule).
pub fn apply_str_precision(s: &str, spec: &FormatSpec) -> String {
    match spec.precision {
        Some(p) => s.chars().take(p).collect(),
        None => s.to_string(),
    }
}
