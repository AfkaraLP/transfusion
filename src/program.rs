// Program model: workspaces, packages, item tables, type resolution.
use crate::ast::*;
use crate::shared::Rc;
use crate::shared::RefCell;
use crate::value::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const PRELUDE_FILE: &str = "<prelude>";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ItemRef {
    Fn(u32),
    Struct(u32),
    Enum(u32),
    Const(u32),
    Service(u32),
    Layer(u32),
    Native(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum RType {
    Any,
    Unit,
    Bool,
    Int(IntTy),
    F64,
    F32,
    Str,
    CStr,
    Bytes,
    List(Box<RType>),
    Map(Box<RType>, Box<RType>),
    Option(Box<RType>),
    Result(Box<RType>, Box<RType>),
    Tuple(Vec<RType>),
    Struct(u32),
    Enum(u32),
    Fn,
}

pub struct FnDef {
    pub name: String,
    pub ns: Vec<String>,
    pub decl: Rc<FnDecl>,
    /// Compiled on first call; never replaced, so tasks read it without locking or counting.
    pub compiled: std::sync::OnceLock<Box<crate::ir::CompiledFn>>,
    pub layer: Option<u32>,
    pub file: Rc<str>,
}

pub struct FieldDef {
    pub name: Sym,
    pub ty: RType,
    pub default: Option<Expr>,
    pub default_node: RefCell<Option<Rc<crate::ir::Node>>>,
    pub attrs: Vec<Attr>,
}

pub struct StructDef {
    pub file: Rc<str>,
    pub name: String,
    pub ns: Vec<String>,
    pub ast: StructDecl,
    pub fields: Vec<FieldDef>,
    pub field_idx: crate::value::FastMap<Sym, usize>,
    pub copy: bool,
    pub methods: RefCell<HashMap<Sym, Option<u32>>>,
    /// The package that declares it: only that package may build it from `priv` fields.
    pub package: String,
}

pub struct VariantDef {
    pub name: Sym,
    pub fields: Vec<FieldDef>,
    pub field_idx: crate::value::FastMap<Sym, usize>,
    pub tuple: bool,
    pub value: Option<Expr>,
}

pub struct EnumDef {
    pub file: Rc<str>,
    pub name: String,
    pub ns: Vec<String>,
    pub ast: EnumDecl,
    pub variants: Vec<VariantDef>,
    pub var_idx: crate::value::FastMap<Sym, usize>,
    pub copy: bool,
}

pub struct ConstDef {
    pub name: String,
    pub ns: Vec<String>,
    pub decl: ConstDecl,
    pub file: Rc<str>,
    /// Set once, by whichever task evaluates it first; read without locking.
    pub value: std::sync::OnceLock<Value>,
    /// The threads evaluating it: a second visit from one of them is a cycle.
    pub evaluating: RefCell<Vec<std::thread::ThreadId>>,
}

pub struct ServiceDef {
    pub name: String,
    pub ns: Vec<String>,
    pub methods: HashMap<Sym, Rc<FnDecl>>,
    pub is_extern: bool,
    pub is_std: bool,
}

pub struct LayerDef {
    pub name: String,
    pub ns: Vec<String>,
    pub decl: LayerDecl,
    pub implements: RefCell<Vec<u32>>,
    pub fns: HashMap<Sym, u32>,
    pub is_std: bool,
    pub init: RefCell<Option<Rc<crate::ir::LayerInit>>>,
}

pub struct TestDef {
    pub name: String,
    pub ns: Vec<String>,
    pub decl: TestDecl,
    pub file: Rc<str>,
    pub package: String,
    pub compiled: RefCell<Option<Rc<crate::ir::CompiledFn>>>,
}

#[derive(Clone, Debug, Default)]
pub struct PackageInfo {
    pub name: String,
    pub dir: PathBuf,
    pub src: PathBuf,
    pub entry: Option<String>,
    pub deps: Vec<(String, Option<String>)>,
    pub ffi_symbols: Vec<String>,
    pub c_sources: Vec<String>,
    pub files: Vec<PathBuf>,
}

#[derive(Default)]
pub struct Program {
    pub fns: Vec<FnDef>,
    pub structs: Vec<StructDef>,
    pub enums: Vec<EnumDef>,
    pub consts: Vec<ConstDef>,
    pub services: Vec<ServiceDef>,
    pub layers: Vec<LayerDef>,
    pub tests: Vec<TestDef>,
    pub natives: Vec<&'static str>,
    pub native_fns: Vec<crate::stdlib::NativeFn>,
    pub svc_natives: HashMap<String, u32>,
    pub items: HashMap<String, ItemRef>,
    pub namespaces: HashSet<String>,
    pub packages: Vec<PackageInfo>,
    pub root: PathBuf,
    pub errors: Vec<String>,
    /// The package of each source file.
    pub file_package: HashMap<String, String>,
    // which namespaces declared each item: used for "first segment is namespace" decisions
}

fn join(p: &[String]) -> String {
    p.join(".")
}

impl Program {
    pub fn new() -> Program {
        let mut p = Program::default();
        for (name, f) in crate::stdlib::natives() {
            let id = p.native_fns.len() as u32;
            p.native_fns.push(f);
            p.natives.push(name);
            if let Some(rest) = name.strip_prefix("svc:") {
                p.svc_natives.insert(rest.to_string(), id);
            } else {
                p.declare(name.to_string(), ItemRef::Native(id));
            }
        }
        // builtin enums with fixed ids
        p.load_source(PRELUDE_FILE, crate::prelude::PRELUDE.as_bytes(), "std");
        p
    }

    pub fn load_source(&mut self, path: &str, src: &[u8], package: &str) {
        match crate::parser::parse_source(path, src) {
            Ok(sf) => self.add_file(sf, package),
            Err(e) => self.errors.push(e),
        }
    }

    fn full_name(&self, ns: &[String], name: &[String]) -> Vec<String> {
        // An item name whose first segment is the file namespace's root is absolute.
        if !ns.is_empty() && name.len() > 1 && name[0] == ns[0] {
            return name.to_vec();
        }
        if name.len() > 1 && name[0] == "std" {
            return name.to_vec();
        }
        let mut v = ns.to_vec();
        v.extend(name.iter().cloned());
        v
    }

    fn declare(&mut self, name: String, r: ItemRef) {
        // register namespace prefixes
        let parts: Vec<&str> = name.split('.').collect();
        for i in 1..parts.len() {
            self.namespaces.insert(parts[..i].join("."));
        }
        self.items.insert(name, r);
    }

    pub fn add_file(&mut self, sf: SourceFile, package: &str) {
        let ns = sf.namespace.clone().unwrap_or_default();
        if !ns.is_empty() {
            for i in 1..=ns.len() {
                self.namespaces.insert(join(&ns[..i]));
            }
        }
        let file: Rc<str> = Rc::from(sf.path.as_str());
        self.file_package.insert(sf.path.clone(), package.to_string());
        for item in sf.items {
            self.add_item(item, &ns, &file, package);
        }
    }

    fn duplicate_type(&mut self, name: &str, file: &str, line: u32) -> bool {
        let (first, at) = match self.items.get(name) {
            Some(ItemRef::Struct(id)) => {
                let def = &self.structs[*id as usize];
                (def.file.as_ref(), def.ast.line)
            }
            Some(ItemRef::Enum(id)) => {
                let def = &self.enums[*id as usize];
                (def.file.as_ref(), def.ast.line)
            }
            _ => return false,
        };
        if first == PRELUDE_FILE {
            return false;
        }
        self.errors.push(format!("{file}:{line}: duplicate type `{name}` (first defined at {first}:{at})"));
        true
    }

    pub fn add_item(&mut self, item: Item, ns: &[String], file: &Rc<str>, package: &str) {
        match item {
            Item::Fn(f) => {
                let full = self.full_name(ns, &f.name);
                let name = join(&full);
                if let Some(&ItemRef::Fn(id)) = self.items.get(&name) {
                    let prev = &self.fns[id as usize];
                    if prev.file.as_ref() != PRELUDE_FILE {
                        self.errors.push(format!(
                            "{file}:{}: duplicate function `{name}` (first defined at {}:{})",
                            f.line, prev.file, prev.decl.line
                        ));
                        return;
                    }
                }
                let id = self.fns.len() as u32;
                self.fns.push(FnDef {
                    name: name.clone(),
                    ns: ns.to_vec(),
                    decl: Rc::new(f),
                    compiled: std::sync::OnceLock::new(),
                    layer: None,
                    file: file.clone(),
                });
                self.declare(name, ItemRef::Fn(id));
            }
            Item::Struct(s) => {
                let full = self.full_name(ns, &s.name);
                let name = join(&full);
                if self.duplicate_type(&name, file, s.line) {
                    return;
                }
                let id = self.structs.len() as u32;
                self.structs.push(StructDef {
                    file: file.clone(),
                    name: name.clone(),
                    ns: ns.to_vec(),
                    copy: s.copy,
                    ast: s,
                    fields: vec![],
                    field_idx: Default::default(),
                    methods: RefCell::new(HashMap::new()),
                    package: package.to_string(),
                });
                self.declare(name, ItemRef::Struct(id));
            }
            Item::Enum(e) => {
                let full = self.full_name(ns, &e.name);
                let name = join(&full);
                if self.duplicate_type(&name, file, e.line) {
                    return;
                }
                let id = self.enums.len() as u32;
                self.enums.push(EnumDef {
                    file: file.clone(),
                    name: name.clone(),
                    ns: ns.to_vec(),
                    copy: e.copy,
                    ast: e,
                    variants: vec![],
                    var_idx: Default::default(),
                });
                self.declare(name, ItemRef::Enum(id));
            }
            Item::Const(c) => {
                let full = self.full_name(ns, &c.name);
                let name = join(&full);
                if let Some(&ItemRef::Const(id)) = self.items.get(&name) {
                    let prev = &self.consts[id as usize];
                    if prev.file.as_ref() != PRELUDE_FILE {
                        self.errors.push(format!(
                            "{file}:{}: duplicate constant `{name}` (first defined at {}:{})",
                            c.line, prev.file, prev.decl.line
                        ));
                        return;
                    }
                }
                let id = self.consts.len() as u32;
                self.consts.push(ConstDef {
                    name: name.clone(),
                    ns: ns.to_vec(),
                    decl: c,
                    file: file.clone(),
                    value: std::sync::OnceLock::new(),
                    evaluating: RefCell::new(Vec::new()),
                });
                self.declare(name, ItemRef::Const(id));
            }
            Item::Service(s) => {
                let full = self.full_name(ns, &s.name);
                let name = join(&full);
                let id = self.services.len() as u32;
                let mut methods = HashMap::new();
                for f in s.fns {
                    let m = intern(f.name.last().unwrap());
                    methods.insert(m, Rc::new(f));
                }
                self.services.push(ServiceDef {
                    name: name.clone(),
                    ns: ns.to_vec(),
                    methods,
                    is_extern: s.is_extern,
                    is_std: package == "std",
                });
                self.declare(name, ItemRef::Service(id));
            }
            Item::Layer(l) => {
                let full = self.full_name(ns, &l.name);
                let name = join(&full);
                let id = self.layers.len() as u32;
                let mut fns = HashMap::new();
                if let LayerBody::Impl { fns: lfns, .. } = &l.body {
                    for f in lfns {
                        let fid = self.fns.len() as u32;
                        let fname = format!("{}::{}", name, f.name.last().unwrap());
                        self.fns.push(FnDef {
                            name: fname,
                            ns: ns.to_vec(),
                            decl: Rc::new(f.clone()),
                            compiled: std::sync::OnceLock::new(),
                            layer: Some(id),
                            file: file.clone(),
                        });
                        fns.insert(intern(f.name.last().unwrap()), fid);
                    }
                }
                self.layers.push(LayerDef {
                    name: name.clone(),
                    ns: ns.to_vec(),
                    decl: l,
                    implements: RefCell::new(vec![]),
                    fns,
                    is_std: package == "std",
                    init: RefCell::new(None),
                });
                self.declare(name, ItemRef::Layer(id));
            }
            Item::Test(t) => {
                self.tests.push(TestDef {
                    name: t.name.clone(),
                    ns: ns.to_vec(),
                    decl: t,
                    file: file.clone(),
                    package: package.to_string(),
                    compiled: RefCell::new(None),
                });
            }
        }
    }

    fn try_base(&self, base: &[String], segs: &[String]) -> Option<(ItemRef, usize)> {
        let mut full: Vec<String> = base.to_vec();
        let blen = base.len();
        full.extend(segs.iter().cloned());
        for n in (1..=segs.len()).rev() {
            let key = join(&full[..blen + n]);
            if let Some(r) = self.items.get(&key) {
                return Some((*r, n));
            }
        }
        None
    }

    /// Resolve an item path from a namespace context: returns (item, number of segments consumed).
    pub fn lookup(&self, ns: &[String], segs: &[String]) -> Option<(ItemRef, usize)> {
        // the base that resolves the most segments wins; ties go to the innermost namespace
        let mut best: Option<(ItemRef, usize)> = None;
        for k in (0..=ns.len()).rev() {
            if let Some(r) = self.try_base(&ns[..k], segs) {
                if r.1 == segs.len() {
                    return Some(r);
                }
                if best.as_ref().map(|b| r.1 > b.1).unwrap_or(true) {
                    best = Some(r);
                }
            }
        }
        if let Some(r) = self.try_base(&["std".to_string()], segs) {
            if best.as_ref().map(|b| r.1 > b.1).unwrap_or(true) {
                best = Some(r);
            }
        }
        best
    }

    pub fn resolve_type(&self, ns: &[String], t: &TypeExpr) -> RType {
        match t {
            TypeExpr::Infer => RType::Any,
            TypeExpr::Slice(inner) | TypeExpr::Array(inner, _) => {
                let it = self.resolve_type(ns, inner);
                if it == RType::Int(IntTy::U8) { RType::Bytes } else { RType::List(Box::new(it)) }
            }
            TypeExpr::Tuple(ts) => {
                if ts.is_empty() {
                    RType::Unit
                } else {
                    RType::Tuple(ts.iter().map(|t| self.resolve_type(ns, t)).collect())
                }
            }
            TypeExpr::View(t) => self.resolve_type(ns, t),
            TypeExpr::Fn(..) => RType::Fn,
            TypeExpr::Named { path, args } => {
                let last = path.last().unwrap().as_str();
                let is_std_like = path.len() == 1 || (path.len() == 2 && path[0] == "std");
                if path.len() == 1 {
                    if let Some(it) = IntTy::from_name(last) {
                        return RType::Int(it);
                    }
                    match last {
                        "bool" => return RType::Bool,
                        "str" | "String" => return RType::Str,
                        "f64" => return RType::F64,
                        "f32" => return RType::F32,
                        "unit" => return RType::Unit,
                        _ => {}
                    }
                }
                let a = |i: usize| args.get(i).map(|t| self.resolve_type(ns, t)).unwrap_or(RType::Any);
                if is_std_like {
                    match last {
                        "Vec" | "buf" | "slice" => {
                            let it = a(0);
                            return if it == RType::Int(IntTy::U8) { RType::Bytes } else { RType::List(Box::new(it)) };
                        }
                        "Map" => return RType::Map(Box::new(a(0)), Box::new(a(1))),
                        "Option" => return RType::Option(Box::new(a(0))),
                        "Result" => return RType::Result(Box::new(a(0)), Box::new(a(1))),
                        _ => {}
                    }
                }
                if path.len() == 3 && path[0] == "std" && path[1] == "bytes" && last == "Bytes" {
                    return RType::Bytes;
                }
                if path.len() == 3 && path[0] == "std" && path[1] == "ffi" && last == "CStr" {
                    return RType::CStr;
                }
                match self.lookup(ns, path) {
                    Some((ItemRef::Struct(id), n)) if n == path.len() => RType::Struct(id),
                    Some((ItemRef::Enum(id), n)) if n == path.len() => RType::Enum(id),
                    _ => RType::Any,
                }
            }
        }
    }

    /// Second pass: resolve struct fields and enum variants.
    pub fn finish(&mut self) {
        for i in 0..self.structs.len() {
            let ns = self.structs[i].ns.clone();
            let ast = self.structs[i].ast.clone();
            let mut fields = vec![];
            let mut idx = crate::value::FastMap::default();
            for (k, f) in ast.fields.iter().enumerate() {
                let s = intern(&f.name);
                idx.insert(s, k);
                fields.push(FieldDef {
                    name: s,
                    ty: self.resolve_type(&ns, &f.ty),
                    default: f.default.clone(),
                    default_node: RefCell::new(None),
                    attrs: f.attrs.clone(),
                });
            }
            self.structs[i].fields = fields;
            self.structs[i].field_idx = idx;
        }
        for i in 0..self.enums.len() {
            let ns = self.enums[i].ns.clone();
            let ast = self.enums[i].ast.clone();
            let mut vars = vec![];
            let mut vidx = crate::value::FastMap::default();
            for (k, v) in ast.variants.iter().enumerate() {
                let s = intern(&v.name);
                vidx.insert(s, k);
                let (fields, tuple) = match &v.shape {
                    VariantShape::Unit => (vec![], false),
                    VariantShape::Tuple(ts) => (
                        ts.iter()
                            .enumerate()
                            .map(|(j, t)| FieldDef {
                                name: intern(&j.to_string()),
                                ty: self.resolve_type(&ns, t),
                                default: None,
                                default_node: RefCell::new(None),
                                attrs: vec![],
                            })
                            .collect(),
                        true,
                    ),
                    VariantShape::Struct(fs) => (
                        fs.iter()
                            .map(|f| FieldDef {
                                name: intern(&f.name),
                                ty: self.resolve_type(&ns, &f.ty),
                                default: f.default.clone(),
                                default_node: RefCell::new(None),
                                attrs: f.attrs.clone(),
                            })
                            .collect(),
                        false,
                    ),
                };
                let mut fidx = crate::value::FastMap::default();
                for (j, f) in fields.iter().enumerate() {
                    fidx.insert(f.name, j);
                }
                vars.push(VariantDef { name: s, fields, field_idx: fidx, tuple, value: v.value.clone() });
            }
            self.enums[i].variants = vars;
            self.enums[i].var_idx = vidx;
        }
        for i in 0..self.layers.len() {
            let ns = self.layers[i].ns.clone();
            let mut imps = vec![];
            for p in &self.layers[i].decl.implements {
                if let Some((ItemRef::Service(s), n)) = self.lookup(&ns, p) {
                    if n == p.len() {
                        imps.push(s);
                    }
                }
            }
            *self.layers[i].implements.borrow_mut() = imps;
        }
    }

    pub fn fn_by_name(&self, name: &str) -> Option<u32> {
        match self.items.get(name) {
            Some(ItemRef::Fn(f)) => Some(*f),
            _ => None,
        }
    }

    // ---------------- loading workspaces ----------------

    pub fn load_workspace(&mut self, root: &Path) -> Result<(), String> {
        self.root = root.to_path_buf();
        let ws = root.join("workspace.blood");
        let mut members: Vec<PathBuf> = vec![];
        if ws.exists() {
            let src = std::fs::read(&ws).map_err(|e| e.to_string())?;
            let sf = crate::parser::parse_source(&ws.to_string_lossy(), &src)?;
            let m = sf.manifest.ok_or("workspace.blood: expected Workspace { .. }")?;
            for pat in manifest_strings(&m, "members") {
                if let Some(prefix) = pat.strip_suffix("/*") {
                    let dir = root.join(prefix);
                    if let Ok(rd) = std::fs::read_dir(&dir) {
                        let mut ds: Vec<PathBuf> =
                            rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.join("package.blood").exists()).collect();
                        ds.sort();
                        members.extend(ds);
                    }
                } else {
                    members.push(root.join(&pat));
                }
            }
        } else if root.join("package.blood").exists() {
            members.push(root.to_path_buf());
        } else {
            return Err(format!("no workspace.blood or package.blood in {}", root.display()));
        }
        for m in members {
            self.load_package(&m)?;
        }
        self.finish();
        Ok(())
    }

    pub fn load_package(&mut self, dir: &Path) -> Result<(), String> {
        let pf = dir.join("package.blood");
        let src = std::fs::read(&pf).map_err(|e| format!("{}: {}", pf.display(), e))?;
        let sf = crate::parser::parse_source(&pf.to_string_lossy(), &src)?;
        let m = sf.manifest.ok_or(format!("{}: expected Package {{ .. }}", pf.display()))?;
        let mut info = PackageInfo::default();
        info.dir = dir.to_path_buf();
        info.name = manifest_str(&m, "name").unwrap_or_default();
        info.entry = manifest_str(&m, "entry");
        let srcdir = manifest_str(&m, "src").unwrap_or_else(|| ".".into());
        info.src = dir.join(&srcdir);
        info.ffi_symbols = manifest_strings(&m, "symbols");
        info.c_sources = manifest_strings(&m, "c_sources");
        let mut files = vec![];
        collect_blood_files(&info.src, &mut files, true);
        files.sort();
        for f in &files {
            let src = std::fs::read(f).map_err(|e| format!("{}: {}", f.display(), e))?;
            let pkg = info.name.clone();
            self.load_source(&f.to_string_lossy(), &src, &pkg);
        }
        info.files = files;
        self.packages.push(info);
        Ok(())
    }
}

fn collect_blood_files(dir: &Path, out: &mut Vec<PathBuf>, top: bool) {
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if !top && p.join("package.blood").exists() {
                continue;
            }
            if p.join("package.blood").exists() {
                continue;
            }
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            collect_blood_files(&p, out, false);
        } else if p.extension().map(|x| x == "blood").unwrap_or(false) {
            let name = p.file_name().unwrap().to_string_lossy();
            if name == "package.blood" || name == "workspace.blood" {
                continue;
            }
            out.push(p);
        }
    }
}

/// Find a field in a manifest record expression (searching nested records), returning string values.
fn manifest_field<'a>(e: &'a Expr, field: &str, out: &mut Vec<&'a Expr>) {
    match &e.kind {
        ExprKind::StructLit(_, fields, _) | ExprKind::DotStructLit(_, fields) => {
            for (n, v) in fields {
                if n == field {
                    out.push(v);
                }
                manifest_field(v, field, out);
            }
        }
        ExprKind::Array(items) => {
            for i in items {
                manifest_field(i, field, out);
            }
        }
        ExprKind::Call(_, args) => {
            for a in args {
                manifest_field(&a.expr, field, out);
            }
        }
        _ => {}
    }
}

fn lit_str(e: &Expr) -> Option<String> {
    if let ExprKind::Str(segs) = &e.kind {
        let mut s = vec![];
        for seg in segs {
            match seg {
                StrSeg::Lit(b) => s.extend(b),
                _ => return None,
            }
        }
        return Some(String::from_utf8_lossy(&s).to_string());
    }
    None
}

pub fn manifest_str(e: &Expr, field: &str) -> Option<String> {
    // only top-level field
    if let ExprKind::StructLit(_, fields, _) = &e.kind {
        for (n, v) in fields {
            if n == field {
                return lit_str(v);
            }
        }
    }
    None
}

pub fn manifest_strings(e: &Expr, field: &str) -> Vec<String> {
    let mut found = vec![];
    manifest_field(e, field, &mut found);
    let mut out = vec![];
    for f in found {
        if let ExprKind::Array(items) = &f.kind {
            for i in items {
                if let Some(s) = lit_str(i) {
                    out.push(s);
                }
            }
        }
    }
    out
}

/// Dependencies declared in a package manifest: (name, optional relative path).
pub fn package_deps(dir: &Path) -> Vec<(String, Option<String>)> {
    let pf = dir.join("package.blood");
    let src = match std::fs::read(&pf) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let sf = match crate::parser::parse_source(&pf.to_string_lossy(), &src) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let m = match sf.manifest {
        Some(m) => m,
        None => return vec![],
    };
    let mut out = vec![];
    if let ExprKind::StructLit(_, fields, _) = &m.kind {
        for (n, v) in fields {
            if n == "deps" {
                if let ExprKind::Array(items) = &v.kind {
                    for i in items {
                        if let Some(name) = manifest_str(i, "name") {
                            out.push((name, manifest_str(i, "path")));
                        }
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_structs_report_both_sites_and_keep_the_original_layout() {
        let mut p = Program::default();
        p.load_source("axis.blood", b"namespace example\n\nstruct Span { start: u64, widths: Vec<f64> }", "example");
        let first = p.items["example.Span"];
        p.load_source("sight.blood", b"namespace example\nstruct Span { start: f64, end: f64 }", "example");
        assert_eq!(p.errors, ["sight.blood:2: duplicate type `example.Span` (first defined at axis.blood:3)"]);
        assert_eq!(p.items["example.Span"], first);
        assert_eq!(p.structs.len(), 1);
    }

    #[test]
    fn structs_and_enums_share_the_resolved_type_name() {
        for first in ["struct Shape(u8)", "struct Shape", "copy enum Shape { Round }"] {
            for second in ["struct example.Shape {}", "enum example.Shape { Flat }"] {
                let mut p = Program::default();
                let source = format!("namespace example\n{first}\n{second}");
                p.load_source("types.blood", source.as_bytes(), "example");
                assert_eq!(p.errors, ["types.blood:3: duplicate type `example.Shape` (first defined at types.blood:2)"]);
                assert_eq!(p.structs.len() + p.enums.len(), 1);
            }
        }
    }

    #[test]
    fn same_type_name_in_a_different_namespace_is_independent() {
        let mut p = Program::default();
        p.load_source("a.blood", b"namespace example.a\nstruct Span {}", "example");
        p.load_source("b.blood", b"namespace example.b\nenum Span { Empty }", "example");
        assert!(p.errors.is_empty());
        assert_ne!(p.items["example.a.Span"], p.items["example.b.Span"]);
    }

    #[test]
    fn types_can_replace_a_prelude_definition_once() {
        let mut p = Program::default();
        p.load_source(PRELUDE_FILE, b"namespace std\nenum Ordering { Less, Equal, Greater }", "std");
        p.load_source("order.blood", b"namespace std\ncopy enum Ordering { Less, Equal, Greater }", "std");
        assert!(p.errors.is_empty());
        let first = p.items["std.Ordering"];
        p.load_source("extra.blood", b"namespace std\nenum Ordering { Other }", "std");
        assert_eq!(p.errors, ["extra.blood:2: duplicate type `std.Ordering` (first defined at order.blood:2)"]);
        assert_eq!(p.items["std.Ordering"], first);
    }

    #[test]
    fn duplicate_functions_report_both_sites_and_keep_the_first_body() {
        let mut p = Program::default();
        p.load_source("a.blood", b"namespace optic\nfn sample(x: f64, y: bool) -> f64 { x }", "optic");
        let first = p.items["optic.sample"];
        p.load_source("b.blood", b"namespace optic\n\nfn sample(x: f64, y: f64) -> f64 { x*y }", "optic");

        assert_eq!(p.errors, ["b.blood:3: duplicate function `optic.sample` (first defined at a.blood:2)"]);
        assert_eq!(p.items["optic.sample"], first);
        assert_eq!(p.fns.len(), 1);
    }

    #[test]
    fn duplicate_functions_use_the_resolved_name() {
        let mut p = Program::default();
        p.load_source("a.blood", b"namespace optic\nfn sample() {}\nfn optic.sample() {}", "optic");

        assert_eq!(p.errors, ["a.blood:3: duplicate function `optic.sample` (first defined at a.blood:2)"]);
    }

    #[test]
    fn functions_can_share_a_name_in_different_namespaces() {
        let mut p = Program::default();
        p.load_source("a.blood", b"namespace optic.red\nfn sample() {}", "optic");
        p.load_source("b.blood", b"namespace optic.blue\nfn sample() {}", "optic");

        assert!(p.errors.is_empty());
        assert_ne!(p.items["optic.red.sample"], p.items["optic.blue.sample"]);
    }

    #[test]
    fn a_function_can_replace_a_prelude_definition_once() {
        let mut p = Program::default();
        p.load_source(PRELUDE_FILE, b"namespace std\nfn id(n: u64) -> u64 { n }", "std");
        p.load_source("id.blood", b"namespace std\nfn id(n: u64) -> u64 { n }", "std");
        assert!(p.errors.is_empty());

        p.load_source("other.blood", b"namespace std\nfn id() {}", "std");
        assert_eq!(p.errors, ["other.blood:2: duplicate function `std.id` (first defined at id.blood:2)"]);
    }

    #[test]
    fn duplicate_constant_across_files_reports_both_declarations() {
        let mut p = Program::default();
        p.load_source("draw.blood", b"namespace bonk\nconst DETAIL: u32 =\n    0x425576", "bonk");
        let original = p.items["bonk.DETAIL"];
        p.load_source("menu.blood", b"namespace bonk\n\nconst DETAIL: i32 = 200", "bonk");

        assert_eq!(p.errors, ["menu.blood:3: duplicate constant `bonk.DETAIL` (first defined at draw.blood:2)"]);
        assert_eq!(p.items["bonk.DETAIL"], original);
    }

    #[test]
    fn duplicate_constant_uses_the_full_name() {
        let mut p = Program::default();
        p.load_source("draw.blood", b"namespace bonk\nconst DETAIL = 1\nconst bonk.DETAIL = 2", "bonk");

        assert_eq!(p.errors, ["draw.blood:3: duplicate constant `bonk.DETAIL` (first defined at draw.blood:2)"]);
    }

    #[test]
    fn constants_can_share_a_name_in_different_namespaces() {
        let mut p = Program::default();
        p.load_source("draw.blood", b"namespace draw\nconst DETAIL = 1", "bonk");
        p.load_source("menu.blood", b"namespace menu\nconst DETAIL = 2", "bonk");

        assert!(p.errors.is_empty());
        assert_ne!(p.items["draw.DETAIL"], p.items["menu.DETAIL"]);
    }

    #[test]
    fn prelude_constants_can_be_overridden() {
        let mut p = Program::new();
        let original = p.items["std.os.EPERM"];
        p.load_source("os.blood", b"namespace std.os\nconst EPERM: i32 = 42", "std");

        assert!(p.errors.is_empty());
        assert_ne!(p.items["std.os.EPERM"], original);

        p.load_source("other.blood", b"namespace std.os\nconst EPERM: i32 = 43", "std");
        assert_eq!(p.errors, ["other.blood:2: duplicate constant `std.os.EPERM` (first defined at os.blood:2)"]);
    }
}
