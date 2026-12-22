// AST -> IR compiler with name resolution.
use crate::ast::{self, Expr, ExprKind, Mode, PatPayload, Stmt, StrSeg};
use crate::ir::*;
use crate::program::*;
use crate::shared::Cell;
use crate::shared::Rc;
use crate::value::*;

struct ClosureParams {
    own: std::ops::Range<u32>,
    captured: Vec<u32>,
    outer: Vec<u32>,
}

pub struct Compiler<'p> {
    pub prog: &'p Program,
    pub ns: Vec<String>,
    scopes: Vec<Vec<(String, u32)>>,
    or_binds: Option<Vec<(String, u32)>>,
    pub nslots: u32,
    layer_vars: Vec<(String, u32)>,
    wrap: bool,
    pub errors: Vec<String>,
    file: Rc<str>,
    loop_state: Vec<bool>,
    closure_params: Vec<ClosureParams>,
}

pub fn has_attr(attrs: &[ast::Attr], name: &str) -> bool {
    attrs.iter().any(|a| a.path.len() == 1 && a.path[0] == name)
}

fn attr_arg_ident(attrs: &[ast::Attr], name: &str) -> Option<String> {
    for a in attrs {
        if a.path.len() == 1 && a.path[0] == name {
            if let Some((_, e)) = a.args.first() {
                if let ExprKind::Ident(s) = &e.kind {
                    return Some(s.clone());
                }
            }
        }
    }
    None
}

pub fn expr_path(e: &Expr) -> Option<Vec<String>> {
    match &e.kind {
        ExprKind::Ident(s) => Some(vec![s.clone()]),
        ExprKind::Field(b, n) => {
            let mut p = expr_path(b)?;
            p.push(n.clone());
            Some(p)
        }
        _ => None,
    }
}

impl<'p> Compiler<'p> {
    pub fn new(prog: &'p Program, ns: Vec<String>, file: Rc<str>) -> Compiler<'p> {
        Compiler {
            prog,
            ns,
            scopes: vec![vec![]],
            or_binds: None,
            nslots: 0,
            layer_vars: vec![],
            wrap: false,
            errors: vec![],
            file,
            loop_state: vec![],
            closure_params: vec![],
        }
    }

    fn err(&mut self, line: u32, msg: impl Into<String>) -> Node {
        let m = format!("{}:{}: {}", self.file, line, msg.into());
        self.errors.push(m.clone());
        Node::Error(Rc::from(m.as_str()))
    }

    fn push_scope(&mut self) {
        self.scopes.push(vec![]);
    }
    fn pop_scope(&mut self) {
        self.scopes.pop();
    }
    pub fn declare(&mut self, name: &str) -> u32 {
        if let Some(b) = &self.or_binds {
            if let Some((_, s)) = b.iter().find(|(n, _)| n == name) {
                return *s;
            }
        }
        let s = self.nslots;
        self.nslots += 1;
        self.scopes.last_mut().unwrap().push((name.to_string(), s));
        s
    }
    fn local(&self, name: &str) -> Option<u32> {
        for sc in self.scopes.iter().rev() {
            for (n, s) in sc.iter().rev() {
                if n == name {
                    return Some(*s);
                }
            }
        }
        None
    }
    fn used_local(&mut self, name: &str) -> Option<u32> {
        let slot = self.local(name)?;
        if let Some(owner) = self.closure_params.iter().rposition(|p| p.own.contains(&slot)) {
            let (parents, nested) = self.closure_params.split_at_mut(owner + 1);
            let captured = &mut parents[owner].captured;
            if !nested.is_empty() && !captured.contains(&slot) {
                captured.push(slot);
            }
            for p in nested {
                if !p.outer.contains(&slot) {
                    p.outer.push(slot);
                }
            }
        }
        Some(slot)
    }
    fn layer_var(&self, name: &str) -> Option<u32> {
        self.layer_vars.iter().rev().find(|(n, _)| n == name).map(|(_, s)| *s)
    }
    fn is_value_name(&self, name: &str) -> bool {
        self.local(name).is_some() || self.layer_var(name).is_some()
    }

    pub fn rtype(&self, t: &Option<ast::TypeExpr>) -> RType {
        match t {
            Some(t) => self.prog.resolve_type(&self.ns, t),
            None => RType::Any,
        }
    }

    // ---------------- top-level entry points ----------------

    pub fn compile_fn(prog: &Program, fid: u32) -> (CompiledFn, Vec<String>) {
        let f = &prog.fns[fid as usize];
        let mut c = Compiler::new(prog, f.ns.clone(), f.file.clone());
        let decl = f.decl.clone();
        c.wrap = attr_arg_ident(&decl.attrs, "overflow").map(|s| s == "wrap").unwrap_or(false);
        if let Some(lid) = f.layer {
            if let Some(init) = prog.layers[lid as usize].init.borrow().as_ref() {
                let _ = init;
            }
            c.layer_vars = layer_var_names(prog, lid);
        }
        let mut params = vec![];
        for p in &decl.params {
            let s = c.declare(&p.name);
            params.push((s, p.mode, c.rtype(&p.ty)));
        }
        let requires: Vec<Node> = decl.requires.iter().map(|e| c.expr(e)).collect();
        let body = match decl.body.get() {
            Ok(Some(b)) => c.block(&b),
            Ok(None) => Node::Error(Rc::from(format!("{} has no body", f.name).as_str())),
            Err(e) => {
                c.errors.push(e.clone());
                Node::Error(Rc::from(e.as_str()))
            }
        };
        let ret = c.rtype(&decl.ret);
        (CompiledFn { name: Rc::from(f.name.as_str()), nslots: c.nslots, params, ret, body, requires, wrap: c.wrap }, c.errors)
    }

    pub fn compile_test(prog: &Program, tid: usize) -> (CompiledFn, Vec<String>) {
        let t = &prog.tests[tid];
        let mut c = Compiler::new(prog, t.ns.clone(), t.file.clone());
        let mut params = vec![];
        for p in &t.decl.params {
            let s = c.declare(&p.name);
            params.push((s, p.mode, c.rtype(&p.ty)));
        }
        let body = c.block(&t.decl.body);
        (
            CompiledFn { name: Rc::from(t.name.as_str()), nslots: c.nslots, params, ret: RType::Any, body, requires: vec![], wrap: false },
            c.errors,
        )
    }

    pub fn compile_layer_init(prog: &Program, lid: u32) -> (LayerInit, Vec<String>) {
        let l = &prog.layers[lid as usize];
        let mut c = Compiler::new(prog, l.ns.clone(), Rc::from(l.name.as_str()));
        let mut params = vec![];
        if let Some(ps) = &l.decl.params {
            for p in ps {
                let s = c.declare(&p.name);
                params.push((s, c.rtype(&p.ty)));
            }
        }
        let mut body = vec![];
        if let ast::LayerBody::Impl { lets, .. } = &l.decl.body {
            for st in lets {
                body.push(c.stmt(st));
            }
        }
        (LayerInit { nslots: c.nslots, params, body }, c.errors)
    }

    pub fn compile_expr_standalone(prog: &Program, ns: &[String], e: &Expr, file: &str) -> (Node, u32, Vec<String>) {
        let mut c = Compiler::new(prog, ns.to_vec(), Rc::from(file));
        let n = c.expr(e);
        (n, c.nslots, c.errors)
    }

    // ---------------- statements ----------------

    pub fn block(&mut self, b: &ast::Block) -> Node {
        self.push_scope();
        let mut nodes = Vec::with_capacity(b.stmts.len());
        let mut has_defer = false;
        let mut views: Vec<ViewSync> = vec![];
        for s in &b.stmts {
            let mut n = self.stmt(s);
            if matches!(n, Node::Defer(_) | Node::Errdefer(_)) {
                has_defer = true;
            }
            if !views.is_empty() {
                n = Node::ViewSync(Box::new(n), Rc::new(views.clone()));
            }
            nodes.push(n);
            if let Some((v, extra)) = self.view_binding(s) {
                nodes.extend(extra);
                views.push(v);
            }
        }
        self.pop_scope();
        Node::Block(nodes, has_defer)
    }

    /// `let v: [u8] = place.slice_mut(at, n)` makes `v` a view of `place`: writes through `v` must show
    /// in `place`. Returns the view and the statements that set up its bookkeeping slots.
    fn view_binding(&mut self, s: &Stmt) -> Option<(ViewSync, Vec<Node>)> {
        let (name, init) = match s {
            Stmt::Let { pat: ast::Pat::Bind(n) | ast::Pat::BindMode(n, _), init: Some(init), els: None, .. } => (n, init),
            _ => return None,
        };
        let (callee, args) = match &init.kind {
            ExprKind::Call(c, a) => (c, a),
            _ => return None,
        };
        let (recv, m) = match &callee.kind {
            ExprKind::Field(r, m) => (r, m.as_str()),
            _ => return None,
        };
        if !matches!(m, "slice_mut" | "slice_u8_mut" | "view_of_mut" | "view_mut") {
            return None;
        }
        let mut recv: &Expr = recv;
        if let ExprKind::Field(inner, f) = &recv.kind {
            if f == "items" {
                recv = inner;
            }
        }
        let place = self.place(recv);
        if matches!(place, Place::Temp(_)) {
            return None;
        }
        let view = self.used_local(name)?;
        let off = self.declare(&format!("\u{0}view_off{}", view));
        let snap = self.declare(&format!("\u{0}view_snap{}", view));
        let off_expr = match args.first() {
            Some(a) => self.expr(&a.expr),
            None => Node::Lit(Value::u64(0)),
        };
        let extra = vec![
            Node::Let(Pat::Bind(off), Some(Box::new(off_expr)), RType::Any, None),
            Node::Let(Pat::Bind(snap), Some(Box::new(Node::Local(view))), RType::Any, None),
        ];
        Some((ViewSync { view, snap, off, place: Rc::new(place) }, extra))
    }

    fn stmt(&mut self, s: &Stmt) -> Node {
        match s {
            Stmt::Let { pat, ty, init, els, .. } => {
                let rt = self.rtype(ty);
                let init_n = init.as_ref().map(|e| Box::new(self.expr(e)));
                let els_n = els.as_ref().map(|b| Box::new(self.block(b)));
                let p = self.pattern(pat);
                Node::Let(p, init_n, rt, els_n)
            }
            Stmt::Expr(e) => self.expr(e),
            Stmt::Item(_) => Node::Unit,
        }
    }

    // ---------------- places ----------------

    fn place(&mut self, e: &Expr) -> Place {
        match &e.kind {
            ExprKind::Ident(n) => {
                if let Some(s) = self.used_local(n) {
                    return Place::Local(s);
                }
                if let Some(s) = self.layer_var(n) {
                    return Place::LayerVar(s);
                }
                Place::Temp(Box::new(self.expr(e)))
            }
            ExprKind::Field(b, name) => {
                if self.path_root_is_value(e) {
                    let mut base = self.place(b);
                    let elem = PathElem::Field(intern(name), Cell::new((u32::MAX, 0)));
                    match &mut base {
                        Place::Path(_, elems) => {
                            elems.push(elem);
                            base
                        }
                        Place::Temp(_) => Place::Temp(Box::new(self.expr(e))),
                        _ => Place::Path(Box::new(base), vec![elem]),
                    }
                } else {
                    Place::Temp(Box::new(self.expr(e)))
                }
            }
            ExprKind::Index(b, idx) => {
                let mut base = self.place(b);
                let elem = PathElem::Index(Box::new(self.expr(idx)));
                match &mut base {
                    Place::Path(_, elems) => {
                        elems.push(elem);
                        base
                    }
                    Place::Temp(_) => Place::Temp(Box::new(self.expr(e))),
                    _ => Place::Path(Box::new(base), vec![elem]),
                }
            }
            ExprKind::Move(inner) => self.place(inner),
            _ => Place::Temp(Box::new(self.expr(e))),
        }
    }

    /// `mut place.slice_mut(a, b)` (and the other mutable views) as an argument.
    fn slice_place(&mut self, e: &Expr) -> Option<Place> {
        let (callee, args) = match &e.kind {
            ExprKind::Call(c, a) => (c, a),
            _ => return None,
        };
        let (recv, m) = match &callee.kind {
            ExprKind::Field(r, m) => (r, m.as_str()),
            _ => return None,
        };
        if !matches!(m, "slice_mut" | "slice_u8_mut" | "view_of_mut" | "view_mut" | "view_range_mut") {
            return None;
        }
        let mut recv: &Expr = recv;
        if let ExprKind::Field(inner, f) = &recv.kind {
            if f == "items" {
                recv = inner;
            }
        }
        let place = self.place(recv);
        if matches!(place, Place::Temp(_)) {
            return None;
        }
        let start = match args.first() {
            Some(a) => self.expr(&a.expr),
            None => Node::Lit(Value::u64(0)),
        };
        let end = args.get(1).map(|a| Box::new(self.expr(&a.expr)));
        Some(Place::Slice(Box::new(place), Box::new(start), end))
    }

    /// Is the root of a field chain a value (local / layer var / non-path expression)?
    fn path_root_is_value(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Ident(n) => self.is_value_name(n),
            ExprKind::Field(b, _) => self.path_root_is_value(b),
            ExprKind::Index(..) | ExprKind::Call(..) => true,
            _ => true,
        }
    }

    // ---------------- expressions ----------------

    fn args(&mut self, args: &[ast::Arg]) -> Vec<Arg> {
        args.iter()
            .map(|a| {
                if a.mode == Mode::Mut {
                    if let Some(place) = self.slice_place(&a.expr) {
                        return Arg { mode: Mode::Mut, node: Node::Unit, place: Some(place) };
                    }
                    let place = self.place(&a.expr);
                    Arg { mode: Mode::Mut, node: Node::Unit, place: Some(place) }
                } else {
                    Arg { mode: a.mode, node: self.expr(&a.expr), place: None }
                }
            })
            .collect()
    }

    fn int_lit(&mut self, v: u128, sfx: &Option<String>, line: u32, neg: bool) -> Node {
        let t = match sfx {
            Some(s) => match IntTy::from_name(s) {
                Some(t) => t,
                None => {
                    if s == "f64" {
                        let x = v as f64;
                        return Node::Lit(Value::F64(if neg { -x } else { x }));
                    }
                    if s == "f32" {
                        let x = v as f32;
                        return Node::Lit(Value::F32(if neg { -x } else { x }));
                    }
                    return self.err(line, format!("bad integer suffix {}", s));
                }
            },
            None => IntTy::Lit,
        };
        let iv: i128 = if neg { -(v as i128) } else { v as i128 };
        if t == IntTy::Lit {
            if iv >= i64::MIN as i128 && iv <= i64::MAX as i128 {
                return Node::Lit(Value::Int(iv as i64 as u64, IntTy::Lit));
            }
            if iv >= 0 && iv <= u64::MAX as i128 {
                return Node::Lit(Value::Int(iv as u64, IntTy::U64));
            }
            return self.err(line, "integer literal out of range");
        }
        if iv < t.min() || iv > t.max() {
            return self.err(line, format!("integer literal out of range for {}", t.name()));
        }
        Node::Lit(Value::int(iv, t))
    }

    fn segs(&mut self, segs: &[StrSeg]) -> Vec<Seg> {
        segs.iter()
            .map(|s| match s {
                StrSeg::Lit(b) => Seg::Lit(Rc::new(b.clone())),
                StrSeg::Expr(e) => Seg::Expr(self.expr(e)),
            })
            .collect()
    }

    pub fn expr(&mut self, e: &Expr) -> Node {
        let line = e.line;
        match &e.kind {
            ExprKind::Int(v, s) => self.int_lit(*v, s, line, false),
            ExprKind::Float(v, s) => {
                if s.as_deref() == Some("f32") {
                    Node::Lit(Value::F32(*v as f32))
                } else {
                    Node::Lit(Value::F64(*v))
                }
            }
            ExprKind::Str(segs) => {
                if segs.len() == 1 {
                    if let StrSeg::Lit(b) = &segs[0] {
                        return Node::Lit(Value::Str(Rc::new(b.clone())));
                    }
                }
                if segs.is_empty() {
                    return Node::Lit(Value::str(""));
                }
                Node::Interp(self.segs(segs))
            }
            ExprKind::CStr(segs) => Node::CInterp(self.segs(segs)),
            ExprKind::BStr(b) => Node::Lit(Value::bytes(b.clone())),
            ExprKind::Char(c) => Node::Lit(Value::Int(*c as u64, IntTy::Lit)),
            ExprKind::Bool(b) => Node::Lit(Value::Bool(*b)),
            ExprKind::Unit => Node::Unit,
            ExprKind::Ident(name) => self.ident(name, line),
            ExprKind::DotVariant(name) => self.dot_variant(name, vec![]),
            ExprKind::Field(base, name) => self.field(e, base, name, line),
            ExprKind::OptField(base, name) => Node::OptField(Box::new(self.expr(base)), intern(name)),
            ExprKind::Generic(inner, _) => self.expr(inner),
            ExprKind::Call(callee, args) => self.call(callee, args, line),
            ExprKind::Index(b, i) => Node::Index(Box::new(self.expr(b)), Box::new(self.expr(i))),
            ExprKind::Range(lo, hi, incl) => {
                Node::Range(lo.as_ref().map(|x| Box::new(self.expr(x))), hi.as_ref().map(|x| Box::new(self.expr(x))), *incl)
            }
            ExprKind::Unary(op, inner) => {
                if *op == "-" {
                    if let ExprKind::Int(v, s) = &inner.kind {
                        return self.int_lit(*v, s, line, true);
                    }
                    if let ExprKind::Float(v, s) = &inner.kind {
                        if s.as_deref() == Some("f32") {
                            return Node::Lit(Value::F32(-(*v as f32)));
                        }
                        return Node::Lit(Value::F64(-*v));
                    }
                    return Node::Neg(Box::new(self.expr(inner)));
                }
                let n = Box::new(self.expr(inner));
                match *op {
                    "!" => Node::Not(n),
                    _ => Node::BitNot(n),
                }
            }
            ExprKind::Binary(op, a, b) => {
                let an = Box::new(self.expr(a));
                let bn = Box::new(self.expr(b));
                match *op {
                    "&&" => Node::And(an, bn),
                    "||" => Node::Or(an, bn),
                    o => Node::Bin(BinOp::from_str(o).unwrap(), an, bn, self.wrap),
                }
            }
            ExprKind::Assign(op, lhs, rhs) => {
                let r = Box::new(self.expr(rhs));
                if let ExprKind::Ident(n) = &lhs.kind {
                    if n == "_" {
                        return Node::Let(Pat::Wild, Some(r), RType::Any, None);
                    }
                }
                let p = self.place(lhs);
                if let Place::Temp(_) = p {
                    return self.err(line, "cannot assign to this expression");
                }
                if *op == "=" {
                    Node::Assign(p, r)
                } else {
                    let bop = BinOp::from_str(&op[..op.len() - 1]).unwrap();
                    Node::OpAssign(p, bop, r, self.wrap)
                }
            }
            ExprKind::Is(v, pat) => {
                let vn = Box::new(self.expr(v));
                let p = self.pattern(pat);
                Node::Is(vn, p)
            }
            ExprKind::Try(inner) => Node::TryPost(Box::new(self.expr(inner))),
            ExprKind::Default(a, b) => {
                let keep = is_optionish(b);
                let propagate = matches!(a.kind, ExprKind::Try(_));
                Node::Default(Box::new(self.expr(a)), Box::new(self.expr(b)), keep, propagate)
            }
            ExprKind::StructLit(path, fields, base) => self.struct_lit(path, fields, base, line),
            ExprKind::DotStructLit(name, fields) => {
                let fs: Vec<(Option<Sym>, Node)> = fields.iter().map(|(n, v)| (Some(intern(n)), self.expr(v))).collect();
                self.dot_variant(name, fs)
            }
            ExprKind::Array(items) => Node::List(items.iter().map(|x| self.expr(x)).collect(), RType::Any),
            ExprKind::Repeat(v, n) => Node::Repeat(Box::new(self.expr(v)), Box::new(self.expr(n))),
            ExprKind::MapLit(pairs) => Node::MapLit(pairs.iter().map(|(k, v)| (self.expr(k), self.expr(v))).collect()),
            ExprKind::Tuple(items) => Node::Tuple(items.iter().map(|x| self.expr(x)).collect()),
            ExprKind::Block(b) => self.block(b),
            ExprKind::If(c, t, e2) => {
                self.push_scope();
                let cn = self.expr(c);
                let tn = self.block(t);
                self.pop_scope();
                let en = e2.as_ref().map(|x| Box::new(self.expr(x)));
                Node::If(Box::new(cn), Box::new(tn), en)
            }
            ExprKind::IfLet(p, v, t, e2) => {
                self.push_scope();
                let vn = self.expr(v);
                let pn = self.pattern(p);
                let tn = self.block(t);
                self.pop_scope();
                let en = e2.as_ref().map(|x| Box::new(self.expr(x)));
                Node::If(Box::new(Node::Is(Box::new(vn), pn)), Box::new(tn), en)
            }
            ExprKind::Match(v, arms) => {
                let vn = self.expr(v);
                let arms = self.arms(arms);
                Node::Match(Box::new(vn), arms, line)
            }
            ExprKind::While(c, b, _) => {
                self.push_scope();
                let cn = self.expr(c);
                self.loop_state.push(false);
                let bn = self.block(b);
                self.loop_state.pop();
                self.pop_scope();
                Node::While(Box::new(cn), Box::new(bn))
            }
            ExprKind::Loop(b, _) => {
                self.loop_state.push(false);
                let bn = self.block(b);
                self.loop_state.pop();
                Node::Loop(Box::new(bn))
            }
            ExprKind::For(p, ty, iter, body, _) => {
                let it = self.expr(iter);
                self.push_scope();
                let pn = self.pattern(p);
                let _ = ty;
                self.loop_state.push(false);
                let bn = self.block(body);
                self.loop_state.pop();
                self.pop_scope();
                let it = match ty {
                    Some(t) => {
                        let rt = self.prog.resolve_type(&self.ns, t);
                        Node::Coerce(Box::new(it), RType::List(Box::new(rt)))
                    }
                    None => it,
                };
                Node::For(pn, Box::new(it), Box::new(bn))
            }
            ExprKind::LoopState(vars, body) => {
                let inits: Vec<(RType, Node)> = vars.iter().map(|(_, t, e)| (self.rtype(t), self.expr(e))).collect();
                self.push_scope();
                let mut vs = vec![];
                for ((n, _, _), (rt, init)) in vars.iter().zip(inits) {
                    let s = self.declare(n);
                    vs.push((s, rt, init));
                }
                self.loop_state.push(true);
                let bn = self.block(body);
                self.loop_state.pop();
                self.pop_scope();
                Node::LoopState(vs, Box::new(bn))
            }
            ExprKind::Break(_, v) => Node::Break(v.as_ref().map(|x| Box::new(self.expr(x)))),
            ExprKind::Continue(_) => Node::Continue,
            ExprKind::Return(v) => Node::Return(v.as_ref().map(|x| Box::new(self.expr(x)))),
            ExprKind::Fail(v) => Node::Fail(Box::new(self.expr(v))),
            ExprKind::TryCatch(b, arms) => {
                let bn = self.block(b);
                let arms = self.arms(arms);
                Node::TryCatch(Box::new(bn), arms)
            }
            ExprKind::TryExpr(inner) => Node::TryOpt(Box::new(self.expr(inner))),
            ExprKind::Provide(items, body) => {
                let its: Vec<ProvideItem> = items.iter().map(|it| self.provide_item(it)).collect();
                let bn = self.block(body);
                Node::Provide(its, Box::new(bn))
            }
            ExprKind::Defer(b) => Node::Defer(Box::new(self.block(b))),
            ExprKind::Errdefer(b) => Node::Errdefer(Box::new(self.block(b))),
            ExprKind::Assert(c, _) => Node::Assert(Box::new(self.expr(c)), line, self.file.clone()),
            ExprKind::Closure(cl) => {
                self.push_scope();
                let first = self.nslots;
                let mut params = vec![];
                for p in &cl.params {
                    let s = self.declare(&p.name);
                    params.push((s, p.mode, self.rtype(&p.ty)));
                }
                self.closure_params.push(ClosureParams { own: first..self.nslots, captured: vec![], outer: vec![] });
                self.loop_state.push(false);
                let body = self.block(&cl.body);
                self.loop_state.pop();
                let ClosureParams { captured, outer, .. } = self.closure_params.pop().unwrap();
                self.pop_scope();
                let ret = self.rtype(&cl.ret);
                Node::Closure(Rc::new(ClosureDef { params, captured, outer, ret, body }))
            }
            ExprKind::Move(inner) => self.expr(inner),
            ExprKind::Cast(inner, t) => {
                let rt = self.prog.resolve_type(&self.ns, t);
                Node::Coerce(Box::new(self.expr(inner)), rt)
            }
            ExprKind::Attributed(attrs, inner) => {
                let saved = self.wrap;
                if let Some(o) = attr_arg_ident(attrs, "overflow") {
                    self.wrap = o == "wrap";
                }
                let n = self.expr(inner);
                self.wrap = saved;
                n
            }
            ExprKind::Fork(b) => Node::Fork(Box::new(self.block(b))),
            ExprKind::Scope(b) => Node::Scope(Box::new(self.block(b))),
            ExprKind::Comprehension(v, p, iter, cond) => {
                let it = self.expr(iter);
                self.push_scope();
                let pn = self.pattern(p);
                let cn = cond.as_ref().map(|c| Box::new(self.expr(c)));
                let vn = self.expr(v);
                self.pop_scope();
                Node::Comprehension(Box::new(vn), pn, Box::new(it), cn)
            }
        }
    }

    fn dot_variant(&mut self, name: &str, fields: Vec<(Option<Sym>, Node)>) -> Node {
        match name {
            "None" if fields.is_empty() => return Node::Lit(Value::none()),
            "Some" if fields.len() == 1 => {
                let (_, n) = fields.into_iter().next().unwrap();
                return Node::VariantLit(OPTION_ID, 0, vec![(0, n)]);
            }
            "Ok" | "Err" if fields.len() <= 1 => {
                let var = if name == "Ok" { 0 } else { 1 };
                let fs = fields.into_iter().map(|(_, n)| (0usize, n)).collect();
                return Node::VariantLit(RESULT_ID, var, fs);
            }
            "Less" if fields.is_empty() => return Node::Lit(Value::Tag(ORDERING_ID, 0)),
            "Equal" if fields.is_empty() => return Node::Lit(Value::Tag(ORDERING_ID, 1)),
            "Greater" if fields.is_empty() => return Node::Lit(Value::Tag(ORDERING_ID, 2)),
            _ => {}
        }
        Node::DotLit(intern(name), fields)
    }

    fn ident(&mut self, name: &str, line: u32) -> Node {
        if let Some(s) = self.used_local(name) {
            return Node::Local(s);
        }
        if let Some(s) = self.layer_var(name) {
            return Node::LayerVar(s);
        }
        let segs = vec![name.to_string()];
        self.item_value(&segs, line)
    }

    /// A path naming an item (or item + trailing fields) in value position.
    fn item_value(&mut self, segs: &[String], line: u32) -> Node {
        match self.prog.lookup(&self.ns, segs) {
            Some((r, n)) => {
                let rest = &segs[n..];
                let base = match r {
                    ItemRef::Const(id) => Node::Const(id),
                    ItemRef::Fn(id) => {
                        if rest.is_empty() {
                            return Node::FnRef(id);
                        }
                        return self.err(line, format!("field access on function {}", segs.join(".")));
                    }
                    ItemRef::Native(id) => Node::Call(Callee::Native(id, vec![]), vec![], line),
                    ItemRef::Enum(en) => {
                        if rest.len() >= 1 {
                            let vs = intern(&rest[0]);
                            let ed = &self.prog.enums[en as usize];
                            match ed.var_idx.get(&vs) {
                                Some(&vi) => {
                                    let node = if ed.variants[vi].fields.is_empty() {
                                        Node::Lit(Value::Tag(en, vi as u32))
                                    } else {
                                        Node::VariantLit(en, vi as u32, vec![])
                                    };
                                    return self.fields_on(node, &rest[1..]);
                                }
                                None => return self.err(line, format!("unknown variant {}", segs.join("."))),
                            }
                        }
                        return self.err(line, format!("enum type {} used as value", segs.join(".")));
                    }
                    ItemRef::Service(_) | ItemRef::Layer(_) | ItemRef::Struct(_) => {
                        return self.err(line, format!("type {} used as value", segs.join(".")));
                    }
                };
                self.fields_on(base, rest)
            }
            None => self.err(line, format!("unresolved name {}", segs.join("."))),
        }
    }

    fn fields_on(&mut self, mut node: Node, rest: &[String]) -> Node {
        for f in rest {
            node = Node::Field(Box::new(node), intern(f), Cell::new((u32::MAX, 0)));
        }
        node
    }

    fn field(&mut self, whole: &Expr, base: &Expr, name: &str, line: u32) -> Node {
        if let Some(p) = expr_path(whole) {
            if !self.is_value_name(&p[0]) {
                return self.item_value(&p, line);
            }
        }
        let b = self.expr(base);
        Node::Field(Box::new(b), intern(name), Cell::new((u32::MAX, 0)))
    }

    fn call(&mut self, callee: &Expr, args: &[ast::Arg], line: u32) -> Node {
        let mut targs: Vec<RType> = vec![];
        let mut ce = callee;
        if let ExprKind::Generic(inner, ts) = &callee.kind {
            targs = ts.iter().map(|t| self.prog.resolve_type(&self.ns, t)).collect();
            ce = inner;
        }
        match &ce.kind {
            ExprKind::DotVariant(name) => {
                let fs: Vec<(Option<Sym>, Node)> = args.iter().map(|a| (None, self.expr(&a.expr))).collect();
                return self.dot_variant(name, fs);
            }
            ExprKind::Ident(n) if n == "recur" && self.loop_state.last() == Some(&true) && !self.is_value_name(n) => {
                return Node::Recur(args.iter().map(|a| self.expr(&a.expr)).collect());
            }
            _ => {}
        }
        if let Some(path) = expr_path(ce) {
            if self.is_value_name(&path[0]) {
                if path.len() == 1 {
                    // calling a closure held in a local
                    let f = self.expr(ce);
                    let a = self.args(args);
                    return Node::Call(Callee::Value(Box::new(f)), a, line);
                }
                // method call on a value
                if let ExprKind::Field(recv, m) = &ce.kind {
                    let place = self.place(recv);
                    let a = self.args(args);
                    return Node::Method(Box::new(place), intern(m), a, line, Cell::new((u32::MAX, 0)));
                }
            }
            match self.prog.lookup(&self.ns, &path) {
                Some((r, n)) => {
                    let rest = &path[n..];
                    match (r, rest.len()) {
                        (ItemRef::Fn(id), 0) => {
                            let target = &self.prog.fns[id as usize];
                            let params = &target.decl.params;
                            if params.len() != args.len() && !params.iter().any(|p| p.mode == Mode::Variadic) {
                                let noun = if params.len() == 1 { "argument" } else { "arguments" };
                                return self.err(line, format!("{} expects {} {noun}, got {}", target.name, params.len(), args.len()));
                            }
                            let a = self.args(args);
                            return Node::Call(Callee::Fn(id), a, line);
                        }
                        (ItemRef::Native(id), 0) => {
                            let a = self.args(args);
                            return Node::Call(Callee::Native(id, targs), a, line);
                        }
                        (ItemRef::Service(sid), 1) => {
                            let a = self.args(args);
                            return Node::Call(Callee::Service(sid, intern(&rest[0])), a, line);
                        }
                        (ItemRef::Enum(en), 1) => {
                            let ed = &self.prog.enums[en as usize];
                            if let Some(&vi) = ed.var_idx.get(&intern(&rest[0])) {
                                let fs: Vec<(usize, Node)> = args.iter().enumerate().map(|(i, a)| (i, self.expr(&a.expr))).collect();
                                return Node::VariantLit(en, vi as u32, fs);
                            }
                            return self.err(line, format!("unknown variant {}", path.join(".")));
                        }
                        (ItemRef::Struct(sid), 0) => {
                            let a = self.args(args);
                            return Node::Call(Callee::Struct(sid), a, line);
                        }
                        (ItemRef::Struct(sid), 1) => {
                            // Type.method not declared: try builtin std method names like Vec.new on std types
                            let sname = &self.prog.structs[sid as usize].name;
                            return self.err(line, format!("unknown function {}.{}", sname, rest[0]));
                        }
                        (ItemRef::Const(_), _) | (ItemRef::Enum(_), _) if rest.len() >= 1 => {
                            // method call on a constant value
                            if let ExprKind::Field(recv, m) = &ce.kind {
                                let place = self.place(recv);
                                let a = self.args(args);
                                return Node::Method(Box::new(place), intern(m), a, line, Cell::new((u32::MAX, 0)));
                            }
                        }
                        _ => {}
                    }
                    if let ExprKind::Field(recv, m) = &ce.kind {
                        if n < path.len() {
                            let place = self.place(recv);
                            let a = self.args(args);
                            return Node::Method(Box::new(place), intern(m), a, line, Cell::new((u32::MAX, 0)));
                        }
                    }
                    return self.err(line, format!("cannot call {}", path.join(".")));
                }
                None => {
                    return self.err(line, format!("unresolved function {}", path.join(".")));
                }
            }
        }
        // method call on arbitrary expression
        if let ExprKind::Field(recv, m) = &ce.kind {
            let place = self.place(recv);
            let a = self.args(args);
            return Node::Method(Box::new(place), intern(m), a, line, Cell::new((u32::MAX, 0)));
        }
        let f = self.expr(ce);
        let a = self.args(args);
        Node::Call(Callee::Value(Box::new(f)), a, line)
    }

    fn struct_lit(&mut self, path: &Expr, fields: &[(String, Expr)], base: &Option<Box<Expr>>, line: u32) -> Node {
        let mut pe = path;
        if let ExprKind::Generic(inner, _) = &path.kind {
            pe = inner;
        }
        let segs = match expr_path(pe) {
            Some(s) => s,
            None => return self.err(line, "bad struct literal path"),
        };
        match self.prog.lookup(&self.ns, &segs) {
            Some((ItemRef::Struct(sid), n)) if n == segs.len() => {
                let sd = &self.prog.structs[sid as usize];
                if sd.ast.fields.iter().any(|f| f.is_priv) {
                    if let Some(pkg) = self.prog.file_package.get(&*self.file) {
                        if *pkg != sd.package {
                            let sname = sd.name.clone();
                            return self.err(
                                line,
                                format!("priv struct literal: {} has private fields, so only package {} can build it", sname, sd.package),
                            );
                        }
                    }
                }
                let mut fs = vec![];
                for (fname, fe) in fields {
                    match sd.field_idx.get(&intern(fname)) {
                        Some(&i) => {
                            let node = self.expr(fe);
                            fs.push((i, node));
                        }
                        None => {
                            let sname = sd.name.clone();
                            return self.err(line, format!("struct {} has no field {}", sname, fname));
                        }
                    }
                }
                let b = base.as_ref().map(|x| Box::new(self.expr(x)));
                Node::StructLit(sid, fs, b)
            }
            Some((ItemRef::Enum(en), n)) if n + 1 == segs.len() => {
                let ed = &self.prog.enums[en as usize];
                let vs = intern(&segs[n]);
                let vi = match ed.var_idx.get(&vs) {
                    Some(&v) => v,
                    None => return self.err(line, format!("unknown variant {}", segs.join("."))),
                };
                let vd = &ed.variants[vi];
                let mut fs = vec![];
                for (fname, fe) in fields {
                    match vd.field_idx.get(&intern(fname)) {
                        Some(&i) => {
                            let node = self.expr(fe);
                            fs.push((i, node));
                        }
                        None => return self.err(line, format!("variant {} has no field {}", segs.join("."), fname)),
                    }
                }
                Node::VariantLit(en, vi as u32, fs)
            }
            _ => self.err(line, format!("unknown struct {}", segs.join("."))),
        }
    }

    fn provide_item(&mut self, e: &Expr) -> ProvideItem {
        if let ExprKind::Assign(_, lhs, rhs) = &e.kind {
            let svc = expr_path(lhs).and_then(|p| match self.prog.lookup(&self.ns, &p) {
                Some((ItemRef::Service(s), n)) if n == p.len() => Some(s),
                _ => None,
            });
            let inner = self.provide_item(rhs);
            return match svc {
                Some(s) => ProvideItem::Bind(s, Box::new(inner)),
                None => inner,
            };
        }
        let (pe, args): (&Expr, Vec<Node>) = match &e.kind {
            ExprKind::Call(c, args) => (c.as_ref(), args.iter().map(|a| self.expr(&a.expr)).collect()),
            _ => (e, vec![]),
        };
        let path = match expr_path(pe) {
            Some(p) => p,
            None => return ProvideItem::Value(self.expr(e)),
        };
        if self.is_value_name(&path[0]) {
            return ProvideItem::Value(self.expr(e));
        }
        let mut found = self.prog.lookup(&self.ns, &path);
        if found.is_none() && path.len() == 1 {
            // a bare core service name (`provide { Arena }`), as in `needs`
            for space in ["sys", "mem", "tasks", "os"] {
                let full = vec!["std".to_string(), space.to_string(), path[0].clone()];
                if let Some((ItemRef::Service(s), 3)) = self.prog.lookup(&[], &full) {
                    found = Some((ItemRef::Service(s), 1));
                    break;
                }
            }
        }
        match found {
            Some((ItemRef::Layer(l), n)) if n == path.len() => ProvideItem::Layer(l, args),
            Some((ItemRef::Service(s), n)) if n == path.len() => ProvideItem::Service(s),
            _ => {
                let msg = format!("{}:{}: unknown layer {}", self.file, e.line, path.join("."));
                self.errors.push(msg.clone());
                ProvideItem::Unknown(Rc::from(msg.as_str()))
            }
        }
    }

    fn arms(&mut self, arms: &[ast::MatchArm]) -> Vec<Arm> {
        arms.iter()
            .map(|a| {
                self.push_scope();
                let pat = self.pattern(&a.pat);
                let guard = a.guard.as_ref().map(|g| self.expr(g));
                let body = self.expr(&a.body);
                self.pop_scope();
                Arm { pat, guard, body }
            })
            .collect()
    }

    // ---------------- patterns ----------------

    fn payload(&mut self, p: &PatPayload) -> Vec<(FieldSel, Pat)> {
        match p {
            PatPayload::None => vec![],
            PatPayload::Tuple(ps) => ps.iter().enumerate().map(|(i, p)| (FieldSel::Pos(i), self.pattern(p))).collect(),
            PatPayload::Struct(fs, _) => fs.iter().map(|(n, p)| (FieldSel::Named(intern(n)), self.pattern(p))).collect(),
        }
    }

    pub fn pattern(&mut self, p: &ast::Pat) -> Pat {
        match p {
            ast::Pat::Wild | ast::Pat::Rest => Pat::Wild,
            ast::Pat::Bind(n) | ast::Pat::BindMode(n, _) => {
                if n == "_" {
                    return Pat::Wild;
                }
                Pat::Bind(self.declare(n))
            }
            ast::Pat::Lit(e) => match self.expr(e) {
                Node::Lit(v) => Pat::Lit(v),
                other => Pat::Eq(Box::new(other)),
            },
            ast::Pat::Range(lo, hi, incl) => {
                let l = lo.as_ref().and_then(|e| match self.expr(e) {
                    Node::Lit(v) => Some(v),
                    _ => None,
                });
                let h = hi.as_ref().and_then(|e| match self.expr(e) {
                    Node::Lit(v) => Some(v),
                    _ => None,
                });
                Pat::Range(l, h, *incl)
            }
            ast::Pat::Tuple(ps) => Pat::Tuple(ps.iter().map(|p| self.pattern(p)).collect()),
            ast::Pat::Slice(ps) => Pat::Tuple(ps.iter().map(|p| self.pattern(p)).collect()),
            ast::Pat::Or(ps) => {
                // all alternatives bind the same names to the same slots
                let mark = self.scopes.last().map(|s| s.len()).unwrap_or(0);
                let mut out = vec![];
                let mut first_binds: Vec<(String, u32)> = vec![];
                for (i, p) in ps.iter().enumerate() {
                    if i == 0 {
                        out.push(self.pattern(p));
                        first_binds = self.scopes.last().unwrap()[mark..].to_vec();
                    } else {
                        self.or_binds = Some(first_binds.clone());
                        out.push(self.pattern(p));
                        self.or_binds = None;
                        self.scopes.last_mut().unwrap().truncate(mark);
                        self.scopes.last_mut().unwrap().extend(first_binds.iter().cloned());
                    }
                }
                Pat::Or(out)
            }
            ast::Pat::Variant { path, dot, payload } => {
                if *dot {
                    let name = path[0].as_str();
                    let fields = self.payload(payload);
                    return match name {
                        "Some" => Pat::Variant { en: OPTION_ID, var: 0, fields: fix_pos(fields, "value") },
                        "None" => Pat::Variant { en: OPTION_ID, var: 1, fields },
                        "Ok" => Pat::Variant { en: RESULT_ID, var: 0, fields: fix_pos(fields, "value") },
                        "Err" => Pat::Variant { en: RESULT_ID, var: 1, fields: fix_pos(fields, "error") },
                        _ => Pat::DotVariant { name: intern(name), fields },
                    };
                }
                match self.prog.lookup(&self.ns, path) {
                    Some((ItemRef::Enum(en), n)) if n + 1 == path.len() => {
                        let vs = intern(&path[n]);
                        match self.prog.enums[en as usize].var_idx.get(&vs) {
                            Some(&vi) => {
                                let fields = self.payload(payload);
                                Pat::Variant { en, var: vi as u32, fields }
                            }
                            None => {
                                let _ = self.err(0, format!("unknown variant in pattern {}", path.join(".")));
                                Pat::Wild
                            }
                        }
                    }
                    Some((ItemRef::Struct(sid), n)) if n == path.len() => {
                        let fields = self.payload(payload);
                        Pat::Struct { id: sid, fields }
                    }
                    Some((ItemRef::Const(c), n)) if n == path.len() => Pat::Eq(Box::new(Node::Const(c))),
                    Some((ItemRef::Native(_), n)) if n == path.len() => {
                        let node = self.item_value(path, 0);
                        Pat::Eq(Box::new(node))
                    }
                    _ => {
                        if path.len() == 1 && matches!(payload, PatPayload::None) {
                            // capitalized binding
                            return Pat::Bind(self.declare(&path[0]));
                        }
                        let _ = self.err(0, format!("unresolved pattern {}", path.join(".")));
                        Pat::Wild
                    }
                }
            }
        }
    }
}

fn fix_pos(fields: Vec<(FieldSel, Pat)>, name: &str) -> Vec<(FieldSel, Pat)> {
    fields
        .into_iter()
        .map(|(s, p)| match s {
            FieldSel::Pos(0) => (FieldSel::Named(intern(name)), p),
            other => (other, p),
        })
        .collect()
}

fn is_optionish(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::DotVariant(n) => n == "None" || n == "Some",
        ExprKind::Call(c, _) => matches!(&c.kind, ExprKind::DotVariant(n) if n == "Some"),
        ExprKind::DotStructLit(n, _) => n == "Some",
        ExprKind::Field(_, n) => n == "None",
        _ => false,
    }
}

pub fn layer_var_names(prog: &Program, lid: u32) -> Vec<(String, u32)> {
    // Recompute the slot numbering used by compile_layer_init: params first, then let bindings in order.
    let l = &prog.layers[lid as usize];
    let mut out = vec![];
    let mut slot = 0u32;
    if let Some(ps) = &l.decl.params {
        for p in ps {
            out.push((p.name.clone(), slot));
            slot += 1;
        }
    }
    if let ast::LayerBody::Impl { lets, .. } = &l.decl.body {
        for st in lets {
            if let Stmt::Let { pat, .. } = st {
                if let ast::Pat::Bind(n) | ast::Pat::BindMode(n, _) = pat {
                    out.push((n.clone(), slot));
                    slot += 1;
                } else {
                    // complex patterns in layer lets are not supported for naming
                    slot += count_binds(pat);
                }
            }
        }
    }
    out
}

fn count_binds(p: &ast::Pat) -> u32 {
    match p {
        ast::Pat::Bind(_) | ast::Pat::BindMode(..) => 1,
        ast::Pat::Tuple(ps) | ast::Pat::Slice(ps) => ps.iter().map(count_binds).sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(src: &str) -> Vec<String> {
        let mut p = Program::new();
        p.load_source("main.blood", src.as_bytes(), "demo");
        p.finish();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        Compiler::compile_fn(&p, p.fn_by_name("demo.main").unwrap()).1
    }

    #[test]
    fn direct_calls_check_arity_at_the_call_site() {
        let errors = compile(
            r#"namespace demo
fn mark(n: u64, show: bool) -> str { if show { "$n" } else { "hidden" } }
fn main() {
    let text = "value ${mark(2u64)}"
    demo.mark(2, true, false)
}"#,
        );
        assert_eq!(errors, ["main.blood:4: demo.mark expects 2 arguments, got 1", "main.blood:5: demo.mark expects 2 arguments, got 3",]);
    }

    #[test]
    fn direct_call_check_respects_local_shadowing_and_variadics() {
        let errors = compile(
            r#"namespace demo
fn mark(n: u64, show: bool) -> u64 { n }
fn sink(n: i32, ...values: i32) {}
fn main() {
    mark(1, true)
    let mark = |x: i32| -> i32 { x + 1 }
    sink(mark(1))
    sink(1, 2, 3)
}"#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
}
