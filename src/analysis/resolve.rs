//! Best-effort name and type resolution across files.
//!
//! The goal is to answer "what container does this expression refer to, and is
//! it a type or a value of that type?" well enough to offer member completions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use super::parse::{
    locals_before, nth_operand, CaptureSource, ContainerKind, ContainerRef, ParsedFile, SymKind,
    Symbol, TokRange,
};
use super::tokenizer::Tag;

const MAX_DEPTH: u32 = 24;

/// What an expression resolved to.
#[derive(Clone)]
pub struct Resolved {
    pub file: Arc<ParsedFile>,
    pub container: ContainerRef,
    /// `true` for a value of the container type, `false` for the type itself.
    pub instance: bool,
}

/// A lexical scope frame.
#[derive(Clone)]
pub enum Frame {
    Locals(Vec<Symbol>),
    Container(ContainerRef),
}

/// Result of resolving a name or a chain step.
#[derive(Clone)]
enum Cur {
    Res(Resolved),
    Func { file: Arc<ParsedFile>, sym: Symbol },
}

pub struct Analyzer {
    std_dir: Option<PathBuf>,
    cache: Mutex<HashMap<PathBuf, (Option<SystemTime>, Arc<ParsedFile>)>>,
}

const PRIMITIVES: &[&str] = &[
    "type", "anytype", "anyopaque", "anyerror", "void", "noreturn", "bool", "comptime_int",
    "comptime_float", "isize", "usize", "c_char", "c_short", "c_ushort", "c_int", "c_uint",
    "c_long", "c_ulong", "c_longlong", "c_ulonglong", "c_longdouble", "f16", "f32", "f64",
    "f80", "f128",
];

pub fn is_primitive_type(s: &str) -> bool {
    if PRIMITIVES.contains(&s) {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 2 && (b[0] == b'i' || b[0] == b'u') && b[1..].iter().all(|c| c.is_ascii_digit())
}

impl Analyzer {
    pub fn new(std_dir: Option<PathBuf>) -> Self {
        Analyzer { std_dir, cache: Mutex::new(HashMap::new()) }
    }

    /// Load and parse a file from disk, cached by modification time.
    pub fn load(&self, path: &Path) -> Option<Arc<ParsedFile>> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        if let Some((t, pf)) = self.cache.lock().unwrap().get(&path) {
            if *t == mtime {
                return Some(pf.clone());
            }
        }
        let src = std::fs::read_to_string(&path).ok()?;
        let pf = Arc::new(ParsedFile::new(Some(path.clone()), src));
        self.cache.lock().unwrap().insert(path, (mtime, pf.clone()));
        Some(pf)
    }

    /// Resolve the target of `@import("name")` from a file.
    pub fn import_path(&self, from: &ParsedFile, name: &str) -> Option<PathBuf> {
        match name {
            "std" => self.std_dir.as_ref().map(|d| d.join("std.zig")),
            "builtin" | "root" => None,
            _ if name.ends_with(".zig") || name.ends_with(".zon") => {
                let dir = from.path.as_ref()?.parent()?;
                Some(dir.join(name))
            }
            _ => None,
        }
    }

    // ---------------------------------------------------------------- scopes

    /// Scope frames visible at token `pos`, innermost first.
    pub fn scope_at(&self, pf: &ParsedFile, pos: usize) -> Vec<Frame> {
        let mut frames = vec![Frame::Container(ContainerRef::ROOT)];
        let mut members = pf.root_members().to_vec();

        for _ in 0..64 {
            let mut next: Option<ContainerRef> = None;
            for m in &members {
                if let Some(body) = m.body {
                    if body.0 <= pos && pos <= body.1 {
                        frames.push(Frame::Locals(m.params.clone()));
                        frames.push(Frame::Locals(locals_before(pf, body.0, body.1, pos)));
                        next = innermost_container(pf, body, pos);
                        break;
                    }
                }
                if m.kind == SymKind::Fn {
                    // inside the parameter list / return type: params are visible
                    if let (Some(p), Some(r)) = (m.params.first(), m.return_range) {
                        if p.name_tok <= pos && pos <= r.1 {
                            frames.push(Frame::Locals(m.params.clone()));
                            break;
                        }
                    }
                }
                for r in [m.value_range, m.type_range].into_iter().flatten() {
                    if r.0 <= pos && pos <= r.1 {
                        next = innermost_container(pf, r, pos);
                    }
                }
                if next.is_some() {
                    break;
                }
            }
            match next {
                Some(c) => {
                    frames.push(Frame::Container(c));
                    members = pf.members(c);
                }
                None => break,
            }
        }
        frames.reverse();
        frames
    }

    /// Symbols visible at `pos` (locals first, then containers outward).
    pub fn visible_symbols(&self, pf: &ParsedFile, pos: usize) -> Vec<Symbol> {
        let mut out: Vec<Symbol> = Vec::new();
        for f in self.scope_at(pf, pos) {
            let syms = match f {
                Frame::Locals(l) => l,
                Frame::Container(c) => pf.members(c),
            };
            for s in syms {
                if s.name.is_empty() || out.iter().any(|o| o.name == s.name) {
                    continue;
                }
                out.push(s);
            }
        }
        out
    }

    pub fn lookup(&self, pf: &ParsedFile, pos: usize, name: &str) -> Option<Symbol> {
        for f in self.scope_at(pf, pos) {
            match f {
                Frame::Locals(l) => {
                    if let Some(s) = l.into_iter().find(|s| s.name == name) {
                        return Some(s);
                    }
                }
                Frame::Container(c) => {
                    let found = if c.open.is_none() {
                        pf.root_members().iter().find(|s| s.name == name).cloned()
                    } else {
                        pf.members(c).into_iter().find(|s| s.name == name)
                    };
                    if let Some(s) = found {
                        // fields and tags are not in scope by bare name
                        if !matches!(s.kind, SymKind::Field | SymKind::Tag) {
                            return Some(s);
                        }
                    }
                }
            }
        }
        None
    }

    pub fn enclosing_container(&self, pf: &ParsedFile, pos: usize) -> ContainerRef {
        for f in self.scope_at(pf, pos) {
            if let Frame::Container(c) = f {
                return c;
            }
        }
        ContainerRef::ROOT
    }

    // ------------------------------------------------------------ resolution

    /// Resolve a symbol declared in `file` to a container.
    pub fn resolve_symbol(&self, file: &Arc<ParsedFile>, sym: &Symbol, depth: u32) -> Option<Resolved> {
        if depth > MAX_DEPTH {
            return None;
        }
        match sym.kind {
            SymKind::Const | SymKind::Var => {
                if let Some(t) = sym.type_range {
                    if !(file.is(t.0, "type") && t.1 == t.0 + 1) {
                        return self.resolve_type(file, t, depth + 1);
                    }
                }
                let v = sym.value_range?;
                self.resolve_expr(file, v, depth + 1)
            }
            SymKind::Field | SymKind::Param => {
                let t = sym.type_range?;
                self.resolve_type(file, t, depth + 1)
            }
            SymKind::Capture => {
                let (operand, _idx, src) = sym.capture_of?;
                match src {
                    CaptureSource::Unwrap | CaptureSource::ForElem => {
                        if operand.0 >= operand.1 {
                            return None;
                        }
                        let r = self.resolve_expr(file, operand, depth + 1)?;
                        Some(Resolved { instance: true, ..r })
                    }
                    CaptureSource::Switch => None,
                }
            }
            SymKind::Fn | SymKind::Tag => None,
        }
    }

    /// Resolve a value/type expression spanning `range` in `file`.
    pub fn resolve_expr(&self, file: &Arc<ParsedFile>, range: TokRange, depth: u32) -> Option<Resolved> {
        match self.resolve_chain(file, range, depth)? {
            Cur::Res(r) => Some(r),
            Cur::Func { .. } => None,
        }
    }

    /// Resolve a type expression and return an *instance* of it.
    pub fn resolve_type(&self, file: &Arc<ParsedFile>, range: TokRange, depth: u32) -> Option<Resolved> {
        if depth > MAX_DEPTH {
            return None;
        }
        let (mut s, e) = range;
        // error union `E!T` -> T
        let mut j = s;
        while j < e {
            if file.is(j, "!") && file.tag(j) == Some(Tag::Punct) {
                s = j + 1;
            } else if matches!(file.text(j), "(" | "[" | "{") {
                j = file.matching(j);
            }
            j += 1;
        }
        // strip pointer / optional / slice / array prefixes and qualifiers
        loop {
            if s >= e {
                return None;
            }
            match file.text(s) {
                "?" | "*" | "**" | "const" | "volatile" | "allowzero" | "!" => s += 1,
                "[" => s = file.matching(s) + 1,
                "align" | "addrspace" if file.is(s + 1, "(") => s = file.matching(s + 1) + 1,
                _ => break,
            }
        }
        let r = self.resolve_expr(file, (s, e), depth + 1)?;
        Some(Resolved { instance: true, ..r })
    }

    fn resolve_chain(&self, file: &Arc<ParsedFile>, range: TokRange, depth: u32) -> Option<Cur> {
        if depth > MAX_DEPTH {
            return None;
        }
        let (mut i, end) = range;
        while i < end && matches!(file.text(i), "try" | "comptime" | "&" | "nosuspend") {
            i += 1;
        }
        if i >= end {
            return None;
        }

        // primary expression
        let mut cur: Cur = if let Some(c) = file.container_at(i) {
            let close = file.matching(c.open.unwrap());
            i = close + 1;
            Cur::Res(Resolved { file: file.clone(), container: c, instance: false })
        } else {
            match file.tag(i)? {
                Tag::Builtin => {
                    let name = file.text(i);
                    if !file.is(i + 1, "(") {
                        return None;
                    }
                    let close = file.matching(i + 1);
                    let args = (i + 2, close.min(end));
                    i = close + 1;
                    match name {
                        "@import" => {
                            if file.tag(args.0) != Some(Tag::Str) {
                                return None;
                            }
                            let lit = file.text(args.0);
                            let lit = lit.trim_matches('"');
                            let path = self.import_path(file, lit)?;
                            let target = self.load(&path)?;
                            Cur::Res(Resolved { file: target, container: ContainerRef::ROOT, instance: false })
                        }
                        "@This" => Cur::Res(Resolved {
                            file: file.clone(),
                            container: self.enclosing_container(file, args.0),
                            instance: false,
                        }),
                        "@as" => {
                            let t = nth_operand(file, args, 0)?;
                            Cur::Res(self.resolve_type(file, t, depth + 1)?)
                        }
                        "@TypeOf" | "@constCast" | "@volatileCast" | "@alignCast" => {
                            let r = self.resolve_expr(file, nth_operand(file, args, 0)?, depth + 1)?;
                            let instance = name != "@TypeOf" && r.instance;
                            Cur::Res(Resolved { instance, ..r })
                        }
                        "@fieldParentPtr" => {
                            // result type comes from context; not resolvable here
                            return None;
                        }
                        _ => return None,
                    }
                }
                // array literal `[_]T{ ... }` / `[N]T{ ... }`: a value whose
                // elements are `T` (arrays are transparent for completion)
                Tag::Punct if file.is(i, "[") => {
                    let ty_start = file.matching(i) + 1;
                    let brace = file.skip_to(ty_start, end, &["{"]);
                    if brace >= end {
                        return None;
                    }
                    let r = self.resolve_type(file, (ty_start, brace), depth + 1)?;
                    i = file.matching(brace) + 1;
                    Cur::Res(r)
                }
                Tag::Ident => {
                    let name = file.ident(i).to_string();
                    if is_primitive_type(&name) {
                        return None;
                    }
                    let sym = self.lookup(file, i, &name)?;
                    i += 1;
                    self.symbol_cur(file, sym, depth + 1)?
                }
                _ => return None,
            }
        };

        // suffixes
        while i < end {
            match file.text(i) {
                "." => {
                    let n = i + 1;
                    if file.is(n, "?") || file.is(n, "*") {
                        i += 2;
                        continue;
                    }
                    if !file.is_ident(n) {
                        return None;
                    }
                    let name = file.ident(n).to_string();
                    let Cur::Res(r) = &cur else { return None };
                    cur = self.member(r, &name, depth + 1)?;
                    i += 2;
                }
                "(" => {
                    let close = file.matching(i);
                    cur = match &cur {
                        Cur::Func { file: f, sym } => Cur::Res(self.resolve_return(f, sym, depth + 1)?),
                        Cur::Res(_) => return None,
                    };
                    i = close + 1;
                }
                "{" => {
                    let close = file.matching(i);
                    let Cur::Res(r) = &cur else { return None };
                    cur = Cur::Res(Resolved { instance: true, ..r.clone() });
                    i = close + 1;
                }
                "[" => {
                    i = file.matching(i) + 1;
                }
                _ => break,
            }
        }
        Some(cur)
    }

    /// Look up `name` as a member of a resolved container.
    fn member(&self, r: &Resolved, name: &str, depth: u32) -> Option<Cur> {
        let members = r.file.members(r.container);
        let m = members.into_iter().find(|m| m.name == name)?;
        match m.kind {
            SymKind::Fn => Some(Cur::Func { file: r.file.clone(), sym: m }),
            SymKind::Tag => Some(Cur::Res(Resolved { instance: true, ..r.clone() })),
            SymKind::Field => {
                if r.instance {
                    Some(Cur::Res(self.resolve_type(&r.file, m.type_range?, depth + 1)?))
                } else {
                    None
                }
            }
            _ => self.symbol_cur(&r.file, m, depth + 1),
        }
    }

    /// Like `resolve_symbol`, but keeps fn values: `const Alias = someFn;`
    /// resolves to the fn so that `Alias(T)` can be followed.
    fn symbol_cur(&self, file: &Arc<ParsedFile>, sym: Symbol, depth: u32) -> Option<Cur> {
        if depth > MAX_DEPTH {
            return None;
        }
        match sym.kind {
            SymKind::Fn => Some(Cur::Func { file: file.clone(), sym }),
            SymKind::Const if sym.type_range.is_none() => self.resolve_chain(file, sym.value_range?, depth + 1),
            _ => Some(Cur::Res(self.resolve_symbol(file, &sym, depth)?)),
        }
    }

    /// Whether the type expression `ty` (in `file`) denotes the container `r`.
    pub fn type_is(&self, file: &Arc<ParsedFile>, ty: TokRange, r: &Resolved) -> bool {
        match self.resolve_type(file, ty, 0) {
            Some(t) => t.container == r.container && (Arc::ptr_eq(&t.file, &r.file) || (t.file.path.is_some() && t.file.path == r.file.path)),
            None => false,
        }
    }

    /// Resolve the result of calling `sym`.
    fn resolve_return(&self, file: &Arc<ParsedFile>, sym: &Symbol, depth: u32) -> Option<Resolved> {
        let ret = sym.return_range?;
        let is_type = file.is(ret.0, "type") && ret.1 == ret.0 + 1;
        if is_type {
            // generic type constructor: find `return <expr>;` in the body
            let body = sym.body?;
            let mut i = body.0;
            while i < body.1 {
                if file.is(i, "return") && file.tag(i) == Some(Tag::Keyword) {
                    let e = file.skip_to(i + 1, body.1, &[";"]);
                    if let Some(r) = self.resolve_expr(file, (i + 1, e), depth + 1) {
                        return Some(Resolved { instance: false, ..r });
                    }
                    i = e;
                }
                i += 1;
            }
            return None;
        }
        self.resolve_type(file, ret, depth + 1)
    }

    /// Resolve a fn symbol by name chain (for call-argument inference).
    pub fn resolve_callee(&self, file: &Arc<ParsedFile>, range: TokRange) -> Option<(Arc<ParsedFile>, Symbol, bool)> {
        // `a.b.c(` where c is a fn
        let (s, e) = range;
        if e <= s {
            return None;
        }
        if e - s == 1 {
            let sym = self.lookup(file, s, file.ident(s))?;
            return (sym.kind == SymKind::Fn).then(|| (file.clone(), sym, false));
        }
        if !file.is(e - 2, ".") || !file.is_ident(e - 1) {
            return None;
        }
        let base = self.resolve_expr(file, (s, e - 2), 0)?;
        let m = base.file.members(base.container).into_iter().find(|m| m.name == file.ident(e - 1))?;
        (m.kind == SymKind::Fn).then(|| (base.file.clone(), m, base.instance))
    }
}

/// The outermost container literal inside `range` that contains `pos`.
fn innermost_container(pf: &ParsedFile, range: TokRange, pos: usize) -> Option<ContainerRef> {
    let mut i = range.0;
    while i < range.1.min(pos) {
        if let Some(c) = pf.container_at(i) {
            let open = c.open.unwrap();
            let close = pf.matching(open);
            if open < pos && pos <= close {
                return Some(c);
            }
            i = close.max(i) + 1;
            continue;
        }
        i += 1;
    }
    None
}

/// Kinds of container for which a type-level access lists its tags.
pub fn lists_tags(k: ContainerKind) -> bool {
    matches!(k, ContainerKind::Enum | ContainerKind::ErrorSet)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_at(src: &str, expr_end_marker: &str) -> Option<(Resolved, Vec<String>)> {
        let a = Analyzer::new(None);
        let pf = Arc::new(ParsedFile::new(None, src.to_string()));
        let off = src.find(expr_end_marker).unwrap();
        // expression: tokens from the start of the line up to the marker's `.`
        let end = pf.tok_at_offset(off);
        let mut start = end;
        while start > 0 && (pf.is_ident(start - 1) || pf.is(start - 1, ".") || pf.is(start - 1, ")") || pf.is(start - 1, "(")) {
            if pf.is(start - 1, ")") {
                start = pf.matching_back(start - 1).unwrap();
                continue;
            }
            start -= 1;
        }
        let r = a.resolve_expr(&pf, (start, end), 0)?;
        let names = r.file.members(r.container).into_iter().map(|m| m.name).collect();
        Some((r, names))
    }

    #[test]
    fn resolves_struct_instance_via_init() {
        let src = r#"
const Foo = struct {
    a: u32,
    const Self = @This();
    pub fn init() Self { return .{ .a = 1 }; }
    pub fn get(self: *Self) u32 { return self.a; }
};
pub fn main() void {
    var f = Foo.init();
    f@
}
"#;
        let (r, names) = resolve_at(src, "@\n}").unwrap();
        assert!(r.instance);
        assert_eq!(names, vec!["a", "Self", "init", "get"]);
    }

    #[test]
    fn resolves_generic_and_captures() {
        let src = r#"
fn List(comptime T: type) type {
    return struct {
        items: []T,
        pub fn append(self: *@This(), x: T) void { _ = self; _ = x; }
    };
}
const Item = struct { id: u32 };
fn f(maybe: ?*Item, xs: []const Item) void {
    var l: List(u8) = undefined;
    if (maybe) |m| {
        for (xs) |x| {
            l@ m@ x@
        }
    }
}
"#;
        let (r, names) = resolve_at(src, "@ m@").unwrap();
        assert!(r.instance);
        assert_eq!(names, vec!["items", "append"]);
        let (_, names) = resolve_at(src, "@ x@").unwrap();
        assert_eq!(names, vec!["id"]);
        let (_, names) = resolve_at(src, "@\n").unwrap();
        assert_eq!(names, vec!["id"]);
    }
}
