// Resolved intermediate representation executed by the interpreter.
use crate::ast::Mode;
use crate::program::RType;
use crate::shared::Cell;
use crate::shared::Rc;
use crate::value::{Sym, Value};

pub struct CompiledFn {
    pub name: Rc<str>,
    pub nslots: u32,
    pub params: Vec<(u32, Mode, RType)>,
    pub ret: RType,
    pub body: Node,
    pub requires: Vec<Node>,
    pub wrap: bool,
}

pub struct LayerInit {
    pub nslots: u32,
    pub params: Vec<(u32, RType)>,
    pub body: Vec<Node>,
}

pub struct ClosureDef {
    pub captured: Vec<u32>,
    pub outer: Vec<u32>,
    pub params: Vec<(u32, Mode, RType)>,
    pub ret: RType,
    pub body: Node,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

impl BinOp {
    pub fn from_str(s: &str) -> Option<BinOp> {
        Some(match s {
            "+" => BinOp::Add,
            "-" => BinOp::Sub,
            "*" => BinOp::Mul,
            "/" => BinOp::Div,
            "%" => BinOp::Rem,
            "&" => BinOp::BitAnd,
            "|" => BinOp::BitOr,
            "^" => BinOp::BitXor,
            "<<" => BinOp::Shl,
            ">>" => BinOp::Shr,
            "==" => BinOp::Eq,
            "!=" => BinOp::Ne,
            "<" => BinOp::Lt,
            ">" => BinOp::Gt,
            "<=" => BinOp::Le,
            ">=" => BinOp::Ge,
            _ => return None,
        })
    }
}

pub enum PathElem {
    Field(Sym, Cell<(u32, u32)>),
    Index(Box<Node>),
}

pub enum Place {
    Local(u32),
    LayerVar(u32),
    Path(Box<Place>, Vec<PathElem>),
    // not assignable: evaluate expression into a temporary
    Temp(Box<Node>),
    /// `place.slice_mut(start, end)` passed as `mut`: a window whose changes are written back into place.
    Slice(Box<Place>, Box<Node>, Option<Box<Node>>),
}

pub struct Arg {
    pub mode: Mode,
    pub node: Node,
    pub place: Option<Place>,
}

pub enum Callee {
    Fn(u32),
    Native(u32, Vec<RType>),
    Service(u32, Sym),
    Value(Box<Node>),
    Variant(u32, u32),
    // `.Name(args)` with unknown enum
    DotVariant(Sym),
    // StructType(args) for tuple structs
    Struct(u32),
}

pub enum Pat {
    Wild,
    Bind(u32),
    Lit(Value),
    Range(Option<Value>, Option<Value>, bool),
    Variant { en: u32, var: u32, fields: Vec<(FieldSel, Pat)> },
    DotVariant { name: Sym, fields: Vec<(FieldSel, Pat)> },
    Struct { id: u32, fields: Vec<(FieldSel, Pat)> },
    Tuple(Vec<Pat>),
    Or(Vec<Pat>),
    // Constant pattern compared by equality (const item or path)
    Eq(Box<Node>),
}

pub enum FieldSel {
    Named(Sym),
    Pos(usize),
}

pub enum Seg {
    Lit(Rc<Vec<u8>>),
    Expr(Node),
}

pub struct Arm {
    pub pat: Pat,
    pub guard: Option<Node>,
    pub body: Node,
}

pub enum ProvideItem {
    Layer(u32, Vec<Node>),
    Service(u32),
    Bind(u32, Box<ProvideItem>),
    Value(Node),
    Unknown(Rc<str>),
}

pub enum Node {
    Lit(Value),
    Local(u32),
    LayerVar(u32),
    Const(u32),
    FnRef(u32),
    Field(Box<Node>, Sym, Cell<(u32, u32)>),
    OptField(Box<Node>, Sym),
    Index(Box<Node>, Box<Node>),
    Range(Option<Box<Node>>, Option<Box<Node>>, bool),
    Neg(Box<Node>),
    Not(Box<Node>),
    BitNot(Box<Node>),
    Bin(BinOp, Box<Node>, Box<Node>, bool),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Assign(Place, Box<Node>),
    OpAssign(Place, BinOp, Box<Node>, bool),
    Let(Pat, Option<Box<Node>>, RType, Option<Box<Node>>),
    // a statement after which live slice views are written back into their sources
    ViewSync(Box<Node>, Rc<Vec<ViewSync>>),
    Is(Box<Node>, Pat),
    Call(Callee, Vec<Arg>, u32),
    Method(Box<Place>, Sym, Vec<Arg>, u32, Cell<(u32, u32)>),
    StructLit(u32, Vec<(usize, Node)>, Option<Box<Node>>),
    VariantLit(u32, u32, Vec<(usize, Node)>),
    DotLit(Sym, Vec<(Option<Sym>, Node)>),
    List(Vec<Node>, RType),
    Repeat(Box<Node>, Box<Node>),
    MapLit(Vec<(Node, Node)>),
    Tuple(Vec<Node>),
    Block(Vec<Node>, bool),
    If(Box<Node>, Box<Node>, Option<Box<Node>>),
    Match(Box<Node>, Vec<Arm>, u32),
    While(Box<Node>, Box<Node>),
    Loop(Box<Node>),
    For(Pat, Box<Node>, Box<Node>),
    LoopState(Vec<(u32, RType, Node)>, Box<Node>),
    Recur(Vec<Node>),
    Break(Option<Box<Node>>),
    Continue,
    Return(Option<Box<Node>>),
    Fail(Box<Node>),
    TryPost(Box<Node>),
    /// `a ?? b`: keep (b is an option itself), propagate (a ends in `?`, so its failure is not caught).
    Default(Box<Node>, Box<Node>, bool, bool),
    TryOpt(Box<Node>),
    TryCatch(Box<Node>, Vec<Arm>),
    Provide(Vec<ProvideItem>, Box<Node>),
    Defer(Box<Node>),
    Errdefer(Box<Node>),
    Assert(Box<Node>, u32, Rc<str>),
    Closure(Rc<ClosureDef>),
    Interp(Vec<Seg>),
    CInterp(Vec<Seg>),
    Fork(Box<Node>),
    Scope(Box<Node>),
    Comprehension(Box<Node>, Pat, Box<Node>, Option<Box<Node>>),
    Coerce(Box<Node>, RType),
    Unit,
    Error(Rc<str>),
}

#[derive(Clone)]
pub struct ViewSync {
    pub view: u32,
    pub snap: u32,
    pub off: u32,
    pub place: Rc<Place>,
}
