// Recursive-descent parser for Blood.
use crate::ast::*;
use crate::lexer::{StrPart, Tok, Token};
use std::rc::Rc;

pub struct PErr {
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

type PResult<T> = Result<T, PErr>;

#[derive(Clone, Copy)]
struct State {
    pos: usize,
    split: u8,
}

pub struct Parser {
    toks: Rc<Vec<Token>>,
    /// The file, for bodies parsed later; empty when bodies are parsed at once.
    lazy_path: Option<Rc<str>>,
    pos: usize,
    // number of '>' already consumed from a compound token at pos ('>>' etc.)
    split: u8,
    // stack: true = newlines significant (inside braces), false = inside parens/brackets
    nl_stack: Vec<bool>,
    // when true, `Path {` is not a struct literal (if/while/match heads)
    no_struct: bool,
}

const BINOP_LEVELS: &[&[&str]] = &[
    &["??"],
    &["||"],
    &["&&"],
    &["==", "!=", "<", ">", "<=", ">="],
    &["|"],
    &["^"],
    &["&"],
    &["<<", ">>"],
    &["+", "-"],
    &["*", "/", "%"],
];

impl Parser {
    pub fn new(toks: Vec<Token>) -> Parser {
        Parser { toks: Rc::new(toks), lazy_path: None, pos: 0, split: 0, nl_stack: vec![true], no_struct: false }
    }

    fn state(&self) -> State {
        State { pos: self.pos, split: self.split }
    }
    fn restore(&mut self, s: State) {
        self.pos = s.pos;
        self.split = s.split;
    }

    fn tok(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    fn tok_at(&self, n: usize) -> &Tok {
        let i = (self.pos + n).min(self.toks.len() - 1);
        &self.toks[i].tok
    }
    fn line(&self) -> u32 {
        self.toks[self.pos].line
    }
    fn nl_before(&self) -> bool {
        self.toks[self.pos].nl_before && self.split == 0
    }
    fn nl_significant(&self) -> bool {
        *self.nl_stack.last().unwrap()
    }
    fn err<T>(&self, msg: impl Into<String>) -> PResult<T> {
        let t = &self.toks[self.pos];
        Err(PErr { line: t.line, col: t.col, msg: format!("{} (at {:?})", msg.into(), t.tok) })
    }
    fn advance(&mut self) {
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        self.split = 0;
    }
    fn is_punct(&self, p: &str) -> bool {
        if self.split > 0 {
            // remaining part of a split '>'-compound
            return match self.tok() {
                Tok::Punct(">>") => p == ">" && self.split == 1,
                Tok::Punct(">=") => p == "=" && self.split == 1,
                Tok::Punct(">>=") => (p == ">=" && self.split == 1) || (p == "=" && self.split == 2),
                _ => false,
            };
        }
        matches!(self.tok(), Tok::Punct(q) if *q == p)
    }
    fn is_punct_at(&self, n: usize, p: &str) -> bool {
        matches!(self.tok_at(n), Tok::Punct(q) if *q == p)
    }
    fn eat(&mut self, p: &str) -> bool {
        if self.is_punct(p) {
            self.advance();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, p: &str) -> PResult<()> {
        if self.eat(p) {
            Ok(())
        } else {
            self.err(format!("expected `{}`", p))
        }
    }
    /// Consume a single '>' possibly splitting '>>', '>=', '>>='.
    fn eat_gt(&mut self) -> bool {
        if self.split == 0 {
            match self.tok() {
                Tok::Punct(">") => {
                    self.advance();
                    true
                }
                Tok::Punct(">>") | Tok::Punct(">=") | Tok::Punct(">>=") => {
                    self.split = 1;
                    true
                }
                _ => false,
            }
        } else {
            match (self.tok(), self.split) {
                (Tok::Punct(">>"), 1) => {
                    self.advance();
                    true
                }
                (Tok::Punct(">>="), 1) => {
                    self.split = 2;
                    true
                }
                _ => false,
            }
        }
    }
    fn is_ident(&self, s: &str) -> bool {
        self.split == 0 && matches!(self.tok(), Tok::Ident(x) if x == s)
    }
    fn is_ident_at(&self, n: usize, s: &str) -> bool {
        matches!(self.tok_at(n), Tok::Ident(x) if x == s)
    }
    fn eat_ident(&mut self, s: &str) -> bool {
        if self.is_ident(s) {
            self.advance();
            true
        } else {
            false
        }
    }
    fn ident(&mut self) -> PResult<String> {
        if self.split == 0 {
            if let Tok::Ident(s) = self.tok() {
                let s = s.clone();
                self.advance();
                return Ok(s);
            }
        }
        self.err("expected identifier")
    }
    fn any_ident(&self) -> Option<String> {
        if self.split > 0 {
            return None;
        }
        if let Tok::Ident(s) = self.tok() {
            Some(s.clone())
        } else {
            None
        }
    }
    fn at_eof(&self) -> bool {
        matches!(self.tok(), Tok::Eof)
    }
    fn skip_semis(&mut self) {
        while self.eat(";") {}
    }

    // ---------------- files ----------------

    pub fn parse_file(&mut self, path: &str) -> PResult<SourceFile> {
        let mut sf = SourceFile { path: path.to_string(), namespace: None, items: vec![], manifest: None };
        self.skip_semis();
        // manifest?
        if let Some(id) = self.any_ident() {
            if (id == "Package" || id == "Workspace") && self.is_punct_at(1, "{") {
                let e = self.expr()?;
                sf.manifest = Some(e);
                return Ok(sf);
            }
        }
        if self.eat_ident("namespace") {
            sf.namespace = Some(self.path()?);
            self.skip_semis();
        }
        while !self.at_eof() {
            let item = self.item()?;
            sf.items.push(item);
            self.skip_semis();
        }
        Ok(sf)
    }

    fn path(&mut self) -> PResult<Vec<String>> {
        let mut p = vec![self.ident()?];
        while self.is_punct(".") && matches!(self.tok_at(1), Tok::Ident(_)) {
            self.advance();
            p.push(self.ident()?);
        }
        Ok(p)
    }

    fn attrs(&mut self) -> PResult<Vec<Attr>> {
        let mut out = vec![];
        while self.is_punct("@") {
            self.advance();
            let path = self.path()?;
            let mut args = vec![];
            if self.is_punct("(") && !self.nl_before() {
                self.advance();
                self.nl_stack.push(false);
                while !self.is_punct(")") {
                    // key = value | key: value | value
                    let name = if matches!(self.tok(), Tok::Ident(_))
                        && (self.is_punct_at(1, "=") || self.is_punct_at(1, ":"))
                    {
                        let n = self.ident()?;
                        self.advance();
                        Some(n)
                    } else {
                        None
                    };
                    let e = self.expr()?;
                    args.push((name, e));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.nl_stack.pop();
                self.expect(")")?;
            }
            out.push(Attr { path, args });
        }
        Ok(out)
    }

    pub fn item(&mut self) -> PResult<Item> {
        let mut attrs = self.attrs()?;
        // visibility
        if self.eat_ident("pub") || self.eat_ident("priv") {
            if self.is_punct("(") {
                self.advance();
                self.ident()?;
                self.expect(")")?;
            }
        }
        attrs.extend(self.attrs()?);
        while self.eat_ident("linear") || self.eat_ident("shareable") || self.eat_ident("affine") {}
        let copy = self.eat_ident("copy");
        while self.eat_ident("linear") || self.eat_ident("shareable") {}
        let is_extern = self.eat_ident("extern");
        let kw = match self.any_ident() {
            Some(k) => k,
            None => return self.err("expected item"),
        };
        match kw.as_str() {
            "fn" => {
                self.advance();
                Ok(Item::Fn(self.fn_decl(attrs, false)?))
            }
            "struct" => {
                self.advance();
                Ok(Item::Struct(self.struct_decl(attrs, copy)?))
            }
            "enum" => {
                self.advance();
                Ok(Item::Enum(self.enum_decl(attrs, copy)?))
            }
            "const" | "static" => {
                self.advance();
                let name = self.path()?;
                let ty = if self.eat(":") { Some(self.ty()?) } else { None };
                self.expect("=")?;
                let value = self.expr()?;
                self.skip_semis();
                Ok(Item::Const(ConstDecl { name, ty, value }))
            }
            "service" => {
                self.advance();
                let name = self.path()?;
                self.expect("{")?;
                self.nl_stack.push(true);
                let mut fns = vec![];
                self.skip_semis();
                while !self.is_punct("}") {
                    let fattrs = self.attrs()?;
                    self.eat_ident("pub");
                    if !self.eat_ident("fn") {
                        return self.err("expected fn in service");
                    }
                    fns.push(self.fn_decl(fattrs, true)?);
                    self.skip_semis();
                }
                self.nl_stack.pop();
                self.expect("}")?;
                Ok(Item::Service(ServiceDecl { name, fns, is_extern, attrs }))
            }
            "layer" => {
                self.advance();
                Ok(Item::Layer(self.layer_decl(attrs)?))
            }
            "test" => {
                let line = self.line();
                self.advance();
                let name = match self.tok().clone() {
                    Tok::Str(parts) => {
                        self.advance();
                        let mut s = Vec::new();
                        for p in parts {
                            if let StrPart::Lit(b) = p {
                                s.extend(b);
                            }
                        }
                        String::from_utf8_lossy(&s).to_string()
                    }
                    Tok::Ident(n) => {
                        self.advance();
                        n
                    }
                    _ => return self.err("expected test name"),
                };
                let mut params = vec![];
                if self.eat("(") {
                    while !self.is_punct(")") {
                        params.push(self.param()?);
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect(")")?;
                }
                let body = self.block()?;
                Ok(Item::Test(TestDecl { name, params, body: Rc::new(body), attrs, line }))
            }
            _ => self.err(format!("unknown item keyword {}", kw)),
        }
    }

    fn fn_decl(&mut self, attrs: Vec<Attr>, in_service: bool) -> PResult<FnDecl> {
        let line = self.line();
        let name = self.path()?;
        // generic params (std-only, tolerate)
        if self.is_punct("<") {
            self.advance();
            while !self.eat_gt() {
                self.advance();
            }
        }
        self.expect("(")?;
        self.nl_stack.push(false);
        let mut params = vec![];
        while !self.is_punct(")") {
            params.push(self.param()?);
            if !self.eat(",") {
                break;
            }
        }
        self.nl_stack.pop();
        self.expect(")")?;
        let mut ret = None;
        let mut needs = vec![];
        let mut fails = vec![];
        let mut symbol = None;
        let mut requires = vec![];
        loop {
            if self.is_ident("requires") {
                self.advance();
                requires.push(self.expr_no_struct()?);
            } else if self.is_punct("->") {
                self.advance();
                ret = Some(self.ty()?);
            } else if self.is_ident("needs") {
                self.advance();
                needs = self.path_set()?;
            } else if self.is_ident("fails") {
                self.advance();
                fails = self.path_set()?;
            } else if self.is_ident("from") {
                self.advance();
                self.expect("{")?;
                let mut d = 1;
                while d > 0 {
                    if self.is_punct("{") {
                        d += 1
                    } else if self.is_punct("}") {
                        d -= 1
                    }
                    self.advance();
                }
            } else {
                break;
            }
        }
        if self.is_punct("=") {
            self.advance();
            match self.tok().clone() {
                Tok::Str(parts) => {
                    self.advance();
                    let mut s = Vec::new();
                    for p in parts {
                        if let StrPart::Lit(b) = p {
                            s.extend(b);
                        }
                    }
                    symbol = Some(String::from_utf8_lossy(&s).to_string());
                }
                _ => return self.err("expected symbol string"),
            }
        }
        let body = if self.is_punct("{") {
            match self.lazy_path.clone() {
                Some(path) => {
                    // keep the tokens; parse when the function is first needed
                    let start = self.pos;
                    let mut d = 0;
                    loop {
                        match self.tok() {
                            Tok::Punct("{") => d += 1,
                            Tok::Punct("}") => d -= 1,
                            Tok::Eof => return self.err("unexpected EOF in function body"),
                            _ => {}
                        }
                        self.advance();
                        if d == 0 {
                            break;
                        }
                    }
                    LazyBlock(Rc::new(std::cell::RefCell::new(LazyBody::Pending { toks: self.toks.clone(), start, end: self.pos, path })))
                }
                None => LazyBlock::ready(Rc::new(self.block()?)),
            }
        } else {
            LazyBlock::none()
        };
        self.skip_semis();
        Ok(FnDecl { name, params, ret, needs, fails, body, attrs, symbol, requires, line })
    }

    fn path_set(&mut self) -> PResult<Vec<Vec<String>>> {
        self.expect("{")?;
        self.nl_stack.push(false);
        let mut out = vec![];
        while !self.is_punct("}") {
            let p = self.path()?;
            // generic args on services? skip
            if self.is_punct("<") {
                let _ = self.type_args()?;
            }
            if self.is_punct("(") {
                self.advance();
                let mut d = 1;
                while d > 0 {
                    if self.is_punct("(") {
                        d += 1
                    } else if self.is_punct(")") {
                        d -= 1
                    }
                    self.advance();
                }
            }
            out.push(p);
            if !self.eat(",") {
                break;
            }
        }
        self.nl_stack.pop();
        self.expect("}")?;
        Ok(out)
    }

    fn param(&mut self) -> PResult<Param> {
        let _ = self.attrs()?;
        let mut mode = Mode::Plain;
        if self.is_punct("...") {
            self.advance();
            mode = Mode::Variadic;
            if self.is_ident("mut") && matches!(self.tok_at(1), Tok::Ident(_)) {
                self.advance();
            }
        } else if self.is_ident("mut") && matches!(self.tok_at(1), Tok::Ident(_)) {
            self.advance();
            mode = Mode::Mut;
        } else if self.is_ident("move") && matches!(self.tok_at(1), Tok::Ident(_)) {
            self.advance();
            mode = Mode::Move;
        } else if self.is_ident("ref") && matches!(self.tok_at(1), Tok::Ident(_)) {
            self.advance();
            mode = Mode::Ref;
        }
        let name = self.ident()?;
        let ty = if self.eat(":") { Some(self.ty()?) } else { None };
        Ok(Param { name, ty, mode })
    }

    fn struct_decl(&mut self, attrs: Vec<Attr>, copy: bool) -> PResult<StructDecl> {
        let name = self.path()?;
        if self.is_punct("(") {
            // tuple struct
            self.advance();
            let mut fields = vec![];
            let mut i = 0;
            while !self.is_punct(")") {
                let ty = self.ty()?;
                fields.push(Field { name: format!("{}", i), ty, default: None, attrs: vec![], is_priv: false });
                i += 1;
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            self.skip_semis();
            return Ok(StructDecl { name, fields, copy, attrs, tuple: true });
        }
        if !self.is_punct("{") {
            self.skip_semis();
            return Ok(StructDecl { name, fields: vec![], copy, attrs, tuple: false });
        }
        let fields = self.field_list()?;
        Ok(StructDecl { name, fields, copy, attrs, tuple: false })
    }

    fn field_list(&mut self) -> PResult<Vec<Field>> {
        self.expect("{")?;
        self.nl_stack.push(true);
        let mut fields = vec![];
        loop {
            while self.eat(",") || self.eat(";") {}
            if self.is_punct("}") {
                break;
            }
            let fattrs = self.attrs()?;
            self.eat_ident("pub");
            let is_priv = self.eat_ident("priv");
            let name = self.ident()?;
            self.expect(":")?;
            let ty = self.ty()?;
            let default = if self.eat("=") { Some(self.expr()?) } else { None };
            fields.push(Field { name, ty, default, attrs: fattrs, is_priv });
            if !(self.is_punct(",") || self.is_punct(";") || self.is_punct("}") || self.nl_before()) {
                return self.err("expected field separator");
            }
        }
        self.nl_stack.pop();
        self.expect("}")?;
        Ok(fields)
    }

    fn enum_decl(&mut self, attrs: Vec<Attr>, copy: bool) -> PResult<EnumDecl> {
        let name = self.path()?;
        self.expect("{")?;
        self.nl_stack.push(true);
        let mut variants = vec![];
        loop {
            while self.eat(",") || self.eat(";") {}
            if self.is_punct("}") {
                break;
            }
            let _ = self.attrs()?;
            let vname = self.ident()?;
            let shape = if self.is_punct("{") {
                VariantShape::Struct(self.field_list()?)
            } else if self.is_punct("(") {
                self.advance();
                let mut tys = vec![];
                while !self.is_punct(")") {
                    tys.push(self.ty()?);
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect(")")?;
                VariantShape::Tuple(tys)
            } else {
                VariantShape::Unit
            };
            let value = if self.eat("=") { Some(self.expr()?) } else { None };
            variants.push(Variant { name: vname, shape, value });
        }
        self.nl_stack.pop();
        self.expect("}")?;
        Ok(EnumDecl { name, variants, copy, attrs })
    }

    fn layer_decl(&mut self, attrs: Vec<Attr>) -> PResult<LayerDecl> {
        let name = self.path()?;
        let mut params = None;
        if self.is_punct("(") {
            self.advance();
            let mut ps = vec![];
            while !self.is_punct(")") {
                ps.push(self.param()?);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            params = Some(ps);
        }
        if self.eat("=") {
            self.expect("{")?;
            self.nl_stack.push(false);
            let mut members = vec![];
            while !self.is_punct("}") {
                members.push(self.ty()?);
                if self.is_punct("(") {
                    self.advance();
                    self.expect(")")?;
                }
                if !self.eat(",") {
                    break;
                }
            }
            self.nl_stack.pop();
            self.expect("}")?;
            self.skip_semis();
            return Ok(LayerDecl {
                name,
                params,
                implements: vec![],
                needs: vec![],
                body: LayerBody::Bundle(members),
                attrs,
            });
        }
        let mut implements = vec![];
        if self.eat(":") {
            implements.push(self.path()?);
            while self.eat(",") {
                implements.push(self.path()?);
            }
        }
        let mut needs = vec![];
        if self.eat_ident("needs") {
            needs = self.path_set()?;
        }
        self.expect("{")?;
        self.nl_stack.push(true);
        let mut lets = vec![];
        let mut fns = vec![];
        loop {
            self.skip_semis();
            if self.is_punct("}") {
                break;
            }
            let fattrs = self.attrs()?;
            self.eat_ident("pub");
            self.eat_ident("priv");
            if self.eat_ident("fn") {
                fns.push(self.fn_decl(fattrs, true)?);
            } else {
                lets.push(self.stmt()?);
            }
        }
        self.nl_stack.pop();
        self.expect("}")?;
        Ok(LayerDecl { name, params, implements, needs, body: LayerBody::Impl { lets, fns }, attrs })
    }

    // ---------------- types ----------------

    fn type_args(&mut self) -> PResult<Vec<TypeExpr>> {
        self.expect("<")?;
        self.nl_stack.push(false);
        let mut args = vec![];
        loop {
            if self.eat_gt() {
                break;
            }
            args.push(self.ty()?);
            if self.eat(",") {
                continue;
            }
            if self.eat_gt() {
                break;
            }
            self.nl_stack.pop();
            return self.err("expected `,` or `>` in type arguments");
        }
        self.nl_stack.pop();
        Ok(args)
    }

    pub fn ty(&mut self) -> PResult<TypeExpr> {
        if self.is_punct("[") {
            self.advance();
            let inner = self.ty()?;
            if self.eat(";") {
                let n = self.expr()?;
                self.expect("]")?;
                return Ok(TypeExpr::Array(Box::new(inner), Box::new(n)));
            }
            self.expect("]")?;
            return Ok(TypeExpr::Slice(Box::new(inner)));
        }
        if self.is_punct("(") {
            self.advance();
            let mut tys = vec![];
            while !self.is_punct(")") {
                tys.push(self.ty()?);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            if tys.len() == 1 {
                return Ok(tys.pop().unwrap());
            }
            return Ok(TypeExpr::Tuple(tys));
        }
        if self.is_ident("view") || self.is_ident("mut") || self.is_ident("ref") {
            let v = self.is_ident("view");
            self.advance();
            let t = self.ty()?;
            return Ok(if v { TypeExpr::View(Box::new(t)) } else { t });
        }
        if self.is_punct("|") || self.is_punct("||") {
            let mut tys = vec![];
            if !self.eat("||") {
                self.advance();
                while !self.is_punct("|") {
                    let _ = self.eat_ident("mut");
                    tys.push(self.ty()?);
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect("|")?;
            }
            let ret = if self.eat("->") { Some(Box::new(self.ty()?)) } else { None };
            return Ok(TypeExpr::Fn(tys, ret));
        }
        if let Tok::Int(v, _) = self.tok().clone() {
            self.advance();
            return Ok(TypeExpr::Named { path: vec![v.to_string()], args: vec![] });
        }
        if self.is_ident("fn") {
            self.advance();
            self.expect("(")?;
            let mut tys = vec![];
            while !self.is_punct(")") {
                tys.push(self.ty()?);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            let ret = if self.eat("->") { Some(Box::new(self.ty()?)) } else { None };
            return Ok(TypeExpr::Fn(tys, ret));
        }
        if self.is_punct("_") || self.is_ident("_") {
            self.advance();
            return Ok(TypeExpr::Infer);
        }
        let path = self.path()?;
        let args = if self.is_punct("<") { self.type_args()? } else { vec![] };
        Ok(TypeExpr::Named { path, args })
    }

    // ---------------- blocks & statements ----------------

    pub fn block(&mut self) -> PResult<Block> {
        self.expect("{")?;
        self.nl_stack.push(true);
        let saved_ns = self.no_struct;
        self.no_struct = false;
        let mut stmts = vec![];
        loop {
            self.skip_semis();
            if self.is_punct("}") {
                break;
            }
            if self.at_eof() {
                return self.err("unexpected EOF in block");
            }
            let s = self.stmt()?;
            stmts.push(s);
            // statements end at newline, `;` or `}`
            if !(self.is_punct(";") || self.is_punct("}") || self.nl_before()) {
                return self.err("expected end of statement");
            }
        }
        self.no_struct = saved_ns;
        self.nl_stack.pop();
        self.expect("}")?;
        Ok(Block { stmts })
    }

    fn stmt(&mut self) -> PResult<Stmt> {
        let line = self.line();
        if self.is_ident("let") || (self.is_ident("var") && matches!(self.tok_at(1), Tok::Ident(_))) {
            self.advance();
            let pat = self.pattern(false)?;
            let ty = if self.eat(":") { Some(self.ty()?) } else { None };
            let init = if self.eat("=") { Some(self.expr()?) } else { None };
            let els = if self.is_ident("else") && !self.nl_before() {
                self.advance();
                Some(Rc::new(self.block()?))
            } else {
                None
            };
            return Ok(Stmt::Let { pat, ty, init, els, line });
        }
        if self.is_ident("fn") && matches!(self.tok_at(1), Tok::Ident(_)) {
            return Ok(Stmt::Item(Box::new(self.item()?)));
        }
        if self.is_ident("const") && matches!(self.tok_at(1), Tok::Ident(_)) && self.is_punct_at(2, ":") {
            return Ok(Stmt::Item(Box::new(self.item()?)));
        }
        let e = self.expr()?;
        Ok(Stmt::Expr(e))
    }

    // ---------------- expressions ----------------

    pub fn expr(&mut self) -> PResult<Expr> {
        self.assign_expr()
    }

    fn expr_no_struct(&mut self) -> PResult<Expr> {
        let saved = self.no_struct;
        self.no_struct = true;
        let r = self.expr();
        self.no_struct = saved;
        r
    }

    /// Can the current token continue a binary expression? Newlines end expressions in brace context
    /// unless the operator cannot start an expression.
    fn binop_here(&self, op: &str) -> bool {
        if !self.is_punct(op) {
            return false;
        }
        if self.nl_before() && self.nl_significant() {
            // operators that may begin an expression end the statement
            if matches!(op, "-" | "!") {
                return false;
            }
        }
        true
    }

    fn assign_expr(&mut self) -> PResult<Expr> {
        let lhs = self.range_expr()?;
        for op in ["=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>="] {
            if self.is_punct(op) && !(self.nl_before() && self.nl_significant()) {
                let line = self.line();
                self.advance();
                let rhs = self.assign_expr()?;
                return Ok(Expr::new(ExprKind::Assign(op_static(op), Box::new(lhs), Box::new(rhs)), line));
            }
        }
        Ok(lhs)
    }

    fn range_expr(&mut self) -> PResult<Expr> {
        let line = self.line();
        if self.is_punct("..") || self.is_punct("..=") {
            let incl = self.is_punct("..=");
            self.advance();
            let hi = if self.range_end_follows() { None } else { Some(Box::new(self.bin_expr(0)?)) };
            return Ok(Expr::new(ExprKind::Range(None, hi, incl), line));
        }
        let lo = self.bin_expr(0)?;
        if (self.is_punct("..") || self.is_punct("..=")) && !(self.nl_before() && self.nl_significant()) {
            let incl = self.is_punct("..=");
            self.advance();
            let hi = if self.range_end_follows() { None } else { Some(Box::new(self.bin_expr(0)?)) };
            return Ok(Expr::new(ExprKind::Range(Some(Box::new(lo)), hi, incl), line));
        }
        Ok(lo)
    }

    fn range_end_follows(&self) -> bool {
        self.is_punct("]") || self.is_punct(")") || self.is_punct(",") || self.is_punct("}")
            || (self.is_punct("{") && self.no_struct)
            || (self.nl_before() && self.nl_significant())
    }

    /// The binary operator at the cursor and its level in BINOP_LEVELS.
    fn cur_binop(&self) -> Option<(&'static str, usize)> {
        if self.split > 0 {
            for (level, ops) in BINOP_LEVELS.iter().enumerate() {
                for op in *ops {
                    if self.binop_here(op) {
                        return Some((*op, level));
                    }
                }
            }
            return None;
        }
        let p = match self.tok() {
            Tok::Punct(p) => *p,
            _ => return None,
        };
        let level = match p {
            "??" => 0,
            "||" => 1,
            "&&" => 2,
            "==" | "!=" | "<" | ">" | "<=" | ">=" => 3,
            "|" => 4,
            "^" => 5,
            "&" => 6,
            "<<" | ">>" => 7,
            "+" | "-" => 8,
            "*" | "/" | "%" => 9,
            _ => return None,
        };
        if p == "-" && self.nl_before() && self.nl_significant() {
            // an operator that may begin an expression ends the statement
            return None;
        }
        Some((p, level))
    }

    /// Precedence climbing over BINOP_LEVELS: operators below `min` are left to the caller.
    fn bin_expr(&mut self, min: usize) -> PResult<Expr> {
        let mut lhs = self.unary_expr()?;
        loop {
            let line = self.line();
            // `is` and `as` bind at comparison level
            if min <= 3 && self.is_ident("is") && !(self.nl_before() && self.nl_significant()) {
                self.advance();
                let pat = self.pattern(true)?;
                lhs = Expr::new(ExprKind::Is(Box::new(lhs), Box::new(pat)), line);
                continue;
            }
            if min <= 3 && self.is_ident("as") && !(self.nl_before() && self.nl_significant()) {
                self.advance();
                let t = self.ty()?;
                lhs = Expr::new(ExprKind::Cast(Box::new(lhs), t), line);
                continue;
            }
            let (op, level) = match self.cur_binop() {
                Some(x) if x.1 >= min => x,
                _ => break,
            };
            self.advance();
            let rhs = self.bin_expr(level + 1)?;
            if op == "??" {
                lhs = Expr::new(ExprKind::Default(Box::new(lhs), Box::new(rhs)), line);
            } else {
                lhs = Expr::new(ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), line);
            }
        }
        Ok(lhs)
    }

    fn unary_expr(&mut self) -> PResult<Expr> {
        let line = self.line();
        for op in ["-", "!", "~"] {
            if self.is_punct(op) {
                self.advance();
                let e = self.unary_expr()?;
                // fold negative literals
                if op == "-" {
                    if let ExprKind::Int(v, s) = &e.kind {
                        return Ok(Expr::new(ExprKind::Unary("-", Box::new(Expr::new(ExprKind::Int(*v, s.clone()), line))), line));
                    }
                }
                return Ok(Expr::new(ExprKind::Unary(op_static(op), Box::new(e)), line));
            }
        }
        if self.is_ident("move") && !self.is_punct_at(1, "|") && !self.is_punct_at(1, "||") && self.next_starts_expr() {
            self.advance();
            let e = self.unary_expr()?;
            return Ok(Expr::new(ExprKind::Move(Box::new(e)), line));
        }
        if self.is_punct("@") {
            let attrs = self.attrs()?;
            let e = self.unary_expr()?;
            return Ok(Expr::new(ExprKind::Attributed(attrs, Box::new(e)), line));
        }
        self.postfix_expr()
    }

    fn next_starts_expr(&self) -> bool {
        match self.tok_at(1) {
            Tok::Ident(_) | Tok::Int(..) | Tok::Float(..) | Tok::Str(_) => true,
            Tok::Punct(p) => matches!(*p, "(" | "[" | "." | "-" | "!"),
            _ => false,
        }
    }

    fn call_args(&mut self) -> PResult<Vec<Arg>> {
        self.expect("(")?;
        self.nl_stack.push(false);
        let saved = self.no_struct;
        self.no_struct = false;
        let mut args = vec![];
        while !self.is_punct(")") {
            let mut mode = Mode::Plain;
            if self.is_ident("mut") && !self.is_punct_at(1, ",") && !self.is_punct_at(1, ")") && !self.is_punct_at(1, "|") {
                self.advance();
                mode = Mode::Mut;
            } else if self.is_ident("move") && !self.is_punct_at(1, ",") && !self.is_punct_at(1, ")") && !self.is_punct_at(1, "|") && !self.is_punct_at(1, "||") {
                self.advance();
                mode = Mode::Move;
            } else if self.is_ident("ref") && matches!(self.tok_at(1), Tok::Ident(_)) {
                self.advance();
                mode = Mode::Ref;
            }
            let name = if mode == Mode::Plain
                && matches!(self.tok(), Tok::Ident(_))
                && self.is_punct_at(1, ":")
                && !self.is_punct_at(1, "::")
            {
                let n = self.ident()?;
                self.advance();
                Some(n)
            } else {
                None
            };
            let expr = self.expr()?;
            args.push(Arg { mode, name, expr });
            if !self.eat(",") {
                break;
            }
        }
        self.no_struct = saved;
        self.nl_stack.pop();
        self.expect(")")?;
        Ok(args)
    }

    /// Speculatively parse `<types>` followed by `(` or `.` or `{`.
    fn try_generic_args(&mut self) -> Option<Vec<TypeExpr>> {
        let st = self.state();
        let depth = self.nl_stack.len();
        match self.type_args() {
            Ok(args) => {
                if self.is_punct("(") || self.is_punct(".") || self.is_punct("::") || (self.is_punct("{") && !self.no_struct) {
                    Some(args)
                } else {
                    self.restore(st);
                    self.nl_stack.truncate(depth);
                    None
                }
            }
            Err(_) => {
                self.restore(st);
                self.nl_stack.truncate(depth);
                None
            }
        }
    }

    fn postfix_expr(&mut self) -> PResult<Expr> {
        let mut e = self.primary_expr()?;
        loop {
            let line = self.line();
            let nl = self.nl_before() && self.nl_significant();
            if self.is_punct(".") && !nl {
                self.advance();
                match self.tok().clone() {
                    Tok::Ident(name) => {
                        self.advance();
                        e = Expr::new(ExprKind::Field(Box::new(e), name), line);
                    }
                    Tok::Int(v, _) => {
                        self.advance();
                        e = Expr::new(ExprKind::Field(Box::new(e), v.to_string()), line);
                    }
                    Tok::Float(_, _) => {
                        // `x.0.1` lexed as float
                        return self.err("tuple float index unsupported");
                    }
                    _ => return self.err("expected field name"),
                }
            } else if self.is_punct("?.") && !nl {
                self.advance();
                let name = self.ident()?;
                let t = Expr::new(ExprKind::Try(Box::new(e)), line);
                e = Expr::new(ExprKind::Field(Box::new(t), name), line);
            } else if self.is_punct("(") && !nl {
                let args = self.call_args()?;
                e = Expr::new(ExprKind::Call(Box::new(e), args), line);
            } else if self.is_punct("[") && !nl {
                self.advance();
                self.nl_stack.push(false);
                let saved = self.no_struct;
                self.no_struct = false;
                let idx = self.expr()?;
                self.no_struct = saved;
                self.nl_stack.pop();
                self.expect("]")?;
                e = Expr::new(ExprKind::Index(Box::new(e), Box::new(idx)), line);
            } else if self.is_punct("?") && !nl {
                self.advance();
                e = Expr::new(ExprKind::Try(Box::new(e)), line);
            } else if self.is_punct("<") && !nl && is_pathlike(&e) {
                match self.try_generic_args() {
                    Some(args) => e = Expr::new(ExprKind::Generic(Box::new(e), args), line),
                    None => break,
                }
            } else if self.is_punct("{") && !nl && !self.no_struct && is_pathlike(&e) {
                let (fields, base) = self.struct_lit_body()?;
                e = Expr::new(ExprKind::StructLit(Box::new(e), fields, base), line);
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn struct_lit_body(&mut self) -> PResult<(Vec<(String, Expr)>, Option<Box<Expr>>)> {
        self.expect("{")?;
        self.nl_stack.push(true);
        let saved = self.no_struct;
        self.no_struct = false;
        let mut fields = vec![];
        let mut base = None;
        loop {
            while self.eat(",") {}
            if self.is_punct("}") {
                break;
            }
            if self.is_punct("..") {
                self.advance();
                if !self.is_punct("}") {
                    base = Some(Box::new(self.expr()?));
                }
                continue;
            }
            let line = self.line();
            let name = match self.tok().clone() {
                Tok::Ident(n) => {
                    self.advance();
                    n
                }
                Tok::Int(v, _) => {
                    self.advance();
                    v.to_string()
                }
                _ => return self.err("expected field name in struct literal"),
            };
            if self.eat(":") {
                let v = self.expr()?;
                fields.push((name, v));
            } else {
                fields.push((name.clone(), Expr::new(ExprKind::Ident(name), line)));
            }
            if !(self.is_punct(",") || self.is_punct("}") || self.nl_before()) {
                return self.err("expected `,` in struct literal");
            }
        }
        self.no_struct = saved;
        self.nl_stack.pop();
        self.expect("}")?;
        Ok((fields, base))
    }

    fn str_segs(&mut self, parts: Vec<StrPart>) -> PResult<Vec<StrSeg>> {
        let mut out = vec![];
        for p in parts {
            match p {
                StrPart::Lit(b) => out.push(StrSeg::Lit(b)),
                StrPart::Expr(toks) => {
                    let mut sub = Parser::new(toks);
                    sub.nl_stack = vec![false];
                    let e = sub.expr()?;
                    if !sub.at_eof() {
                        return sub.err("trailing tokens in interpolation");
                    }
                    out.push(StrSeg::Expr(e));
                }
            }
        }
        Ok(out)
    }

    fn primary_expr(&mut self) -> PResult<Expr> {
        let line = self.line();
        let t = self.tok().clone();
        if self.split > 0 {
            return self.err("unexpected split token");
        }
        match t {
            Tok::Int(v, s) => {
                self.advance();
                Ok(Expr::new(ExprKind::Int(v, s), line))
            }
            Tok::Float(v, s) => {
                self.advance();
                Ok(Expr::new(ExprKind::Float(v, s), line))
            }
            Tok::Str(parts) => {
                self.advance();
                let segs = self.str_segs(parts)?;
                Ok(Expr::new(ExprKind::Str(segs), line))
            }
            Tok::CStr(parts) => {
                self.advance();
                let segs = self.str_segs(parts)?;
                Ok(Expr::new(ExprKind::CStr(segs), line))
            }
            Tok::BStr(b) => {
                self.advance();
                Ok(Expr::new(ExprKind::BStr(b), line))
            }
            Tok::Char(c) => {
                self.advance();
                Ok(Expr::new(ExprKind::Char(c), line))
            }
            Tok::Punct("(") => {
                self.advance();
                self.nl_stack.push(false);
                let saved = self.no_struct;
                self.no_struct = false;
                if self.is_punct(")") {
                    self.advance();
                    self.nl_stack.pop();
                    self.no_struct = saved;
                    return Ok(Expr::new(ExprKind::Unit, line));
                }
                let first = self.expr()?;
                let r = if self.is_punct(",") {
                    let mut items = vec![first];
                    while self.eat(",") {
                        if self.is_punct(")") {
                            break;
                        }
                        items.push(self.expr()?);
                    }
                    Expr::new(ExprKind::Tuple(items), line)
                } else {
                    first
                };
                self.nl_stack.pop();
                self.no_struct = saved;
                self.expect(")")?;
                Ok(r)
            }
            Tok::Punct("[") => self.array_lit(),
            Tok::Punct("{") => {
                let b = self.block()?;
                Ok(Expr::new(ExprKind::Block(Rc::new(b)), line))
            }
            Tok::Punct(".") => {
                self.advance();
                let name = self.ident()?;
                if self.is_punct("{") && !self.no_struct {
                    let (fields, _) = self.struct_lit_body()?;
                    return Ok(Expr::new(ExprKind::DotStructLit(name, fields), line));
                }
                Ok(Expr::new(ExprKind::DotVariant(name), line))
            }
            Tok::Punct("|") | Tok::Punct("||") => self.closure(),
            Tok::Ident(id) => self.keyword_or_ident(id, line),
            _ => self.err("expected expression"),
        }
    }

    fn closure(&mut self) -> PResult<Expr> {
        let mut params = vec![];
        if self.eat("||") {
        } else {
            self.expect("|")?;
            self.nl_stack.push(false);
            while !self.is_punct("|") {
                params.push(self.param()?);
                if !self.eat(",") {
                    break;
                }
            }
            self.nl_stack.pop();
            self.expect("|")?;
        }
        let ret = if self.eat("->") { Some(self.ty()?) } else { None };
        let body = if self.is_punct("{") {
            self.block()?
        } else {
            let line = self.line();
            let e = self.expr()?;
            let _ = line;
            Block { stmts: vec![Stmt::Expr(e)] }
        };
        Ok(Expr::new(ExprKind::Closure(Rc::new(Closure { params, ret, body: Rc::new(body) })), self.line()))
    }

    fn array_lit(&mut self) -> PResult<Expr> {
        let line = self.line();
        self.expect("[")?;
        self.nl_stack.push(false);
        let saved = self.no_struct;
        self.no_struct = false;
        let r = (|| -> PResult<Expr> {
            if self.is_punct("]") {
                self.advance();
                return Ok(Expr::new(ExprKind::Array(vec![]), line));
            }
            if self.is_punct(":") && self.is_punct_at(1, "]") {
                self.advance();
                self.advance();
                return Ok(Expr::new(ExprKind::MapLit(vec![]), line));
            }
            let first = self.expr()?;
            if self.eat(";") {
                let n = self.expr()?;
                self.expect("]")?;
                return Ok(Expr::new(ExprKind::Repeat(Box::new(first), Box::new(n)), line));
            }
            if self.eat(":") {
                let v = self.expr()?;
                let mut pairs = vec![(first, v)];
                while self.eat(",") {
                    if self.is_punct("]") {
                        break;
                    }
                    let k = self.expr()?;
                    self.expect(":")?;
                    let v = self.expr()?;
                    pairs.push((k, v));
                }
                self.expect("]")?;
                return Ok(Expr::new(ExprKind::MapLit(pairs), line));
            }
            if self.is_ident("for") {
                self.advance();
                let pat = self.pattern(false)?;
                if !self.eat_ident("in") {
                    return self.err("expected `in`");
                }
                let iter = self.expr()?;
                let cond = if self.eat_ident("if") { Some(Box::new(self.expr()?)) } else { None };
                self.expect("]")?;
                return Ok(Expr::new(ExprKind::Comprehension(Box::new(first), Box::new(pat), Box::new(iter), cond), line));
            }
            let mut items = vec![first];
            while self.eat(",") {
                if self.is_punct("]") {
                    break;
                }
                items.push(self.expr()?);
            }
            self.expect("]")?;
            Ok(Expr::new(ExprKind::Array(items), line))
        })();
        self.no_struct = saved;
        self.nl_stack.pop();
        r
    }

    /// Does an optional operand follow (`return x`, `break x`)?
    fn operand_follows(&self) -> bool {
        if self.nl_before() && self.nl_significant() {
            return false;
        }
        !(self.is_punct("}") || self.is_punct(")") || self.is_punct("]") || self.is_punct(",") || self.is_punct(";") || self.at_eof())
    }

    fn keyword_or_ident(&mut self, id: String, line: u32) -> PResult<Expr> {
        match id.as_str() {
            "true" => {
                self.advance();
                Ok(Expr::new(ExprKind::Bool(true), line))
            }
            "false" => {
                self.advance();
                Ok(Expr::new(ExprKind::Bool(false), line))
            }
            "if" => {
                self.advance();
                self.if_rest(line)
            }
            "match" => {
                self.advance();
                let scrut = self.expr_no_struct()?;
                let arms = self.arms()?;
                Ok(Expr::new(ExprKind::Match(Box::new(scrut), arms), line))
            }
            "while" => {
                self.advance();
                let cond = self.expr_no_struct()?;
                let body = self.block()?;
                Ok(Expr::new(ExprKind::While(Box::new(cond), Rc::new(body), None), line))
            }
            "loop" if self.is_punct_at(1, "{") => {
                self.advance();
                let body = self.block()?;
                Ok(Expr::new(ExprKind::Loop(Rc::new(body), None), line))
            }
            "for" => {
                self.advance();
                let pat = self.pattern(false)?;
                let ty = if self.eat(":") { Some(self.ty()?) } else { None };
                if !self.eat_ident("in") {
                    return self.err("expected `in`");
                }
                let iter = self.expr_no_struct()?;
                let body = self.block()?;
                Ok(Expr::new(ExprKind::For(Box::new(pat), ty, Box::new(iter), Rc::new(body), None), line))
            }
            "break" => {
                self.advance();
                let v = if self.operand_follows() { Some(Box::new(self.expr()?)) } else { None };
                Ok(Expr::new(ExprKind::Break(None, v), line))
            }
            "continue" => {
                self.advance();
                Ok(Expr::new(ExprKind::Continue(None), line))
            }
            "return" => {
                self.advance();
                let v = if self.operand_follows() { Some(Box::new(self.expr()?)) } else { None };
                Ok(Expr::new(ExprKind::Return(v), line))
            }
            "fail" if self.next_is_operand() => {
                self.advance();
                let v = self.expr()?;
                Ok(Expr::new(ExprKind::Fail(Box::new(v)), line))
            }
            "try" if self.next_is_operand() => {
                self.advance();
                if self.is_punct("{") {
                    let st = self.state();
                    let depth = self.nl_stack.len();
                    let body = self.block()?;
                    if self.is_ident("catch") {
                        self.advance();
                        let arms = self.arms()?;
                        return Ok(Expr::new(ExprKind::TryCatch(Rc::new(body), arms), line));
                    }
                    // `try { .. }` without catch: treat as try-expression on the block
                    let _ = (st, depth);
                    return Ok(Expr::new(ExprKind::TryExpr(Box::new(Expr::new(ExprKind::Block(Rc::new(body)), line))), line));
                }
                let e = self.expr()?;
                if self.is_ident("catch") && !self.nl_before() {
                    self.advance();
                    let arms = self.arms()?;
                    let b = Block { stmts: vec![Stmt::Expr(e)] };
                    return Ok(Expr::new(ExprKind::TryCatch(Rc::new(b), arms), line));
                }
                Ok(Expr::new(ExprKind::TryExpr(Box::new(e)), line))
            }
            "provide" if self.is_punct_at(1, "{") => {
                self.advance();
                self.expect("{")?;
                self.nl_stack.push(false);
                let mut layers = vec![];
                while !self.is_punct("}") {
                    let e = self.postfix_expr()?;
                    if self.eat("=") {
                        let l = self.line();
                        let rhs = self.postfix_expr()?;
                        layers.push(Expr::new(ExprKind::Assign("=", Box::new(e), Box::new(rhs)), l));
                    } else {
                        layers.push(e);
                    }
                    if !self.eat(",") {
                        break;
                    }
                }
                self.nl_stack.pop();
                self.expect("}")?;
                let body = self.block()?;
                Ok(Expr::new(ExprKind::Provide(layers, Rc::new(body)), line))
            }
            "defer" if self.next_is_operand() => {
                self.advance();
                let body = if self.is_punct("{") {
                    self.block()?
                } else {
                    let e = self.expr()?;
                    Block { stmts: vec![Stmt::Expr(e)] }
                };
                Ok(Expr::new(ExprKind::Defer(Rc::new(body)), line))
            }
            "errdefer" if self.next_is_operand() => {
                self.advance();
                let body = if self.is_punct("{") {
                    self.block()?
                } else {
                    let e = self.expr()?;
                    Block { stmts: vec![Stmt::Expr(e)] }
                };
                Ok(Expr::new(ExprKind::Errdefer(Rc::new(body)), line))
            }
            "fork" if self.is_punct_at(1, "{") => {
                self.advance();
                let b = self.block()?;
                Ok(Expr::new(ExprKind::Fork(Rc::new(b)), line))
            }
            "scope" if self.is_punct_at(1, "{") => {
                self.advance();
                let b = self.block()?;
                Ok(Expr::new(ExprKind::Scope(Rc::new(b)), line))
            }
            "loop" if self.is_punct_at(1, "(") => {
                self.advance();
                self.expect("(")?;
                self.nl_stack.push(false);
                let mut vars = vec![];
                while !self.is_punct(")") {
                    let n = self.ident()?;
                    let t = if self.eat(":") { Some(self.ty()?) } else { None };
                    self.expect("=")?;
                    let e = self.expr()?;
                    vars.push((n, t, e));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.nl_stack.pop();
                self.expect(")")?;
                let b = self.block()?;
                Ok(Expr::new(ExprKind::LoopState(vars, Rc::new(b)), line))
            }
            "assert" if self.next_is_operand() => {
                self.advance();
                let e = self.expr()?;
                Ok(Expr::new(ExprKind::Assert(Box::new(e), None), line))
            }
            _ => {
                self.advance();
                Ok(Expr::new(ExprKind::Ident(id), line))
            }
        }
    }

    fn next_is_operand(&self) -> bool {
        if self.toks[(self.pos + 1).min(self.toks.len() - 1)].nl_before {
            return false;
        }
        match self.tok_at(1) {
            Tok::Ident(_) | Tok::Int(..) | Tok::Float(..) | Tok::Str(_) | Tok::CStr(_) | Tok::Char(_) | Tok::BStr(_) => true,
            Tok::Punct(p) => matches!(*p, "(" | "[" | "{" | "." | "-" | "!" | "|" | "||"),
            _ => false,
        }
    }

    fn if_rest(&mut self, line: u32) -> PResult<Expr> {
        if self.is_ident("let") {
            self.advance();
            let pat = self.pattern(true)?;
            self.expect("=")?;
            let e = self.expr_no_struct()?;
            let then = self.block()?;
            let els = self.else_part()?;
            return Ok(Expr::new(ExprKind::IfLet(Box::new(pat), Box::new(e), Rc::new(then), els), line));
        }
        let cond = self.expr_no_struct()?;
        let then = self.block()?;
        let els = self.else_part()?;
        Ok(Expr::new(ExprKind::If(Box::new(cond), Rc::new(then), els), line))
    }

    fn else_part(&mut self) -> PResult<Option<Box<Expr>>> {
        if self.is_ident("else") {
            self.advance();
            let line = self.line();
            if self.is_ident("if") {
                self.advance();
                return Ok(Some(Box::new(self.if_rest(line)?)));
            }
            let b = self.block()?;
            return Ok(Some(Box::new(Expr::new(ExprKind::Block(Rc::new(b)), line))));
        }
        Ok(None)
    }

    fn arms(&mut self) -> PResult<Vec<MatchArm>> {
        self.expect("{")?;
        self.nl_stack.push(true);
        let saved = self.no_struct;
        self.no_struct = false;
        let mut arms = vec![];
        loop {
            while self.eat(",") || self.eat(";") {}
            if self.is_punct("}") {
                break;
            }
            let pat = self.pattern(false)?;
            let guard = if self.eat_ident("if") { Some(self.expr()?) } else { None };
            self.expect("=>")?;
            let body = self.expr()?;
            arms.push(MatchArm { pat, guard, body });
            if !(self.is_punct(",") || self.is_punct("}") || self.nl_before() || self.is_punct(";")) {
                return self.err("expected `,` after match arm");
            }
        }
        self.no_struct = saved;
        self.nl_stack.pop();
        self.expect("}")?;
        Ok(arms)
    }

    // ---------------- patterns ----------------

    /// `cond`: the pattern appears in a condition (`x is P {`), so a `{` payload is only taken if a block follows.
    pub fn pattern(&mut self, cond: bool) -> PResult<Pat> {
        let first = self.pattern1(cond)?;
        if self.is_punct("|") && matches!(self.tok_at(1), Tok::Punct(".") | Tok::Ident(_) | Tok::Int(..) | Tok::Str(_) | Tok::Char(_)) {
            let mut alts = vec![first];
            while self.eat("|") {
                alts.push(self.pattern1(cond)?);
            }
            return Ok(Pat::Or(alts));
        }
        Ok(first)
    }

    fn lit_pattern_expr(&mut self) -> PResult<Expr> {
        let line = self.line();
        if self.is_punct("-") {
            self.advance();
            let e = self.primary_expr()?;
            return Ok(Expr::new(ExprKind::Unary("-", Box::new(e)), line));
        }
        self.primary_expr()
    }

    fn pattern1(&mut self, cond: bool) -> PResult<Pat> {
        let t = self.tok().clone();
        match t {
            Tok::Punct("..") => {
                self.advance();
                Ok(Pat::Rest)
            }
            Tok::Punct("(") => {
                self.advance();
                let mut ps = vec![];
                while !self.is_punct(")") {
                    ps.push(self.pattern(false)?);
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect(")")?;
                if ps.len() == 1 {
                    return Ok(ps.pop().unwrap());
                }
                Ok(Pat::Tuple(ps))
            }
            Tok::Punct("[") => {
                self.advance();
                let mut ps = vec![];
                while !self.is_punct("]") {
                    ps.push(self.pattern(false)?);
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect("]")?;
                Ok(Pat::Slice(ps))
            }
            Tok::Int(..) | Tok::Float(..) | Tok::Str(_) | Tok::Char(_) | Tok::Punct("-") | Tok::BStr(_) => {
                let e = self.lit_pattern_expr()?;
                if self.is_punct("..=") || self.is_punct("..") {
                    let incl = self.is_punct("..=");
                    self.advance();
                    let hi = self.lit_pattern_expr()?;
                    return Ok(Pat::Range(Some(e), Some(hi), incl));
                }
                Ok(Pat::Lit(e))
            }
            Tok::Punct(".") => {
                self.advance();
                let name = self.ident()?;
                let payload = self.pat_payload(cond)?;
                Ok(Pat::Variant { path: vec![name], dot: true, payload })
            }
            Tok::Ident(id) => {
                if id == "_" {
                    self.advance();
                    return Ok(Pat::Wild);
                }
                if id == "true" || id == "false" {
                    let e = self.primary_expr()?;
                    return Ok(Pat::Lit(e));
                }
                if (id == "mut" || id == "ref" || id == "move") && matches!(self.tok_at(1), Tok::Ident(_)) {
                    self.advance();
                    let n = self.ident()?;
                    return Ok(Pat::BindMode(n, if id == "mut" { Mode::Mut } else { Mode::Ref }));
                }
                let path = self.path()?;
                let payload = self.pat_payload(cond)?;
                if path.len() == 1 && matches!(payload, PatPayload::None) {
                    let starts_upper = path[0].chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false);
                    if !starts_upper {
                        return Ok(Pat::Bind(path[0].clone()));
                    }
                }
                Ok(Pat::Variant { path, dot: false, payload })
            }
            _ => self.err("expected pattern"),
        }
    }

    fn pat_payload(&mut self, cond: bool) -> PResult<PatPayload> {
        if self.is_punct("(") && !self.nl_before() {
            self.advance();
            let mut ps = vec![];
            while !self.is_punct(")") {
                ps.push(self.pattern(false)?);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            return Ok(PatPayload::Tuple(ps));
        }
        if self.is_punct("{") && !self.nl_before() {
            let st = self.state();
            let depth = self.nl_stack.len();
            match self.struct_pat_body() {
                Ok(p) => {
                    if cond && self.no_struct {
                        let ok = self.is_punct("{") || self.is_punct("&&") || self.is_punct("||") || self.is_punct(")") || self.is_punct("=");
                        if !ok {
                            self.restore(st);
                            self.nl_stack.truncate(depth);
                            return Ok(PatPayload::None);
                        }
                        // `x is A { y } {` ambiguity: if what follows is `{`, payload accepted.
                        // If followed by `&&`/`||` etc it's also a payload.
                    }
                    return Ok(p);
                }
                Err(e) => {
                    self.restore(st);
                    self.nl_stack.truncate(depth);
                    if cond {
                        return Ok(PatPayload::None);
                    }
                    return Err(e);
                }
            }
        }
        Ok(PatPayload::None)
    }

    fn struct_pat_body(&mut self) -> PResult<PatPayload> {
        self.expect("{")?;
        self.nl_stack.push(false);
        let mut fields = vec![];
        let mut rest = false;
        loop {
            while self.eat(",") {}
            if self.is_punct("}") {
                break;
            }
            if self.eat("..") {
                rest = true;
                continue;
            }
            let mut mode_mut = false;
            if (self.is_ident("mut") || self.is_ident("ref")) && matches!(self.tok_at(1), Tok::Ident(_)) {
                self.advance();
                mode_mut = true;
            }
            let name = self.ident()?;
            if self.eat(":") {
                let p = self.pattern(false)?;
                fields.push((name, p));
            } else {
                let _ = mode_mut;
                fields.push((name.clone(), Pat::Bind(name)));
            }
            if !(self.is_punct(",") || self.is_punct("}")) {
                self.nl_stack.pop();
                return self.err("expected `,` in pattern");
            }
        }
        self.nl_stack.pop();
        self.expect("}")?;
        Ok(PatPayload::Struct(fields, rest))
    }
}

fn is_pathlike(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident(_) => true,
        ExprKind::Field(b, _) => is_pathlike(b),
        ExprKind::Generic(b, _) => is_pathlike(b),
        _ => false,
    }
}

fn op_static(op: &str) -> &'static str {
    for p in [
        "=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=", "-", "!", "~", "+", "*", "/", "%", "==", "!=",
        "<", ">", "<=", ">=", "&&", "||", "&", "|", "^", "<<", ">>", "??",
    ] {
        if p == op {
            return p;
        }
    }
    panic!("unknown op {}", op)
}

pub fn parse_source(path: &str, src: &[u8]) -> Result<SourceFile, String> {
    let toks = crate::lexer::lex(src).map_err(|e| format!("{}:{}:{}: lex error: {}", path, e.line, e.col, e.msg))?;
    let mut p = Parser::new(toks);
    p.lazy_path = Some(Rc::from(path));
    p.parse_file(path).map_err(|e| format!("{}:{}:{}: parse error: {}", path, e.line, e.col, e.msg))
}

/// Parse a function body kept by a lazy parse: `toks` runs from its `{` to its `}`.
pub fn parse_body(toks: &[Token], path: &str) -> Result<Block, String> {
    let mut v = toks.to_vec();
    let (line, col) = toks.last().map(|t| (t.line, t.col)).unwrap_or((0, 0));
    v.push(Token { tok: Tok::Eof, line, col, nl_before: true });
    let mut p = Parser::new(v);
    p.block().map_err(|e| format!("{}:{}:{}: parse error: {}", path, e.line, e.col, e.msg))
}
