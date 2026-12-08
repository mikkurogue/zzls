//! Lightweight declaration scanner on top of the tokenizer.

use std::path::PathBuf;
use std::sync::OnceLock;

use super::tokenizer::{tokenize, Tag, Token};

/// Half-open token index range.
pub type TokRange = (usize, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerKind {
    Struct,
    Enum,
    Union,
    /// `union(enum)` or `union(Tag)`: members are both fields and tags
    TaggedUnion,
    Opaque,
    ErrorSet,
}

/// A container: the file root (`open == None`) or a `{ ... }` body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContainerRef {
    pub open: Option<usize>,
    pub kind: ContainerKind,
}

impl ContainerRef {
    pub const ROOT: ContainerRef = ContainerRef { open: None, kind: ContainerKind::Struct };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymKind {
    Const,
    Var,
    Fn,
    Field,
    /// Enum value / error set member / tag-only union member
    Tag,
    Param,
    /// Payload capture: `|x|`
    Capture,
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub kind: SymKind,
    pub is_pub: bool,
    pub doc: Option<String>,
    /// Token index of the name
    pub name_tok: usize,
    /// Type annotation (`: T`), field type, param type
    pub type_range: Option<TokRange>,
    /// Initializer / default value
    pub value_range: Option<TokRange>,
    /// fn only
    pub params: Vec<Symbol>,
    pub return_range: Option<TokRange>,
    pub body: Option<TokRange>,
    /// For captures: the expression being captured from and the capture index.
    pub capture_of: Option<(TokRange, usize, CaptureSource)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureSource {
    /// `if (opt) |x|`, `while (it.next()) |x|`, `orelse`/`catch |e|`
    Unwrap,
    /// `for (items) |x|`
    ForElem,
    /// `switch (u) { .tag => |x| }`
    Switch,
}

impl Symbol {
    fn new(name: String, kind: SymKind, name_tok: usize) -> Self {
        Symbol {
            name,
            kind,
            is_pub: false,
            doc: None,
            name_tok,
            type_range: None,
            value_range: None,
            params: vec![],
            return_range: None,
            body: None,
            capture_of: None,
        }
    }
}

pub struct ParsedFile {
    pub path: Option<PathBuf>,
    pub src: String,
    pub toks: Vec<Token>,
    root_members: OnceLock<Vec<Symbol>>,
}

impl ParsedFile {
    pub fn new(path: Option<PathBuf>, src: String) -> Self {
        let toks = tokenize(&src);
        ParsedFile { path, src, toks, root_members: OnceLock::new() }
    }

    pub fn len(&self) -> usize {
        self.toks.len()
    }

    pub fn text(&self, i: usize) -> &str {
        match self.toks.get(i) {
            Some(t) => &self.src[t.start..t.end],
            None => "",
        }
    }

    pub fn tag(&self, i: usize) -> Option<Tag> {
        self.toks.get(i).map(|t| t.tag)
    }

    pub fn is(&self, i: usize, s: &str) -> bool {
        i < self.toks.len() && self.text(i) == s
    }

    /// Identifier text with `@"..."` quoting removed.
    pub fn ident(&self, i: usize) -> &str {
        let t = self.text(i);
        if t.starts_with("@\"") && t.ends_with('"') && t.len() >= 3 {
            &t[2..t.len() - 1]
        } else {
            t
        }
    }

    pub fn is_ident(&self, i: usize) -> bool {
        self.tag(i) == Some(Tag::Ident)
    }

    /// Index of the first token whose start is >= `offset`.
    pub fn tok_at_offset(&self, offset: usize) -> usize {
        self.toks.partition_point(|t| t.start < offset)
    }

    /// Index of the matching closing bracket for the opener at `open`.
    /// Returns `len()` when unbalanced.
    pub fn matching(&self, open: usize) -> usize {
        let (o, c) = match self.text(open) {
            "(" => ("(", ")"),
            "[" => ("[", "]"),
            "{" => ("{", "}"),
            _ => return open,
        };
        let mut depth = 0i32;
        let mut i = open;
        while i < self.toks.len() {
            if self.toks[i].tag == Tag::Punct {
                let t = self.text(i);
                if t == o {
                    depth += 1;
                } else if t == c {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
            }
            i += 1;
        }
        self.toks.len()
    }

    /// Index of the matching opening bracket for the closer at `close`.
    pub fn matching_back(&self, close: usize) -> Option<usize> {
        let (o, c) = match self.text(close) {
            ")" => ("(", ")"),
            "]" => ("[", "]"),
            "}" => ("{", "}"),
            _ => return None,
        };
        let mut depth = 0i32;
        let mut i = close as isize;
        while i >= 0 {
            let iu = i as usize;
            if self.toks[iu].tag == Tag::Punct {
                let t = self.text(iu);
                if t == c {
                    depth += 1;
                } else if t == o {
                    depth -= 1;
                    if depth == 0 {
                        return Some(iu);
                    }
                }
            }
            i -= 1;
        }
        None
    }

    /// Source text spanned by a token range, with whitespace collapsed.
    pub fn range_text(&self, r: TokRange) -> String {
        if r.0 >= r.1 || r.0 >= self.toks.len() {
            return String::new();
        }
        let end = r.1.min(self.toks.len());
        let s = &self.src[self.toks[r.0].start..self.toks[end - 1].end];
        let mut out = String::with_capacity(s.len());
        let mut last_ws = false;
        for line in s.lines() {
            let l = line.trim();
            if l.starts_with("//") && !l.starts_with("///") {
                continue;
            }
            for ch in l.chars() {
                if ch.is_whitespace() {
                    if !last_ws {
                        out.push(' ');
                    }
                    last_ws = true;
                } else {
                    out.push(ch);
                    last_ws = false;
                }
            }
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        }
        out.trim().replace("( ", "(").replace(" )", ")").replace(" ,", ",")
    }

    /// Skip forward from `i` to the first token at bracket depth 0 that is one
    /// of `stops` (or the end bound). Brackets are skipped as units.
    pub fn skip_to(&self, mut i: usize, end: usize, stops: &[&str]) -> usize {
        while i < end {
            if self.toks[i].tag == Tag::Punct {
                let t = self.text(i);
                if stops.contains(&t) {
                    return i;
                }
                if t == "(" || t == "[" || t == "{" {
                    i = self.matching(i).min(end);
                } else if t == ")" || t == "]" || t == "}" {
                    // unbalanced closer: belongs to an outer scope
                    return i;
                }
            }
            i += 1;
        }
        end
    }

    pub fn root_members(&self) -> &[Symbol] {
        self.root_members
            .get_or_init(|| scan_members(self, 0, self.toks.len(), ContainerKind::Struct))
    }

    /// Token range of a container's members.
    pub fn container_range(&self, c: ContainerRef) -> TokRange {
        match c.open {
            None => (0, self.toks.len()),
            Some(o) => (o + 1, self.matching(o)),
        }
    }

    pub fn members(&self, c: ContainerRef) -> Vec<Symbol> {
        match c.open {
            None => self.root_members().to_vec(),
            Some(_) => {
                let (s, e) = self.container_range(c);
                scan_members(self, s, e, c.kind)
            }
        }
    }

    /// If token `i` starts a container type expression (`struct {`,
    /// `packed struct(u8) {`, `union(enum) {`, `error {` ...), return it.
    pub fn container_at(&self, mut i: usize) -> Option<ContainerRef> {
        while self.is(i, "extern") || self.is(i, "packed") {
            i += 1;
        }
        let kind = match self.text(i) {
            "struct" => ContainerKind::Struct,
            "enum" => ContainerKind::Enum,
            "union" => ContainerKind::Union,
            "opaque" => ContainerKind::Opaque,
            "error" => ContainerKind::ErrorSet,
            _ => return None,
        };
        if self.tag(i) != Some(Tag::Keyword) {
            return None;
        }
        let mut j = i + 1;
        let mut kind = kind;
        if self.is(j, "(") {
            if kind == ContainerKind::Union {
                kind = ContainerKind::TaggedUnion;
            }
            j = self.matching(j) + 1;
        }
        if self.is(j, "{") {
            Some(ContainerRef { open: Some(j), kind })
        } else {
            None
        }
    }

    /// LSP position (0-based line, UTF-16 column) of a byte offset.
    pub fn position(&self, byte: usize) -> (u32, u32) {
        let byte = byte.min(self.src.len());
        let before = &self.src[..byte];
        let line = before.matches('\n').count();
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col: usize = self.src[line_start..byte].chars().map(char::len_utf16).sum();
        (line as u32, col as u32)
    }

    /// Text of the `//!` doc comment at the top of the file.
    pub fn file_doc(&self) -> Option<String> {
        let lines: Vec<&str> = self
            .toks
            .iter()
            .take_while(|t| t.tag == Tag::ContainerDoc)
            .map(|t| {
                let s = self.src[t.start..t.end].trim_start_matches("//!");
                s.strip_prefix(' ').unwrap_or(s)
            })
            .collect();
        if lines.is_empty() { None } else { Some(lines.join("\n")) }
    }

    /// Collect doc comment text ending right before token `i`.
    fn doc_before(&self, i: usize) -> Option<String> {
        let mut j = i;
        let mut lines = Vec::new();
        while j > 0 && self.toks[j - 1].tag == Tag::DocComment {
            j -= 1;
            lines.push(self.text(j).trim_start_matches("///").strip_prefix(' ').unwrap_or_else(|| self.text(j).trim_start_matches("///")));
        }
        if lines.is_empty() {
            return None;
        }
        lines.reverse();
        Some(lines.join("\n"))
    }
}

/// Scan the members of a container whose body spans token range `[start, end)`.
pub fn scan_members(pf: &ParsedFile, start: usize, end: usize, kind: ContainerKind) -> Vec<Symbol> {
    let mut out = Vec::new();
    let mut i = start;
    let end = end.min(pf.len());

    while i < end {
        let tag = pf.toks[i].tag;
        if matches!(tag, Tag::DocComment | Tag::ContainerDoc) {
            i += 1;
            continue;
        }
        let decl_start = i;
        let mut is_pub = false;

        // modifiers
        loop {
            match pf.text(i) {
                "pub" => {
                    is_pub = true;
                    i += 1;
                }
                "export" | "inline" | "noinline" | "threadlocal" => i += 1,
                "extern" => {
                    i += 1;
                    if pf.tag(i) == Some(Tag::Str) {
                        i += 1;
                    }
                }
                _ => break,
            }
        }

        let t = pf.text(i);
        match t {
            "const" | "var" if pf.tag(i) == Some(Tag::Keyword) => {
                let sk = if t == "const" { SymKind::Const } else { SymKind::Var };
                if let Some(sym) = parse_var_decl(pf, i, end, sk) {
                    let next = sym.value_range.map(|r| r.1).or(sym.type_range.map(|r| r.1)).unwrap_or(i + 2);
                    let mut sym = sym;
                    sym.is_pub = is_pub;
                    sym.doc = pf.doc_before(decl_start);
                    out.push(sym);
                    i = pf.skip_to(next, end, &[";"]) + 1;
                } else {
                    i = pf.skip_to(i + 1, end, &[";"]) + 1;
                }
            }
            "fn" if pf.tag(i) == Some(Tag::Keyword) => {
                let (sym, next) = parse_fn(pf, i, end);
                if let Some(mut sym) = sym {
                    sym.is_pub = is_pub;
                    sym.doc = pf.doc_before(decl_start);
                    out.push(sym);
                }
                i = next;
            }
            "test" | "comptime" if pf.tag(i) == Some(Tag::Keyword) && !(t == "comptime" && pf.is_ident(i + 1)) => {
                let j = pf.skip_to(i + 1, end, &["{", ";"]);
                i = if pf.is(j, "{") { pf.matching(j) + 1 } else { j + 1 };
            }
            "usingnamespace" => {
                i = pf.skip_to(i + 1, end, &[";"]) + 1;
            }
            _ => {
                // field or tag
                let mut k = i;
                if pf.is(k, "comptime") {
                    k += 1;
                }
                if pf.is_ident(k) {
                    let name = pf.ident(k).to_string();
                    let mut sym = Symbol::new(name, SymKind::Tag, k);
                    sym.doc = pf.doc_before(decl_start);
                    sym.is_pub = true;
                    let mut j = k + 1;
                    if pf.is(j, ":") && kind != ContainerKind::Enum && kind != ContainerKind::ErrorSet {
                        let ty_end = pf.skip_to(j + 1, end, &[",", "="]);
                        sym.kind = SymKind::Field;
                        sym.type_range = Some((j + 1, ty_end));
                        j = ty_end;
                    } else if kind == ContainerKind::Struct {
                        // a bare identifier in a struct: tuple-ish / garbage; still a field
                        sym.kind = SymKind::Field;
                    }
                    if pf.is(j, "=") {
                        let v_end = pf.skip_to(j + 1, end, &[","]);
                        sym.value_range = Some((j + 1, v_end));
                        j = v_end;
                    }
                    if matches!(kind, ContainerKind::Union | ContainerKind::TaggedUnion) && sym.kind == SymKind::Tag {
                        sym.kind = SymKind::Field;
                    }
                    out.push(sym);
                    i = pf.skip_to(j, end, &[",", ";"]) + 1;
                } else {
                    i = pf.skip_to(i + 1, end, &[",", ";"]) + 1;
                }
            }
        }
    }

    out
}

/// Parse `const name: T = value` starting at the `const`/`var` token.
fn parse_var_decl(pf: &ParsedFile, i: usize, end: usize, kind: SymKind) -> Option<Symbol> {
    if !pf.is_ident(i + 1) {
        return None;
    }
    let mut sym = Symbol::new(pf.ident(i + 1).to_string(), kind, i + 1);
    let mut j = i + 2;
    if pf.is(j, ":") {
        let ty_end = pf.skip_to(j + 1, end, &["=", ";"]);
        sym.type_range = Some((j + 1, ty_end));
        j = ty_end;
    }
    // align(...) / linksection(...) / addrspace(...)
    while pf.is(j, "align") || pf.is(j, "linksection") || pf.is(j, "addrspace") || pf.is(j, "callconv") {
        j += 1;
        if pf.is(j, "(") {
            j = pf.matching(j) + 1;
        }
    }
    if pf.is(j, "=") {
        let v_end = pf.skip_to(j + 1, end, &[";"]);
        sym.value_range = Some((j + 1, v_end));
    }
    Some(sym)
}

/// Parse a fn declaration starting at the `fn` keyword. Returns the symbol (if
/// named) and the token index after the declaration.
pub fn parse_fn(pf: &ParsedFile, i: usize, end: usize) -> (Option<Symbol>, usize) {
    let mut j = i + 1;
    let name_tok = if pf.is_ident(j) { Some(j) } else { None };
    if name_tok.is_some() {
        j += 1;
    }
    if !pf.is(j, "(") {
        return (None, pf.skip_to(j, end, &[";", "}"]) + 1);
    }
    let close = pf.matching(j);
    let params = parse_params(pf, j + 1, close.min(end));
    j = close + 1;

    // return type: up to `{` (body) or `;` (extern/proto) at depth 0,
    // skipping braces that belong to the type (`error{...}`, `struct {...}`)
    let ret_start = j;
    while j < end {
        let t = pf.text(j);
        if pf.toks[j].tag == Tag::Punct {
            if t == ";" || t == "," || t == ")" || t == "}" {
                break;
            }
            if t == "(" || t == "[" {
                j = pf.matching(j) + 1;
                continue;
            }
            if t == "{" {
                // brace belongs to the type if the previous token opens a type
                let prev = if j > 0 { pf.text(j - 1) } else { "" };
                let type_brace = matches!(prev, "error" | "struct" | "enum" | "union" | "opaque")
                    || (prev == ")" && {
                        let o = pf.matching_back(j - 1).unwrap_or(0);
                        o > 0 && matches!(pf.text(o - 1), "enum" | "union" | "struct")
                    });
                if type_brace {
                    j = pf.matching(j) + 1;
                    continue;
                }
                break;
            }
        }
        j += 1;
    }
    let ret = (ret_start, j);
    let (body, next) = if pf.is(j, "{") {
        let c = pf.matching(j);
        (Some((j + 1, c)), c + 1)
    } else {
        (None, j + 1)
    };

    let sym = name_tok.map(|nt| {
        let mut s = Symbol::new(pf.ident(nt).to_string(), SymKind::Fn, nt);
        s.params = params;
        s.return_range = Some(strip_fn_suffixes(pf, ret));
        s.body = body;
        s
    });
    (sym, next)
}

/// Drop `callconv(..)`, `align(..)`, `linksection(..)` prefixes from a return type range.
fn strip_fn_suffixes(pf: &ParsedFile, mut r: TokRange) -> TokRange {
    while r.0 < r.1 && matches!(pf.text(r.0), "callconv" | "align" | "linksection" | "addrspace") {
        r.0 += 1;
        if pf.is(r.0, "(") {
            r.0 = pf.matching(r.0) + 1;
        }
    }
    r
}

fn parse_params(pf: &ParsedFile, start: usize, end: usize) -> Vec<Symbol> {
    let mut out = Vec::new();
    let mut i = start;
    while i < end {
        while matches!(pf.tag(i), Some(Tag::DocComment)) {
            i += 1;
        }
        let pstart = i;
        while pf.is(i, "comptime") || pf.is(i, "noalias") {
            i += 1;
        }
        let pend = pf.skip_to(i, end, &[","]);
        if pf.is_ident(i) && pf.is(i + 1, ":") {
            let mut s = Symbol::new(pf.ident(i).to_string(), SymKind::Param, i);
            s.type_range = Some((i + 2, pend));
            out.push(s);
        } else if pend > pstart {
            // unnamed param (fn type) or `...`
            let mut s = Symbol::new(String::new(), SymKind::Param, i);
            s.type_range = Some((i, pend));
            out.push(s);
        }
        i = pend + 1;
    }
    out
}

/// Visible local symbols at `cursor` inside a block body `[start, end)`.
/// Walks statements forward, tracking nested blocks; symbols declared in
/// blocks that closed before the cursor are dropped.
pub fn locals_before(pf: &ParsedFile, start: usize, end: usize, cursor: usize) -> Vec<Symbol> {
    let mut scopes: Vec<Vec<Symbol>> = vec![vec![]];
    let mut pending_captures: Vec<Symbol> = vec![];
    let mut i = start;
    let stop = cursor.min(end);

    while i < stop {
        let t = pf.text(i);
        let tag = pf.toks[i].tag;
        match (tag, t) {
            (Tag::Punct, "{") => {
                // a container literal inside a function: its members are not locals
                if i > 0 && pf.container_at_brace(i) {
                    let c = pf.matching(i);
                    if c < stop {
                        i = c + 1;
                        continue;
                    }
                    // cursor is inside the nested container: locals so far stay visible
                    break;
                }
                let mut frame = Vec::new();
                frame.append(&mut pending_captures);
                scopes.push(frame);
            }
            (Tag::Punct, "}") => {
                if scopes.len() > 1 {
                    scopes.pop();
                }
                pending_captures.clear();
            }
            (Tag::Punct, ";") => {
                // captures without braces (`catch |e| return e;`) end at the statement
                pending_captures.clear();
            }
            (Tag::Punct, "|") => {
                let caps = parse_capture(pf, i, stop);
                if let Some((syms, close)) = caps {
                    if close >= stop {
                        break;
                    }
                    if pf.is(close + 1, "{") {
                        pending_captures.extend(syms);
                    } else {
                        // braceless body: visible in the rest of the enclosing block
                        // (slightly over-approximates, which is fine for completion)
                        scopes.last_mut().unwrap().extend(syms);
                    }
                    i = close + 1;
                    continue;
                }
            }
            (Tag::Keyword, "const") | (Tag::Keyword, "var") => {
                let sk = if t == "const" { SymKind::Const } else { SymKind::Var };
                if let Some(mut sym) = parse_var_decl(pf, i, end, sk) {
                    sym.doc = pf.doc_before(i);
                    // Only visible after its declaration ends, but completion
                    // while typing the initializer would otherwise suggest it.
                    let decl_end = sym.value_range.map(|r| r.1).unwrap_or(i + 2);
                    if decl_end < stop {
                        scopes.last_mut().unwrap().push(sym);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    // innermost scope wins on name clashes: emit innermost first
    let mut out = Vec::new();
    for frame in scopes.into_iter().rev() {
        for s in frame.into_iter().rev() {
            if !out.iter().any(|o: &Symbol| o.name == s.name) {
                out.push(s);
            }
        }
    }
    out
}

impl ParsedFile {
    fn container_at_brace(&self, brace: usize) -> bool {
        let prev = self.text(brace - 1);
        if matches!(prev, "struct" | "enum" | "union" | "opaque") {
            return true;
        }
        if prev == ")" {
            if let Some(o) = self.matching_back(brace - 1) {
                return o > 0 && matches!(self.text(o - 1), "struct" | "enum" | "union");
            }
        }
        false
    }
}

/// Parse a payload capture `|a, *b|` starting at the opening `|` at `open`.
/// Returns the captured symbols and the index of the closing `|`.
fn parse_capture(pf: &ParsedFile, open: usize, end: usize) -> Option<(Vec<Symbol>, usize)> {
    // the token before `|` must close a condition `)` or be `else`/`catch`/`=>`
    let prev = if open > 0 { pf.text(open - 1) } else { return None };
    let src = match prev {
        ")" => {
            let o = pf.matching_back(open - 1)?;
            let kw = if o > 0 { pf.text(o - 1) } else { "" };
            match kw {
                "for" => Some(CaptureSource::ForElem),
                "if" | "while" => Some(CaptureSource::Unwrap),
                _ => None,
            }
            .map(|s| (s, (o + 1, open - 1)))
        }
        "catch" | "orelse" | "else" => Some((CaptureSource::Unwrap, (open - 1, open - 1))),
        "=>" => Some((CaptureSource::Switch, (open - 1, open - 1))),
        _ => None,
    }?;
    let mut syms = Vec::new();
    let mut j = open + 1;
    let mut idx = 0;
    while j < end && !pf.is(j, "|") {
        if pf.is_ident(j) {
            let mut s = Symbol::new(pf.ident(j).to_string(), SymKind::Capture, j);
            // for (a, b) |x, y| -> each capture binds to the matching operand
            let operand = if src.0 == CaptureSource::ForElem {
                nth_operand(pf, src.1, idx).unwrap_or(src.1)
            } else {
                src.1
            };
            s.capture_of = Some((operand, idx, src.0));
            syms.push(s);
            idx += 1;
        } else if pf.is(j, ",") {
            // counted on identifiers
        } else if !pf.is(j, "*") {
            return None;
        }
        j += 1;
    }
    if j >= end && !pf.is(j, "|") {
        return None;
    }
    Some((syms, j))
}

/// The `n`th comma-separated operand within a token range.
pub fn nth_operand(pf: &ParsedFile, r: TokRange, n: usize) -> Option<TokRange> {
    let mut i = r.0;
    let mut k = 0;
    while i < r.1 {
        let e = pf.skip_to(i, r.1, &[","]);
        if k == n {
            return Some((i, e));
        }
        k += 1;
        i = e + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_members() {
        let src = r#"
//! file doc
const std = @import("std");
/// A point.
pub const Point = struct {
    x: f32,
    y: f32 = 0,

    pub fn len(self: Point) f32 { return self.x; }
};
pub fn main() !void {}
fn err() error{Oops}!u8 { return 1; }
test "t" { const zz = 1; }
pub extern "c" fn puts(s: [*:0]const u8) c_int;
"#;
        let pf = ParsedFile::new(None, src.to_string());
        let names: Vec<_> = pf.root_members().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["std", "Point", "main", "err", "puts"]);
        let point = &pf.root_members()[1];
        assert_eq!(point.doc.as_deref(), Some("A point."));
        assert!(point.is_pub);
        let c = pf.container_at(point.value_range.unwrap().0).unwrap();
        let members = pf.members(c);
        let names: Vec<_> = members.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert_eq!(names, vec![("x", SymKind::Field), ("y", SymKind::Field), ("len", SymKind::Fn)]);
        let err = &pf.root_members()[3];
        assert_eq!(pf.range_text(err.return_range.unwrap()), "error{Oops}!u8");
        assert!(err.body.is_some());
    }

    #[test]
    fn enum_members() {
        let src = "const E = enum(u8) { a, b = 3, c, pub fn f() void {} };";
        let pf = ParsedFile::new(None, src.to_string());
        let e = &pf.root_members()[0];
        let c = pf.container_at(e.value_range.unwrap().0).unwrap();
        assert_eq!(c.kind, ContainerKind::Enum);
        let m: Vec<_> = pf.members(c).iter().map(|s| (s.name.clone(), s.kind)).collect();
        assert_eq!(
            m,
            vec![
                ("a".into(), SymKind::Tag),
                ("b".into(), SymKind::Tag),
                ("c".into(), SymKind::Tag),
                ("f".into(), SymKind::Fn)
            ]
        );
    }

    #[test]
    fn locals() {
        let src = "fn f(a: u8) void {\n const x = 1;\n { const hidden = 2; }\n if (opt) |val| {\n  const y = 3;\n  CURSOR\n }\n}";
        let pf = ParsedFile::new(None, src.to_string());
        let f = &pf.root_members()[0];
        let cursor = pf.tok_at_offset(src.find("CURSOR").unwrap());
        let body = f.body.unwrap();
        let names: Vec<_> = locals_before(&pf, body.0, body.1, cursor).into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["y", "val", "x"]);
    }
}
