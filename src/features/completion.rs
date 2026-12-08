//! Completion provider.
//!
//! Contexts handled:
//! - `@`            builtins of the installed Zig version, with signatures/docs
//! - `@import("`    std/builtin/root, build.zig modules, relative files
//! - `expr.`        members of whatever `expr` resolves to (types, instances,
//!                  imports, std namespaces, generic containers, captures...)
//! - `.` alone      enum literals / decl literals / struct-init fields inferred
//!                  from the expected type (annotations, `==`, switch, calls,
//!                  `return`, struct init)
//! - otherwise      locals, params, container decls, keywords, primitives

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tower_lsp_server::ls_types::*;

use crate::analysis::parse::{ContainerKind, SymKind, Symbol};
use crate::analysis::resolve::{lists_tags, Resolved, is_primitive_type};
use crate::analysis::tokenizer::{Tag, KEYWORDS};
use crate::analysis::{Analyzer, Builtin, ParsedFile};
use crate::document::Document;

pub struct CompletionContext<'a> {
    pub document: &'a Document,
    pub position: Position,
    pub workspace_root: Option<&'a Path>,
    pub analyzer: &'a Analyzer,
    pub builtins: &'a [Builtin],
    /// Client supports snippet insert text.
    pub snippets: bool,
}

// sort_text prefixes: lower sorts first
const SORT_LOCAL: &str = "0";
const SORT_MEMBER: &str = "1";
const SORT_DECL: &str = "2";
const SORT_KEYWORD: &str = "3";
const SORT_TYPE: &str = "4";
const SORT_SNIPPET: &str = "5";

pub fn provide_completions(ctx: CompletionContext) -> Vec<CompletionItem> {
    let text = ctx.document.get_text();
    let cursor = ctx.document.position_to_byte(ctx.position).min(text.len());
    let path = ctx.document.uri().to_file_path().map(|p| p.into_owned());
    let pf = Arc::new(ParsedFile::new(path.clone(), text));
    let src = pf.src.as_str();
    let bytes = src.as_bytes();

    // Inside a string or comment?
    let tok_idx = pf.tok_at_offset(cursor);
    if tok_idx > 0 {
        let t = pf.toks[tok_idx - 1];
        if t.start < cursor && (cursor < t.end || unterminated(src, t.start, t.end)) {
            match t.tag {
                Tag::Str => {
                    if tok_idx >= 3 && pf.is(tok_idx - 2, "(") && pf.is(tok_idx - 3, "@import") {
                        return import_completions(&ctx, &pf, t.start + 1, cursor);
                    }
                    if tok_idx >= 3 && pf.is(tok_idx - 2, "(") && pf.is(tok_idx - 3, "@embedFile") {
                        return file_completions(&ctx, &pf, t.start + 1, cursor, &[]);
                    }
                    return vec![];
                }
                Tag::Char | Tag::DocComment | Tag::ContainerDoc => return vec![],
                _ => {}
            }
        }
    }
    if in_line_comment(src, cursor) {
        return vec![];
    }

    // Identifier prefix being typed
    let mut word_start = cursor;
    while word_start > 0 && (bytes[word_start - 1].is_ascii_alphanumeric() || bytes[word_start - 1] == b'_') {
        word_start -= 1;
    }

    // `@buil|`
    if word_start > 0 && bytes[word_start - 1] == b'@' {
        return builtin_completions(&ctx, word_start - 1, cursor);
    }

    // `expr.|` (allowing whitespace/newlines before the dot for chained calls)
    let mut k = word_start;
    while k > 0 && bytes[k - 1].is_ascii_whitespace() {
        k -= 1;
    }
    if k > 0 && bytes[k - 1] == b'.' && !(k > 1 && bytes[k - 2] == b'.') {
        let dot_tok = pf.tok_at_offset(k - 1);
        if !pf.is(dot_tok, ".") {
            return vec![];
        }
        let start = chain_start(&pf, dot_tok);
        if start < dot_tok {
            return member_completions(&ctx, &pf, (start, dot_tok));
        }
        return dot_literal_completions(&ctx, &pf, dot_tok);
    }

    general_completions(&ctx, &pf, tok_idx.min(pf.tok_at_offset(word_start)))
}

pub(crate) fn unterminated(src: &str, start: usize, end: usize) -> bool {
    let s = &src[start..end];
    if s.starts_with("\\\\") || s.starts_with("//") {
        return true;
    }
    s.len() < 2 || !(s.ends_with('"') || s.ends_with('\'')) || s.ends_with("\\\"")
}

fn in_line_comment(src: &str, cursor: usize) -> bool {
    let line_start = src[..cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line = &src[line_start..cursor];
    let mut in_str = false;
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'/' if !in_str && i + 1 < b.len() && b[i + 1] == b'/' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Walk back from the dot at `dot_tok` over a member-access chain:
/// `a.b(c)[0].?.d` -> index of `a`.
pub(crate) fn chain_start(pf: &ParsedFile, dot_tok: usize) -> usize {
    let mut i = dot_tok;
    while i > 0 {
        let p = i - 1;
        let t = pf.text(p);
        match t {
            ")" | "]" | "}" => match pf.matching_back(p) {
                Some(o) => {
                    i = o;
                    // `{` of a struct init / `(` of a call: include the callee
                    if o > 0 && (pf.is_ident(o - 1) || pf.tag(o - 1) == Some(Tag::Builtin) || matches!(pf.text(o - 1), ")" | "]")) {
                        continue;
                    }
                    if t == "}" {
                        // `.{ ... }.` or a block: not a resolvable chain
                        return dot_tok;
                    }
                    break;
                }
                None => return dot_tok,
            },
            "?" | "*" if p > 0 && pf.is(p - 1, ".") => i = p - 1,
            "." => i = p,
            _ => {
                let tag = pf.tag(p);
                if tag == Some(Tag::Ident) || tag == Some(Tag::Builtin) {
                    i = p;
                    if p > 0 && pf.is(p - 1, ".") && !(p > 1 && pf.is(p - 2, ".")) {
                        // `.a.b` where the leading `.` starts an enum literal
                        if p >= 2 && (pf.is_ident(p - 2) || matches!(pf.text(p - 2), ")" | "]" | "}" | "?" | "*")) {
                            continue;
                        }
                    }
                    break;
                }
                break;
            }
        }
    }
    // a chain must start with an identifier, builtin or container
    if i < dot_tok && (pf.is_ident(i) || pf.tag(i) == Some(Tag::Builtin)) {
        i
    } else {
        dot_tok
    }
}

// ------------------------------------------------------------------ members

fn member_completions(ctx: &CompletionContext, pf: &Arc<ParsedFile>, expr: (usize, usize)) -> Vec<CompletionItem> {
    let Some(r) = ctx.analyzer.resolve_expr(pf, expr, 0) else {
        return vec![];
    };
    members_of(ctx, pf, &r)
}

fn members_of(ctx: &CompletionContext, current: &Arc<ParsedFile>, r: &Resolved) -> Vec<CompletionItem> {
    let same_file = r.file.path.is_some() && r.file.path == current.path || Arc::ptr_eq(&r.file, current);
    let kind = r.container.kind;
    let mut items = Vec::new();
    for m in r.file.members(r.container) {
        if m.name.is_empty() || (!same_file && !m.is_pub) {
            continue;
        }
        let show = if r.instance {
            match m.kind {
                SymKind::Field => true,
                SymKind::Fn => takes_self(ctx, &r.file, &m, r),
                _ => false,
            }
        } else {
            match m.kind {
                SymKind::Const | SymKind::Var | SymKind::Fn => true,
                SymKind::Tag => lists_tags(kind),
                _ => false,
            }
        };
        if !show {
            continue;
        }
        let is_method = r.instance && m.kind == SymKind::Fn;
        items.push(symbol_item(ctx, &r.file, &m, SORT_MEMBER, is_method));
    }
    items
}

/// Does `f`'s first parameter look like a receiver of container `r`
/// (i.e. can it be called with method syntax on an instance)?
fn takes_self(ctx: &CompletionContext, file: &Arc<ParsedFile>, f: &Symbol, r: &Resolved) -> bool {
    let Some(p) = f.params.first() else { return false };
    if p.name == "self" || p.name == "this" {
        return true;
    }
    let Some(t) = p.type_range else { return false };
    let ty = file.range_text(t);
    let ty = ty.trim_start_matches(['*', '?']).trim_start_matches("const ").trim();
    if ty == "Self" || ty == "@This()" || ty == "anytype" || container_name(r).is_some_and(|n| n == ty) {
        return true;
    }
    ctx.analyzer.type_is(file, t, r)
}

// ------------------------------------------------------------ dot literals

pub(crate) enum LiteralMode {
    /// `.foo` where an enum/union/decl-literal is expected
    Tags,
    /// `.{ .foo = ... }` struct-init field names
    Fields,
}

fn dot_literal_completions(ctx: &CompletionContext, pf: &Arc<ParsedFile>, dot_tok: usize) -> Vec<CompletionItem> {
    let Some((r, mode)) = expected_type(ctx.analyzer, pf, dot_tok, 0) else {
        return vec![];
    };
    let same_file = r.file.path == pf.path;
    let mut items = Vec::new();
    let container_name = container_name(&r);
    for m in r.file.members(r.container) {
        if m.name.is_empty() {
            continue;
        }
        let ok = match mode {
            LiteralMode::Fields => m.kind == SymKind::Field,
            LiteralMode::Tags => match m.kind {
                SymKind::Tag => true,
                SymKind::Field => matches!(r.container.kind, ContainerKind::TaggedUnion | ContainerKind::Union),
                // decl literals: `.empty`, `.init(...)`, `.default`
                SymKind::Const | SymKind::Var => {
                    (same_file || m.is_pub) && returns_self(&r.file, m.type_range, container_name.as_deref())
                }
                SymKind::Fn => (same_file || m.is_pub) && returns_self(&r.file, m.return_range, container_name.as_deref()),
                _ => false,
            },
        };
        if !ok {
            continue;
        }
        let mut item = symbol_item(ctx, &r.file, &m, SORT_MEMBER, false);
        if matches!(mode, LiteralMode::Fields) && ctx.snippets {
            item.insert_text = Some(format!("{} = $0", m.name));
            item.insert_text_format = Some(InsertTextFormat::SNIPPET);
        }
        items.push(item);
    }
    items
}

/// Name a container is bound to (`const Foo = struct {...}` -> "Foo").
pub(crate) fn container_name(r: &Resolved) -> Option<String> {
    let Some(open) = r.container.open else {
        // file-as-struct: `Foo.zig` is the type `Foo`
        return r.file.path.as_ref()?.file_stem().map(|s| s.to_string_lossy().into_owned());
    };
    // walk back from the keyword to `const NAME =`
    let mut i = open;
    while i > 0 && !r.file.is(i, "=") {
        i -= 1;
        if open - i > 8 {
            return None;
        }
    }
    if i >= 2 && r.file.is_ident(i - 1) {
        Some(r.file.ident(i - 1).to_string())
    } else if i >= 4 && r.file.is(i - 2, ":") {
        None
    } else {
        None
    }
}

fn returns_self(file: &ParsedFile, ty: Option<(usize, usize)>, name: Option<&str>) -> bool {
    let Some(t) = ty else { return false };
    let s = file.range_text(t);
    let s = s.rsplit('!').next().unwrap_or(&s).trim();
    s == "Self" || s == "@This()" || name.is_some_and(|n| s == n)
}

/// Infer the type expected at an anonymous `.` literal.
pub(crate) fn expected_type(a: &Analyzer, pf: &Arc<ParsedFile>, dot_tok: usize, depth: u32) -> Option<(Resolved, LiteralMode)> {
    if depth > 8 || dot_tok == 0 {
        return None;
    }
    let p = dot_tok - 1;
    let prev = pf.text(p);

    // innermost unclosed bracket before the dot
    let opener = {
        let mut i = dot_tok;
        let mut found = None;
        while i > 0 {
            i -= 1;
            match pf.text(i) {
                ")" | "]" | "}" => match pf.matching_back(i) {
                    Some(o) => i = o,
                    None => break,
                },
                "(" | "[" | "{" => {
                    found = Some(i);
                    break;
                }
                ";" => break,
                _ => {}
            }
        }
        found
    };

    match prev {
        "{" | "," => {
            let o = opener?;
            if pf.is(o, "{") {
                // switch prongs: `switch (x) { .a => ..., .|`
                if o > 0 && pf.is(o - 1, ")") {
                    let po = pf.matching_back(o - 1)?;
                    if po > 0 && pf.is(po - 1, "switch") {
                        let r = a.resolve_expr(pf, (po + 1, o - 1), 0)?;
                        return Some((r, LiteralMode::Tags));
                    }
                }
                // `.{ .|` anonymous init: type comes from the context of that `.`
                if o > 0 && pf.is(o - 1, ".") {
                    let (r, _) = expected_type(a, pf, o - 1, depth + 1)?;
                    return Some((r, LiteralMode::Fields));
                }
                // `Foo{ .|` typed init
                let start = chain_start_expr(pf, o);
                if start < o {
                    let r = a.resolve_expr(pf, (start, o), 0)?;
                    if !r.instance {
                        return Some((r, LiteralMode::Fields));
                    }
                }
                return None;
            }
            if pf.is(o, "(") {
                return call_arg_type(a, pf, o, dot_tok).map(|r| (r, LiteralMode::Tags));
            }
            None
        }
        "(" => call_arg_type(a, pf, p, dot_tok).map(|r| (r, LiteralMode::Tags)),
        "=" => {
            // `const x: T = .|`, `field: T = .|`, or `lhs = .|`
            let stmt_start = statement_start(pf, p);
            let mut i = stmt_start;
            while matches!(pf.text(i), "pub" | "const" | "var" | "comptime" | "threadlocal" | "export") {
                i += 1;
            }
            if pf.is_ident(i) && pf.is(i + 1, ":") {
                return a.resolve_type(pf, (i + 2, p), 0).map(|r| (r, LiteralMode::Tags));
            }
            let r = a.resolve_expr(pf, (stmt_start, p), 0)?;
            Some((Resolved { instance: true, ..r }, LiteralMode::Tags))
        }
        "==" | "!=" => {
            let start = chain_start_expr(pf, p);
            let r = a.resolve_expr(pf, (start, p), 0)?;
            Some((r, LiteralMode::Tags))
        }
        "return" => {
            let f = enclosing_fn(pf, p)?;
            let r = a.resolve_type(pf, f.return_range?, 0)?;
            Some((r, LiteralMode::Tags))
        }
        _ => None,
    }
}

/// Start of the expression ending right before token `end` (exclusive).
fn chain_start_expr(pf: &ParsedFile, end: usize) -> usize {
    // reuse chain_start by pretending there is a dot at `end`
    let mut i = end;
    while i > 0 {
        let p = i - 1;
        match pf.text(p) {
            ")" | "]" => match pf.matching_back(p) {
                Some(o) => i = o,
                None => break,
            },
            "." => i = p,
            "?" | "*" if p > 0 && pf.is(p - 1, ".") => i = p - 1,
            _ if pf.is_ident(p) || pf.tag(p) == Some(Tag::Builtin) => {
                i = p;
                if !(p > 0 && pf.is(p - 1, ".")) {
                    break;
                }
            }
            _ => break,
        }
    }
    i
}

fn statement_start(pf: &ParsedFile, from: usize) -> usize {
    let mut i = from;
    while i > 0 {
        let p = i - 1;
        match pf.text(p) {
            ";" | "{" | "}" => return i,
            ")" | "]" => match pf.matching_back(p) {
                Some(o) => i = o,
                None => return i,
            },
            "," if pf.tag(p) == Some(Tag::Punct) => return i,
            _ => i = p,
        }
    }
    0
}

/// Type of the argument at the position of `dot_tok` in the call whose `(` is `open`.
fn call_arg_type(a: &Analyzer, pf: &Arc<ParsedFile>, open: usize, dot_tok: usize) -> Option<Resolved> {
    let callee_start = chain_start_expr(pf, open);
    if callee_start >= open || pf.tag(callee_start) == Some(Tag::Builtin) {
        return None;
    }
    let mut arg_idx = 0;
    let mut i = open + 1;
    while i < dot_tok {
        match pf.text(i) {
            "(" | "[" | "{" => i = pf.matching(i),
            "," => arg_idx += 1,
            _ => {}
        }
        i += 1;
    }
    let (file, f, on_instance) = a.resolve_callee(pf, (callee_start, open))?;
    let skip = if on_instance && !f.params.is_empty() { 1 } else { 0 };
    let param = f.params.get(arg_idx + skip)?;
    a.resolve_type(&file, param.type_range?, 0)
}

/// The innermost fn whose body contains token `pos`.
fn enclosing_fn(pf: &ParsedFile, pos: usize) -> Option<Symbol> {
    let mut members = pf.root_members().to_vec();
    let mut best = None;
    for _ in 0..32 {
        let mut next = None;
        for m in &members {
            if let Some(b) = m.body {
                if b.0 <= pos && pos <= b.1 {
                    best = Some(m.clone());
                    // nested containers inside the body
                    let mut i = b.0;
                    while i < pos {
                        if let Some(c) = pf.container_at(i) {
                            let o = c.open.unwrap();
                            let close = pf.matching(o);
                            if o < pos && pos <= close {
                                next = Some(c);
                                break;
                            }
                            i = close.max(i);
                        }
                        i += 1;
                    }
                    break;
                }
            }
            if let Some(v) = m.value_range {
                if v.0 <= pos && pos <= v.1 {
                    let mut i = v.0;
                    while i < pos {
                        if let Some(c) = pf.container_at(i) {
                            let o = c.open.unwrap();
                            let close = pf.matching(o);
                            if o < pos && pos <= close {
                                next = Some(c);
                                break;
                            }
                            i = close.max(i);
                        }
                        i += 1;
                    }
                    break;
                }
            }
        }
        match next {
            Some(c) => members = pf.members(c),
            None => break,
        }
    }
    best
}

// ---------------------------------------------------------------- general

fn general_completions(ctx: &CompletionContext, pf: &Arc<ParsedFile>, pos: usize) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let a = ctx.analyzer;

    let frames_syms = a.visible_symbols(pf, pos);
    let mut has_std = false;
    for s in &frames_syms {
        if matches!(s.kind, SymKind::Field | SymKind::Tag) {
            continue;
        }
        if s.name == "std" {
            has_std = true;
        }
        let sort = match s.kind {
            SymKind::Param | SymKind::Capture => SORT_LOCAL,
            _ if is_local(pf, s) => SORT_LOCAL,
            _ => SORT_DECL,
        };
        items.push(symbol_item(ctx, pf, s, sort, false));
    }

    for kw in KEYWORDS {
        items.push(CompletionItem {
            label: kw.to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            sort_text: Some(format!("{SORT_KEYWORD}{kw}")),
            ..Default::default()
        });
    }

    for (v, d) in [
        ("true", "bool"),
        ("false", "bool"),
        ("null", "@TypeOf(null)"),
        ("undefined", "@TypeOf(undefined)"),
    ] {
        items.push(CompletionItem {
            label: v.to_string(),
            kind: Some(CompletionItemKind::CONSTANT),
            detail: Some(d.to_string()),
            sort_text: Some(format!("{SORT_KEYWORD}{v}")),
            ..Default::default()
        });
    }

    for (t, d) in PRIMITIVE_DOCS {
        items.push(CompletionItem {
            label: t.to_string(),
            kind: Some(CompletionItemKind::TYPE_PARAMETER),
            detail: Some(d.to_string()),
            sort_text: Some(format!("{SORT_TYPE}{t}")),
            ..Default::default()
        });
    }

    if !has_std {
        let insert_at = pf
            .toks
            .iter()
            .take_while(|t| t.tag == Tag::ContainerDoc)
            .last()
            .map(|t| t.end + 1)
            .unwrap_or(0)
            .min(pf.src.len());
        items.push(CompletionItem {
            label: "std".to_string(),
            kind: Some(CompletionItemKind::MODULE),
            detail: Some("const std = @import(\"std\");".to_string()),
            label_details: Some(CompletionItemLabelDetails {
                detail: None,
                description: Some("auto-import".to_string()),
            }),
            additional_text_edits: Some(vec![TextEdit {
                range: Range {
                    start: ctx.document.byte_to_position(insert_at),
                    end: ctx.document.byte_to_position(insert_at),
                },
                new_text: "const std = @import(\"std\");\n".to_string(),
            }]),
            sort_text: Some(format!("{SORT_DECL}std")),
            ..Default::default()
        });
    }

    if ctx.snippets {
        let at_top_level = a.scope_at(pf, pos).iter().all(|f| matches!(f, crate::analysis::resolve::Frame::Container(_)));
        for (label, detail, body, top) in SNIPPETS {
            if *top && !at_top_level {
                continue;
            }
            items.push(CompletionItem {
                label: label.to_string(),
                kind: Some(CompletionItemKind::SNIPPET),
                detail: Some(detail.to_string()),
                insert_text: Some(body.to_string()),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                sort_text: Some(format!("{SORT_SNIPPET}{label}")),
                ..Default::default()
            });
        }
    }

    items
}

fn is_local(pf: &ParsedFile, s: &Symbol) -> bool {
    !pf.root_members().iter().any(|m| m.name_tok == s.name_tok)
}

/// (label, detail, snippet, top-level only)
const SNIPPETS: &[(&str, &str, &str, bool)] = &[
    ("main", "pub fn main", "pub fn main(init: std.process.Init) !void {\n\t${1:_ = init;}$0\n}", true),
    ("fn", "function", "fn ${1:name}(${2}) ${3:void} {\n\t$0\n}", false),
    ("pubfn", "public function", "pub fn ${1:name}(${2}) ${3:void} {\n\t$0\n}", true),
    ("test", "test block", "test \"${1:name}\" {\n\t$0\n}", true),
    ("import", "@import declaration", "const ${1:name} = @import(\"${2:$1}\");", false),
    ("struct", "struct declaration", "const ${1:Name} = struct {\n\t$0\n};", false),
    ("enum", "enum declaration", "const ${1:Name} = enum {\n\t$0\n};", false),
    ("union", "tagged union declaration", "const ${1:Name} = union(enum) {\n\t$0\n};", false),
    ("if", "if block", "if (${1:condition}) {\n\t$0\n}", false),
    ("ifopt", "if with optional capture", "if (${1:optional}) |${2:value}| {\n\t$0\n}", false),
    ("ifelse", "if/else block", "if (${1:condition}) {\n\t$2\n} else {\n\t$0\n}", false),
    ("for", "for loop", "for (${1:items}) |${2:item}| {\n\t$0\n}", false),
    ("fori", "for loop with index", "for (${1:items}, 0..) |${2:item}, ${3:i}| {\n\t$0\n}", false),
    ("while", "while loop", "while (${1:condition}) {\n\t$0\n}", false),
    ("whileopt", "while with optional capture", "while (${1:it.next()}) |${2:item}| {\n\t$0\n}", false),
    ("switch", "switch expression", "switch (${1:value}) {\n\t${2:else} => ${3:{}},\n}", false),
    ("catch", "catch with capture", "catch |${1:err}| ${0:return err}", false),
    ("defer", "defer block", "defer ${0}", false),
    ("errdefer", "errdefer", "errdefer ${0}", false),
    ("print", "std.debug.print", "std.debug.print(\"${1}\\n\", .{${2}});", false),
];

const PRIMITIVE_DOCS: &[(&str, &str)] = &[
    ("i8", "signed 8-bit integer"),
    ("u8", "unsigned 8-bit integer"),
    ("i16", "signed 16-bit integer"),
    ("u16", "unsigned 16-bit integer"),
    ("i32", "signed 32-bit integer"),
    ("u32", "unsigned 32-bit integer"),
    ("i64", "signed 64-bit integer"),
    ("u64", "unsigned 64-bit integer"),
    ("i128", "signed 128-bit integer"),
    ("u128", "unsigned 128-bit integer"),
    ("isize", "signed pointer sized integer"),
    ("usize", "unsigned pointer sized integer"),
    ("c_char", "C char"),
    ("c_short", "C short"),
    ("c_ushort", "C unsigned short"),
    ("c_int", "C int"),
    ("c_uint", "C unsigned int"),
    ("c_long", "C long"),
    ("c_ulong", "C unsigned long"),
    ("c_longlong", "C long long"),
    ("c_ulonglong", "C unsigned long long"),
    ("c_longdouble", "C long double"),
    ("f16", "16-bit float"),
    ("f32", "32-bit float"),
    ("f64", "64-bit float"),
    ("f80", "80-bit float"),
    ("f128", "128-bit float"),
    ("bool", "true or false"),
    ("anyopaque", "type-erased pointee type"),
    ("void", "zero-bit type"),
    ("noreturn", "type of break, continue, return, unreachable"),
    ("type", "the type of types"),
    ("anyerror", "global error set"),
    ("comptime_int", "comptime-known integer"),
    ("comptime_float", "comptime-known float"),
    ("anytype", "inferred parameter type"),
];

// --------------------------------------------------------------- builtins

fn builtin_completions(ctx: &CompletionContext, at: usize, cursor: usize) -> Vec<CompletionItem> {
    let range = Range {
        start: ctx.document.byte_to_position(at),
        end: ctx.document.byte_to_position(cursor),
    };
    ctx.builtins
        .iter()
        .map(|b| {
            let mut doc = String::new();
            if let Some(sig) = &b.signature {
                doc.push_str(&format!("```zig\n{sig}\n```\n"));
            }
            if let Some(d) = crate::analysis::builtins::deprecation(&b.name) {
                doc.push_str(&format!("**{d}**\n\n"));
            }
            if let Some(d) = &b.doc {
                doc.push_str(d);
            }
            let (new_text, fmt) = if ctx.snippets {
                (b.snippet(), InsertTextFormat::SNIPPET)
            } else {
                (b.name.clone(), InsertTextFormat::PLAIN_TEXT)
            };
            CompletionItem {
                label: b.name.clone(),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: b.signature.clone().map(|s| s.lines().map(str::trim).collect::<Vec<_>>().join(" ")),
                documentation: (!doc.is_empty()).then(|| {
                    Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value: doc })
                }),
                deprecated: Some(crate::analysis::builtins::deprecation(&b.name).is_some()),
                tags: crate::analysis::builtins::deprecation(&b.name).map(|_| vec![CompletionItemTag::DEPRECATED]),
                filter_text: Some(b.name.clone()),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text })),
                insert_text_format: Some(fmt),
                ..Default::default()
            }
        })
        .collect()
}

// ---------------------------------------------------------------- imports

fn import_completions(ctx: &CompletionContext, pf: &ParsedFile, content_start: usize, cursor: usize) -> Vec<CompletionItem> {
    let range = Range {
        start: ctx.document.byte_to_position(content_start),
        end: ctx.document.byte_to_position(cursor),
    };
    let typed = &pf.src[content_start..cursor];
    let mut items = Vec::new();

    if !typed.contains('/') {
        let mut modules: Vec<(String, &str)> = vec![
            ("std".into(), "Zig standard library"),
            ("builtin".into(), "Compilation options (target, optimize mode, ...)"),
            ("root".into(), "Root source file of the compilation"),
        ];
        if let Some(root) = ctx.workspace_root {
            for m in build_modules(root) {
                if !modules.iter().any(|(n, _)| *n == m) {
                    modules.push((m, "module from build.zig / build.zig.zon"));
                }
            }
        }
        for (name, detail) in modules {
            items.push(CompletionItem {
                label: name.clone(),
                kind: Some(CompletionItemKind::MODULE),
                detail: Some(detail.to_string()),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: name })),
                sort_text: Some(format!("{SORT_LOCAL}")),
                ..Default::default()
            });
        }
    }

    items.extend(file_completions(ctx, pf, content_start, cursor, &["zig", "zon"]));
    items
}

/// Path completions relative to the current file's directory.
/// `exts` empty = any file.
fn file_completions(ctx: &CompletionContext, pf: &ParsedFile, content_start: usize, cursor: usize, exts: &[&str]) -> Vec<CompletionItem> {
    let Some(dir) = pf.path.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf) else {
        return vec![];
    };
    let typed = &pf.src[content_start..cursor];
    let (sub, _partial) = match typed.rfind('/') {
        Some(i) => (&typed[..=i], &typed[i + 1..]),
        None => ("", typed),
    };
    let base: PathBuf = dir.join(sub);
    let range = Range {
        start: ctx.document.byte_to_position(content_start),
        end: ctx.document.byte_to_position(cursor),
    };
    let own = pf.path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_owned());

    let mut items = Vec::new();
    let Ok(entries) = std::fs::read_dir(&base) else { return items };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || matches!(name.as_str(), "zig-out" | "zig-cache" | "node_modules") {
            continue;
        }
        let path = e.path();
        if path.is_dir() {
            items.push(CompletionItem {
                label: format!("{sub}{name}/"),
                kind: Some(CompletionItemKind::FOLDER),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: format!("{sub}{name}/") })),
                command: Some(Command {
                    title: "Trigger suggest".into(),
                    command: "editor.action.triggerSuggest".into(),
                    arguments: None,
                }),
                sort_text: Some(format!("{SORT_DECL}{name}")),
                ..Default::default()
            });
        } else {
            let ext = path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
            if !exts.is_empty() && !exts.contains(&ext.as_str()) {
                continue;
            }
            if sub.is_empty() && own.as_deref() == Some(e.file_name().as_os_str()) {
                continue;
            }
            items.push(CompletionItem {
                label: format!("{sub}{name}"),
                kind: Some(CompletionItemKind::FILE),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: format!("{sub}{name}") })),
                sort_text: Some(format!("{SORT_MEMBER}{name}")),
                ..Default::default()
            });
        }
    }
    items
}

/// Module names a `build.zig` makes importable, and dependencies from `build.zig.zon`.
fn build_modules(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |s: &str| {
        if !s.is_empty() && !out.iter().any(|o: &String| o == s) {
            out.push(s.to_string());
        }
    };
    if let Ok(src) = std::fs::read_to_string(root.join("build.zig")) {
        for pat in ["addModule(\"", "addImport(\"", ".name = \"", "createModule(\""] {
            let mut rest = src.as_str();
            while let Some(i) = rest.find(pat) {
                let after = &rest[i + pat.len()..];
                if let Some(end) = after.find('"') {
                    let name = &after[..end];
                    // `.name = "..."` also names executables; keep only import-looking ones
                    if pat != ".name = \"" || src.contains(&format!("\"{name}\", ")) || rest[..i].trim_end().ends_with('{') {
                        push(name);
                    }
                }
                rest = after;
            }
        }
    }
    if let Ok(src) = std::fs::read_to_string(root.join("build.zig.zon")) {
        let pf = ParsedFile::new(None, src);
        // .dependencies = .{ .name = .{ ... }, ... }
        for i in 0..pf.len() {
            if pf.is(i, ".") && pf.is(i + 1, "dependencies") && pf.is(i + 2, "=") && pf.is(i + 3, ".") && pf.is(i + 4, "{") {
                let close = pf.matching(i + 4);
                let mut j = i + 5;
                while j < close {
                    if pf.is(j, ".") && pf.is_ident(j + 1) && pf.is(j + 2, "=") {
                        push(pf.ident(j + 1));
                        j = pf.skip_to(j + 3, close, &[","]);
                    }
                    j += 1;
                }
                break;
            }
        }
    }
    out
}

// --------------------------------------------------------------- rendering

fn symbol_item(ctx: &CompletionContext, file: &ParsedFile, s: &Symbol, sort: &str, as_method: bool) -> CompletionItem {
    let kind = match s.kind {
        SymKind::Fn => {
            if as_method { CompletionItemKind::METHOD } else { CompletionItemKind::FUNCTION }
        }
        SymKind::Field => CompletionItemKind::FIELD,
        SymKind::Tag => CompletionItemKind::ENUM_MEMBER,
        SymKind::Param | SymKind::Capture => CompletionItemKind::VARIABLE,
        SymKind::Var => CompletionItemKind::VARIABLE,
        SymKind::Const => match s.value_range.and_then(|v| file.container_at(v.0)) {
            Some(c) => match c.kind {
                ContainerKind::Struct | ContainerKind::Opaque => CompletionItemKind::STRUCT,
                ContainerKind::Enum | ContainerKind::ErrorSet => CompletionItemKind::ENUM,
                ContainerKind::Union | ContainerKind::TaggedUnion => CompletionItemKind::STRUCT,
            },
            None => {
                let v = s.value_range.map(|v| file.text(v.0)).unwrap_or("");
                if v == "@import" {
                    CompletionItemKind::MODULE
                } else if s.name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    CompletionItemKind::CLASS
                } else {
                    CompletionItemKind::CONSTANT
                }
            }
        },
    };

    let detail = signature(file, s);
    let mut doc = String::new();
    if let Some(d) = &s.doc {
        doc.push_str(d);
    }

    let mut item = CompletionItem {
        label: s.name.clone(),
        kind: Some(kind),
        detail: Some(detail),
        documentation: (!doc.is_empty()).then(|| {
            Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value: doc })
        }),
        sort_text: Some(format!("{sort}{}", s.name)),
        ..Default::default()
    };

    if s.name.contains(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) || is_primitive_type(&s.name) || crate::analysis::tokenizer::is_keyword(&s.name) {
        item.insert_text = Some(format!("@\"{}\"", s.name));
    }

    if s.kind == SymKind::Fn {
        let params: Vec<&Symbol> = s.params.iter().skip(if as_method { 1 } else { 0 }).collect();
        if ctx.snippets {
            let args: Vec<String> = params
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let n = if p.name.is_empty() { format!("arg{}", i + 1) } else { p.name.clone() };
                    format!("${{{}:{}}}", i + 1, n)
                })
                .collect();
            item.insert_text = Some(format!("{}({})", item.insert_text.as_deref().unwrap_or(&s.name), args.join(", ")));
            item.insert_text_format = Some(InsertTextFormat::SNIPPET);
        }
        let sig: Vec<String> = params.iter().map(|p| param_text(file, p)).collect();
        item.label_details = Some(CompletionItemLabelDetails {
            detail: Some(format!("({})", sig.join(", "))),
            description: s.return_range.map(|r| file.range_text(r)),
        });
    } else if let Some(t) = s.type_range {
        item.label_details = Some(CompletionItemLabelDetails {
            detail: None,
            description: Some(truncate(&file.range_text(t), 40)),
        });
    }

    item
}

fn param_text(file: &ParsedFile, p: &Symbol) -> String {
    let t = p.type_range.map(|r| file.range_text(r)).unwrap_or_default();
    let mut prefix = "";
    if p.name_tok > 0 && file.is(p.name_tok - 1, "comptime") {
        prefix = "comptime ";
    } else if p.name_tok > 0 && file.is(p.name_tok - 1, "noalias") {
        prefix = "noalias ";
    }
    if p.name.is_empty() { t } else { format!("{prefix}{}: {}", p.name, t) }
}

/// Human readable declaration signature.
pub fn signature(file: &ParsedFile, s: &Symbol) -> String {
    match s.kind {
        SymKind::Fn => {
            let params: Vec<String> = s.params.iter().map(|p| param_text(file, p)).collect();
            let ret = s.return_range.map(|r| file.range_text(r)).unwrap_or_default();
            format!("fn {}({}) {}", s.name, params.join(", "), ret)
        }
        SymKind::Const | SymKind::Var => {
            let kw = if s.kind == SymKind::Const { "const" } else { "var" };
            let mut out = format!("{kw} {}", s.name);
            if let Some(t) = s.type_range {
                out.push_str(&format!(": {}", file.range_text(t)));
            }
            if let Some(v) = s.value_range {
                let value = match file.container_at(v.0) {
                    Some(c) => {
                        let open = c.open.unwrap();
                        format!("{} {{...}}", file.range_text((v.0, open)))
                    }
                    None => truncate(&file.range_text(v), 60),
                };
                out.push_str(&format!(" = {value}"));
            }
            out
        }
        SymKind::Field | SymKind::Param => {
            let mut out = s.name.clone();
            if let Some(t) = s.type_range {
                out.push_str(&format!(": {}", file.range_text(t)));
            }
            if let Some(v) = s.value_range {
                out.push_str(&format!(" = {}", truncate(&file.range_text(v), 40)));
            }
            out
        }
        SymKind::Tag => match s.value_range {
            Some(v) => format!("{} = {}", s.name, file.range_text(v)),
            None => s.name.clone(),
        },
        SymKind::Capture => format!("|{}|", s.name),
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n).collect();
        format!("{t}…")
    }
}
