// AST for Blood.
use crate::shared::Rc;

#[derive(Clone, Debug)]
pub struct Attr {
    pub path: Vec<String>,
    pub args: Vec<(Option<String>, Expr)>,
}

#[derive(Clone, Debug)]
pub enum TypeExpr {
    Named { path: Vec<String>, args: Vec<TypeExpr> },
    Slice(Box<TypeExpr>),
    Array(Box<TypeExpr>, Box<Expr>),
    Tuple(Vec<TypeExpr>),
    View(Box<TypeExpr>),
    Fn(Vec<TypeExpr>, Option<Box<TypeExpr>>),
    Infer,
}

impl TypeExpr {
    pub fn last_name(&self) -> Option<&str> {
        match self {
            TypeExpr::Named { path, .. } => path.last().map(|s| s.as_str()),
            TypeExpr::View(t) => t.last_name(),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Plain,
    Mut,
    Move,
    Ref,
    Variadic,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub ty: Option<TypeExpr>,
    pub mode: Mode,
}

/// A function body, parsed on first use: most functions of a large program never run.
#[derive(Clone, Debug)]
pub struct LazyBlock(pub Rc<crate::shared::RefCell<LazyBody>>);

#[derive(Debug)]
pub enum LazyBody {
    Empty,
    Ready(Rc<Block>),
    /// Tokens `start..end` of `toks` are the braces and everything between them.
    Pending {
        toks: Rc<Vec<crate::lexer::Token>>,
        start: usize,
        end: usize,
        path: Rc<str>,
    },
    Failed(String),
}

impl LazyBlock {
    pub fn none() -> LazyBlock {
        LazyBlock(Rc::new(crate::shared::RefCell::new(LazyBody::Empty)))
    }
    pub fn ready(b: Rc<Block>) -> LazyBlock {
        LazyBlock(Rc::new(crate::shared::RefCell::new(LazyBody::Ready(b))))
    }
    pub fn is_none(&self) -> bool {
        matches!(&*self.0.borrow(), LazyBody::Empty)
    }
    pub fn is_some(&self) -> bool {
        !self.is_none()
    }
    /// The body, parsing it now if needed.
    pub fn get(&self) -> Result<Option<Rc<Block>>, String> {
        let pending = match &*self.0.borrow() {
            LazyBody::Empty => return Ok(None),
            LazyBody::Ready(b) => return Ok(Some(b.clone())),
            LazyBody::Failed(e) => return Err(e.clone()),
            LazyBody::Pending { toks, start, end, path } => (toks.clone(), *start, *end, path.clone()),
        };
        let (toks, start, end, path) = pending;
        let next = match crate::parser::parse_body(&toks[start..end], &path) {
            Ok(b) => LazyBody::Ready(Rc::new(b)),
            Err(e) => LazyBody::Failed(e),
        };
        *self.0.borrow_mut() = next;
        self.get()
    }
}

#[derive(Clone, Debug)]
pub struct FnDecl {
    pub name: Vec<String>,
    pub params: Vec<Param>,
    pub ret: Option<TypeExpr>,
    pub needs: Vec<Vec<String>>,
    pub fails: Vec<Vec<String>>,
    pub body: LazyBlock,
    pub attrs: Vec<Attr>,
    pub symbol: Option<String>,
    pub requires: Vec<Expr>,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
    pub attrs: Vec<Attr>,
    pub is_priv: bool,
}

#[derive(Clone, Debug)]
pub struct StructDecl {
    pub line: u32,
    pub name: Vec<String>,
    pub fields: Vec<Field>,
    pub copy: bool,
    pub attrs: Vec<Attr>,
    pub tuple: bool,
}

#[derive(Clone, Debug)]
pub enum VariantShape {
    Unit,
    Tuple(Vec<TypeExpr>),
    Struct(Vec<Field>),
}

#[derive(Clone, Debug)]
pub struct Variant {
    pub name: String,
    pub shape: VariantShape,
    pub value: Option<Expr>,
}

#[derive(Clone, Debug)]
pub struct EnumDecl {
    pub line: u32,
    pub name: Vec<String>,
    pub variants: Vec<Variant>,
    pub copy: bool,
    pub attrs: Vec<Attr>,
}

#[derive(Clone, Debug)]
pub struct ConstDecl {
    pub name: Vec<String>,
    pub ty: Option<TypeExpr>,
    pub value: Expr,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub struct ServiceDecl {
    pub name: Vec<String>,
    pub fns: Vec<FnDecl>,
    pub is_extern: bool,
    pub attrs: Vec<Attr>,
}

#[derive(Clone, Debug)]
pub enum LayerBody {
    Bundle(Vec<TypeExpr>),
    Impl { lets: Vec<Stmt>, fns: Vec<FnDecl> },
}

#[derive(Clone, Debug)]
pub struct LayerDecl {
    pub name: Vec<String>,
    pub params: Option<Vec<Param>>,
    pub implements: Vec<Vec<String>>,
    pub needs: Vec<Vec<String>>,
    pub body: LayerBody,
    pub attrs: Vec<Attr>,
}

#[derive(Clone, Debug)]
pub struct TestDecl {
    pub name: String,
    pub params: Vec<Param>,
    pub body: Rc<Block>,
    pub attrs: Vec<Attr>,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub enum Item {
    Fn(FnDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    Const(ConstDecl),
    Service(ServiceDecl),
    Layer(LayerDecl),
    Test(TestDecl),
}

#[derive(Clone, Debug)]
pub struct Block {
    pub stmts: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Let { pat: Pat, ty: Option<TypeExpr>, init: Option<Expr>, els: Option<Rc<Block>>, line: u32 },
    Expr(Expr),
    Item(Box<Item>),
}

#[derive(Clone, Debug)]
pub enum Pat {
    Wild,
    Bind(String),
    // `mut x` / `ref x` binding
    BindMode(String, Mode),
    Lit(Expr),
    Range(Option<Expr>, Option<Expr>, bool),
    // Path (possibly `.Variant` with empty path prefix => leading dot) and optional payload.
    Variant { path: Vec<String>, dot: bool, payload: PatPayload },
    Tuple(Vec<Pat>),
    Or(Vec<Pat>),
    Slice(Vec<Pat>),
    Rest,
}

#[derive(Clone, Debug)]
pub enum PatPayload {
    None,
    Tuple(Vec<Pat>),
    Struct(Vec<(String, Pat)>, bool), // fields, has rest `..`
}

#[derive(Clone, Debug)]
pub struct MatchArm {
    pub pat: Pat,
    pub guard: Option<Expr>,
    pub body: Expr,
}

#[derive(Clone, Debug)]
pub enum StrSeg {
    Lit(Vec<u8>),
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub struct Arg {
    pub mode: Mode,
    pub name: Option<String>,
    pub expr: Expr,
}

#[derive(Clone, Debug)]
pub struct Closure {
    pub params: Vec<Param>,
    pub ret: Option<TypeExpr>,
    pub body: Rc<Block>,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(u128, Option<String>),
    Float(f64, Option<String>),
    Str(Vec<StrSeg>),
    CStr(Vec<StrSeg>),
    BStr(Vec<u8>),
    Char(u32),
    Bool(bool),
    Unit,
    Ident(String),
    // `.Name` enum shorthand, optional payload
    DotVariant(String),
    Field(Box<Expr>, String),
    OptField(Box<Expr>, String),
    Generic(Box<Expr>, Vec<TypeExpr>),
    Call(Box<Expr>, Vec<Arg>),
    Index(Box<Expr>, Box<Expr>),
    Range(Option<Box<Expr>>, Option<Box<Expr>>, bool),
    Unary(&'static str, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    Assign(&'static str, Box<Expr>, Box<Expr>),
    Is(Box<Expr>, Box<Pat>),
    Try(Box<Expr>),                                               // postfix ?
    Default(Box<Expr>, Box<Expr>),                                // a ?? b
    StructLit(Box<Expr>, Vec<(String, Expr)>, Option<Box<Expr>>), // path expr, fields, ..base
    DotStructLit(String, Vec<(String, Expr)>),
    Array(Vec<Expr>),
    Repeat(Box<Expr>, Box<Expr>),
    MapLit(Vec<(Expr, Expr)>),
    Tuple(Vec<Expr>),
    Block(Rc<Block>),
    If(Box<Expr>, Rc<Block>, Option<Box<Expr>>),
    IfLet(Box<Pat>, Box<Expr>, Rc<Block>, Option<Box<Expr>>),
    Match(Box<Expr>, Vec<MatchArm>),
    While(Box<Expr>, Rc<Block>, Option<String>),
    Loop(Rc<Block>, Option<String>),
    For(Box<Pat>, Option<TypeExpr>, Box<Expr>, Rc<Block>, Option<String>),
    Break(Option<String>, Option<Box<Expr>>),
    Continue(Option<String>),
    Return(Option<Box<Expr>>),
    Fail(Box<Expr>),
    TryCatch(Rc<Block>, Vec<MatchArm>),
    TryExpr(Box<Expr>), // prefix `try expr`
    Provide(Vec<Expr>, Rc<Block>),
    Defer(Rc<Block>),
    Errdefer(Rc<Block>),
    Fork(Rc<Block>),
    Scope(Rc<Block>),
    LoopState(Vec<(String, Option<TypeExpr>, Expr)>, Rc<Block>),
    Comprehension(Box<Expr>, Box<Pat>, Box<Expr>, Option<Box<Expr>>),
    Assert(Box<Expr>, Option<Box<Expr>>),
    Closure(Rc<Closure>),
    Move(Box<Expr>),
    Cast(Box<Expr>, TypeExpr),
    Attributed(Vec<Attr>, Box<Expr>),
}

impl Expr {
    pub fn new(kind: ExprKind, line: u32) -> Expr {
        Expr { kind, line }
    }
}

#[derive(Clone, Debug)]
pub struct SourceFile {
    pub path: String,
    pub namespace: Option<Vec<String>>,
    pub items: Vec<Item>,
    // For manifests (package.blood / workspace.blood): the single expression.
    pub manifest: Option<Expr>,
}
