// Tree-walking interpreter over the IR.
use crate::ast::Mode;
use crate::compile::Compiler;
use crate::ir::*;
use crate::program::*;
use crate::shared::Rc;
use crate::shared::{Cell, RefCell};
use crate::value::*;
use std::cmp::Ordering;

pub enum Ctrl {
    Return(Value),
    Break(Value),
    Continue,
    Fail(Value),
    Recur(Vec<Value>),
    Trap(String),
    Exit(i32),
}

pub type R<T> = Result<T, Ctrl>;

pub fn trap<T>(msg: impl Into<String>) -> R<T> {
    Err(Ctrl::Trap(msg.into()))
}

pub struct LayerInst {
    pub def: u32,
    pub vars: RefCell<Vec<Value>>,
    pub handlers: RefCell<Handlers>,
    pub defers: RefCell<Vec<NodePtr>>,
}

/// A compiled function of the program. The program outlives the interpreters that run it (each
/// holds it) and a compiled function is never replaced, so this borrows it without counting.
#[derive(Clone, Copy)]
pub struct CompiledRef(*const CompiledFn);

impl std::ops::Deref for CompiledRef {
    type Target = CompiledFn;
    fn deref(&self) -> &CompiledFn {
        // SAFETY: see above
        unsafe { &*self.0 }
    }
}

/// A node of the program, which outlives every interpreter and task that runs it.
#[derive(Clone, Copy)]
pub struct NodePtr(pub *const Node);
// SAFETY: compiled nodes are immutable, apart from atomic inline caches
unsafe impl Send for NodePtr {}
unsafe impl Sync for NodePtr {}

impl std::fmt::Debug for LayerInst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<layer {}>", self.def)
    }
}

#[derive(Clone)]
pub enum Handler {
    User(Rc<LayerInst>),
    Extern(u32),
    Native(u32), // std layer id
}

pub struct HNode {
    pub svc: u32,
    pub h: Handler,
    pub parent: Handlers,
}

pub type Handlers = Option<Rc<HNode>>;

/// Set every 50 ms when BLOOD_PROF is on; the next call prints the Blood call stack.
pub static PROF_TICK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn start_profiler() {
    if std::env::var_os("BLOOD_PROF").is_some() {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(50));
                PROF_TICK.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }
}

type Component = Vec<Rc<ParamSlot>>;

pub struct ParamBinding {
    state: Rc<ParamSlot>,
    component: RefCell<Option<Rc<Component>>>,
}

struct ParamSlot {
    slot: u32,
    owner: std::sync::Weak<()>,
    value: RefCell<SavedParam>,
    binding: RefCell<std::sync::Weak<ParamBinding>>,
    component: RefCell<std::sync::Weak<Component>>,
}

impl ParamSlot {
    fn bind(self: &Rc<Self>) -> Rc<ParamBinding> {
        let mut current = self.binding.borrow_mut();
        if let Some(binding) = current.upgrade() {
            return binding;
        }
        let binding = Rc::new(ParamBinding { state: self.clone(), component: RefCell::new(self.component.borrow().upgrade()) });
        *current = Rc::downgrade(&binding);
        binding
    }

    fn live_binding(self: &Rc<Self>) -> Option<Rc<ParamBinding>> {
        let binding = self.binding.borrow().upgrade();
        binding.or_else(|| {
            let _component = self.component.borrow().upgrade()?;
            Some(self.bind())
        })
    }
}

#[derive(Clone)]
enum SavedParam {
    Plain(Value),
    Recursive { template: Rc<ClosureVal>, index: usize },
    Mutual { template: Rc<ClosureVal>, links: Vec<(usize, std::sync::Weak<ParamSlot>)> },
}

impl SavedParam {
    fn captures(&self) -> &[Rc<ParamBinding>] {
        match self {
            Self::Plain(Value::Closure(c)) | Self::Recursive { template: c, .. } | Self::Mutual { template: c, .. } => &c.params,
            _ => &[],
        }
    }

    fn save(value: Value, binding: &Rc<ParamBinding>) -> Self {
        let Value::Closure(mut callback) = value else { return Self::Plain(value) };
        if binding.state.owner.strong_count() == 0 {
            let group = binding.component.borrow().clone();
            if let Some(group) = group {
                return Self::mutual(callback, &group);
            }
        }
        if let Some(index) = callback.params.iter().position(|p| Rc::ptr_eq(p, binding)) {
            Rc::make_mut(&mut callback).params.remove(index);
            Self::Recursive { template: callback, index }
        } else {
            Self::Plain(Value::Closure(callback))
        }
    }

    fn mutual(mut template: Rc<ClosureVal>, component: &Rc<Component>) -> Self {
        let params = &mut Rc::make_mut(&mut template).params;
        let mut links = Vec::new();
        for index in (0..params.len()).rev() {
            if params[index].component.borrow().as_ref().is_some_and(|group| Rc::ptr_eq(group, component)) {
                let p = params.remove(index);
                links.push((index, Rc::downgrade(&p.state)));
            }
        }
        Self::Mutual { template, links }
    }

    fn restore(self, binding: &Rc<ParamBinding>) -> Value {
        match self {
            Self::Plain(value) => value,
            Self::Recursive { mut template, index } => {
                Rc::make_mut(&mut template).params.insert(index, binding.clone());
                Value::Closure(template)
            }
            Self::Mutual { mut template, links } => {
                let params = &mut Rc::make_mut(&mut template).params;
                for (index, link) in links.into_iter().rev() {
                    params.insert(index, link.upgrade().expect("component owns its callback slots").bind());
                }
                Value::Closure(template)
            }
        }
    }

    fn exchange(&mut self, slot: &mut Value, binding: &Rc<ParamBinding>) {
        let saved = Self::save(std::mem::take(slot), binding);
        *slot = std::mem::replace(self, saved).restore(binding);
    }
}

impl ParamBinding {
    fn new(slot: u32, value: Value, owner: &Rc<()>) -> Rc<Self> {
        Rc::new(ParamSlot {
            slot,
            owner: Rc::downgrade(owner),
            value: RefCell::new(SavedParam::Plain(value)),
            binding: RefCell::default(),
            component: RefCell::default(),
        })
        .bind()
    }

    fn key(&self) -> usize {
        Rc::as_ptr(&self.state).addr()
    }

    fn snapshot(self: &Rc<Self>) -> SavedParam {
        let saved = self.state.value.borrow();
        match &*saved {
            SavedParam::Mutual { .. } if self.state.owner.strong_count() != 0 => SavedParam::save(saved.clone().restore(self), self),
            _ => saved.clone(),
        }
    }

    fn regroup(members: &[Rc<Self>], component: Option<Rc<Component>>) {
        for p in members {
            *p.state.component.borrow_mut() = component.as_ref().map(Rc::downgrade).unwrap_or_default();
            *p.component.borrow_mut() = component.clone();
        }
        for p in members {
            let mut saved = p.state.value.borrow_mut();
            let current = std::mem::replace(&mut *saved, SavedParam::Plain(Value::Unit));
            let value = current.restore(p);
            *saved = match (&component, value) {
                (Some(group), Value::Closure(c)) => SavedParam::mutual(c, group),
                (_, value) => SavedParam::save(value, p),
            };
        }
    }

    fn exchange(self: &Rc<Self>, slot: &mut Value, saved: &SavedParams) {
        let saving = matches!(slot, Value::Closure(_));
        self.state.value.borrow_mut().exchange(slot, self);
        let group = self.component.borrow().clone();
        if let Some(group) = group {
            let members: Vec<_> = group.iter().map(ParamSlot::bind).collect();
            Self::regroup(&members, None);
            for p in &members {
                if p.component.borrow().is_none() {
                    p.close_cycle(saved);
                }
            }
        } else if saving {
            self.close_cycle(saved);
        }
    }

    fn has_edges(&self) -> bool {
        self.component.borrow().is_some() || !self.state.value.borrow().captures().is_empty()
    }

    fn close_cycle(self: &Rc<Self>, saved: &SavedParams) {
        if !self.state.value.borrow().captures().iter().any(|p| p.has_edges()) {
            return;
        }
        let mut incoming = std::collections::HashMap::<usize, Vec<Rc<Self>>>::new();
        let mut pending = vec![self.clone()];
        while let Some(p) = pending.pop() {
            let mut visit = |next: &Rc<Self>| {
                if !matches!(saved.get(&next.key()), Some((_, None))) {
                    return;
                }
                let parents = incoming.entry(next.key()).or_default();
                if parents.is_empty() && !Rc::ptr_eq(self, next) {
                    pending.push(next.clone());
                }
                parents.push(p.clone());
            };
            let value = p.state.value.borrow();
            for next in value.captures() {
                visit(next);
            }
            if let SavedParam::Mutual { links, .. } = &*value {
                for (_, link) in links {
                    visit(&link.upgrade().expect("component owns its callback slots").bind());
                }
            }
        }
        if !incoming.contains_key(&self.key()) {
            return;
        }
        let mut members = Vec::new();
        pending.push(self.clone());
        while let Some(p) = pending.pop() {
            if let Some(parents) = incoming.remove(&p.key()) {
                pending.extend(parents);
                members.push(p);
            }
        }
        let component = Rc::new(members.iter().map(|p| p.state.clone()).collect::<Component>());
        Self::regroup(&members, Some(component));
    }
}

type SavedParams = std::collections::HashMap<usize, (std::sync::Weak<ParamSlot>, Option<SavedParam>)>;

#[derive(Default)]
struct ClosureParams {
    owner: Rc<()>,
    active: Vec<(usize, Vec<Rc<ParamBinding>>)>,
    saved: Vec<SavedParams>,
}

impl ClosureParams {
    fn fork(&self) -> Self {
        let mut child = Self { active: self.active.clone(), saved: self.saved.clone(), ..Self::default() };
        for frame in &mut child.saved {
            frame.retain(|_, (key, value)| {
                let Some(binding) = key.upgrade().and_then(|slot| slot.live_binding()) else { return false };
                value.get_or_insert_with(|| binding.snapshot());
                true
            });
        }
        child
    }

    fn current(&self, frame: usize) -> &[Rc<ParamBinding>] {
        self.active.iter().rev().find(|(f, _)| *f == frame).map_or(&[], |(_, scope)| scope)
    }

    fn capture(&self, frame: usize, slots: &[u32]) -> Vec<Rc<ParamBinding>> {
        self.current(frame).iter().filter(|b| slots.contains(&b.state.slot)).cloned().collect()
    }

    fn snapshot(&mut self, index: usize, p: &Rc<ParamBinding>, imported: bool) -> &mut Option<SavedParam> {
        if self.saved.len() <= index {
            self.saved.resize_with(index + 1, SavedParams::new);
        }
        let saved = &mut self.saved[index];
        if saved.len() == saved.capacity() && !saved.contains_key(&p.key()) {
            saved.retain(|_, (key, _)| key.strong_count() != 0);
        }
        let (_, value) = saved.entry(p.key()).or_insert_with(|| (Rc::downgrade(&p.state), imported.then(|| p.snapshot())));
        value
    }

    fn exchange(&mut self, index: usize, frame: &mut [Value], scope: &[Rc<ParamBinding>]) {
        for p in scope {
            let local = self.snapshot(index, p, true);
            let slot = &mut frame[p.state.slot as usize];
            if let Some(copy) = local {
                copy.exchange(slot, p);
            } else {
                p.exchange(slot, &self.saved[index]);
            }
        }
    }

    fn enter(&mut self, frame: &mut [Value], cv: &ClosureVal, args: &mut Vec<Value>) -> R<()> {
        let index = cv.fn_id as usize;
        if cv.def.params.last().is_some_and(|p| p.0 as usize >= frame.len())
            || cv.params.iter().any(|b| b.state.slot as usize >= frame.len())
        {
            return trap("closure called after its frame ended");
        }
        self.exchange(index, frame, &self.current(index).to_vec());
        let mut active = cv.params.clone();
        for &slot in &cv.def.captured {
            let binding = ParamBinding::new(slot, Value::Unit, &self.owner);
            self.snapshot(index, &binding, false);
            active.push(binding);
        }
        self.exchange(index, frame, &active);
        args.resize(cv.def.params.len(), Value::Unit);
        for (arg, (slot, ..)) in args.iter_mut().zip(&cv.def.params) {
            std::mem::swap(&mut frame[*slot as usize], arg);
        }
        self.active.push((index, active));
        Ok(())
    }

    fn leave(&mut self, frame: &mut [Value], cv: &ClosureVal, args: &mut [Value]) {
        let (index, active) = self.active.pop().unwrap();
        for (arg, (slot, ..)) in args.iter_mut().zip(&cv.def.params) {
            std::mem::swap(&mut frame[*slot as usize], arg);
        }
        for &slot in &cv.def.captured {
            let offset = (slot - cv.def.params[0].0) as usize;
            frame[slot as usize] = args[offset].clone();
        }
        self.exchange(index, frame, &active);
        self.exchange(index, frame, &self.current(index).to_vec());
    }
}

pub struct Interp {
    /// The `mut` parameters' values when a call failed: passed by reference, their changes stay.
    pub err_finals: Option<Vec<Value>>,
    pub prog: Rc<Program>,
    pub frames: Vec<Vec<Value>>,
    /// Emptied frames kept for reuse, to save an allocation per call.
    pub spare_frames: Vec<Vec<Value>>,
    pub cur: usize,
    pub cur_layer: Option<Rc<LayerInst>>,
    pub handlers: Handlers,
    pub args: Vec<String>,
    pub method_cache: crate::value::FastMap<(u32, u32, Sym), MethodTarget>,
    pub depth: u32,
    pub ffi: crate::ffi::Ffi,
    pub self_path: String,
    pub hot: std::collections::HashMap<u64, Value>,
    pub hot_next: u64,
    pub wrap: bool,
    pub scope_tasks: Vec<Vec<Value>>,
    pub stack: Vec<u32>,
    closure_params: ClosureParams,
}

thread_local! {
    static TRACE_CALLS: bool = std::env::var_os("BLOOD_TRACE_CALLS").is_some();
}

#[derive(Clone, Copy)]
pub enum MethodTarget {
    Fn(u32),
    Native(u32),
    Builtin,
}

const KEY_STRUCT: u32 = 1;
const KEY_ENUM: u32 = 2;

impl Interp {
    pub fn new(prog: Rc<Program>) -> Interp {
        Interp {
            prog,
            frames: vec![vec![]],
            spare_frames: Vec::new(),
            cur: 0,
            cur_layer: None,
            handlers: None,
            args: vec![],
            method_cache: Default::default(),
            err_finals: None,
            depth: 0,
            ffi: crate::ffi::Ffi::new(),
            self_path: String::new(),
            hot: Default::default(),
            hot_next: 1,
            wrap: false,
            scope_tasks: vec![],
            stack: vec![],
            closure_params: ClosureParams::default(),
        }
    }

    /// The Blood functions being run, innermost last.
    pub fn stack_text(&self) -> String {
        self.stack.iter().rev().take(25).map(|f| format!("  at {}", self.prog.fns[*f as usize].name)).collect::<Vec<_>>().join("\n")
    }

    /// For BLOOD_TRACE_WAIT: report a wait that has gone on too long, once.
    pub fn trace_wait(&self, what: &str, since: std::time::Instant, told: &mut bool) {
        if !*told && since.elapsed().as_secs() >= 5 && std::env::var_os("BLOOD_TRACE_WAIT").is_some() {
            *told = true;
            eprintln!("[{:?}] blocked in {} for 5s\n{}", std::thread::current().id(), what, self.stack_text());
        }
    }

    /// An interpreter for a forked task: it sees copies of every frame, so closures keep working.
    pub fn fork_child(&self) -> Interp {
        Interp {
            prog: self.prog.clone(),
            frames: self.frames.clone(),
            spare_frames: Vec::new(),
            cur: self.cur,
            cur_layer: self.cur_layer.clone(),
            handlers: self.handlers.clone(),
            args: self.args.clone(),
            method_cache: Default::default(),
            err_finals: None,
            depth: self.depth,
            ffi: self.ffi.clone(),
            self_path: self.self_path.clone(),
            hot: self.hot.clone(),
            hot_next: self.hot_next,
            wrap: self.wrap,
            scope_tasks: vec![],
            stack: self.stack.clone(),
            closure_params: self.closure_params.fork(),
        }
    }

    fn spawn_task(&mut self, body: &Node) -> R<Value> {
        let cell = Rc::new(RefCell::new(NativeObj::Other("running".into(), Value::Unit)));
        let task = Value::Native(cell.clone());
        let child = self.fork_child();
        // the body node lives in the program, which the child keeps alive
        let body_ptr = body as *const Node;
        let payload = (child, cell, NodePtr(body_ptr));
        crate::gil::TASKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let spawned = std::thread::Builder::new().stack_size(256 << 20).spawn(move || {
            let p = payload;
            let (mut child, cell, body_ptr) = p;
            let body: &Node = unsafe { &*body_ptr.0 };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| child.eval(body)));
            let out = match r {
                Ok(Ok(v)) | Ok(Err(Ctrl::Return(v))) => Ok(v),
                Ok(Err(Ctrl::Fail(e))) => Err(e),
                Ok(Err(Ctrl::Exit(c))) => {
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    std::process::exit(c);
                }
                Ok(Err(Ctrl::Trap(m))) => {
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    eprintln!("blood: trap in task: {}", m);
                    Err(Value::string(format!("\u{0}TRAP:{}", m)))
                }
                Ok(Err(_)) => Err(Value::string("\u{0}TRAP:loop control escaped a task".to_string())),
                Err(_) => Err(Value::string("\u{0}TRAP:panic in task".to_string())),
            };
            drop(child);
            *cell.borrow_mut() = NativeObj::Task(Some(out));
            drop(cell);
            crate::gil::TASKS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            crate::gil::notify();
        });
        if spawned.is_err() {
            crate::gil::TASKS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return trap("cannot start a task thread");
        }
        if let Some(top) = self.scope_tasks.last_mut() {
            top.push(task.clone());
        }
        Ok(task)
    }

    fn sync_view(&mut self, v: &crate::ir::ViewSync) -> R<()> {
        let f = self.cur;
        let cur = self.frames[f][v.view as usize].clone();
        let changed = match (&cur, &self.frames[f][v.snap as usize]) {
            (Value::Bytes(a), Value::Bytes(b)) | (Value::Str(a), Value::Str(b)) => !Rc::ptr_eq(a, b),
            (Value::List(a), Value::List(b)) => !Rc::ptr_eq(a, b),
            _ => false,
        };
        if !changed {
            return Ok(());
        }
        let off = self.frames[f][v.off as usize].as_int().unwrap_or(0) as usize;
        self.frames[f][v.snap as usize] = cur.clone();
        let r = self.modify_place(&v.place, |t| {
            match (t, &cur) {
                (Value::Bytes(d) | Value::Str(d), Value::Bytes(s) | Value::Str(s)) => {
                    let d = Rc::make_mut(d);
                    let n = s.len().min(d.len().saturating_sub(off));
                    d[off..off + n].copy_from_slice(&s[..n]);
                }
                (Value::List(d), Value::Bytes(s)) => {
                    let d = Rc::make_mut(d);
                    for k in 0..s.len().min(d.len().saturating_sub(off)) {
                        d[off + k] = Value::u8(s[k]);
                    }
                }
                (Value::List(d), Value::List(s)) => {
                    let d = Rc::make_mut(d);
                    for k in 0..s.len().min(d.len().saturating_sub(off)) {
                        d[off + k] = s[k].clone();
                    }
                }
                (Value::Bytes(d), Value::List(s)) => {
                    let d = Rc::make_mut(d);
                    for k in 0..s.len().min(d.len().saturating_sub(off)) {
                        d[off + k] = s[k].as_int().unwrap_or(0) as u8;
                    }
                }
                _ => {}
            }
            Ok(())
        });
        match r {
            Err(Ctrl::Trap(_)) => Ok(()),
            other => other,
        }
    }

    /// Wait until a task has finished.
    pub fn await_task(&mut self, cell: &Rc<RefCell<NativeObj>>) {
        let since = std::time::Instant::now();
        let mut told = false;
        loop {
            self.trace_wait("join", since, &mut told);
            if !matches!(&*cell.borrow(), NativeObj::Other(k, _) if k == "running") {
                return;
            }
            crate::gil::wait(None);
        }
    }

    // ---------------- compilation caches ----------------

    /// The program, borrowed without counting: the interpreter holds it for its whole life, so the
    /// reference stays valid while `self` is borrowed mutably.
    pub fn program(&self) -> &'static Program {
        // SAFETY: `self.prog` keeps the program alive as long as this interpreter, and callers use
        // the reference only within a method of it
        unsafe { &*Rc::as_ptr(&self.prog) }
    }

    pub fn compiled(&mut self, fid: u32) -> R<CompiledRef> {
        if let Some(c) = self.prog.fns[fid as usize].compiled.get() {
            return Ok(CompiledRef(&**c));
        }
        let (cf, errs) = Compiler::compile_fn(&self.prog, fid);
        if std::env::var("BLOOD_WARN").is_ok() {
            for e in &errs {
                eprintln!("warning: {}", e);
            }
        }
        // another task may have compiled it meanwhile: keep whichever was first
        let c = self.prog.fns[fid as usize].compiled.get_or_init(|| Box::new(cf));
        Ok(CompiledRef(&**c))
    }

    fn layer_init(&mut self, lid: u32) -> Rc<LayerInit> {
        if let Some(c) = self.prog.layers[lid as usize].init.borrow().as_ref() {
            return c.clone();
        }
        let (li, _errs) = Compiler::compile_layer_init(&self.prog, lid);
        let rc = Rc::new(li);
        *self.prog.layers[lid as usize].init.borrow_mut() = Some(rc.clone());
        rc
    }

    pub fn const_value(&mut self, id: u32) -> R<Value> {
        if let Some(v) = self.prog.consts[id as usize].value.get() {
            return Ok(v.clone());
        }
        let me = std::thread::current().id();
        if self.prog.consts[id as usize].evaluating.borrow().contains(&me) {
            return trap(format!("cyclic constant {}", self.prog.consts[id as usize].name));
        }
        self.prog.consts[id as usize].evaluating.borrow_mut().push(me);
        let prog = self.program();
        let c = &prog.consts[id as usize];
        let (node, nslots, _errs) = Compiler::compile_expr_standalone(&prog, &c.ns, &c.decl.value, &c.name);
        let rt = match &c.decl.ty {
            Some(t) => prog.resolve_type(&c.ns, t),
            None => RType::Any,
        };
        let v = self.with_frame(nslots as usize, |me| me.eval(&node)).and_then(|v| self.coerce(v, &rt));
        c.evaluating.borrow_mut().retain(|t| *t != me);
        let v = v?;
        // another task may have finished first: every task then sees that one value
        Ok(c.value.get_or_init(|| v).clone())
    }

    /// Evaluate a standalone compiled expression (a constant or an array length).
    pub fn eval_standalone(&mut self, node: &Node, nslots: u32) -> R<Value> {
        self.with_frame(nslots as usize, |me| me.eval(node))
    }

    fn with_frame<T>(&mut self, n: usize, f: impl FnOnce(&mut Interp) -> R<T>) -> R<T> {
        let frame = self.new_frame(n);
        self.frames.push(frame);
        let saved = self.cur;
        self.cur = self.frames.len() - 1;
        let r = f(self);
        self.cur = saved;
        let frame = self.pop_frame();
        self.free_frame(frame);
        r
    }

    /// A frame of `n` unit slots, reusing a spare one.
    fn new_frame(&mut self, n: usize) -> Vec<Value> {
        let mut f = self.spare_frames.pop().unwrap_or_default();
        f.resize(n, Value::Unit);
        f
    }

    pub fn pop_frame(&mut self) -> Vec<Value> {
        let values = self.frames.pop().unwrap();
        self.closure_params.saved.truncate(self.frames.len());
        values
    }

    fn free_frame(&mut self, mut f: Vec<Value>) {
        f.clear();
        if self.spare_frames.len() < 256 && f.capacity() <= 4096 {
            self.spare_frames.push(f);
        }
    }

    // ---------------- calls ----------------

    pub fn call_fn(&mut self, fid: u32, mut args: Vec<Value>) -> R<(Value, Vec<Value>)> {
        let cf = self.compiled(fid)?;
        if args.len() != cf.params.len() {
            // variadic or default args: pad/truncate
            if args.len() < cf.params.len() {
                args.resize(cf.params.len(), Value::Unit);
            }
        }
        let mut frame = self.new_frame((cf.nslots as usize).max(args.len()));
        let nparams = cf.params.len();
        for (i, a) in args.into_iter().enumerate() {
            if i < nparams {
                let (slot, _, ref ty) = cf.params[i];
                frame[slot as usize] = self.coerce(a, ty)?;
            }
        }
        self.depth += 1;
        if self.depth > 20000 {
            self.depth -= 1;
            return trap("stack overflow");
        }
        self.frames.push(frame);
        self.stack.push(fid);
        if PROF_TICK.load(std::sync::atomic::Ordering::Relaxed) {
            PROF_TICK.store(false, std::sync::atomic::Ordering::Relaxed);
            let names: Vec<&str> = self.stack.iter().rev().take(12).map(|f| self.prog.fns[*f as usize].name.as_str()).collect();
            eprintln!("[prof] {}", names.join(" < "));
        }
        if TRACE_CALLS.with(|t| *t) {
            eprintln!("[{:?}] {}> {}", std::thread::current().id(), self.stack.len(), cf.name);
        }
        let saved = self.cur;
        let saved_wrap = std::mem::replace(&mut self.wrap, cf.wrap);
        self.cur = self.frames.len() - 1;
        let mut res = Ok(Value::Unit);
        for r in &cf.requires {
            match self.eval(r) {
                Ok(Value::Bool(true)) => {}
                Ok(_) => {
                    res = trap(format!("precondition failed in {}", cf.name));
                    break;
                }
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        if res.is_ok() {
            res = match self.eval(&cf.body) {
                Ok(v) => Ok(v),
                Err(Ctrl::Return(v)) => Ok(v),
                Err(e) => Err(e),
            };
        }
        self.cur = saved;
        self.wrap = saved_wrap;
        let mut frame = self.pop_frame();
        self.stack.pop();
        self.depth -= 1;
        if let Err(Ctrl::Trap(m)) = &mut res {
            if m.matches("\n  in ").count() < 10 && m != "BYTES_INDEX" && m != "PSEUDO_FIELD" {
                m.push_str("\n  in ");
                m.push_str(&cf.name);
            }
        }
        // the frame is done with: move the parameters' final values out of it
        let has_mut = cf.params.iter().any(|p| p.1 == Mode::Mut);
        let finals =
            |frame: &mut Vec<Value>| -> Vec<Value> { cf.params.iter().map(|p| std::mem::take(&mut frame[p.0 as usize])).collect() };
        if res.is_err() && has_mut {
            self.err_finals = Some(finals(&mut frame));
        }
        let params: Vec<Value> = if has_mut && res.is_ok() { finals(&mut frame) } else { vec![] };
        self.free_frame(frame);
        let v = res?;
        let v = self.coerce(v, &cf.ret)?;
        Ok((v, params))
    }

    /// Call a layer function with the layer's context.
    fn call_layer_fn(&mut self, inst: &Rc<LayerInst>, fid: u32, args: Vec<Value>) -> R<(Value, Vec<Value>)> {
        let saved_l = self.cur_layer.replace(inst.clone());
        let hs = inst.handlers.borrow().clone();
        let saved_h = std::mem::replace(&mut self.handlers, hs);
        let r = self.call_fn(fid, args);
        self.cur_layer = saved_l;
        self.handlers = saved_h;
        r
    }

    pub fn call_closure(&mut self, cv: &Rc<ClosureVal>, args: Vec<Value>) -> R<(Value, Vec<Value>)> {
        let (result, params) = self.eval_closure(cv, args)?;
        Ok((result?, params))
    }

    fn eval_closure(&mut self, cv: &Rc<ClosureVal>, mut args: Vec<Value>) -> R<(R<Value>, Vec<Value>)> {
        let def = cv.def.clone();
        let fidx = cv.fn_id as usize;
        if fidx >= self.frames.len() {
            return trap("closure called after its frame ended");
        }
        for (arg, (_, _, ty)) in args.iter_mut().zip(&def.params) {
            *arg = self.coerce(std::mem::take(arg), ty)?;
        }
        self.closure_params.enter(&mut self.frames[fidx], cv, &mut args)?;
        let saved = self.cur;
        self.cur = fidx;
        let saved_l = std::mem::replace(&mut self.cur_layer, cv.layer.clone());
        let saved_h = std::mem::replace(&mut self.handlers, cv.handlers.clone());
        let r = match self.eval(&def.body) {
            Ok(v) => Ok(v),
            Err(Ctrl::Return(v)) => Ok(v),
            Err(e) => Err(e),
        };
        self.cur = saved;
        self.cur_layer = saved_l;
        self.handlers = saved_h;
        let result = r.and_then(|v| self.coerce(v, &def.ret));
        self.closure_params.leave(&mut self.frames[fidx], cv, &mut args);
        Ok((result, args))
    }

    /// Call any callable value (closure or function reference).
    pub fn call_value(&mut self, f: &Value, args: Vec<Value>) -> R<(Value, Vec<Value>)> {
        match f {
            Value::Closure(c) => {
                let c = c.clone();
                self.call_closure(&c, args)
            }
            _ => trap(format!("not callable: {}", f.kind_name())),
        }
    }

    pub fn call1(&mut self, f: &Value, args: Vec<Value>) -> R<Value> {
        Ok(self.call_value(f, args)?.0)
    }

    fn find_handler(&self, svc: u32) -> Option<Handler> {
        let mut n = self.handlers.clone();
        while let Some(node) = n {
            if node.svc == svc {
                let skip = match (&node.h, &self.cur_layer) {
                    (Handler::User(i), Some(c)) => Rc::ptr_eq(i, c),
                    _ => false,
                };
                if !skip {
                    return Some(node.h.clone());
                }
            }
            n = node.parent.clone();
        }
        None
    }

    pub fn call_service(&mut self, sid: u32, m: Sym, mut args: Vec<Value>, line: u32) -> R<(Value, Vec<Value>)> {
        let prog = self.program();
        let sd = &prog.services[sid as usize];
        match self.find_handler(sid) {
            Some(Handler::User(inst)) => {
                let ld = &prog.layers[inst.def as usize];
                match ld.fns.get(&m) {
                    Some(&fid) => return self.call_layer_fn(&inst, fid, args),
                    None => {
                        if !sd.is_std {
                            return trap(format!("layer {} has no {}", ld.name, sym_str(m)));
                        }
                    }
                }
            }
            Some(Handler::Extern(_)) | Some(Handler::Native(_)) | None => {}
        }
        if sd.is_std {
            let name = format!("{}.{}", sd.name, sym_str(m));
            if let Some(id) = prog.svc_natives.get(&name) {
                let v = crate::stdlib::call_native(self, *id, &mut args, &[])?;
                return Ok((v, args));
            }
            if let Some(ItemRef::Native(id)) = prog.items.get(&name) {
                let v = crate::stdlib::call_native(self, *id, &mut args, &[])?;
                return Ok((v, args));
            }
            if let Some(decl) = sd.methods.get(&m) {
                if let Some(sym) = &decl.symbol {
                    let decl = decl.clone();
                    let v = crate::ffi::call_extern(self, &sd.ns, &decl, sym, &mut args)?;
                    return Ok((v, args));
                }
            }
            return trap(format!("{}:{}: std service method {} not implemented", "?", line, name));
        }
        if sd.is_extern {
            let decl = match sd.methods.get(&m) {
                Some(d) => d.clone(),
                None => return trap(format!("extern service {} has no {}", sd.name, sym_str(m))),
            };
            let sym = decl.symbol.clone().unwrap_or_else(|| sym_str(m).to_string());
            let v = crate::ffi::call_extern(self, &sd.ns, &decl, &sym, &mut args)?;
            return Ok((v, args));
        }
        trap(format!("service {} is not provided (calling {})", sd.name, sym_str(m)))
    }

    fn resolve_arg(&mut self, p: &Place) -> R<Option<(Place, Vec<ArgStep>)>> {
        let base = match p {
            Place::Slice(base, ..) => base.as_ref(),
            Place::Path(..) => p,
            _ => return Ok(None),
        };
        let (root, elems): (_, &[PathElem]) = match base {
            Place::Path(root, elems) => (root.as_ref(), elems),
            _ => (base, &[]),
        };
        if !matches!(p, Place::Slice(..)) && !elems.iter().any(|e| matches!(e, PathElem::Index(_))) {
            return Ok(None);
        }
        let target = match root {
            Place::Local(s) => Place::Local(*s),
            Place::LayerVar(s) => Place::LayerVar(*s),
            _ => return Ok(None),
        };
        let mut path = Vec::with_capacity(elems.len());
        for elem in elems {
            path.push(match elem {
                PathElem::Field(f, cache) => ArgStep::Field(*f, Cell::new(cache.get())),
                PathElem::Index(index) => match &**index {
                    Node::Range(lo, hi, incl) => ArgStep::Range(self.eval_bounds(lo.as_deref(), hi.as_deref(), *incl)?),
                    _ => match self.eval(index)? {
                        Value::Range(r) => ArgStep::Range(Bounds::Computed(r)),
                        i => ArgStep::Index(i),
                    },
                },
            });
        }
        if let Place::Slice(_, lo, hi) = p {
            path.push(ArgStep::Range(self.eval_bounds(Some(lo), hi.as_deref(), false)?));
        }
        Ok(Some((target, path)))
    }

    fn resolve_ranges(
        &mut self,
        mut base: Place,
        path: Vec<ArgStep>,
        view: bool,
        value: &mut Value,
    ) -> R<(Place, Option<std::ops::Range<usize>>)> {
        let mut window: Option<std::ops::Range<usize>> = None;
        let mut path = path.into_iter();
        while let Some(step) = path.next() {
            let key = match step {
                ArgStep::Field(f, cache) => {
                    if window.is_some() {
                        if sym_str(f) == "items" {
                            continue;
                        }
                        return trap("cannot take a mutable field of a slice");
                    }
                    base = extend_place(base, PathElem::Field(f, cache));
                    continue;
                }
                ArgStep::Index(i) => {
                    if let Some(w) = window.take() {
                        let Some(n) = i.as_int() else { return trap("non-integer index") };
                        if n < 0 || n >= w.len() as i128 {
                            return trap(format!("index out of bounds: the len is {} but the index is {}", w.len(), n));
                        }
                        Value::int(w.start as i128 + n, IntTy::U64)
                    } else {
                        i
                    }
                }
                ArgStep::Range(range) => {
                    let is_view = view && path.len() == 0;
                    let whole = self.peek_place(&base)?;
                    if let Value::Map(map) = &whole
                        && !is_view
                    {
                        let key = range.key()?;
                        if map.get(&key).is_none() {
                            return trap("map key not found");
                        }
                        key
                    } else {
                        let w = match window {
                            Some(w) => w,
                            None => 0..self.slice_len(&whole)?,
                        };
                        let part = range.check(w.len(), is_view)?;
                        window = Some(w.start + part.start..w.start + part.end);
                        continue;
                    }
                }
            };
            base = extend_place(base, PathElem::Index(Box::new(Node::Lit(key))));
        }
        if let Some(w) = &window {
            let kind = if view { SliceKind::View } else { SliceKind::Range };
            *value = slice_value(&self.peek_place(&base)?, w.clone(), kind);
        }
        Ok((base, window))
    }

    fn eval_args(&mut self, args: &[Arg]) -> R<(Vec<Value>, Vec<ArgPlace>)> {
        let mut vals = Vec::with_capacity(args.len());
        let mut pending = Vec::new();
        for (i, a) in args.iter().enumerate() {
            if a.mode != Mode::Mut {
                vals.push(self.eval(&a.node)?);
                continue;
            }
            let place = a.place.as_ref().unwrap();
            if let Place::Temp(expr) = place {
                vals.push(self.eval(expr)?);
                continue;
            }
            vals.push(Value::Unit);
            if let Some((base, path)) = self.resolve_arg(place)? {
                pending.push((i, base, path));
            }
        }
        let mut places = Vec::with_capacity(pending.len());
        for (index, base, path) in pending {
            let view = matches!(args[index].place, Some(Place::Slice(..)));
            let (base, window) = self.resolve_ranges(base, path, view, &mut vals[index])?;
            places.push(ArgPlace { index, base, window });
        }
        let mut resolved = places.iter().peekable();
        for (i, a) in args.iter().enumerate() {
            if a.mode != Mode::Mut || matches!(a.place, Some(Place::Temp(_))) {
                continue;
            }
            match resolved.next_if(|p| p.index == i) {
                Some(p) if p.window.is_some() => {}
                Some(p) => vals[i] = self.take_place(&p.base)?,
                None => vals[i] = self.take_place(a.place.as_ref().unwrap())?,
            }
        }
        Ok((vals, places))
    }

    fn write_back(&mut self, args: &[Arg], finals: &[Value], places: &[ArgPlace]) -> R<()> {
        let mut resolved = places.iter().peekable();
        let mut result = Ok(());
        for (i, a) in args.iter().enumerate() {
            if a.mode != Mode::Mut {
                continue;
            }
            let v = finals.get(i).cloned().unwrap_or(Value::Unit);
            result = result.and(match resolved.next_if(|p| p.index == i) {
                Some(ArgPlace { base, window: Some(w), .. }) => self.write_range(base, w, v),
                Some(p) => self.put_place(&p.base, v),
                None => self.put_place(a.place.as_ref().unwrap(), v),
            });
        }
        result
    }

    fn write_range(&mut self, base: &Place, window: &std::ops::Range<usize>, val: Value) -> R<()> {
        if self.slice_len(&val)? > window.len() {
            return trap("slice write-back out of range");
        }
        self.modify_place(base, |whole| write_slice(whole, window.start, &val))
    }

    fn eval_call(&mut self, callee: &Callee, args: &[Arg], line: u32) -> R<Value> {
        match callee {
            Callee::Fn(fid) => {
                let (vals, places) = self.eval_args(args)?;
                let has_mut = args.iter().any(|a| a.mode == Mode::Mut);
                // a callee with `mut` parameters hands their final values back, even when it fails; only
                // a callee without them needs the caller's copy (holding one would make every change
                // the callee makes copy the value first)
                let callee_mut = has_mut && self.compiled(*fid)?.params.iter().any(|p| p.1 == Mode::Mut);
                let backup = if has_mut && !callee_mut { Some(vals.clone()) } else { None };
                self.err_finals = None;
                match self.call_fn(*fid, vals) {
                    Ok((v, finals)) => {
                        if has_mut {
                            if finals.is_empty() {
                                if let Some(b) = backup {
                                    let _ = self.write_back(args, &b, &places);
                                }
                            } else {
                                self.write_back(args, &finals, &places)?;
                            }
                        }
                        Ok(v)
                    }
                    Err(e) => {
                        if let Some(b) = backup {
                            let _ = self.write_back(args, &b, &places);
                        } else if let Some(f) = self.err_finals.take() {
                            let _ = self.write_back(args, &f, &places);
                        }
                        Err(add_line(e, &self.prog.fns[*fid as usize].name, line))
                    }
                }
            }
            Callee::Native(id, targs) => {
                let (mut vals, places) = self.eval_args(args)?;
                let r = crate::stdlib::call_native(self, *id, &mut vals, targs);
                if args.iter().any(|a| a.mode == Mode::Mut) {
                    self.write_back(args, &vals, &places)?;
                }
                r
            }
            Callee::Service(sid, m) => {
                let (vals, places) = self.eval_args(args)?;
                let has_mut = args.iter().any(|a| a.mode == Mode::Mut);
                let backup = if has_mut { Some(vals.clone()) } else { None };
                match self.call_service(*sid, *m, vals, line) {
                    Ok((v, finals)) => {
                        if has_mut {
                            if finals.len() < args.len() {
                                let _ = self.write_back(args, &backup.unwrap(), &places);
                            } else {
                                self.write_back(args, &finals, &places)?;
                            }
                        }
                        Ok(v)
                    }
                    Err(e) => {
                        if let Some(b) = backup {
                            let _ = self.write_back(args, &b, &places);
                        }
                        Err(e)
                    }
                }
            }
            Callee::Value(f) => {
                let fv = self.eval(f)?;
                if let Some(fid) = fn_ref_id(&fv) {
                    return self.eval_call(&Callee::Fn(fid), args, line);
                }
                let (vals, places) = self.eval_args(args)?;
                let Value::Closure(c) = &fv else {
                    return trap(format!("line {}: calling non-function {}", line, self.debug_value(&fv)));
                };
                let (result, finals) = self.eval_closure(c, vals)?;
                if args.iter().any(|a| a.mode == Mode::Mut) {
                    self.write_back(args, &finals, &places)?;
                }
                result
            }
            Callee::Variant(en, var) => {
                let mut vals = Vec::new();
                for a in args {
                    vals.push(self.eval(&a.node)?);
                }
                Ok(Value::Enum(Rc::new(EnumObj { ty: *en, var: *var, fields: vals })))
            }
            Callee::DotVariant(name) => {
                let mut vals = Vec::new();
                for a in args {
                    vals.push((None, self.eval(&a.node)?));
                }
                Ok(Value::Dot(Rc::new((*name, vals))))
            }
            Callee::Struct(sid) => {
                let mut vals = Vec::new();
                for a in args {
                    vals.push(self.eval(&a.node)?);
                }
                let prog = self.program();
                let sd = &prog.structs[*sid as usize];
                let mut fields = Vec::with_capacity(sd.fields.len());
                for (i, f) in sd.fields.iter().enumerate() {
                    let v = vals.get(i).cloned().unwrap_or(Value::Unit);
                    fields.push(self.coerce(v, &f.ty)?);
                }
                Ok(Value::Struct(Rc::new(Obj { ty: *sid, fields })))
            }
        }
    }

    fn method_target_of(&mut self, key: Option<(u32, u32)>, m: Sym) -> MethodTarget {
        let key = match key {
            Some(k) => k,
            None => return MethodTarget::Builtin,
        };
        if let Some(t) = self.method_cache.get(&(key.0, key.1, m)) {
            return *t;
        }
        let tname = if key.0 == KEY_STRUCT { &self.prog.structs[key.1 as usize].name } else { &self.prog.enums[key.1 as usize].name };
        let full = format!("{}.{}", tname, sym_str(m));
        let t = match self.prog.items.get(&full) {
            Some(ItemRef::Fn(f)) => MethodTarget::Fn(*f),
            Some(ItemRef::Native(n)) => MethodTarget::Native(*n),
            _ => MethodTarget::Builtin,
        };
        self.method_cache.insert((key.0, key.1, m), t);
        t
    }

    fn eval_method(&mut self, recv: &Place, m: Sym, args: &[Arg], line: u32) -> R<Value> {
        // Evaluate args first (they may read the receiver), then take the receiver.
        let (mut vals, places) = self.eval_args(args)?;
        let has_mut = args.iter().any(|a| a.mode == Mode::Mut);
        // a receiver that is not a place is evaluated exactly once
        let mut tmp: Option<Value> = if temp_rooted(recv) { Some(self.peek_place(recv)?) } else { None };
        // a handle to shared state (channel, task, flag) is used in place: taking it out for the
        // call would hide it from other tasks while the call blocks
        let see = |v: &Value| (type_key(v), if matches!(v, Value::Native(_)) { Some(v.clone()) } else { None });
        let (key, shared) = match &tmp {
            Some(v) => see(v),
            None => self.with_place_ref(recv, see)?,
        };
        let target = self.method_target_of(key, m);
        if let (Some(mut rv), MethodTarget::Builtin) = (shared.clone(), target) {
            let r = crate::methods::call_method(self, &mut rv, m, &mut vals, line);
            if has_mut {
                self.write_back(args, &vals, &places)?;
            }
            return r;
        }
        if let (Some(rv), MethodTarget::Native(nid)) = (shared, target) {
            let mut all = Vec::with_capacity(vals.len() + 1);
            all.push(rv);
            all.extend(vals);
            let r = crate::stdlib::call_native(self, nid, &mut all, &[]);
            if has_mut {
                self.write_back(args, &all[1..], &places)?;
            }
            return r;
        }
        match target {
            MethodTarget::Fn(fid) => {
                let cf = self.compiled(fid)?;
                let recv_mut = cf.params.first().map(|p| p.1 == Mode::Mut).unwrap_or(false);
                let rv = match tmp.take() {
                    Some(v) => v,
                    None if recv_mut => self.take_place(recv)?,
                    None => self.peek_place(recv)?,
                };
                let is_tmp = temp_rooted(recv);
                let callee_mut = cf.params.iter().any(|p| p.1 == Mode::Mut);
                let mut all = Vec::with_capacity(vals.len() + 1);
                // the receiver moves into the call: a copy kept here would make each change copy it
                all.push(rv);
                let backup = if has_mut && !callee_mut { Some(vals.clone()) } else { None };
                all.extend(vals);
                self.err_finals = None;
                match self.call_fn(fid, all) {
                    Ok((v, finals)) => {
                        if recv_mut && !is_tmp {
                            self.put_place(recv, finals[0].clone())?;
                        }
                        if has_mut {
                            if finals.is_empty() {
                                if let Some(b) = backup {
                                    let _ = self.write_back(args, &b, &places);
                                }
                            } else {
                                self.write_back(args, &finals[1..], &places)?;
                            }
                        }
                        Ok(v)
                    }
                    Err(e) => {
                        let finals = self.err_finals.take();
                        if recv_mut && !is_tmp {
                            if let Some(f) = &finals {
                                let _ = self.put_place(recv, f[0].clone());
                            }
                        }
                        if let Some(b) = backup {
                            let _ = self.write_back(args, &b, &places);
                        } else if has_mut {
                            if let Some(f) = &finals {
                                let _ = self.write_back(args, &f[1..], &places);
                            }
                        }
                        Err(add_line(e, &self.prog.fns[fid as usize].name, line))
                    }
                }
            }
            MethodTarget::Native(nid) => {
                let is_tmp = tmp.is_some();
                let rv = match tmp.take() {
                    Some(v) => v,
                    None => self.take_place(recv)?,
                };
                let mut all = Vec::with_capacity(vals.len() + 1);
                all.push(rv);
                all.extend(vals);
                let r = crate::stdlib::call_native(self, nid, &mut all, &[]);
                let rv = std::mem::take(&mut all[0]);
                if !is_tmp {
                    self.put_place(recv, rv)?;
                }
                if has_mut {
                    self.write_back(args, &all[1..], &places)?;
                }
                r
            }
            MethodTarget::Builtin => {
                // a method that only reads its receiver gets a copy (a count, for shared values):
                // taking the receiver out would make each container on its path unique, copying
                // any that are shared
                let is_tmp = tmp.is_some() || reads_receiver_only(sym_str(m));
                let mut rv = match tmp.take() {
                    Some(v) => v,
                    None if is_tmp => self.peek_place(recv)?,
                    None => self.take_place(recv)?,
                };
                let r = crate::methods::call_method(self, &mut rv, m, &mut vals, line);
                if !is_tmp {
                    self.put_place(recv, rv)?;
                }
                if has_mut {
                    self.write_back(args, &vals, &places)?;
                }
                r
            }
        }
    }

    // ---------------- places ----------------

    fn eval_path(&mut self, elems: &[PathElem]) -> R<Vec<PathKey>> {
        let mut out = Vec::with_capacity(elems.len());
        for e in elems {
            match e {
                PathElem::Field(s, _) => out.push(PathKey::Field(*s)),
                PathElem::Index(n) => {
                    let v = self.eval(n)?;
                    out.push(PathKey::Index(v));
                }
            }
        }
        Ok(out)
    }

    fn root_mut(&mut self, root: &Place) -> R<RootRef> {
        match root {
            Place::Local(s) => Ok(RootRef::Local(*s)),
            Place::LayerVar(s) => Ok(RootRef::Layer(*s)),
            _ => trap("bad place root"),
        }
    }

    fn eval_bounds(&mut self, lo: Option<&Node>, hi: Option<&Node>, inclusive: bool) -> R<Bounds> {
        let lo = lo.map(|n| self.eval(n)).transpose()?;
        let hi = hi.map(|n| self.eval(n)).transpose()?;
        Ok(Bounds::Literal { lo, hi, inclusive })
    }

    fn slice_bounds(&mut self, start: &Node, end: &Option<Box<Node>>, len: usize) -> R<(usize, usize)> {
        let a = self.eval(start)?.as_int().unwrap_or(0).max(0) as usize;
        let b = match end {
            Some(e) => self.eval(e)?.as_int().unwrap_or(0).max(0) as usize,
            None => len,
        };
        if a > b || b > len {
            return trap(format!("slice {}..{} out of range for length {}", a, b, len));
        }
        Ok((a, b))
    }

    fn slice_of(&mut self, base: &Place, start: &Node, end: &Option<Box<Node>>) -> R<Value> {
        let whole = self.peek_place(base)?;
        let (x, y) = self.slice_bounds(start, end, self.slice_len(&whole)?)?;
        Ok(slice_value(&whole, x..y, SliceKind::View))
    }

    fn slice_len(&self, whole: &Value) -> R<usize> {
        match whole {
            Value::Bytes(b) | Value::Str(b) | Value::CStr(b) => Ok(b.len()),
            Value::List(l) => Ok(l.len()),
            other => trap(format!("cannot take a mutable slice of {}", self.debug_value(other))),
        }
    }

    pub fn take_place(&mut self, p: &Place) -> R<Value> {
        if let Place::Slice(base, start, end) = p {
            return self.slice_of(base, start, end);
        }
        match self.modify_place(p, |v| Ok(std::mem::take(v))) {
            Err(Ctrl::Trap(m)) if m == "BYTES_INDEX" || m == "PSEUDO_FIELD" => self.peek_slow(p),
            r => r,
        }
    }

    pub fn put_place(&mut self, p: &Place, val: Value) -> R<()> {
        if let Place::Temp(_) = p {
            return Ok(());
        }
        if let Place::Slice(base, start, _) = p {
            let at = self.eval(start)?.as_int().unwrap_or(0).max(0) as usize;
            return self.modify_place(base, |whole| write_slice(whole, at, &val));
        }
        let mut val = Some(val);
        let r = self.modify_place(p, |v| {
            *v = val.take().unwrap();
            Ok(())
        });
        match r {
            Err(Ctrl::Trap(m)) if m == "PSEUDO_FIELD" => Ok(()),
            Err(Ctrl::Trap(m)) if m == "BYTES_INDEX" => {
                let v = val.take().unwrap();
                if matches!(v, Value::Int(..)) { self.assign_byte(p, v) } else { Ok(()) }
            }
            r => r,
        }
    }

    pub fn peek_place(&mut self, p: &Place) -> R<Value> {
        match p {
            Place::Local(s) => Ok(self.frames[self.cur][*s as usize].clone()),
            Place::Temp(n) => self.eval(n),
            Place::Slice(base, start, end) => self.slice_of(base, start, end),
            Place::Path(root, elems) => match self.read_path(root, elems) {
                Err(Ctrl::Trap(m)) if m == "BYTES_INDEX" || m == "PSEUDO_FIELD" => self.peek_slow(p),
                r => r,
            },
            _ => match self.modify_place(p, |v| Ok(v.clone())) {
                Err(Ctrl::Trap(m)) if m == "BYTES_INDEX" || m == "PSEUDO_FIELD" => self.peek_slow(p),
                r => r,
            },
        }
    }

    /// Look at the value in a place without copying it out.
    fn with_place_ref<T>(&mut self, p: &Place, f: impl FnOnce(&Value) -> T) -> R<T> {
        match p {
            Place::Local(s) => Ok(f(&self.frames[self.cur][*s as usize])),
            Place::Path(root, elems) => {
                let keys = self.eval_path(elems)?;
                let prog = self.program();
                let err = match self.root_mut(root)? {
                    RootRef::Local(s) => match navigate_ref(prog, &self.frames[self.cur][s as usize], &keys) {
                        Ok(v) => return Ok(f(v)),
                        Err(e) => e,
                    },
                    RootRef::Layer(s) => {
                        let inst = match &self.cur_layer {
                            Some(i) => i.clone(),
                            None => return trap("layer variable outside layer"),
                        };
                        let vars = inst.vars.borrow();
                        match navigate_ref(prog, &vars[s as usize], &keys) {
                            Ok(v) => return Ok(f(v)),
                            Err(e) => e,
                        }
                    }
                };
                match err {
                    // a byte or a pseudo field is computed, not stored
                    Ctrl::Trap(m) if m == "BYTES_INDEX" || m == "PSEUDO_FIELD" => Ok(f(&self.peek_slow(p)?)),
                    e => Err(e),
                }
            }
            _ => {
                let v = self.peek_place(p)?;
                Ok(f(&v))
            }
        }
    }

    /// Read a field and index path without making anything unique: a read must not copy shared
    /// lists or structs on the way.
    fn read_path(&mut self, root: &Place, elems: &[PathElem]) -> R<Value> {
        let keys = self.eval_path(elems)?;
        let prog = self.program();
        match self.root_mut(root)? {
            RootRef::Local(s) => navigate_ref(prog, &self.frames[self.cur][s as usize], &keys).map(|v| v.clone()),
            RootRef::Layer(s) => {
                let inst = match &self.cur_layer {
                    Some(i) => i.clone(),
                    None => return trap("layer variable outside layer"),
                };
                let vars = inst.vars.borrow();
                navigate_ref(prog, &vars[s as usize], &keys).map(|v| v.clone())
            }
        }
    }

    fn modify_place<T>(&mut self, p: &Place, f: impl FnOnce(&mut Value) -> R<T>) -> R<T> {
        match p {
            Place::Local(s) => {
                let cur = self.cur;
                f(&mut self.frames[cur][*s as usize])
            }
            Place::LayerVar(s) => {
                let inst = match &self.cur_layer {
                    Some(i) => i.clone(),
                    None => return trap("layer variable outside layer"),
                };
                let mut vars = inst.vars.borrow_mut();
                f(&mut vars[*s as usize])
            }
            Place::Temp(n) => {
                let mut v = self.eval(n)?;
                f(&mut v)
            }
            Place::Slice(..) => {
                let mut v = self.take_place(p)?;
                let r = f(&mut v);
                self.put_place(p, v)?;
                r
            }
            Place::Path(root, elems) => {
                let keys = self.eval_path(elems)?;
                let rr = self.root_mut(root)?;
                let prog = self.program();
                match rr {
                    RootRef::Local(s) => {
                        let cur = self.cur;
                        let v = &mut self.frames[cur][s as usize];
                        let target = navigate(&prog, v, &keys, elems)?;
                        f(target)
                    }
                    RootRef::Layer(s) => {
                        let inst = match &self.cur_layer {
                            Some(i) => i.clone(),
                            None => return trap("layer variable outside layer"),
                        };
                        let mut vars = inst.vars.borrow_mut();
                        let target = navigate(&prog, &mut vars[s as usize], &keys, elems)?;
                        f(target)
                    }
                }
            }
        }
    }

    fn assign(&mut self, p: &Place, v: Value) -> R<()> {
        // assignment adopts the integer type of the previous value for untyped literals
        self.modify_place(p, |slot| {
            let nv = match (&v, &*slot) {
                (Value::Int(b, IntTy::Lit), Value::Int(_, t)) if *t != IntTy::Lit => {
                    let iv = int_val(*b, IntTy::Lit);
                    if iv < t.min() || iv > t.max() {
                        return trap(format!("value {} out of range for {}", iv, t.name()));
                    }
                    Value::Int(t.wrap(iv), *t)
                }
                (Value::Int(b, IntTy::Lit), Value::F64(_)) => Value::F64(int_val(*b, IntTy::Lit) as f64),
                (Value::Dot(_), Value::Enum(e)) => {
                    let ty = e.ty;
                    coerce_dot_static(&v, ty)
                }
                (Value::Dot(_), Value::Tag(ty, _)) => {
                    let ty = *ty;
                    coerce_dot_static(&v, ty)
                }
                (Value::List(l), Value::Bytes(_)) if l.is_empty() => Value::bytes(vec![]),
                _ => v,
            };
            *slot = nv;
            Ok(())
        })
    }
}

/// The struct or enum a value is, for method lookup.
fn type_key(v: &Value) -> Option<(u32, u32)> {
    match v {
        Value::Struct(o) => Some((KEY_STRUCT, o.ty)),
        Value::Enum(e) => Some((KEY_ENUM, e.ty)),
        Value::Tag(t, _) => Some((KEY_ENUM, *t)),
        _ => None,
    }
}

/// Builtin methods that never change their receiver, for any type.
fn reads_receiver_only(name: &str) -> bool {
    matches!(
        name,
        "len"
            | "is_empty"
            | "lookup"
            | "lookup_str"
            | "byte"
            | "clone"
            | "to_u8"
            | "to_u16"
            | "to_u32"
            | "to_u64"
            | "to_i8"
            | "to_i16"
            | "to_i32"
            | "to_i64"
            | "to_f64"
            | "to_bits"
    )
}

fn fn_ref_id(v: &Value) -> Option<u32> {
    if let Value::Native(n) = v {
        if let NativeObj::Other(k, Value::Int(id, _)) = &*n.borrow() {
            if k == "fnref" {
                return Some(*id as u32);
            }
        }
    }
    None
}

fn add_line(e: Ctrl, _fname: &str, _line: u32) -> Ctrl {
    e
}

enum ArgStep {
    Field(Sym, Cell<(u32, u32)>),
    Index(Value),
    Range(Bounds),
}

enum Bounds {
    Literal { lo: Option<Value>, hi: Option<Value>, inclusive: bool },
    Computed(Rc<(i128, i128, IntTy)>),
}

impl Bounds {
    fn key(self) -> R<Value> {
        match self {
            Self::Literal { lo, hi, inclusive } => make_range(lo, hi, inclusive),
            Self::Computed(r) => Ok(Value::Range(r)),
        }
    }

    fn check(&self, len: usize, view: bool) -> R<std::ops::Range<usize>> {
        let index = |v: &Value| {
            let n = v.as_int().unwrap_or(0);
            if view { n.max(0) } else { n }
        };
        match self {
            Self::Computed(r) => computed_window(r, len),
            Self::Literal { lo, hi, inclusive } => {
                let start = lo.as_ref().map(index).unwrap_or(0);
                let end = hi.as_ref().map(index).unwrap_or(len as i128) + *inclusive as i128;
                checked_window(start, end, len)
            }
        }
    }
}

fn extend_place(base: Place, elem: PathElem) -> Place {
    if let Place::Path(root, mut path) = base {
        path.push(elem);
        Place::Path(root, path)
    } else {
        Place::Path(Box::new(base), vec![elem])
    }
}

fn computed_window(r: &(i128, i128, IntTy), len: usize) -> R<std::ops::Range<usize>> {
    let end = if r.1 == i64::MAX as i128 { len as i128 } else { r.1 };
    checked_window(r.0, end, len)
}

fn checked_window(start: i128, end: i128, len: usize) -> R<std::ops::Range<usize>> {
    if start < 0 || end > len as i128 || start > end {
        return trap(format!("slice index {}..{} out of range for length {}", start, end, len));
    }
    Ok(start as usize..end as usize)
}

struct ArgPlace {
    index: usize,
    base: Place,
    window: Option<std::ops::Range<usize>>,
}

enum SliceKind {
    Range,
    View,
}

fn slice_value(whole: &Value, window: std::ops::Range<usize>, kind: SliceKind) -> Value {
    match whole {
        Value::Str(b) if matches!(kind, SliceKind::Range) => Value::bytes_str(b[window].to_vec()),
        Value::Bytes(b) | Value::Str(b) | Value::CStr(b) => Value::bytes(b[window].to_vec()),
        Value::List(l) => Value::list(l[window].to_vec()),
        _ => unreachable!(),
    }
}

fn write_slice(whole: &mut Value, at: usize, val: &Value) -> R<()> {
    match (&mut *whole, val) {
        (Value::Bytes(_) | Value::Str(_) | Value::CStr(_), Value::Bytes(b) | Value::Str(b) | Value::CStr(b)) => {
            crate::methods::write_at(whole, at, b)
        }
        (Value::List(l), Value::List(n)) => {
            let l = Rc::make_mut(l);
            if at + n.len() > l.len() {
                return trap("slice write-back out of range");
            }
            for (k, x) in n.iter().enumerate() {
                l[at + k] = x.clone();
            }
            Ok(())
        }
        (Value::List(l), Value::Bytes(n)) => {
            let l = Rc::make_mut(l);
            if at + n.len() > l.len() {
                return trap("slice write-back out of range");
            }
            for (k, x) in n.iter().enumerate() {
                l[at + k] = Value::u8(*x);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

enum RootRef {
    Local(u32),
    Layer(u32),
}

pub enum PathKey {
    Field(Sym),
    Index(Value),
}

fn coerce_dot_static(v: &Value, ty: u32) -> Value {
    v.clone_with_enum(ty)
}

impl Value {
    fn clone_with_enum(&self, _ty: u32) -> Value {
        self.clone()
    }
}

pub fn field_index(prog: &Program, v: &Value, f: Sym) -> Option<usize> {
    match v {
        Value::Struct(o) => prog.structs[o.ty as usize].field_idx.get(&f).copied(),
        Value::Enum(e) => prog.enums[e.ty as usize].variants[e.var as usize].field_idx.get(&f).copied(),
        _ => None,
    }
}

fn items_alias(v: &Value, field: Sym) -> bool {
    sym_str(field) == "items" && matches!(v, Value::List(_) | Value::Bytes(_) | Value::Str(_) | Value::CStr(_) | Value::Unit)
}

fn navigate<'a>(prog: &Program, mut v: &'a mut Value, keys: &[PathKey], _elems: &[PathElem]) -> R<&'a mut Value> {
    for k in keys {
        v = match k {
            PathKey::Field(f) => {
                let idx = match field_index(prog, v, *f) {
                    Some(i) => i,
                    None => {
                        if let Value::Tuple(_) = v {
                            sym_str(*f).parse::<usize>().unwrap_or(usize::MAX)
                        } else if matches!(v, Value::Struct(_) | Value::Enum(_)) {
                            return trap(format!("no field {} on {}", sym_str(*f), describe(prog, v)));
                        } else if items_alias(v, *f) {
                            // `buf.items` is the buffer itself
                            continue;
                        } else {
                            return trap("PSEUDO_FIELD");
                        }
                    }
                };
                match v {
                    Value::Struct(o) => &mut Rc::make_mut(o).fields[idx],
                    Value::Enum(e) => &mut Rc::make_mut(e).fields[idx],
                    Value::Tuple(t) => match Rc::make_mut(t).get_mut(idx) {
                        Some(x) => x,
                        None => return trap("tuple index out of range"),
                    },
                    _ => unreachable!(),
                }
            }
            PathKey::Index(i) => match v {
                Value::List(l) => {
                    let ix = match i.as_int() {
                        Some(x) => x,
                        None => return trap("non-integer index"),
                    };
                    let l = Rc::make_mut(l);
                    if ix < 0 || ix as usize >= l.len() {
                        return trap(format!("index out of bounds: the len is {} but the index is {}", l.len(), ix));
                    }
                    &mut l[ix as usize]
                }
                Value::Map(m) => {
                    let m = Rc::make_mut(m);
                    if m.get(i).is_none() {
                        return trap("map key not found");
                    }
                    m.get_mut(i).unwrap()
                }
                Value::Bytes(_) | Value::Str(_) | Value::CStr(_) => {
                    return trap("BYTES_INDEX");
                }
                _ => return trap(format!("cannot index into {}", v.kind_name())),
            },
        };
    }
    Ok(v)
}

/// `navigate` for reading: the same steps and errors, through shared references.
fn navigate_ref<'a>(prog: &Program, mut v: &'a Value, keys: &[PathKey]) -> R<&'a Value> {
    for k in keys {
        v = match k {
            PathKey::Field(f) => {
                let idx = match field_index(prog, v, *f) {
                    Some(i) => i,
                    None => {
                        if let Value::Tuple(_) = v {
                            sym_str(*f).parse::<usize>().unwrap_or(usize::MAX)
                        } else if matches!(v, Value::Struct(_) | Value::Enum(_)) {
                            return trap(format!("no field {} on {}", sym_str(*f), describe(prog, v)));
                        } else if items_alias(v, *f) {
                            continue;
                        } else {
                            return trap("PSEUDO_FIELD");
                        }
                    }
                };
                match v {
                    Value::Struct(o) => &o.fields[idx],
                    Value::Enum(e) => &e.fields[idx],
                    Value::Tuple(t) => match t.get(idx) {
                        Some(x) => x,
                        None => return trap("tuple index out of range"),
                    },
                    _ => unreachable!(),
                }
            }
            PathKey::Index(i) => match v {
                Value::List(l) => {
                    let ix = match i.as_int() {
                        Some(x) => x,
                        None => return trap("non-integer index"),
                    };
                    if ix < 0 || ix as usize >= l.len() {
                        return trap(format!("index out of bounds: the len is {} but the index is {}", l.len(), ix));
                    }
                    &l[ix as usize]
                }
                Value::Map(m) => match m.get(i) {
                    Some(x) => x,
                    None => return trap("map key not found"),
                },
                Value::Bytes(_) | Value::Str(_) | Value::CStr(_) => {
                    return trap("BYTES_INDEX");
                }
                _ => return trap(format!("cannot index into {}", v.kind_name())),
            },
        };
    }
    Ok(v)
}

pub fn describe(prog: &Program, v: &Value) -> String {
    match v {
        Value::Struct(o) => format!("struct {}", prog.structs[o.ty as usize].name),
        Value::Enum(e) => format!("enum {}", prog.enums[e.ty as usize].name),
        Value::Tag(t, _) => format!("enum {}", prog.enums[*t as usize].name),
        other => other.kind_name().to_string(),
    }
}

// ---------------- evaluation ----------------

impl Interp {
    #[inline]
    fn local(&self, s: u32) -> Value {
        self.frames[self.cur][s as usize].clone()
    }

    pub fn eval(&mut self, n: &Node) -> R<Value> {
        match n {
            Node::Lit(v) => Ok(v.clone()),
            Node::Unit => Ok(Value::Unit),
            Node::Local(s) => Ok(self.local(*s)),
            Node::LayerVar(s) => match &self.cur_layer {
                Some(i) => Ok(i.vars.borrow()[*s as usize].clone()),
                None => trap("layer variable outside layer"),
            },
            Node::Const(id) => self.const_value(*id),
            Node::FnRef(id) => Ok(Value::Native(Rc::new(RefCell::new(NativeObj::Other("fnref".into(), Value::u64(*id as u64)))))),
            Node::Field(b, f, cache) => {
                if let Some(r) = self.read_chain(n) {
                    return r;
                }
                let bv = self.eval(b)?;
                if let Some(v) = field_ref(&self.prog, &bv, *f, cache) {
                    return Ok(v.clone());
                }
                self.get_field(&bv, *f)
            }
            Node::OptField(b, f) => {
                let bv = self.eval(b)?;
                match bv.as_option() {
                    Some(Some(inner)) => {
                        let inner = inner.clone();
                        Ok(Value::some(self.get_field(&inner, *f)?))
                    }
                    Some(None) => Ok(Value::none()),
                    None => Ok(Value::some(self.get_field(&bv, *f)?)),
                }
            }
            Node::Index(b, i) => {
                if let Some(r) = self.read_chain(n) {
                    return r;
                }
                self.eval_index(b, i)
            }
            Node::Range(lo, hi, incl) => {
                let l = match lo {
                    Some(x) => Some(self.eval(x)?),
                    None => None,
                };
                let h = match hi {
                    Some(x) => Some(self.eval(x)?),
                    None => None,
                };
                make_range(l, h, *incl)
            }
            Node::Neg(x) => {
                let v = self.eval(x)?;
                match v {
                    Value::Int(b, t) => {
                        let iv = -int_val(b, t);
                        int_result(iv, t, false)
                    }
                    Value::F64(f) => Ok(Value::F64(-f)),
                    Value::F32(f) => Ok(Value::F32(-f)),
                    _ => trap("cannot negate"),
                }
            }
            Node::Not(x) => match self.eval(x)? {
                Value::Simd(v) => Ok(crate::simd::not(&v)),
                Value::Bool(b) => Ok(Value::Bool(!b)),
                Value::Int(b, t) => Ok(Value::Int(t.wrap(!(int_val(b, t))), t)),
                other => trap(format!(
                    "cannot apply ! to {} ({}) frame={:?}",
                    other.kind_name(),
                    self.debug_value(&other),
                    self.frames[self.cur].iter().map(|v| self.debug_value(v).chars().take(40).collect::<String>()).collect::<Vec<_>>()
                )),
            },
            Node::BitNot(x) => match self.eval(x)? {
                Value::Int(b, t) => Ok(Value::Int(t.wrap(!(int_val(b, t))), t)),
                Value::Bool(b) => Ok(Value::Bool(!b)),
                _ => trap("cannot apply ~"),
            },
            Node::Bin(op, a, b, wrap) => {
                let av = self.eval(a)?;
                let bv = self.eval(b)?;
                // the common case: two integers of one type
                if let (Value::Int(x, tx), Value::Int(y, ty)) = (&av, &bv) {
                    if tx == ty {
                        let (xi, yi) = (int_val(*x, *tx), int_val(*y, *ty));
                        match op {
                            BinOp::Lt => return Ok(Value::Bool(xi < yi)),
                            BinOp::Le => return Ok(Value::Bool(xi <= yi)),
                            BinOp::Gt => return Ok(Value::Bool(xi > yi)),
                            BinOp::Ge => return Ok(Value::Bool(xi >= yi)),
                            BinOp::Eq => return Ok(Value::Bool(xi == yi)),
                            BinOp::Ne => return Ok(Value::Bool(xi != yi)),
                            BinOp::Add => return int_result(xi + yi, *tx, *wrap),
                            BinOp::Sub => return int_result(xi - yi, *tx, *wrap),
                            _ => {}
                        }
                    }
                }
                binop(&self.prog, *op, &av, &bv, *wrap)
            }
            Node::And(a, b) => {
                if truthy(&self.eval(a)?)? {
                    Ok(Value::Bool(truthy(&self.eval(b)?)?))
                } else {
                    Ok(Value::Bool(false))
                }
            }
            Node::Or(a, b) => {
                if truthy(&self.eval(a)?)? {
                    Ok(Value::Bool(true))
                } else {
                    Ok(Value::Bool(truthy(&self.eval(b)?)?))
                }
            }
            Node::Assign(p, v) => {
                let val = self.eval(v)?;
                match self.assign(p, val.clone()) {
                    Err(Ctrl::Trap(m)) if m == "BYTES_INDEX" => self.assign_byte(p, val)?,
                    r => r?,
                }
                Ok(Value::Unit)
            }
            Node::OpAssign(p, op, v, wrap) => {
                let rhs = self.eval(v)?;
                let prog = self.program();
                let (op, wrap) = (*op, *wrap);
                let r = self.modify_place(p, |slot| {
                    let nv = binop(&prog, op, slot, &rhs, wrap)?;
                    *slot = nv;
                    Ok(())
                });
                match r {
                    Err(Ctrl::Trap(m)) if m == "BYTES_INDEX" => {
                        let cur = self.peek_byte(p)?;
                        let nv = binop(&prog, op, &cur, &rhs, wrap)?;
                        self.assign_byte(p, nv)?;
                    }
                    r => r?,
                }
                Ok(Value::Unit)
            }
            Node::Let(pat, init, ty, els) => {
                let v = match init {
                    Some(i) => self.eval(i)?,
                    None => default_for(&self.prog, ty),
                };
                let v = self.coerce(v, ty)?;
                if !self.match_pat(pat, &v)? {
                    match els {
                        Some(e) => {
                            self.eval(e)?;
                            return trap("let-else block did not diverge");
                        }
                        None => return trap("refutable pattern in let did not match"),
                    }
                }
                Ok(Value::Unit)
            }
            Node::Is(v, pat) => {
                let val = self.eval(v)?;
                Ok(Value::Bool(self.match_pat(pat, &val)?))
            }
            Node::Call(callee, args, line) => self.eval_call(callee, args, *line),
            Node::Method(recv, m, args, line, _) => self.eval_method(recv, *m, args, *line),
            Node::StructLit(sid, fields, base) => self.struct_lit(*sid, fields, base),
            Node::VariantLit(en, var, fields) => {
                let prog = self.program();
                let vd = &prog.enums[*en as usize].variants[*var as usize];
                let mut vals = vec![Value::Unit; vd.fields.len().max(fields.len())];
                let mut set = vec![false; vals.len()];
                for (i, n) in fields {
                    let v = self.eval(n)?;
                    let v = match vd.fields.get(*i) {
                        Some(fd) => self.coerce(v, &fd.ty)?,
                        None => v,
                    };
                    vals[*i] = v;
                    set[*i] = true;
                }
                for (i, fd) in vd.fields.iter().enumerate() {
                    if !set[i] {
                        vals[i] = match &fd.default {
                            Some(d) => {
                                let (node, ns, _) = Compiler::compile_expr_standalone(&prog, &prog.enums[*en as usize].ns, d, "default");
                                let v = self.with_frame(ns as usize, |me| me.eval(&node))?;
                                self.coerce(v, &fd.ty)?
                            }
                            None => default_for(&prog, &fd.ty),
                        };
                    }
                }
                if vals.is_empty() {
                    return Ok(Value::Tag(*en, *var));
                }
                Ok(Value::Enum(Rc::new(EnumObj { ty: *en, var: *var, fields: vals })))
            }
            Node::DotLit(name, fields) => {
                let mut vals = Vec::with_capacity(fields.len());
                for (n, f) in fields {
                    vals.push((*n, self.eval(f)?));
                }
                Ok(Value::Dot(Rc::new((*name, vals))))
            }
            Node::List(items, _) => {
                let mut v = Vec::with_capacity(items.len());
                for i in items {
                    v.push(self.eval(i)?);
                }
                Ok(Value::List(Rc::new(v)))
            }
            Node::Repeat(v, n) => {
                let val = self.eval(v)?;
                let cnt = match self.eval(n)?.as_int() {
                    Some(c) if c >= 0 => c as usize,
                    _ => return trap("bad repeat count"),
                };
                Ok(Value::List(Rc::new(vec![val; cnt])))
            }
            Node::MapLit(pairs) => {
                let mut m = MapObj::default();
                for (k, v) in pairs {
                    let kv = self.eval(k)?;
                    let vv = self.eval(v)?;
                    m.insert(kv, vv);
                }
                Ok(Value::Map(Rc::new(m)))
            }
            Node::Tuple(items) => {
                let mut v = Vec::with_capacity(items.len());
                for i in items {
                    v.push(self.eval(i)?);
                }
                Ok(Value::Tuple(Rc::new(v)))
            }
            Node::Block(stmts, has_defer) => {
                if !*has_defer {
                    let mut last = Value::Unit;
                    for s in stmts {
                        last = self.eval(s)?;
                    }
                    return Ok(last);
                }
                self.eval_block_defer(stmts)
            }
            Node::If(c, t, e) => {
                if truthy(&self.eval(c)?)? {
                    self.eval(t)
                } else if let Some(e) = e {
                    self.eval(e)
                } else {
                    Ok(Value::Unit)
                }
            }
            Node::Match(v, arms, line) => {
                let val = self.eval(v)?;
                for arm in arms {
                    if self.match_pat(&arm.pat, &val)? {
                        if let Some(g) = &arm.guard {
                            if !truthy(&self.eval(g)?)? {
                                continue;
                            }
                        }
                        return self.eval(&arm.body);
                    }
                }
                trap(format!("line {}: no match arm matched {}", line, self.debug_value(&val)))
            }
            Node::While(c, body) => {
                loop {
                    if !truthy(&self.eval(c)?)? {
                        break;
                    }
                    match self.eval(body) {
                        Ok(_) | Err(Ctrl::Continue) => {}
                        Err(Ctrl::Break(v)) => return Ok(v),
                        Err(e) => return Err(e),
                    }
                }
                Ok(Value::Unit)
            }
            Node::Loop(body) => loop {
                match self.eval(body) {
                    Ok(_) | Err(Ctrl::Continue) => {}
                    Err(Ctrl::Break(v)) => return Ok(v),
                    Err(e) => return Err(e),
                }
            },
            Node::LoopState(vars, body) => {
                for (s, ty, init) in vars {
                    let v = self.eval(init)?;
                    let v = self.coerce(v, ty)?;
                    self.frames[self.cur][*s as usize] = v;
                }
                loop {
                    match self.eval(body) {
                        Ok(v) => return Ok(v),
                        Err(Ctrl::Continue) => {}
                        Err(Ctrl::Recur(vals)) => {
                            for ((s, ty, _), v) in vars.iter().zip(vals) {
                                let v = self.coerce(v, ty)?;
                                self.frames[self.cur][*s as usize] = v;
                            }
                        }
                        Err(Ctrl::Break(v)) => return Ok(v),
                        Err(e) => return Err(e),
                    }
                }
            }
            Node::Recur(args) => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a)?);
                }
                Err(Ctrl::Recur(vals))
            }
            Node::For(pat, iter, body) => self.eval_for(pat, iter, body),
            Node::Break(v) => {
                let val = match v {
                    Some(x) => self.eval(x)?,
                    None => Value::Unit,
                };
                Err(Ctrl::Break(val))
            }
            Node::Continue => Err(Ctrl::Continue),
            Node::Return(v) => {
                let val = match v {
                    Some(x) => self.eval(x)?,
                    None => Value::Unit,
                };
                Err(Ctrl::Return(val))
            }
            Node::Fail(v) => {
                let val = self.eval(v)?;
                Err(Ctrl::Fail(val))
            }
            Node::TryPost(x) => self.eval(x),
            Node::Default(a, b, keep, propagate) => match self.eval(a) {
                Ok(v) => {
                    if !*keep {
                        match v.as_option() {
                            Some(Some(inner)) => return Ok(inner.clone()),
                            Some(None) => return self.eval(b),
                            None => {}
                        }
                        if let Value::Enum(e) = &v {
                            if e.ty == RESULT_ID {
                                if e.var == 0 {
                                    return Ok(e.fields.first().cloned().unwrap_or(Value::Unit));
                                }
                                return self.eval(b);
                            }
                        }
                    }
                    Ok(v)
                }
                Err(Ctrl::Fail(_)) if !*propagate => self.eval(b),
                Err(e) => Err(e),
            },
            Node::TryOpt(x) => match self.eval(x) {
                Ok(v) => Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 0, fields: vec![v] }))),
                Err(Ctrl::Fail(e)) => Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 1, fields: vec![e] }))),
                Err(e) => Err(e),
            },
            Node::TryCatch(body, arms) => match self.eval(body) {
                Ok(v) => Ok(v),
                Err(Ctrl::Fail(err)) => {
                    for arm in arms {
                        if self.match_pat(&arm.pat, &err)? {
                            if let Some(g) = &arm.guard {
                                if !truthy(&self.eval(g)?)? {
                                    continue;
                                }
                            }
                            return self.eval(&arm.body);
                        }
                    }
                    Err(Ctrl::Fail(err))
                }
                Err(e) => Err(e),
            },
            Node::Provide(items, body) => self.eval_provide(items, body),
            Node::Defer(_) | Node::Errdefer(_) => Ok(Value::Unit),
            Node::Assert(c, line, file) => {
                let v = self.eval(c)?;
                if truthy(&v)? { Ok(Value::Unit) } else { trap(format!("assertion failed at {}:{}", file, line)) }
            }
            Node::Closure(def) => Ok(Value::Closure(Rc::new(ClosureVal {
                def: def.clone(),
                layer: self.cur_layer.clone(),
                handlers: self.handlers.clone(),
                fn_id: self.cur as u32,
                params: self.closure_params.capture(self.cur, &def.outer),
            }))),
            Node::Interp(segs) => {
                let mut out = Vec::new();
                for s in segs {
                    match s {
                        Seg::Lit(b) => out.extend_from_slice(b),
                        Seg::Expr(e) => {
                            let v = self.eval(e)?;
                            self.display_into(&v, &mut out);
                        }
                    }
                }
                Ok(Value::Str(Rc::new(out)))
            }
            Node::CInterp(segs) => {
                let mut out = Vec::new();
                for s in segs {
                    match s {
                        Seg::Lit(b) => out.extend_from_slice(b),
                        Seg::Expr(e) => {
                            let v = self.eval(e)?;
                            self.display_into(&v, &mut out);
                        }
                    }
                }
                Ok(Value::CStr(Rc::new(out)))
            }
            Node::Fork(b) => self.spawn_task(b),
            Node::ViewSync(inner, views) => {
                let r = self.eval(inner);
                for v in views.iter() {
                    self.sync_view(v)?;
                }
                r
            }
            Node::Scope(b) => {
                self.scope_tasks.push(vec![]);
                let r = self.eval(b);
                let tasks = self.scope_tasks.pop().unwrap_or_default();
                for t in tasks {
                    if let Value::Native(c) = &t {
                        self.await_task(c);
                    }
                }
                r
            }
            Node::Comprehension(v, pat, iter, cond) => {
                let mut out = vec![];
                let it = self.eval(iter)?;
                let items = self.iter_items(&it)?;
                for item in items {
                    if !self.match_pat(pat, &item)? {
                        continue;
                    }
                    if let Some(c) = cond {
                        if !truthy(&self.eval(c)?)? {
                            continue;
                        }
                    }
                    out.push(self.eval(v)?);
                }
                Ok(Value::list(out))
            }
            Node::Coerce(x, t) => {
                let v = self.eval(x)?;
                self.coerce(v, t)
            }
            Node::Error(m) => trap(format!("compile error: {}", m)),
        }
    }

    fn eval_block_defer(&mut self, stmts: &[Node]) -> R<Value> {
        let mut defers: Vec<(&Node, bool)> = vec![];
        let mut result = Ok(Value::Unit);
        for s in stmts {
            match s {
                Node::Defer(b) => defers.push((b, false)),
                Node::Errdefer(b) => defers.push((b, true)),
                _ => match self.eval(s) {
                    Ok(v) => result = Ok(v),
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                },
            }
        }
        let failed = matches!(result, Err(Ctrl::Fail(_)) | Err(Ctrl::Trap(_)));
        for (d, only_err) in defers.into_iter().rev() {
            if only_err && !failed {
                continue;
            }
            match self.eval(d) {
                Ok(_) => {}
                Err(Ctrl::Trap(m)) => {
                    if result.is_ok() {
                        result = Err(Ctrl::Trap(m));
                    }
                }
                Err(Ctrl::Fail(e)) => {
                    if result.is_ok() {
                        result = Err(Ctrl::Fail(e));
                    }
                }
                Err(_) => {}
            }
        }
        result
    }

    fn eval_for(&mut self, pat: &Pat, iter: &Node, body: &Node) -> R<Value> {
        // Fast path: integer ranges
        if let Node::Range(lo, hi, incl) = iter {
            let l = match lo {
                Some(x) => self.eval(x)?,
                None => Value::lit(0),
            };
            let h = match hi {
                Some(x) => self.eval(x)?,
                None => return trap("unbounded range in for"),
            };
            let (li, hi_i) = match (l.as_int(), h.as_int()) {
                (Some(a), Some(b)) => (a, b),
                _ => return trap("non-integer range"),
            };
            let t = match (&l, &h) {
                (Value::Int(_, IntTy::Lit), Value::Int(_, t)) => *t,
                (Value::Int(_, t), _) => *t,
                _ => IntTy::Lit,
            };
            let end = if *incl { hi_i + 1 } else { hi_i };
            let mut i = li;
            while i < end {
                let v = Value::Int(t.wrap(i), t);
                self.match_pat(pat, &v)?;
                match self.eval(body) {
                    Ok(_) | Err(Ctrl::Continue) => {}
                    Err(Ctrl::Break(v)) => return Ok(v),
                    Err(e) => return Err(e),
                }
                i += 1;
            }
            return Ok(Value::Unit);
        }
        let it = self.eval(iter)?;
        if let Value::Range(r) = &it {
            let (lo, hi, t) = **r;
            let mut i = lo;
            while i < hi {
                let v = Value::Int(t.wrap(i), t);
                self.match_pat(pat, &v)?;
                match self.eval(body) {
                    Ok(_) | Err(Ctrl::Continue) => {}
                    Err(Ctrl::Break(v)) => return Ok(v),
                    Err(e) => return Err(e),
                }
                i += 1;
            }
            return Ok(Value::Unit);
        }
        let n = self.iter_len(&it)?;
        for idx in 0..n {
            let item = self.iter_nth(&it, idx);
            self.match_pat(pat, &item)?;
            match self.eval(body) {
                Ok(_) | Err(Ctrl::Continue) => {}
                Err(Ctrl::Break(v)) => return Ok(v),
                Err(e) => return Err(e),
            }
        }
        Ok(Value::Unit)
    }

    fn iter_len(&self, it: &Value) -> R<usize> {
        Ok(match it {
            Value::List(l) => l.len(),
            Value::Bytes(b) => b.len(),
            Value::Str(s) => s.len(),
            Value::Map(m) => m.len(),
            Value::Tuple(t) => t.len(),
            Value::Range(r) => (r.1 - r.0).max(0) as usize,
            v => match v.as_option() {
                Some(Some(_)) => 1,
                Some(None) => 0,
                None => return trap(format!("cannot iterate over {}", describe(&self.prog, v))),
            },
        })
    }

    fn iter_nth(&self, it: &Value, i: usize) -> Value {
        match it {
            Value::List(l) => l[i].clone(),
            Value::Bytes(b) | Value::Str(b) => Value::u8(b[i]),
            Value::Map(m) => Value::Tuple(Rc::new(vec![m.keys[i].clone(), m.vals[i].clone()])),
            Value::Tuple(t) => t[i].clone(),
            Value::Range(r) => Value::Int(r.2.wrap(r.0 + i as i128), r.2),
            v => v.as_option().unwrap().unwrap().clone(),
        }
    }

    pub fn iter_items(&self, it: &Value) -> R<Vec<Value>> {
        let n = self.iter_len(it)?;
        Ok((0..n).map(|i| self.iter_nth(it, i)).collect())
    }

    fn eval_index(&mut self, b: &Node, i: &Node) -> R<Value> {
        let bv = self.eval(b)?;
        if let Node::Range(lo, hi, incl) = i {
            let len = match &bv {
                Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => s.len(),
                Value::List(l) => l.len(),
                _ => return trap(format!("cannot slice {}", bv.kind_name())),
            };
            let window = self.eval_bounds(lo.as_deref(), hi.as_deref(), *incl)?.check(len, false)?;
            return Ok(match &bv {
                Value::Str(s) => Value::Str(Rc::new(s[window].to_vec())),
                Value::Bytes(s) => Value::Bytes(Rc::new(s[window].to_vec())),
                Value::CStr(s) => Value::Bytes(Rc::new(s[window].to_vec())),
                Value::List(v) => Value::List(Rc::new(v[window].to_vec())),
                _ => unreachable!(),
            });
        }
        let iv = self.eval(i)?;
        index_value(&bv, &iv)
    }

    /// Reads `local.f[i].g` (indexes being locals or literals) in place, cloning only the result.
    /// None when the expression has another shape; any step the fast path does not cover (a
    /// pseudo-field, an out-of-range index) finishes the ordinary way.
    fn read_chain(&mut self, n: &Node) -> Option<R<Value>> {
        let mut steps: [&Node; 12] = [n; 12];
        let mut k = 0;
        let mut cur = n;
        let root = loop {
            match cur {
                Node::Field(b, ..) => {
                    if k == steps.len() {
                        return None;
                    }
                    steps[k] = cur;
                    k += 1;
                    cur = b;
                }
                Node::Index(b, i) if matches!(**i, Node::Local(_) | Node::Lit(_)) => {
                    if k == steps.len() {
                        return None;
                    }
                    steps[k] = cur;
                    k += 1;
                    cur = b;
                }
                Node::Local(s) => break *s as usize,
                _ => return None,
            }
        };
        let frame = &self.frames[self.cur];
        let mut v: &Value = &frame[root];
        let mut j = k;
        while j > 0 {
            let next = match steps[j - 1] {
                Node::Field(_, f, cache) => field_ref(&self.prog, v, *f, cache),
                Node::Index(_, i) => {
                    let iv = match &**i {
                        Node::Local(s) => &frame[*s as usize],
                        Node::Lit(x) => x,
                        _ => unreachable!(),
                    };
                    index_ref(v, iv)
                }
                _ => unreachable!(),
            };
            match next {
                Some(nv) => v = nv,
                None => break,
            }
            j -= 1;
        }
        let mut owned = v.clone();
        // the rest, the ordinary way
        while j > 0 {
            let r = match steps[j - 1] {
                Node::Field(_, f, _) => self.get_field(&owned, *f),
                Node::Index(_, i) => {
                    let iv = match self.eval(i) {
                        Ok(x) => x,
                        Err(e) => return Some(Err(e)),
                    };
                    index_value(&owned, &iv)
                }
                _ => unreachable!(),
            };
            match r {
                Ok(x) => owned = x,
                Err(e) => return Some(Err(e)),
            }
            j -= 1;
        }
        Some(Ok(owned))
    }

    pub fn get_field(&mut self, v: &Value, f: Sym) -> R<Value> {
        match v {
            Value::Struct(o) => {
                let sd = &self.prog.structs[o.ty as usize];
                match sd.field_idx.get(&f) {
                    Some(&i) => Ok(o.fields[i].clone()),
                    None => {
                        let n = sym_str(f);
                        if &*n == "len" {
                            // user struct without len field
                        }
                        trap(format!("struct {} has no field {}", sd.name, n))
                    }
                }
            }
            Value::Enum(e) => {
                let vd = &self.prog.enums[e.ty as usize].variants[e.var as usize];
                match vd.field_idx.get(&f) {
                    Some(&i) => Ok(e.fields[i].clone()),
                    None => trap(format!("variant has no field {}", sym_str(f))),
                }
            }
            Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => {
                let n = sym_str(f);
                match &*n {
                    "len" => Ok(Value::u64(s.len() as u64)),
                    "items" => Ok(v.clone()),
                    _ => trap(format!("no field {} on {}", n, v.kind_name())),
                }
            }
            Value::List(l) => {
                let n = sym_str(f);
                match &*n {
                    "len" => Ok(Value::u64(l.len() as u64)),
                    "items" => Ok(v.clone()),
                    _ => trap(format!("no field {} on list", n)),
                }
            }
            Value::Tuple(t) => {
                let n = sym_str(f);
                match n.parse::<usize>() {
                    Ok(i) if i < t.len() => Ok(t[i].clone()),
                    _ => trap(format!("no field {} on tuple", n)),
                }
            }
            Value::Range(r) => {
                let n = sym_str(f);
                match &*n {
                    "start" | "lo" => Ok(Value::Int(r.2.wrap(r.0), r.2)),
                    "end" | "hi" => Ok(Value::Int(r.2.wrap(r.1), r.2)),
                    _ => trap("no field on range"),
                }
            }
            Value::Dot(d) => {
                for (n, v) in &d.1 {
                    if *n == Some(f) {
                        return Ok(v.clone());
                    }
                }
                trap(format!("no field {} on variant {}", sym_str(f), sym_str(d.0)))
            }
            other => crate::methods::builtin_field(self, other, f),
        }
    }

    fn struct_lit(&mut self, sid: u32, fields: &[(usize, Node)], base: &Option<Box<Node>>) -> R<Value> {
        let prog = self.program();
        let sd = &prog.structs[sid as usize];
        let n = sd.fields.len();
        let mut vals: Vec<Option<Value>> = vec![None; n];
        for (i, node) in fields {
            let v = self.eval(node)?;
            vals[*i] = Some(self.coerce(v, &sd.fields[*i].ty)?);
        }
        if let Some(b) = base {
            if let Value::Struct(o) = self.eval(b)? {
                for i in 0..n {
                    if vals[i].is_none() {
                        vals[i] = Some(o.fields[i].clone());
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(n);
        for (i, v) in vals.into_iter().enumerate() {
            match v {
                Some(v) => out.push(v),
                None => out.push(self.field_default(sid, i)?),
            }
        }
        Ok(Value::Struct(Rc::new(Obj { ty: sid, fields: out })))
    }

    pub fn field_default(&mut self, sid: u32, i: usize) -> R<Value> {
        let prog = self.program();
        let sd = &prog.structs[sid as usize];
        let fd = &sd.fields[i];
        match &fd.default {
            Some(d) => {
                let node = {
                    let cached = fd.default_node.borrow().clone();
                    match cached {
                        Some(n) => n,
                        None => {
                            let (node, _ns, _) = Compiler::compile_expr_standalone(&prog, &sd.ns, d, &sd.name);
                            let rc = Rc::new(node);
                            *fd.default_node.borrow_mut() = Some(rc.clone());
                            rc
                        }
                    }
                };
                let v = self.with_frame(8, |me| me.eval(&node))?;
                self.coerce(v, &fd.ty)
            }
            None => Ok(default_for(&prog, &fd.ty)),
        }
    }

    // ---------------- provide ----------------

    fn push_layer(&mut self, lid: u32, args: Vec<Value>, nodes: &mut Vec<(u32, Handler)>, pending: &mut Vec<Rc<LayerInst>>) -> R<()> {
        let prog = self.program();
        let ld = &prog.layers[lid as usize];
        match &ld.decl.body {
            crate::ast::LayerBody::Bundle(members) => {
                for m in members {
                    if let crate::ast::TypeExpr::Named { path, .. } = m {
                        match prog.lookup(&ld.ns, path) {
                            Some((ItemRef::Layer(l), n)) if n == path.len() => self.push_layer(l, vec![], nodes, pending)?,
                            Some((ItemRef::Service(s), n)) if n == path.len() => {
                                nodes.push((s, Handler::Extern(s)));
                            }
                            _ => {}
                        }
                    }
                }
                Ok(())
            }
            crate::ast::LayerBody::Impl { .. } => {
                let imps = ld.implements.borrow().clone();
                if ld.is_std {
                    for s in imps {
                        nodes.push((s, Handler::Native(lid)));
                    }
                    return Ok(());
                }
                let init = self.layer_init(lid);
                let mut vars = vec![Value::Unit; init.nslots as usize];
                for (i, a) in args.into_iter().enumerate() {
                    if let Some((s, ty)) = init.params.get(i) {
                        vars[*s as usize] = self.coerce(a, ty)?;
                    }
                }
                let inst = Rc::new(LayerInst {
                    def: lid,
                    vars: RefCell::new(vec![]),
                    handlers: RefCell::new(self.handlers.clone()),
                    defers: RefCell::new(vec![]),
                });
                // evaluate the lets in a frame; collect defers
                self.frames.push(vars);
                let saved = self.cur;
                self.cur = self.frames.len() - 1;
                let saved_l = self.cur_layer.replace(inst.clone());
                let mut res = Ok(());
                for n in &init.body {
                    match n {
                        Node::Defer(b) => inst.defers.borrow_mut().push(NodePtr(&**b as *const Node)),
                        _ => {
                            if let Err(e) = self.eval(n) {
                                res = Err(e);
                                break;
                            }
                        }
                    }
                }
                self.cur_layer = saved_l;
                self.cur = saved;
                let vars = self.pop_frame();
                *inst.vars.borrow_mut() = vars;
                res?;
                for s in imps {
                    nodes.push((s, Handler::User(inst.clone())));
                }
                pending.push(inst);
                Ok(())
            }
        }
    }

    fn eval_provide(&mut self, items: &[ProvideItem], body: &Node) -> R<Value> {
        let saved = self.handlers.clone();
        let mut insts: Vec<Rc<LayerInst>> = vec![];
        let mut result: R<Value> = Ok(Value::Unit);
        for it in items {
            let mut nodes: Vec<(u32, Handler)> = vec![];
            let r = self.provide_item(it, &mut nodes, &mut insts);
            if let Err(e) = r {
                result = Err(e);
                break;
            }
            for (s, h) in nodes {
                self.handlers = Some(Rc::new(HNode { svc: s, h, parent: self.handlers.clone() }));
            }
        }
        if result.is_ok() {
            for i in &insts {
                *i.handlers.borrow_mut() = self.handlers.clone();
            }
            result = self.eval(body);
        }
        // run layer defers (reverse order)
        for inst in insts.iter().rev() {
            let defers: Vec<*const Node> = inst.defers.borrow().iter().map(|p| p.0).collect();
            let li = self.layer_init(inst.def);
            for d in defers.into_iter().rev() {
                let vars = inst.vars.borrow().clone();
                self.frames.push(vars);
                let saved_c = self.cur;
                self.cur = self.frames.len() - 1;
                let saved_l = self.cur_layer.replace(inst.clone());
                let node: &Node = unsafe { &*d };
                let _ = self.eval(node);
                self.cur_layer = saved_l;
                self.cur = saved_c;
                self.pop_frame();
            }
            let _ = li;
        }
        self.handlers = saved;
        result
    }

    fn provide_item(&mut self, it: &ProvideItem, nodes: &mut Vec<(u32, Handler)>, insts: &mut Vec<Rc<LayerInst>>) -> R<()> {
        match it {
            ProvideItem::Layer(lid, args) => {
                let mut vals = vec![];
                for a in args {
                    vals.push(self.eval(a)?);
                }
                self.push_layer(*lid, vals, nodes, insts)
            }
            ProvideItem::Service(s) => {
                nodes.push((*s, Handler::Extern(*s)));
                Ok(())
            }
            ProvideItem::Bind(s, inner) => {
                let mut tmp = vec![];
                self.provide_item(inner, &mut tmp, insts)?;
                if let Some((_, h)) = tmp.into_iter().next() {
                    nodes.push((*s, h));
                } else {
                    nodes.push((*s, Handler::Extern(*s)));
                }
                Ok(())
            }
            ProvideItem::Value(n) => {
                let _ = self.eval(n)?;
                Ok(())
            }
            ProvideItem::Unknown(_) => Ok(()),
        }
    }

    fn assign_byte(&mut self, p: &Place, val: Value) -> R<()> {
        // p is Path(root, [..., Index(i)]) where the container is Bytes
        if let Place::Path(root, elems) = p {
            let keys = self.eval_path(elems)?;
            let (last, init) = keys.split_last().unwrap();
            let byte = match val.as_int() {
                Some(b) => b as u8,
                None => return trap("assigning non-integer to byte"),
            };
            let ix = match last {
                PathKey::Index(i) => i.as_int().unwrap_or(-1),
                _ => return trap("bad byte assignment"),
            };
            let prog = self.program();
            let rr = self.root_mut(root)?;
            let apply = |v: &mut Value| -> R<()> {
                let target = navigate(&prog, v, init, elems)?;
                match target {
                    Value::Bytes(b) | Value::Str(b) | Value::CStr(b) => {
                        let b = Rc::make_mut(b);
                        if ix < 0 || ix as usize >= b.len() {
                            return trap(format!("index out of bounds: the len is {} but the index is {}", b.len(), ix));
                        }
                        b[ix as usize] = byte;
                        Ok(())
                    }
                    _ => trap("bad byte assignment target"),
                }
            };
            match rr {
                RootRef::Local(s) => {
                    let cur = self.cur;
                    return apply(&mut self.frames[cur][s as usize]);
                }
                RootRef::Layer(s) => {
                    let inst = self.cur_layer.clone().unwrap();
                    let mut vars = inst.vars.borrow_mut();
                    return apply(&mut vars[s as usize]);
                }
            }
        }
        trap("bad byte assignment")
    }

    /// Read a place by evaluating it step by step (for pseudo fields and bytes).
    fn peek_slow(&mut self, p: &Place) -> R<Value> {
        match p {
            Place::Path(root, elems) => {
                let mut v = match &**root {
                    Place::Local(s) => self.frames[self.cur][*s as usize].clone(),
                    Place::LayerVar(s) => match &self.cur_layer {
                        Some(i) => i.vars.borrow()[*s as usize].clone(),
                        None => return trap("layer variable outside layer"),
                    },
                    other => self.peek_place(other)?,
                };
                for e in elems {
                    v = match e {
                        PathElem::Field(f, _) => self.get_field(&v, *f)?,
                        PathElem::Index(n) => {
                            let iv = self.eval(n)?;
                            index_value(&v, &iv)?
                        }
                    };
                }
                Ok(v)
            }
            other => self.peek_place(other),
        }
    }

    fn peek_byte(&mut self, p: &Place) -> R<Value> {
        if let Place::Path(root, elems) = p {
            let keys = self.eval_path(elems)?;
            let (last, init) = keys.split_last().unwrap();
            let prog = self.program();
            let rr = self.root_mut(root)?;
            let get = |v: &mut Value| -> R<Value> {
                let target = navigate(&prog, v, init, elems)?;
                match (target, last) {
                    (t, PathKey::Index(i)) => index_value(t, i),
                    _ => trap("bad"),
                }
            };
            return match rr {
                RootRef::Local(s) => {
                    let cur = self.cur;
                    get(&mut self.frames[cur][s as usize])
                }
                RootRef::Layer(s) => {
                    let inst = self.cur_layer.clone().unwrap();
                    let mut vars = inst.vars.borrow_mut();
                    get(&mut vars[s as usize])
                }
            };
        }
        trap("bad")
    }

    // ---------------- patterns ----------------

    pub fn match_pat(&mut self, p: &Pat, v: &Value) -> R<bool> {
        match p {
            Pat::Wild => Ok(true),
            Pat::Bind(s) => {
                self.frames[self.cur][*s as usize] = v.clone();
                Ok(true)
            }
            Pat::Lit(l) => Ok(values_eq(&self.prog, l, v)),
            Pat::Eq(n) => {
                let l = self.eval(n)?;
                Ok(values_eq(&self.prog, &l, v))
            }
            Pat::Range(lo, hi, incl) => {
                if let Some(l) = lo {
                    if compare(&self.prog, v, l) == Some(Ordering::Less) {
                        return Ok(false);
                    }
                }
                if let Some(h) = hi {
                    let c = compare(&self.prog, v, h);
                    if *incl {
                        if c == Some(Ordering::Greater) {
                            return Ok(false);
                        }
                    } else if c != Some(Ordering::Less) {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Pat::Tuple(ps) => match v {
                Value::Tuple(t) | Value::List(t) => {
                    if t.len() != ps.len() {
                        return Ok(false);
                    }
                    let t = t.clone();
                    for (p, x) in ps.iter().zip(t.iter()) {
                        if !self.match_pat(p, x)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                _ => Ok(false),
            },
            Pat::Or(ps) => {
                for p in ps {
                    if self.match_pat(p, v)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Pat::Variant { en, var, fields } => {
                let (vty, vvar) = match v {
                    Value::Enum(e) => (e.ty, e.var),
                    Value::Tag(t, x) => (*t, *x),
                    Value::Dot(d) => {
                        // compare by name
                        let vd = &self.prog.enums[*en as usize].variants[*var as usize];
                        if vd.name != d.0 {
                            return Ok(false);
                        }
                        let d = d.clone();
                        return self.match_dot_fields(&d, fields, *en, *var);
                    }
                    _ => return Ok(false),
                };
                if vvar != *var {
                    return Ok(false);
                }
                if vty != *en {
                    // different enum with possibly same variant name (e.g. std aliases)
                    let a = self.prog.enums[vty as usize].variants[vvar as usize].name;
                    let b = self.prog.enums[*en as usize].variants[*var as usize].name;
                    if a != b {
                        return Ok(false);
                    }
                }
                self.match_fields(v, fields)
            }
            Pat::DotVariant { name, fields } => {
                let vname = match v {
                    Value::Enum(e) => self.prog.enums[e.ty as usize].variants[e.var as usize].name,
                    Value::Tag(t, x) => self.prog.enums[*t as usize].variants[*x as usize].name,
                    Value::Dot(d) => {
                        if d.0 != *name {
                            return Ok(false);
                        }
                        let d = d.clone();
                        for (sel, p) in fields {
                            let fv = match sel {
                                FieldSel::Pos(i) => d.1.get(*i).map(|x| x.1.clone()),
                                FieldSel::Named(n) => d.1.iter().find(|x| x.0 == Some(*n)).map(|x| x.1.clone()),
                            };
                            match fv {
                                Some(fv) => {
                                    if !self.match_pat(p, &fv)? {
                                        return Ok(false);
                                    }
                                }
                                None => return Ok(false),
                            }
                        }
                        return Ok(true);
                    }
                    _ => return Ok(false),
                };
                if vname != *name {
                    return Ok(false);
                }
                self.match_fields(v, fields)
            }
            Pat::Struct { id, fields } => match v {
                Value::Struct(o) if o.ty == *id => self.match_fields(v, fields),
                Value::Struct(o) => {
                    // allow same-named struct types across packages
                    if self.prog.structs[o.ty as usize].name == self.prog.structs[*id as usize].name {
                        self.match_fields(v, fields)
                    } else {
                        Ok(false)
                    }
                }
                _ => Ok(false),
            },
        }
    }

    fn match_dot_fields(&mut self, d: &Rc<(Sym, Vec<(Option<Sym>, Value)>)>, fields: &[(FieldSel, Pat)], en: u32, var: u32) -> R<bool> {
        let prog = self.program();
        let vd = &prog.enums[en as usize].variants[var as usize];
        for (sel, p) in fields {
            let fv = match sel {
                FieldSel::Pos(i) => d.1.get(*i).map(|x| x.1.clone()),
                FieldSel::Named(n) => {
                    d.1.iter()
                        .enumerate()
                        .find(|(i, x)| x.0 == Some(*n) || (x.0.is_none() && vd.fields.get(*i).map(|f| f.name) == Some(*n)))
                        .map(|(_, x)| x.1.clone())
                }
            };
            match fv {
                Some(fv) => {
                    if !self.match_pat(p, &fv)? {
                        return Ok(false);
                    }
                }
                None => return Ok(false),
            }
        }
        Ok(true)
    }

    fn match_fields(&mut self, v: &Value, fields: &[(FieldSel, Pat)]) -> R<bool> {
        if fields.is_empty() {
            return Ok(true);
        }
        let (vals, idx): (&Vec<Value>, &crate::value::FastMap<Sym, usize>) = match v {
            Value::Struct(o) => (&o.fields, &self.prog.structs[o.ty as usize].field_idx),
            Value::Enum(e) => (&e.fields, &self.prog.enums[e.ty as usize].variants[e.var as usize].field_idx),
            Value::Tag(..) => return Ok(fields.is_empty()),
            _ => return Ok(false),
        };
        let mut got = Vec::with_capacity(fields.len());
        for (sel, _) in fields {
            let i = match sel {
                FieldSel::Pos(i) => *i,
                FieldSel::Named(n) => match idx.get(n) {
                    Some(&i) => i,
                    None => return trap(format!("pattern names unknown field {}", sym_str(*n))),
                },
            };
            match vals.get(i) {
                Some(x) => got.push(x.clone()),
                None => return Ok(false),
            }
        }
        for ((_, p), x) in fields.iter().zip(got) {
            if !self.match_pat(p, &x)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // ---------------- coercion ----------------

    pub fn coerce(&mut self, v: Value, t: &RType) -> R<Value> {
        match (t, &v) {
            (RType::Any, _) => Ok(v),
            (RType::Int(ty), Value::Int(b, vt)) => {
                if vt == ty {
                    return Ok(v);
                }
                let iv = int_val(*b, *vt);
                if iv < ty.min() || iv > ty.max() {
                    if *vt == IntTy::Lit {
                        return trap(format!("literal {} out of range for {}", iv, ty.name()));
                    }
                    // typed mismatch: keep bits (lenient)
                    return Ok(Value::Int(ty.wrap(iv), *ty));
                }
                Ok(Value::Int(ty.wrap(iv), *ty))
            }
            (RType::F64, Value::Int(b, vt)) => Ok(Value::F64(int_val(*b, *vt) as f64)),
            (RType::F32, Value::Int(b, vt)) => Ok(Value::F32(int_val(*b, *vt) as f32)),
            (RType::F32, Value::F64(f)) => Ok(Value::F32(*f as f32)),
            (RType::Bytes, Value::List(l)) => {
                let mut out = Vec::with_capacity(l.len());
                for x in l.iter() {
                    match x.as_int() {
                        Some(b) => out.push(b as u8),
                        None => return Ok(v),
                    }
                }
                Ok(Value::bytes(out))
            }
            (RType::List(inner), Value::List(l)) => {
                if l.is_empty() || **inner == RType::Any {
                    return Ok(v);
                }
                if needs_coerce(&l[0], inner) {
                    let items: Vec<Value> = l.iter().cloned().collect();
                    let mut out = Vec::with_capacity(items.len());
                    for x in items {
                        out.push(self.coerce(x, inner)?);
                    }
                    return Ok(Value::list(out));
                }
                Ok(v)
            }
            (RType::Option(inner), _) => match v.as_option() {
                Some(Some(x)) => {
                    if needs_coerce(x, inner) {
                        let x = x.clone();
                        Ok(Value::some(self.coerce(x, inner)?))
                    } else if let Value::Dot(_) = v {
                        Ok(Value::some(x.clone()))
                    } else {
                        Ok(v)
                    }
                }
                Some(None) => Ok(Value::none()),
                None => {
                    if let Value::Enum(e) = &v {
                        if e.ty == RESULT_ID {
                            // `try` result into option
                            return Ok(if e.var == 0 { Value::some(e.fields[0].clone()) } else { Value::none() });
                        }
                    }
                    if matches!(v, Value::Unit) {
                        return Ok(v);
                    }
                    let x = self.coerce(v, inner)?;
                    Ok(Value::some(x))
                }
            },
            (RType::Enum(en), Value::Dot(d)) => self.resolve_dot(*en, d),
            (RType::Map(kt, vt), Value::Map(m)) => {
                if m.len() == 0 {
                    return Ok(v);
                }
                if needs_coerce(&m.keys[0], kt) || needs_coerce(&m.vals[0], vt) {
                    let mut out = MapObj::default();
                    let m = m.clone();
                    for (k, x) in m.keys.iter().zip(m.vals.iter()) {
                        let k = self.coerce(k.clone(), kt)?;
                        let x = self.coerce(x.clone(), vt)?;
                        out.insert(k, x);
                    }
                    return Ok(Value::Map(Rc::new(out)));
                }
                Ok(v)
            }
            (RType::Map(..), Value::List(l)) if l.is_empty() => Ok(Value::Map(Rc::new(MapObj::default()))),
            (RType::Result(a, b), Value::Enum(e)) if e.ty == RESULT_ID => {
                let inner = if e.var == 0 { a } else { b };
                if let Some(x) = e.fields.first() {
                    if needs_coerce(x, inner) {
                        let x = self.coerce(x.clone(), inner)?;
                        return Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: e.var, fields: vec![x] })));
                    }
                }
                Ok(v)
            }
            (RType::Result(a, _), Value::Dot(d)) => {
                let name = sym_str(d.0);
                let var = if &*name == "Ok" { 0 } else { 1 };
                let x = d.1.first().map(|x| x.1.clone()).unwrap_or(Value::Unit);
                let x = if var == 0 { self.coerce(x, a)? } else { x };
                Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var, fields: vec![x] })))
            }
            (RType::Tuple(ts), Value::Tuple(items)) => {
                if items.iter().zip(ts.iter()).any(|(x, t)| needs_coerce(x, t)) {
                    let items = items.clone();
                    let mut out = vec![];
                    for (x, t) in items.iter().zip(ts.iter()) {
                        out.push(self.coerce(x.clone(), t)?);
                    }
                    return Ok(Value::Tuple(Rc::new(out)));
                }
                Ok(v)
            }
            (RType::Str, Value::CStr(s)) => Ok(Value::Str(s.clone())),
            _ => Ok(v),
        }
    }

    pub fn resolve_dot(&mut self, en: u32, d: &Rc<(Sym, Vec<(Option<Sym>, Value)>)>) -> R<Value> {
        let prog = self.program();
        let ed = &prog.enums[en as usize];
        let vi = match ed.var_idx.get(&d.0) {
            Some(&v) => v,
            None => return trap(format!("enum {} has no variant {}", ed.name, sym_str(d.0))),
        };
        let vd = &ed.variants[vi];
        if vd.fields.is_empty() {
            return Ok(Value::Tag(en, vi as u32));
        }
        let mut vals: Vec<Option<Value>> = vec![None; vd.fields.len()];
        for (k, (n, x)) in d.1.iter().enumerate() {
            let i = match n {
                Some(n) => match vd.field_idx.get(n) {
                    Some(&i) => i,
                    None => return trap(format!("variant {} has no field {}", sym_str(d.0), sym_str(*n))),
                },
                None => k,
            };
            if i < vals.len() {
                vals[i] = Some(self.coerce(x.clone(), &vd.fields[i].ty)?);
            }
        }
        let mut out = vec![];
        for (i, v) in vals.into_iter().enumerate() {
            out.push(match v {
                Some(v) => v,
                None => default_for(&prog, &vd.fields[i].ty),
            });
        }
        Ok(Value::Enum(Rc::new(EnumObj { ty: en, var: vi as u32, fields: out })))
    }

    // ---------------- display ----------------

    pub fn display_into(&self, v: &Value, out: &mut Vec<u8>) {
        display_into(&self.prog, v, out)
    }

    pub fn debug_value(&self, v: &Value) -> String {
        let mut out = vec![];
        debug_into(&self.prog, v, &mut out);
        String::from_utf8_lossy(&out).to_string()
    }
}

pub fn display_into(prog: &Program, v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Str(s) | Value::CStr(s) => out.extend_from_slice(s),
        Value::Int(b, t) => out.extend_from_slice(int_val(*b, *t).to_string().as_bytes()),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::F64(f) => out.extend_from_slice(fmt_f64(*f).as_bytes()),
        Value::F32(f) => out.extend_from_slice(format!("{}", f).as_bytes()),
        Value::Unit => out.extend_from_slice(b"()"),
        _ => debug_into(prog, v, out),
    }
}

pub fn debug_into(prog: &Program, v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Str(s) => {
            out.push(b'"');
            out.extend_from_slice(s);
            out.push(b'"');
        }
        Value::Int(..) | Value::Bool(_) | Value::F64(_) | Value::F32(_) | Value::Unit => display_into(prog, v, out),
        Value::Tag(t, x) => out.extend_from_slice(sym_str(prog.enums[*t as usize].variants[*x as usize].name).as_bytes()),
        Value::Enum(e) => {
            let vd = &prog.enums[e.ty as usize].variants[e.var as usize];
            out.extend_from_slice(sym_str(vd.name).as_bytes());
            if vd.tuple {
                out.push(b'(');
                for (i, f) in e.fields.iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(b", ");
                    }
                    debug_into(prog, f, out);
                }
                out.push(b')');
            } else {
                out.extend_from_slice(b" { ");
                for (i, f) in e.fields.iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(b", ");
                    }
                    out.extend_from_slice(sym_str(vd.fields[i].name).as_bytes());
                    out.extend_from_slice(b": ");
                    debug_into(prog, f, out);
                }
                out.extend_from_slice(b" }");
            }
        }
        Value::Struct(o) => {
            let sd = &prog.structs[o.ty as usize];
            out.extend_from_slice(sd.name.rsplit('.').next().unwrap().as_bytes());
            out.extend_from_slice(b" { ");
            for (i, f) in o.fields.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(b", ");
                }
                out.extend_from_slice(sym_str(sd.fields[i].name).as_bytes());
                out.extend_from_slice(b": ");
                debug_into(prog, f, out);
            }
            out.extend_from_slice(b" }");
        }
        Value::List(l) | Value::Tuple(l) => {
            out.push(b'[');
            for (i, x) in l.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(b", ");
                }
                debug_into(prog, x, out);
            }
            out.push(b']');
        }
        Value::Bytes(b) => {
            out.push(b'[');
            for (i, x) in b.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(b", ");
                }
                out.extend_from_slice(x.to_string().as_bytes());
            }
            out.push(b']');
        }
        Value::Dot(d) => out.extend_from_slice(sym_str(d.0).as_bytes()),
        other => out.extend_from_slice(format!("<{}>", other.kind_name()).as_bytes()),
    }
}

fn needs_coerce(v: &Value, t: &RType) -> bool {
    match (v, t) {
        (_, RType::Any) => false,
        (Value::Int(_, IntTy::Lit), RType::Int(_)) => true,
        (Value::Int(_, a), RType::Int(b)) => a != b,
        (Value::Int(..), RType::F64 | RType::F32) => true,
        (Value::Dot(_), _) => true,
        (Value::List(_), RType::Bytes) => true,
        (Value::List(l), RType::List(inner)) => l.first().map(|x| needs_coerce(x, inner)).unwrap_or(false),
        (Value::Enum(e), RType::Option(inner)) if e.ty == OPTION_ID => needs_coerce(&e.fields[0], inner),
        (Value::Map(m), RType::Map(k, x)) => m.len() > 0 && (needs_coerce(&m.keys[0], k) || needs_coerce(&m.vals[0], x)),
        (Value::Tuple(items), RType::Tuple(ts)) => items.iter().zip(ts.iter()).any(|(x, t)| needs_coerce(x, t)),
        (Value::Enum(e), RType::Result(..)) if e.ty == RESULT_ID => true,
        _ => false,
    }
}

pub fn default_for(prog: &Program, t: &RType) -> Value {
    match t {
        RType::Int(ty) => Value::Int(0, *ty),
        RType::F64 => Value::F64(0.0),
        RType::F32 => Value::F32(0.0),
        RType::Bool => Value::Bool(false),
        RType::Str => Value::str(""),
        RType::Bytes => Value::bytes(vec![]),
        RType::List(_) => Value::list(vec![]),
        RType::Map(..) => Value::Map(Rc::new(MapObj::default())),
        RType::Option(_) => Value::none(),
        RType::Tuple(ts) => Value::Tuple(Rc::new(ts.iter().map(|t| default_for(prog, t)).collect())),
        RType::Struct(sid) => {
            let sd = &prog.structs[*sid as usize];
            Value::Struct(Rc::new(Obj { ty: *sid, fields: sd.fields.iter().map(|f| default_for(prog, &f.ty)).collect() }))
        }
        RType::Enum(en) => {
            let ed = &prog.enums[*en as usize];
            if ed.variants.first().map(|v| v.fields.is_empty()).unwrap_or(false) { Value::Tag(*en, 0) } else { Value::Unit }
        }
        _ => Value::Unit,
    }
}

pub fn truthy(v: &Value) -> R<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        other => trap(format!("expected bool, got {}", other.kind_name())),
    }
}

pub fn make_range(l: Option<Value>, h: Option<Value>, incl: bool) -> R<Value> {
    let li = l.as_ref().and_then(|x| x.as_int()).unwrap_or(0);
    let hi = h.as_ref().and_then(|x| x.as_int()).unwrap_or(i64::MAX as i128);
    let t = match (&l, &h) {
        (Some(Value::Int(_, IntTy::Lit)), Some(Value::Int(_, t))) => *t,
        (Some(Value::Int(_, t)), _) => *t,
        (None, Some(Value::Int(_, t))) => *t,
        _ => IntTy::Lit,
    };
    Ok(Value::Range(Rc::new((li, if incl { hi + 1 } else { hi }, t))))
}

/// A struct's field by reference; the node's cache holds (struct type, field slot) from the last read.
fn field_ref<'a>(prog: &Program, v: &'a Value, f: Sym, cache: &Cell<(u32, u32)>) -> Option<&'a Value> {
    if let Value::Struct(o) = v {
        let (ty, idx) = cache.get();
        if ty == o.ty {
            return o.fields.get(idx as usize);
        }
        let i = *prog.structs[o.ty as usize].field_idx.get(&f)?;
        cache.set((o.ty, i as u32));
        return o.fields.get(i);
    }
    None
}

/// A list element by reference, when the index is an in-range integer.
fn index_ref<'a>(bv: &'a Value, iv: &Value) -> Option<&'a Value> {
    if let (Value::List(l), Value::Int(..)) = (bv, iv) {
        let ix = iv.as_int()?;
        if ix >= 0 {
            return l.get(ix as usize);
        }
    }
    None
}

pub fn index_value(bv: &Value, iv: &Value) -> R<Value> {
    if let Value::Range(r) = iv {
        let len = match bv {
            Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => s.len(),
            Value::List(l) => l.len(),
            _ => return trap(format!("cannot slice {}", bv.kind_name())),
        };
        return Ok(slice_value(bv, computed_window(r, len)?, SliceKind::Range));
    }
    match bv {
        Value::Map(m) => match m.get(iv) {
            Some(v) => Ok(v.clone()),
            None => trap("map key not found"),
        },
        _ => {
            let ix = match iv.as_int() {
                Some(i) => i,
                None => return trap(format!("non-integer index ({})", iv.kind_name())),
            };
            match bv {
                Value::List(l) | Value::Tuple(l) => {
                    if ix < 0 || ix as usize >= l.len() {
                        return trap(format!("index out of bounds: the len is {} but the index is {}", l.len(), ix));
                    }
                    Ok(l[ix as usize].clone())
                }
                Value::Bytes(b) | Value::Str(b) | Value::CStr(b) => {
                    if ix < 0 || ix as usize >= b.len() {
                        return trap(format!("index out of bounds: the len is {} but the index is {}", b.len(), ix));
                    }
                    Ok(Value::u8(b[ix as usize]))
                }
                _ => trap(format!("cannot index {}", bv.kind_name())),
            }
        }
    }
}

pub fn int_result(v: i128, t: IntTy, wrap: bool) -> R<Value> {
    if t == IntTy::Lit {
        if v >= i64::MIN as i128 && v <= i64::MAX as i128 {
            return Ok(Value::Int(v as i64 as u64, IntTy::Lit));
        }
        if v >= 0 && v <= u64::MAX as i128 {
            return Ok(Value::Int(v as u64, IntTy::U64));
        }
        if wrap {
            return Ok(Value::Int(v as u64, IntTy::Lit));
        }
        return trap("attempt to compute with overflow");
    }
    if v < t.min() || v > t.max() {
        if wrap {
            return Ok(Value::Int(t.wrap(v), t));
        }
        return trap(format!("arithmetic overflow ({} does not fit {})", v, t.name()));
    }
    Ok(Value::Int(t.wrap(v), t))
}

pub fn binop(prog: &Program, op: BinOp, a: &Value, b: &Value, wrap: bool) -> R<Value> {
    use BinOp::*;
    if matches!(a, Value::Simd(_)) || matches!(b, Value::Simd(_)) {
        return crate::simd::binop(op, a, b);
    }
    match op {
        Eq => return Ok(Value::Bool(values_eq(prog, a, b))),
        Ne => return Ok(Value::Bool(!values_eq(prog, a, b))),
        Lt | Gt | Le | Ge => {
            let c = match compare(prog, a, b) {
                Some(c) => c,
                None => {
                    // NaN comparisons are false
                    if matches!(a, Value::F64(_) | Value::F32(_)) {
                        return Ok(Value::Bool(false));
                    }
                    return trap(format!("cannot compare {} with {}", a.kind_name(), b.kind_name()));
                }
            };
            return Ok(Value::Bool(match op {
                Lt => c == Ordering::Less,
                Gt => c == Ordering::Greater,
                Le => c != Ordering::Greater,
                _ => c != Ordering::Less,
            }));
        }
        _ => {}
    }
    match (a, b) {
        (Value::Int(x, tx), Value::Int(y, ty)) => {
            let t = if *tx == IntTy::Lit { *ty } else { *tx };
            let xi = int_val(*x, *tx);
            let yi = int_val(*y, *ty);
            let r: i128 = match op {
                Add => xi + yi,
                Sub => xi - yi,
                Mul => match xi.checked_mul(yi) {
                    Some(v) => v,
                    None => {
                        if wrap {
                            xi.wrapping_mul(yi)
                        } else {
                            return trap("attempt to multiply with overflow");
                        }
                    }
                },
                Div | Rem => {
                    if yi == 0 {
                        return trap(if op == Div {
                            "attempt to divide by zero"
                        } else {
                            "attempt to calculate the remainder with a divisor of zero"
                        });
                    }
                    let q = if op == Div { xi / yi } else { xi % yi };
                    q
                }
                BitAnd => {
                    let t2 = if *tx == IntTy::Lit { *ty } else { *tx };
                    return Ok(Value::Int(t2.wrap(xi & yi), t2));
                }
                BitOr => return Ok(Value::Int(t.wrap(xi | yi), t)),
                BitXor => return Ok(Value::Int(t.wrap(xi ^ yi), t)),
                Shl | Shr => {
                    let st = if *tx == IntTy::Lit && *ty != IntTy::Lit { *ty } else { *tx };
                    let bits = if st == IntTy::Lit { 64 } else { st.bits() } as i128;
                    let mut amt = yi;
                    if amt < 0 || amt >= bits {
                        if wrap {
                            amt &= bits - 1;
                        } else {
                            return trap(format!("attempt to shift with overflow ({} by {})", xi, yi));
                        }
                    }
                    if op == Shl {
                        let raw = (xi as u128) << amt;
                        let v = if st == IntTy::Lit { (raw as u64) as i64 as i128 } else { int_val(st.wrap(raw as i128), st) };
                        return Ok(Value::Int(st.wrap(v), st));
                    } else {
                        let v = xi >> amt;
                        return Ok(Value::Int(st.wrap(v), st));
                    }
                }
                _ => unreachable!(),
            };
            int_result(r, t, wrap)
        }
        (Value::F64(x), Value::F64(y)) => fop(op, *x, *y).map(Value::F64),
        (Value::F32(x), Value::F32(y)) => fop(op, *x as f64, *y as f64).map(|v| Value::F32(v as f32)),
        (Value::F64(x), Value::Int(y, t)) => fop(op, *x, int_val(*y, *t) as f64).map(Value::F64),
        (Value::Int(x, t), Value::F64(y)) => fop(op, int_val(*x, *t) as f64, *y).map(Value::F64),
        (Value::F32(x), Value::Int(y, t)) => fop(op, *x as f64, int_val(*y, *t) as f64).map(|v| Value::F32(v as f32)),
        (Value::Int(x, t), Value::F32(y)) => fop(op, int_val(*x, *t) as f64, *y as f64).map(|v| Value::F32(v as f32)),
        (Value::Bool(x), Value::Bool(y)) => match op {
            BitAnd => Ok(Value::Bool(*x & *y)),
            BitOr => Ok(Value::Bool(*x | *y)),
            BitXor => Ok(Value::Bool(*x ^ *y)),
            _ => trap("bad bool op"),
        },
        _ => trap(format!("unsupported operands {:?} {} {}", op, a.kind_name(), b.kind_name())),
    }
}

fn fop(op: BinOp, x: f64, y: f64) -> R<f64> {
    use BinOp::*;
    Ok(match op {
        Add => x + y,
        Sub => x - y,
        Mul => x * y,
        Div => x / y,
        Rem => x % y,
        _ => return trap("bad float op"),
    })
}

pub fn values_eq(prog: &Program, a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x, tx), Value::Int(y, ty)) => int_val(*x, *tx) == int_val(*y, *ty),
        (Value::F64(x), Value::F64(y)) => x == y,
        (Value::F32(x), Value::F32(y)) => x == y,
        (Value::F64(x), Value::Int(y, t)) | (Value::Int(y, t), Value::F64(x)) => *x == int_val(*y, *t) as f64,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Unit, Value::Unit) => true,
        (Value::Str(x) | Value::Bytes(x) | Value::CStr(x), Value::Str(y) | Value::Bytes(y) | Value::CStr(y)) => x == y,
        (Value::List(x), Value::List(y)) | (Value::Tuple(x), Value::Tuple(y)) => {
            Rc::ptr_eq(x, y) || (x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| values_eq(prog, p, q)))
        }
        (Value::Bytes(x), Value::List(y)) | (Value::List(y), Value::Bytes(x)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| q.as_int() == Some(*p as i128))
        }
        (Value::Str(x), Value::List(y)) | (Value::List(y), Value::Str(x)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| q.as_int() == Some(*p as i128))
        }
        (Value::Struct(x), Value::Struct(y)) => {
            Rc::ptr_eq(x, y) || (x.ty == y.ty && x.fields.iter().zip(y.fields.iter()).all(|(p, q)| values_eq(prog, p, q)))
        }
        (Value::Tag(t1, v1), Value::Tag(t2, v2)) => {
            (t1 == t2 && v1 == v2)
                || (t1 != t2
                    && prog.enums[*t1 as usize].variants[*v1 as usize].name == prog.enums[*t2 as usize].variants[*v2 as usize].name)
        }
        (Value::Enum(x), Value::Enum(y)) => {
            x.ty == y.ty && x.var == y.var && x.fields.iter().zip(y.fields.iter()).all(|(p, q)| values_eq(prog, p, q))
        }
        (Value::Tag(..), Value::Enum(_)) | (Value::Enum(_), Value::Tag(..)) => false,
        (Value::Dot(d), other) | (other, Value::Dot(d)) => {
            let (name, fields): (Sym, Vec<&Value>) = match other {
                Value::Tag(t, v) => (prog.enums[*t as usize].variants[*v as usize].name, vec![]),
                Value::Enum(e) => (prog.enums[e.ty as usize].variants[e.var as usize].name, e.fields.iter().collect()),
                Value::Dot(d2) => (d2.0, d2.1.iter().map(|x| &x.1).collect()),
                _ => return false,
            };
            name == d.0 && fields.len() == d.1.len() && fields.iter().zip(d.1.iter()).all(|(p, q)| values_eq(prog, p, &q.1))
        }
        (Value::Map(x), Value::Map(y)) => {
            x.len() == y.len()
                && x.keys.iter().zip(x.vals.iter()).all(|(k, v)| match y.get(k) {
                    Some(v2) => values_eq(prog, v, v2),
                    None => false,
                })
        }
        (Value::Range(x), Value::Range(y)) => x.0 == y.0 && x.1 == y.1,
        _ => false,
    }
}

pub fn compare(prog: &Program, a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(x, tx), Value::Int(y, ty)) => Some(int_val(*x, *tx).cmp(&int_val(*y, *ty))),
        (Value::F64(x), Value::F64(y)) => x.partial_cmp(y),
        (Value::F32(x), Value::F32(y)) => x.partial_cmp(y),
        (Value::F64(x), Value::Int(y, t)) => x.partial_cmp(&(int_val(*y, *t) as f64)),
        (Value::Int(y, t), Value::F64(x)) => (int_val(*y, *t) as f64).partial_cmp(x),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Str(x) | Value::Bytes(x), Value::Str(y) | Value::Bytes(y)) => Some(x.cmp(y)),
        (Value::List(x), Value::List(y)) | (Value::Tuple(x), Value::Tuple(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                match compare(prog, p, q)? {
                    Ordering::Equal => {}
                    o => return Some(o),
                }
            }
            Some(x.len().cmp(&y.len()))
        }
        (Value::Tag(t1, v1), Value::Tag(t2, v2)) if t1 == t2 => Some(v1.cmp(v2)),
        (Value::Enum(x), Value::Enum(y)) if x.ty == y.ty => {
            if x.var != y.var {
                return Some(x.var.cmp(&y.var));
            }
            for (p, q) in x.fields.iter().zip(y.fields.iter()) {
                match compare(prog, p, q)? {
                    Ordering::Equal => {}
                    o => return Some(o),
                }
            }
            Some(Ordering::Equal)
        }
        (Value::Tag(t1, v1), Value::Enum(y)) if *t1 == y.ty => Some(v1.cmp(&y.var).then(Ordering::Less)),
        (Value::Enum(x), Value::Tag(t2, v2)) if x.ty == *t2 => Some(x.var.cmp(v2).then(Ordering::Greater)),
        (Value::Struct(x), Value::Struct(y)) if x.ty == y.ty => {
            for (p, q) in x.fields.iter().zip(y.fields.iter()) {
                match compare(prog, p, q)? {
                    Ordering::Equal => {}
                    o => return Some(o),
                }
            }
            Some(Ordering::Equal)
        }
        _ => None,
    }
}

/// Whether a place is rooted in a temporary value (a call result and the like), not a variable.
fn temp_rooted(p: &Place) -> bool {
    match p {
        Place::Temp(_) => true,
        Place::Path(root, _) | Place::Slice(root, ..) => temp_rooted(root),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Result<(), String> {
        let mut prog = Program::new();
        let src = format!("namespace slices\n{src}");
        prog.load_source("main.blood", src.as_bytes(), "slices");
        prog.finish();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let fid = prog.fn_by_name("slices.main").unwrap();
        match Interp::new(Rc::new(prog)).call_fn(fid, vec![]) {
            Ok(_) => Ok(()),
            Err(Ctrl::Trap(m)) => Err(m),
            Err(_) => panic!("unexpected control flow"),
        }
    }

    #[test]
    fn mutable_range_writes_back_only_the_selected_elements() {
        run("
            fn set(mut a: [i32]) {
                assert a.len == 2
                a[0] = 50
                a[1] = 60
            }
            fn main() {
                let a: [i32; 4] = [7; 4]
                set(mut a[1..3])
                assert a == [7, 50, 60, 7]
            }")
        .unwrap();
    }

    #[test]
    fn mutable_byte_ranges_allow_open_and_inclusive_bounds() {
        run("
            fn set(mut a: [u8], n: u64) {
                assert a.len == n
                if n > 0 { a[0] = 42u8 }
            }
            fn main() {
                let a: [u8; 4] = [0u8; 4]
                set(mut a[..=0], 1)
                set(mut a[2..], 2)
                assert a[0] == 42 && a[1] == 0 && a[2] == 42 && a[3] == 0
                set(mut a[..], 4)
                set(mut a[4..], 0)
            }")
        .unwrap();
    }

    #[test]
    fn mutable_range_evaluates_indices_once() {
        run("
            fn next(mut i: i32) -> i32 {
                i += 1
                i
            }
            fn set(mut a: [i32]) { a[0] = 50 }
            fn main() {
                let rows = [[0; 4]; 2]
                let i: i32 = 0
                set(mut rows[next(mut i)][next(mut i)..next(mut i)])
                assert i == 3
                assert rows[1][2] == 50
                assert rows[0][2] == 0
            }")
        .unwrap();
    }

    #[test]
    fn discarded_foreign_parameters_release_their_snapshots() {
        let mut params = ClosureParams::default();
        let mut frame = [Value::Unit];
        let first = Rc::new(vec![42u8; 1024]);
        for i in 0..128 {
            let data = if i == 0 { first.clone() } else { Rc::new(vec![]) };
            let scope = [ParamBinding::new(0, Value::Bytes(data), &Rc::new(()))];
            params.exchange(0, &mut frame, &scope);
            params.exchange(0, &mut frame, &scope);
        }
        assert_eq!(Rc::strong_count(&first), 1);
    }

    #[test]
    fn c_string_bytes_are_writable_through_an_items_alias() {
        run(r#"
            fn inspect(mut b: u8) { assert b == 97 }
            fn set(mut b: u8) { b = 90u8 }
            fn main() {
                let text = c"abcd"
                inspect(mut text.items[0])
                let original = text
                set(mut text.items[1])
                assert text == c"aZcd" && original == c"abcd"
                let names = [c"abc", c"def"]
                set(mut names[1][2])
                assert names[1] == c"deZ"
            }"#)
        .unwrap();
    }

    #[test]
    fn evaluated_ranges_are_relative_to_the_original_buffer() {
        run(r#"
            fn upper(mut part: str) { part = part.to_uppercase() }
            fn inc(mut byte: u8) { byte += 1 }
            fn main() {
                let text = "abcd"
                let r = 1..3
                let tail = 1..
                upper(mut text[r][0..1])
                assert text == "aBcd"
                upper(mut text[r][tail])
                assert text == "aBCd"
                inc(mut text[1..3][0])
                assert text == "aCCd"
                let rows = [[1u8,2u8,3u8], [4u8,5u8,6u8]]
                inc(mut rows[1][r].items[0])
                assert rows[1][1] == 6
            }"#)
        .unwrap();
    }

    #[test]
    fn a_computed_range_key_can_precede_a_computed_window() {
        run("
            fn inc(mut value: i32) { value += 1 }
            fn set(mut part: [i32]) { part[0] = 9 }
            fn main() {
                let m = Map.new()
                let key = 1i32..=2i32
                m.insert(key, [2,3,4,5])
                let span = 1..3
                set(mut m[key][span])
                inc(mut m[key][span][1])
                let result = m.get(key) ?? [0,0,0,0]
                assert result == [2,9,5,5]
            }")
        .unwrap();
    }

    #[test]
    fn range_valued_index_expressions_evaluate_once_in_order() {
        run("
            fn get(mut n: i32) { n += 1; n..3 }
            fn set(mut part: [i32]) { part[0] = 9 }
            fn main() {
                let n = 0i32
                let a = [0,1,2,3]
                set(mut a[get(mut n)][0..1])
                assert a == [0,9,2,3]
                assert n == 1
            }")
        .unwrap();
    }

    #[test]
    fn an_index_after_a_range_cannot_escape_the_window() {
        let r = run("
            fn inc(mut n: i32) { n += 1 }
            fn main() {
                let a = [1,2,3]
                let r = 0..1
                inc(mut a[r][1])
            }");
        assert!(matches!(r, Err(m) if m.contains("index out of bounds")));
    }

    #[test]
    fn discarded_self_referential_callbacks_release_their_captured_data() {
        let mut prog = Program::new();
        let source = b"namespace captures
            fn make() -> || -> u8 {
                let factory = |cb: || -> u8, data: [u8]| {
                    cb = || { assert data.len == 4; cb() }
                    cb
                }
                factory(|| 9u8, [2u8, 3u8, 4u8, 5u8])
            }";
        prog.load_source("main.blood", source, "captures");
        prog.finish();
        let fid = prog.fn_by_name("captures.make").unwrap();
        let mut it = Interp::new(Rc::new(prog));
        let Ok((Value::Closure(cb), _)) = it.call_fn(fid, vec![]) else { panic!("expected callback") };
        let weak = Rc::downgrade(&cb);
        let bindings: Vec<_> = cb.params.iter().map(Rc::downgrade).collect();
        assert_eq!(bindings.len(), 2);
        drop(cb);
        drop(it);
        assert!(weak.upgrade().is_none());
        assert!(bindings.iter().all(|binding| binding.upgrade().is_none()));
    }

    fn mutual_factory() -> (Interp, u32) {
        let mut prog = Program::new();
        let source = b"namespace captures
            fn make(data: [u8]) -> || -> u8 {
                let install = |a: |u8| -> u8, b: |u8| -> u8, buffer: [u8]| {
                    a = |n: u8| {
                        if n == 0 { return buffer[0] }
                        b(n - 1)
                    };
                    b = |n: u8| {
                        if n == 0 { return buffer[1] }
                        a(n - 1)
                    };
                    assert a(3) == 42
                    assert b(3) == 23
                    return || a(2)
                }
                install(|n: u8| n, |n: u8| n, data)
            }";
        prog.load_source("main.blood", source, "captures");
        prog.finish();
        let fid = prog.fn_by_name("captures.make").unwrap();
        (Interp::new(Rc::new(prog)), fid)
    }

    #[test]
    fn discarded_joined_pairs_do_not_pin_their_private_snapshots() {
        let (source, fid) = mutual_factory();
        let mut receiver = source.fork_child();
        let slots = receiver.compiled(fid).ok().unwrap().nslots;
        receiver.frames.push(vec![Value::Unit; slots as usize]);
        let first = Rc::new(vec![23, 42]);
        let mut keep = None;
        for i in 0..128 {
            let data = if i == 0 { first.clone() } else { Rc::new(vec![23, 42]) };
            let mut child = source.fork_child();
            let Ok((Value::Closure(cb), _)) = child.call_fn(fid, vec![Value::Bytes(data)]) else { panic!("expected callback") };
            drop(child);
            assert_eq!(receiver.call_closure(&cb, vec![]).ok().unwrap().0.as_int(), Some(23));
            assert_eq!(receiver.fork_child().call_closure(&cb, vec![]).ok().unwrap().0.as_int(), Some(23));
            if i == 1 {
                keep = Some(cb);
            }
        }
        assert_eq!(Rc::strong_count(&first), 1);
        assert_eq!(receiver.call_closure(&keep.unwrap(), vec![]).ok().unwrap().0.as_int(), Some(23));
    }

    #[test]
    fn discarded_mutual_callbacks_release_their_captured_data() {
        let (mut it, fid) = mutual_factory();
        let data = Rc::new(vec![23, 42]);
        let Ok((Value::Closure(cb), _)) = it.call_fn(fid, vec![Value::Bytes(data.clone())]) else { panic!("expected callback") };
        assert!(Rc::strong_count(&data) > 1);
        drop(cb);
        assert_eq!(Rc::strong_count(&data), 1);
    }

    #[test]
    fn either_member_can_keep_mutual_callbacks_alive_across_calls_and_forks() {
        run("
            fn main() {
                let install = |a: |i32| -> i32, b: |i32| -> i32, n: i32| {
                    a = |x: i32| {
                        if x == 0 { return n }
                        b(x - 1) + 1
                    };
                    b = |x: i32| {
                        if x == 0 { return n + 100 }
                        a(x - 1) + 1
                    };
                    if n == 7 { return |x: i32| a(x) }
                    return |x: i32| b(x)
                }
                let first = install(|n: i32| n, |n: i32| n, 7)
                let second = install(|n: i32| n, |n: i32| n, 9)
                let child = fork { first(3) + second(3) }
                assert first(4) == 11
                assert second(4) == 113
                assert (child.join_ok() ?? 0) == 122
                assert first(3) == 110
                assert second(3) == 12
            }")
        .unwrap();
    }

    #[test]
    fn nested_callback_replacement_preserves_the_forked_pair() {
        run("
            fn main() {
                let change = |n: i32| {}
                let make = |a: |i32| -> i32| {
                    change = |seed: i32| {
                        let inner = |b: |i32| -> i32| {
                            a = |x: i32| {
                                if x == 0 { return 7 }
                                b(x - 1)
                            };
                            b = |x: i32| {
                                if x == 0 { return seed }
                                a(x - 1)
                            };
                        }
                        inner(|n: i32| n)
                    }
                    return |n: i32| a(n)
                }
                let call = make(|n: i32| n)
                change(23)
                assert call(3) == 23
                let child = fork { call(3) }
                change(42)
                assert call(3) == 42
                assert (child.join_ok() ?? 0) == 23
                assert call(2) == 7
            }")
        .unwrap();
    }

    #[test]
    fn sibling_can_reenter_a_recursive_callback_after_the_factory_returns() {
        run("
            fn main() {
                let install = |before: i32, cb: |i32| -> i32, after: i32| {
                    cb = |n: i32| {
                        if n == 0 { return before + after }
                        cb(n - 1) + 1
                    };
                    || cb(3)
                }
                let call = install(10, |n: i32| n, 5)
                assert call() == 18
                let child = fork { call() }
                assert (child.join_ok() ?? 0) == 18
                assert call() == 18
            }")
        .unwrap();
    }

    #[test]
    fn mutable_range_keys_address_map_entries() {
        run("
            fn inc(mut n: i32) { n += 1 }
            fn next(mut n: i32) -> i32 { n += 1; n }
            fn main() {
                let m = Map.new()
                m.insert(1i32..3i32, 10)
                m.insert(2.., 20)
                let n = 0
                inc(mut m[next(mut n)..=2])
                inc(mut m[2..])
                assert n == 1
                assert (m.get(1i32..3i32) ?? 0) == 11
                assert (m.get(2..) ?? 0) == 21
            }")
        .unwrap();
    }

    #[test]
    fn mutable_slice_can_follow_a_range_key() {
        run("
            fn set(mut part: [i32]) { part[0] = 9 }
            fn main() {
                let m = Map.new()
                m.insert(1..3, [0,1,2])
                set(mut m[1..3][1..2])
                set(mut m[1..3].slice_mut(2, 3))
                let result = m.get(1..3) ?? [0,0,0]
                assert result == [0,9,9]
            }")
        .unwrap();
    }

    #[test]
    fn nested_range_keys_remain_distinct_from_windows() {
        run("
            fn inc(mut n: i32) { n += 1 }
            fn main() {
                let inner = Map.new()
                inner.insert(3..7, 9)
                let outer = Map.new()
                outer.insert(1..3, inner)
                inc(mut outer[1..3][3..7])
                let changed = outer.get(1..3) ?? Map.new()
                assert (changed.get(3..7) ?? 0) == 10
                assert (inner.get(3..7) ?? 0) == 9
            }")
        .unwrap();
    }

    #[test]
    fn mutable_c_string_ranges_expose_and_replace_bytes() {
        run(r#"
            fn set(mut part: [u8]) {
                assert part.len() == 2
                part[0] = 90u8
            }
            fn main() {
                let text = c"abcd"
                set(mut text[1..3])
                assert text == c"aZcd"
            }"#)
        .unwrap();
    }

    #[test]
    fn mutable_brackets_preserve_text_through_nested_ranges() {
        run(r#"
            fn upper(mut part: str) {
                part = part.to_uppercase()
            }
            fn main() {
                let text = "abcde"
                upper(mut text[1..3])
                assert text == "aBCde"
                upper(mut text[2..][1..=1])
                assert text == "aBCDe"
            }"#)
        .unwrap();
    }

    #[test]
    fn mutable_ranges_follow_text_items_aliases() {
        run(r#"
            fn inspect(mut part: str) { assert part == "bc" }
            fn upper(mut part: str) { part = part.to_uppercase() }
            fn set(mut part: [u8]) { part[0] = 90u8 }
            fn main() {
                let text = "abcd"
                inspect(mut text.items[1..3])
                assert text == "abcd"
                upper(mut text.items[1..3])
                assert text == "aBCd"
                let names = [c"abcd", c"efgh"]
                set(mut names[1].items[1..3])
                assert names[1] == c"eZgh"
                assert names[0] == c"abcd"
            }"#)
        .unwrap();
    }

    #[test]
    fn items_on_a_struct_remains_a_field() {
        run(r#"
            struct Label { items: str, other: str }
            fn upper(mut part: str) { part = part.to_uppercase() }
            fn main() {
                let label = Label { items: "abcd", other: "efgh" }
                upper(mut label.items[1..3])
                assert label.items == "aBCd"
                assert label.other == "efgh"
            }"#)
        .unwrap();
    }

    #[test]
    fn mutable_views_of_text_still_expose_bytes() {
        run(r#"
            fn set(mut part: [u8]) {
                part[0] = 90u8
            }
            fn main() {
                let text = "abcd"
                set(mut text.slice_mut(1, 3))
                assert text == "aZcd"
            }"#)
        .unwrap();
    }

    #[test]
    fn mutable_range_sees_changes_from_its_upper_bound() {
        run("
            fn modify(mut a: [i32]) -> u64 {
                a[1] = 9
                3
            }
            fn set(mut a: [i32]) { a[0] = 50 }
            fn main() {
                let a: [i32; 4] = [0; 4]
                set(mut a[0..modify(mut a)])
                assert a == [50, 9, 0, 0]
            }")
        .unwrap();
    }

    #[test]
    fn mutable_range_reads_an_earlier_mutable_argument() {
        run("
            fn set(mut pos: u64, mut a: [i32]) {
                a[0] = 50
                pos += 1
            }
            fn main() {
                let a: [i32; 4] = [0; 4]
                let i = 1u64
                set(mut i, mut a[i..3])
                assert i == 2
                assert a == [0, 50, 0, 0]
            }")
        .unwrap();
    }

    #[test]
    fn mutable_temporaries_run_once_before_slicing_the_next_argument() {
        run("
            fn prepare(mut a: [i32]) -> [i32; 1] {
                a[1] += 9
                [42]
            }
            fn set(mut scratch: [i32], mut target: [i32]) {
                target[0] = scratch[0] + 8
            }
            fn main() {
                let a: [i32; 3] = [0; 3]
                set(mut prepare(mut a), mut a.slice_mut(0, 3))
                assert a == [50, 9, 0]
                set(mut prepare(mut a), mut a[0..3])
                assert a == [50, 18, 0]
            }")
        .unwrap();
    }

    #[test]
    fn mutable_range_evaluates_bounds_in_argument_order() {
        run("
            fn next(mut i: u64) -> u64 {
                i += 1
                i
            }
            fn set(mut a: [i32], n: u64) {
                assert n == 2
                a[0] = 50
            }
            fn main() {
                let a: [i32; 4] = [0; 4]
                let i = 0u64
                set(mut a[next(mut i)..3], next(mut i))
                assert i == 2
                assert a == [0, 50, 0, 0]
            }")
        .unwrap();
    }

    #[test]
    fn reentrant_calls_keep_their_own_mutable_ranges() {
        run("
            fn fill_then(mut a: [i32], again: ||, v: i32) {
                a[0] = v
                again()
            }
            fn main() {
                let a: [i32; 4] = [0; 4]
                let i = 0u64
                let visit = || {}
                visit = || {
                    if i < 2 {
                        i += 1
                        fill_then(mut a[i..i+1], visit, i.to_i32())
                    }
                }
                visit()
                assert a == [0, 1, 2, 0]
            }")
        .unwrap();
    }

    #[test]
    fn nested_mutable_ranges_are_relative_to_the_previous_window() {
        run("
            fn set(mut a: [i32]) { a[0] = 50 }
            fn main() {
                let a: [i32; 4] = [0; 4]
                set(mut a[1..4][1..2])
                assert a == [0, 0, 50, 0]
            }")
        .unwrap();
    }

    #[test]
    fn failing_range_bound_leaves_earlier_arguments_in_place() {
        run("
            fn stop() -> u64 fails { i32 } { fail 1 }
            fn set(mut i: u64, mut a: [i32]) { i = 0 }
            fn main() {
                let a: [i32; 4] = [0; 4]
                let i = 1u64
                try { set(mut i, mut a[..stop()?]) } catch { _ => {} }
                assert i == 1
            }")
        .unwrap();
    }

    #[test]
    fn failing_callee_writes_back_to_the_original_ranges() {
        run("
            fn set(mut a: [i32], mut i: u64, mut b: [i32]) fails { i32 } {
                a[0] = 50
                b[0] = 60
                i += 1
                fail 1
            }
            fn main() {
                let a: [i32; 4] = [0; 4]
                let i = 1u64
                try { set(mut a[..1], mut i, mut a[i..3])? } catch { _ => {} }
                assert a == [50, 60, 0, 0]
                assert i == 2
            }")
        .unwrap();
    }

    #[test]
    fn function_references_write_back_mutable_ranges() {
        run("
            fn set(mut a: [i32]) { a[0] = 50 }
            fn main() {
                let a: [i32; 4] = [0; 4]
                let f = set
                f(mut a[1..3])
                assert a == [0, 50, 0, 0]
            }")
        .unwrap();
    }

    #[test]
    fn failing_closures_write_back_mutable_ranges() {
        run("
            fn main() {
                let a: [i32; 4] = [0; 4]
                let f = |mut b: [i32]| {
                    b[0] = 50
                    fail 1
                }
                try { f(mut a[1..3])? } catch { _ => {} }
                assert a == [0, 50, 0, 0]
            }")
        .unwrap();
    }

    #[test]
    fn mutable_range_cannot_overwrite_the_next_element_by_growing() {
        for ty in ["i32", "u8"] {
            let src = format!(
                "
                fn grow(mut part: [{ty}]) {{ part.push(88{ty}) }}
                fn main() {{
                    let data: [{ty}; 4] = [7{ty}; 4]
                    grow(mut data[1..3])
                }}"
            );
            assert!(matches!(run(&src), Err(m) if m.contains("slice write-back out of range")), "{ty}");
        }
    }

    #[test]
    fn mutable_range_rejects_invalid_bounds() {
        for range in ["[-1..1]", "[2..1]", "[0..=2]", "[0..1][0..2]"] {
            let src = format!(
                "
                fn take(mut a: [i32]) {{}}
                fn main() {{
                    let a: [i32; 2] = [0; 2]
                    take(mut a{range})
                }}"
            );
            assert!(matches!(run(&src), Err(m) if m.contains("out of range")), "{range}");
        }
    }

    #[test]
    fn mut_method_views_keep_their_start_through_indirect_calls() {
        run("
            fn noop(mut a: [i32]) {}
            fn next(mut i: u64) -> u64 { i += 1; i }
            fn main() {
                let a: [i32; 4] = [1,2,3,4]
                let i = 0u64
                let f = noop
                f(mut a.slice_mut(next(mut i), 2))
                assert i == 1
                assert a == [1,2,3,4]
            }")
        .unwrap();
    }

    #[test]
    fn mutable_indices_and_bounds_follow_source_order() {
        run("
            fn next(mut i: u64) -> u64 { i += 1; i }
            fn both(mut x: i32, mut a: [i32]) {
                x = 30
                a[0] = 50
            }
            fn main() {
                let a: [i32; 4] = [0; 4]
                let b: [i32; 4] = [0; 4]
                let i = 0u64
                both(mut b[next(mut i)], mut a[next(mut i)..3])
                assert i == 2
                assert b[1] == 30
                assert a[2] == 50
            }")
        .unwrap();
    }

    #[test]
    fn captured_closure_parameter_survives_recursive_returns() {
        run("
            fn main() {
                let saved = || 99
                let visit = |n: i32| {}
                visit = |n: i32| {
                    if n == 0 { saved = || n }
                    else {
                        visit(n - 1)
                        assert saved() == 0
                        assert n > 0
                    }
                }
                visit(2)
                assert saved() == 0
            }")
        .unwrap();
    }

    #[test]
    fn captured_parameters_are_shared_only_with_sibling_closures() {
        run("
            fn main() {
                let earlier = || 99
                let update = || {}
                let later = || 99
                let install = |n: i32| {
                    if n == 1 {
                        earlier = || n
                        update = || { n += 5 }
                        n += 1
                        assert earlier() == 2
                    } else {
                        later = || n
                        update()
                        assert n == 3
                        assert earlier() == 7
                    }
                }
                install(1)
                install(3)
                update()
                assert earlier() == 12
                assert later() == 3
            }")
        .unwrap();
    }

    #[test]
    fn captured_closure_parameters_follow_the_lexical_parent() {
        run("
            fn main() {
                let read = || 0
                let install = |x: i32| {
                    let nested = |y: i32| {
                        if y < 5 { read = || x * 10 + y }
                    }
                    nested(x + 1)
                }
                install(2)
                install(8)
                assert read() == 23
            }")
        .unwrap();
    }

    #[test]
    fn captured_closure_parameters_fork_with_their_owning_frame() {
        run("
            fn main() {
                let read = || 0
                let bump = || {}
                let save = |x: i32| {
                    read = || x
                    bump = || { x += 2 }
                    let child = fork {
                        bump()
                        read() == 5 && x == 5
                    }
                    assert (child.join_ok() ?? false)
                    assert x == 3
                }
                save(3)
                let child = fork {
                    bump()
                    read() == 5
                }
                assert (child.join_ok() ?? false)
                assert read() == 3
            }")
        .unwrap();
    }

    #[test]
    fn recursive_closure_mutations_and_captures_use_the_same_parameter() {
        run("
            fn main() {
                let a: [i32; 4] = [0,1,2,0]
                let save = || 99
                let bump = || {}
                let visit = |mut x: [i32]| {}
                visit = |mut x: [i32]| {
                    if x[0] == 1 {
                        bump = || { x[0] += 10 }
                        visit(mut a[2..3])
                        assert x[0] == 11
                        assert save() == 20
                    } else {
                        save = || x[0]
                        bump()
                        x[0] *= 10
                    }
                }
                visit(mut a[1..2])
                assert a == [0,11,20,0]
                assert save() == 20
            }")
        .unwrap();
    }

    #[test]
    fn captured_closure_can_cross_a_task_boundary() {
        run("
            fn main() {
                let read = |n: i32| {
                    let child = fork { || n }
                    let f = child.join_ok() ?? (|| 99)
                    assert f() == n
                }
                read(7)
                let make = |n: i32| { || n }
                let child = fork { make(8) }
                let f = child.join_ok() ?? (|| 99)
                assert f() == 8
            }")
        .unwrap();
    }

    #[test]
    fn joined_callback_does_not_share_mutations_with_a_second_task() {
        run("
            fn main() {
                let make = |n: i32| { || { n += 1; n } }
                let first = fork { make(7) }
                let counter = first.join_ok() ?? (|| 99)
                let second = fork { counter() }
                assert (second.join_ok() ?? 99) == 8
                assert counter() == 8
                let third = fork { counter() }
                assert (third.join_ok() ?? 99) == 9
                assert counter() == 9
            }")
        .unwrap();
    }

    #[test]
    fn discarded_callback_does_not_retain_its_own_parameter() {
        let mut prog = Program::new();
        let source = b"namespace captures
            fn make() -> || -> u8 {
                let process = |cb: || -> u8, data: [u8]| {
                    let run = || cb()
                    assert run() == 99u8
                    cb = || data[0]
                    assert run() == 2u8
                    cb
                }
                process(|| 99u8, [2u8])
            }";
        prog.load_source("main.blood", source, "captures");
        prog.finish();
        let fid = prog.fn_by_name("captures.make").unwrap();
        let mut it = Interp::new(Rc::new(prog));
        let Ok((Value::Closure(cb), _)) = it.call_fn(fid, vec![]) else { panic!("expected callback") };
        let weak = Rc::downgrade(&cb);
        drop(cb);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn recursive_closure_parameters_are_local_to_each_call() {
        run("
            fn main() {
                let a: [i32; 4] = [0,1,2,0]
                let visit = |mut x: [i32]| {}
                visit = |mut x: [i32]| {
                    if x[0] == 1 { visit(mut a[2..3]) }
                }
                visit(mut a[1..2])
                assert a == [0,1,2,0]
            }")
        .unwrap();
    }
}
