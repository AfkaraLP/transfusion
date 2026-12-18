// Lexer for Blood source text.

#[derive(Clone, Debug, PartialEq)]
pub enum StrPart {
    Lit(Vec<u8>),
    // Interpolated expression: tokens of the inner expression.
    Expr(Vec<Token>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(String),
    Int(u128, Option<String>), // value, suffix
    Float(f64, Option<String>),
    Str(Vec<StrPart>),
    CStr(Vec<StrPart>),
    BStr(Vec<u8>),
    Char(u32),
    Punct(&'static str),
    DocComment(String),
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub tok: Tok,
    pub line: u32,
    pub col: u32,
    pub nl_before: bool,
}

pub struct LexError {
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

const PUNCTS: &[&str] = &[
    "<<=", ">>=", "..=", "...", "->", "=>", "==", "!=", "<=", ">=", "&&", "||", "??", "?.", "::", "+=", "-=", "*=",
    "/=", "%=", "&=", "|=", "^=", "<<", ">>", "..", "{", "}", "(", ")", "[", "]", ",", ";", ":", ".", "=", "<", ">",
    "+", "-", "*", "/", "%", "&", "|", "^", "!", "~", "?", "@", "#", "$",
];

/// The longest punctuator at the start of `s`.
fn punct_at(s: &[u8]) -> Option<&'static str> {
    let c = *s.first()?;
    let n1 = s.get(1).copied().unwrap_or(0);
    let n2 = s.get(2).copied().unwrap_or(0);
    // three- and two-byte forms first, in PUNCTS order
    for p in PUNCTS {
        let pb = p.as_bytes();
        if pb[0] != c {
            continue;
        }
        let ok = match pb.len() {
            3 => pb[1] == n1 && pb[2] == n2,
            2 => pb[1] == n1,
            _ => true,
        };
        if ok {
            return Some(*p);
        }
    }
    None
}

pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    line: u32,
    col: u32,
    keep_docs: bool,
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}
fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a [u8]) -> Self {
        Lexer { src, pos: 0, line: 1, col: 1, keep_docs: false }
    }

    fn peek(&self) -> u8 {
        *self.src.get(self.pos).unwrap_or(&0)
    }
    fn peek_at(&self, n: usize) -> u8 {
        *self.src.get(self.pos + n).unwrap_or(&0)
    }
    fn bump(&mut self) -> u8 {
        let c = self.peek();
        self.pos += 1;
        if c == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        c
    }
    fn err(&self, msg: impl Into<String>) -> LexError {
        LexError { line: self.line, col: self.col, msg: msg.into() }
    }

    /// Lex until EOF, or (when `until_brace`) until the `}` closing an interpolation.
    pub fn tokens(&mut self, until_brace: bool) -> Result<Vec<Token>, LexError> {
        let mut out = Vec::with_capacity(if until_brace { 8 } else { self.src.len() / 5 });
        let mut nl = true;
        let mut depth = 0i32;
        loop {
            // skip whitespace and comments
            loop {
                let c = self.peek();
                if c == b'\n' {
                    nl = true;
                    self.pos += 1;
                    self.line += 1;
                    self.col = 1;
                } else if c == b' ' || c == b'\t' || c == b'\r' {
                    self.pos += 1;
                    self.col += 1;
                } else if c == b'/' && self.peek_at(1) == b'/' {
                    let doc = self.peek_at(2) == b'/' && self.peek_at(3) != b'/';
                    let start = self.pos;
                    // the comment runs to the end of the line; the newline is handled above
                    let end = self.src[self.pos..].iter().position(|&b| b == b'\n').map(|i| self.pos + i).unwrap_or(self.src.len());
                    self.col += (end - self.pos) as u32;
                    self.pos = end;
                    if doc && self.keep_docs {
                        let text = String::from_utf8_lossy(&self.src[start + 3..self.pos]).to_string();
                        out.push(Token { tok: Tok::DocComment(text), line: self.line, col: 1, nl_before: true });
                    }
                } else if c == b'/' && self.peek_at(1) == b'*' {
                    self.bump();
                    self.bump();
                    let mut d = 1;
                    while d > 0 {
                        if self.pos >= self.src.len() {
                            return Err(self.err("unterminated block comment"));
                        }
                        if self.peek() == b'/' && self.peek_at(1) == b'*' {
                            self.bump();
                            self.bump();
                            d += 1;
                        } else if self.peek() == b'*' && self.peek_at(1) == b'/' {
                            self.bump();
                            self.bump();
                            d -= 1;
                        } else {
                            if self.peek() == b'\n' {
                                nl = true;
                            }
                            self.bump();
                        }
                    }
                } else {
                    break;
                }
            }
            let line = self.line;
            let col = self.col;
            if self.pos >= self.src.len() {
                if until_brace {
                    return Err(self.err("unterminated interpolation"));
                }
                out.push(Token { tok: Tok::Eof, line, col, nl_before: true });
                return Ok(out);
            }
            let c = self.peek();
            let tok = if is_ident_start(c) {
                // string prefixes
                if c == b'c' && self.peek_at(1) == b'"' {
                    self.bump();
                    Tok::CStr(self.string()?)
                } else if c == b'b' && self.peek_at(1) == b'"' {
                    self.bump();
                    let parts = self.string()?;
                    let mut v = Vec::new();
                    for p in parts {
                        match p {
                            StrPart::Lit(b) => v.extend(b),
                            StrPart::Expr(_) => return Err(self.err("interpolation in byte string")),
                        }
                    }
                    Tok::BStr(v)
                } else if c == b'r' && self.peek_at(1) == b'#' && is_ident_start(self.peek_at(2)) {
                    self.bump();
                    self.bump();
                    let s = self.pos;
                    while is_ident_char(self.peek()) {
                        self.bump();
                    }
                    Tok::Ident(String::from_utf8_lossy(&self.src[s..self.pos]).to_string())
                } else {
                    let s = self.pos;
                    let mut e = s;
                    while e < self.src.len() && is_ident_char(self.src[e]) {
                        e += 1;
                    }
                    // identifiers are ASCII and never span lines
                    self.col += (e - s) as u32;
                    self.pos = e;
                    Tok::Ident(String::from(std::str::from_utf8(&self.src[s..e]).unwrap_or("")))
                }
            } else if c.is_ascii_digit() {
                self.number()?
            } else if c == b'"' {
                Tok::Str(self.string()?)
            } else if c == b'\'' {
                self.char_lit()?
            } else {
                let found = punct_at(&self.src[self.pos..]);
                match found {
                    Some(p) => {
                        for _ in 0..p.len() {
                            self.bump();
                        }
                        if until_brace {
                            if p == "{" {
                                depth += 1;
                            } else if p == "}" {
                                if depth == 0 {
                                    out.push(Token { tok: Tok::Eof, line, col, nl_before: false });
                                    return Ok(out);
                                }
                                depth -= 1;
                            }
                        }
                        Tok::Punct(p)
                    }
                    None => {
                        // non-ASCII identifier chars? treat UTF-8 as error
                        return Err(self.err(format!("unexpected character {:?}", c as char)));
                    }
                }
            };
            out.push(Token { tok, line, col, nl_before: nl });
            nl = false;
        }
    }

    fn number(&mut self) -> Result<Tok, LexError> {
        let start = self.pos;
        let mut radix = 10;
        if self.peek() == b'0' && matches!(self.peek_at(1), b'x' | b'X' | b'b' | b'B' | b'o' | b'O') {
            radix = match self.peek_at(1) {
                b'x' | b'X' => 16,
                b'b' | b'B' => 2,
                _ => 8,
            };
            self.bump();
            self.bump();
        }
        let mut digits = String::new();
        let mut is_float = false;
        loop {
            let c = self.peek();
            if c == b'_' {
                self.bump();
                continue;
            }
            let ok = match radix {
                16 => c.is_ascii_hexdigit(),
                2 => c == b'0' || c == b'1',
                8 => (b'0'..=b'7').contains(&c),
                _ => c.is_ascii_digit(),
            };
            if !ok {
                break;
            }
            digits.push(c as char);
            self.bump();
        }
        if radix == 10 {
            if self.peek() == b'.' && self.peek_at(1).is_ascii_digit() {
                is_float = true;
                digits.push('.');
                self.bump();
                while self.peek().is_ascii_digit() || self.peek() == b'_' {
                    let c = self.bump();
                    if c != b'_' {
                        digits.push(c as char);
                    }
                }
            }
            if (self.peek() == b'e' || self.peek() == b'E')
                && (self.peek_at(1).is_ascii_digit()
                    || ((self.peek_at(1) == b'+' || self.peek_at(1) == b'-') && self.peek_at(2).is_ascii_digit()))
            {
                is_float = true;
                digits.push('e');
                self.bump();
                if self.peek() == b'+' || self.peek() == b'-' {
                    digits.push(self.bump() as char);
                }
                while self.peek().is_ascii_digit() {
                    digits.push(self.bump() as char);
                }
            }
        }
        // suffix
        let mut suffix = None;
        if is_ident_start(self.peek()) {
            let s = self.pos;
            while is_ident_char(self.peek()) {
                self.bump();
            }
            suffix = Some(String::from_utf8_lossy(&self.src[s..self.pos]).to_string());
        }
        if let Some(sfx) = &suffix {
            if sfx == "f64" || sfx == "f32" {
                if radix == 10 {
                    is_float = true;
                }
            }
        }
        if is_float {
            let v: f64 = digits.parse().map_err(|_| self.err(format!("bad float {}", digits)))?;
            return Ok(Tok::Float(v, suffix));
        }
        let v = u128::from_str_radix(&digits, radix).map_err(|_| {
            let _ = start;
            self.err(format!("bad integer {}", digits))
        })?;
        Ok(Tok::Int(v, suffix))
    }

    fn escape(&mut self, out: &mut Vec<u8>) -> Result<(), LexError> {
        // after backslash
        let c = self.bump();
        match c {
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'0' => out.push(0),
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            b'\'' => out.push(b'\''),
            b'$' => out.push(b'$'),
            b'x' => {
                let h = [self.bump(), self.bump()];
                let s = std::str::from_utf8(&h).unwrap_or("");
                let v = u8::from_str_radix(s, 16).map_err(|_| self.err("bad \\x escape"))?;
                out.push(v);
            }
            b'u' => {
                let v;
                if self.peek() == b'{' {
                    self.bump();
                    let mut s = String::new();
                    while self.peek() != b'}' {
                        s.push(self.bump() as char);
                    }
                    self.bump();
                    v = u32::from_str_radix(&s, 16).map_err(|_| self.err("bad \\u escape"))?;
                } else {
                    let mut s = String::new();
                    for _ in 0..4 {
                        s.push(self.bump() as char);
                    }
                    v = u32::from_str_radix(&s, 16).map_err(|_| self.err("bad \\u escape"))?;
                }
                match char::from_u32(v) {
                    Some(ch) => {
                        let mut b = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                    }
                    None => return Err(self.err("bad unicode escape")),
                }
            }
            b'\n' => {
                // line continuation: skip leading whitespace
                while self.peek() == b' ' || self.peek() == b'\t' {
                    self.bump();
                }
            }
            other => {
                return Err(self.err(format!("unknown escape \\{}", other as char)));
            }
        }
        Ok(())
    }

    fn string(&mut self) -> Result<Vec<StrPart>, LexError> {
        // at opening quote
        let triple = self.peek_at(1) == b'"' && self.peek_at(2) == b'"';
        if triple {
            self.bump();
            self.bump();
            self.bump();
        } else {
            self.bump();
        }
        let mut parts = Vec::new();
        let mut cur = Vec::new();
        loop {
            if self.pos >= self.src.len() {
                return Err(self.err("unterminated string"));
            }
            let c = self.peek();
            if triple {
                if c == b'"' && self.peek_at(1) == b'"' && self.peek_at(2) == b'"' {
                    self.bump();
                    self.bump();
                    self.bump();
                    break;
                }
            } else if c == b'"' {
                self.bump();
                break;
            }
            if c == b'\\' {
                self.bump();
                self.escape(&mut cur)?;
            } else if c == b'$' {
                if self.peek_at(1) == b'$' {
                    self.bump();
                    self.bump();
                    cur.push(b'$');
                } else if self.peek_at(1) == b'{' {
                    self.bump();
                    self.bump();
                    if !cur.is_empty() {
                        parts.push(StrPart::Lit(std::mem::take(&mut cur)));
                    }
                    let toks = self.tokens(true)?;
                    parts.push(StrPart::Expr(toks));
                } else if is_ident_start(self.peek_at(1)) {
                    self.bump();
                    let line = self.line;
                    let col = self.col;
                    let s = self.pos;
                    while is_ident_char(self.peek()) {
                        self.bump();
                    }
                    let name = String::from_utf8_lossy(&self.src[s..self.pos]).to_string();
                    if !cur.is_empty() {
                        parts.push(StrPart::Lit(std::mem::take(&mut cur)));
                    }
                    parts.push(StrPart::Expr(vec![
                        Token { tok: Tok::Ident(name), line, col, nl_before: false },
                        Token { tok: Tok::Eof, line, col, nl_before: false },
                    ]));
                } else {
                    self.bump();
                    cur.push(b'$');
                }
            } else {
                cur.push(self.bump());
            }
        }
        if !cur.is_empty() || parts.is_empty() {
            parts.push(StrPart::Lit(cur));
        }
        if triple {
            parts = dedent(parts);
        }
        Ok(parts)
    }

    fn char_lit(&mut self) -> Result<Tok, LexError> {
        self.bump();
        let mut buf = Vec::new();
        if self.peek() == b'\\' {
            self.bump();
            self.escape(&mut buf)?;
        } else {
            // one UTF-8 char
            let c = self.bump();
            buf.push(c);
            if c >= 0x80 {
                while self.peek() & 0xC0 == 0x80 {
                    buf.push(self.bump());
                }
            }
        }
        if self.peek() != b'\'' {
            return Err(self.err("bad char literal"));
        }
        self.bump();
        let s = String::from_utf8_lossy(&buf);
        let ch = s.chars().next().map(|c| c as u32).unwrap_or(0);
        if buf.len() == 1 {
            return Ok(Tok::Char(buf[0] as u32));
        }
        Ok(Tok::Char(ch))
    }
}

/// Triple-quoted strings: drop the first newline, and strip the indentation of the closing line from every line.
fn dedent(parts: Vec<StrPart>) -> Vec<StrPart> {
    // Work on literal text only; interpolations stay in place.
    // Determine the indentation of the last line (text after the final '\n' if it is all whitespace).
    let mut parts = parts;
    // remove leading newline
    if let Some(StrPart::Lit(first)) = parts.first_mut() {
        if first.first() == Some(&b'\n') {
            first.remove(0);
        } else if first.starts_with(b"\r\n") {
            first.drain(0..2);
        }
    }
    let mut indent: Option<usize> = None;
    if let Some(StrPart::Lit(last)) = parts.last() {
        if let Some(p) = last.iter().rposition(|&c| c == b'\n') {
            let tail = &last[p + 1..];
            if tail.iter().all(|&c| c == b' ' || c == b'\t') {
                indent = Some(tail.len());
            }
        } else if parts.len() == 1 && last.iter().all(|&c| c == b' ' || c == b'\t') {
            indent = Some(last.len());
        }
    }
    let indent = match indent {
        Some(i) => i,
        None => return parts,
    };
    // strip the final whitespace-only line entirely (keeping the newline before it)
    if let Some(StrPart::Lit(last)) = parts.last_mut() {
        let p = last.iter().rposition(|&c| c == b'\n');
        match p {
            Some(p) => last.truncate(p + 1),
            None => last.clear(),
        }
    }
    if indent == 0 {
        return parts;
    }
    // strip up to `indent` leading whitespace at the start of every line
    let mut at_line_start = true;
    let mut out = Vec::new();
    for part in parts {
        match part {
            StrPart::Lit(text) => {
                let mut v = Vec::with_capacity(text.len());
                let mut i = 0;
                while i < text.len() {
                    if at_line_start {
                        let mut k = 0;
                        while k < indent && i < text.len() && (text[i] == b' ' || text[i] == b'\t') {
                            i += 1;
                            k += 1;
                        }
                        at_line_start = false;
                        continue;
                    }
                    let c = text[i];
                    v.push(c);
                    if c == b'\n' {
                        at_line_start = true;
                    }
                    i += 1;
                }
                out.push(StrPart::Lit(v));
            }
            e => {
                at_line_start = false;
                out.push(e);
            }
        }
    }
    out
}

pub fn lex(src: &[u8]) -> Result<Vec<Token>, LexError> {
    let mut l = Lexer::new(src);
    l.tokens(false)
}
