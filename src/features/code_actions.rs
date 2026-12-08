//! Code actions: quick fixes for zig's diagnostics, deprecated-builtin
//! rewrites, organize imports and fix-all.
//!
//! Fixes are keyed off the exact messages Zig 0.17 emits, and every fix
//! re-checks the source at the diagnostic's location before producing an edit,
//! so a stale diagnostic (published before the user edited the text) never
//! produces a bogus edit.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use tower_lsp_server::ls_types::*;

use crate::analysis::parse::{parse_fn, SymKind};
use crate::analysis::tokenizer::Tag;
use crate::analysis::{Analyzer, ParsedFile};
use crate::document::Document;

pub struct ActionContext<'a> {
    pub document: &'a Document,
    pub range: Range,
    /// Diagnostics the client sent with the request (those under the cursor).
    pub diagnostics: &'a [Diagnostic],
    /// Everything last published for the document (used by fix-all).
    pub all_diagnostics: &'a [Diagnostic],
    pub only: Option<&'a [CodeActionKind]>,
    pub analyzer: &'a Analyzer,
    /// Whether the installed Zig has `@backingInt` (0.17+).
    pub has_backing_int: bool,
}

pub const FIX_ALL_KIND: CodeActionKind = CodeActionKind::new("source.fixAll.zzls");

/// A byte-range replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

impl Edit {
    fn insert(at: usize, text: impl Into<String>) -> Self {
        Edit { start: at, end: at, text: text.into() }
    }
    fn replace(start: usize, end: usize, text: impl Into<String>) -> Self {
        Edit { start, end, text: text.into() }
    }
}

struct Fix {
    title: String,
    kind: CodeActionKind,
    edits: Vec<Edit>,
    preferred: bool,
    diagnostic: Option<Diagnostic>,
}

pub fn code_actions(ctx: ActionContext) -> Vec<CodeActionOrCommand> {
    let text = ctx.document.get_text();
    let path = ctx.document.uri().to_file_path().map(|p| p.into_owned());
    let pf = Arc::new(ParsedFile::new(path, text));

    let mut fixes = Vec::new();
    for d in ctx.diagnostics {
        fixes.extend(fixes_for(&ctx, &pf, d));
    }

    // Deprecated builtins under the cursor/selection (there may be no
    // diagnostic if the client did not send zzls' hints back).
    let sel = (
        ctx.document.position_to_byte(ctx.range.start),
        ctx.document.position_to_byte(ctx.range.end),
    );
    for (i, t) in pf.toks.iter().enumerate() {
        if t.end >= sel.0 && t.start <= sel.1 {
            if let Some(f) = deprecated_builtin_fix(&ctx, &pf, i) {
                if !fixes.iter().any(|x| x.edits == f.edits) {
                    fixes.push(f);
                }
            }
        }
    }

    if let Some(f) = organize_imports(&pf) {
        fixes.push(f);
    }
    if let Some(f) = fix_all(&ctx, &pf) {
        fixes.push(f);
    }

    fixes
        .into_iter()
        .filter(|f| kind_allowed(&f.kind, ctx.only))
        .map(|f| CodeActionOrCommand::CodeAction(to_lsp(ctx.document, f)))
        .collect()
}

fn kind_allowed(kind: &CodeActionKind, only: Option<&[CodeActionKind]>) -> bool {
    match only {
        None => {
            // Source actions are only returned when asked for explicitly,
            // so they don't clutter the lightbulb menu.
            !kind.as_str().starts_with("source")
        }
        Some(only) => only.iter().any(|o| {
            let o = o.as_str();
            kind.as_str() == o || kind.as_str().starts_with(&format!("{o}."))
        }),
    }
}

fn to_lsp(doc: &Document, f: Fix) -> CodeAction {
    let edits: Vec<TextEdit> = f
        .edits
        .into_iter()
        .map(|e| TextEdit {
            range: Range { start: doc.byte_to_position(e.start), end: doc.byte_to_position(e.end) },
            new_text: e.text,
        })
        .collect();
    CodeAction {
        title: f.title,
        kind: Some(f.kind),
        diagnostics: f.diagnostic.map(|d| vec![d]),
        edit: Some(WorkspaceEdit {
            changes: Some(HashMap::from([(doc.uri().clone(), edits)])),
            ..Default::default()
        }),
        is_preferred: f.preferred.then_some(true),
        ..Default::default()
    }
}

// ------------------------------------------------------------ text helpers

fn line_start(src: &str, at: usize) -> usize {
    src[..at.min(src.len())].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

fn line_end(src: &str, at: usize) -> usize {
    src[at.min(src.len())..].find('\n').map(|i| at + i).unwrap_or(src.len())
}

fn indent_at(src: &str, at: usize) -> &str {
    let s = line_start(src, at);
    let line = &src[s..line_end(src, s)];
    &line[..line.len() - line.trim_start().len()]
}

/// Byte range to delete for removing `[start, end)`; widened to whole lines
/// when nothing else is on them.
fn removal_range(src: &str, start: usize, end: usize) -> (usize, usize) {
    let ls = line_start(src, start);
    let le = line_end(src, end);
    let before_blank = src[ls..start].trim().is_empty();
    let after_blank = src[end..le].trim().is_empty();
    if before_blank && after_blank {
        (ls, (le + 1).min(src.len()))
    } else {
        // also eat one following space so `a; _ = x; b;` stays tidy
        let e = if src[end..].starts_with(' ') { end + 1 } else { end };
        (start, e)
    }
}

/// Token index starting exactly at byte `at`.
fn tok_at(pf: &ParsedFile, at: usize) -> Option<usize> {
    let i = pf.tok_at_offset(at);
    (pf.toks.get(i)?.start == at).then_some(i)
}

fn quoted(msg: &str) -> Option<&str> {
    let s = msg.find('\'')?;
    let e = msg[s + 1..].find('\'')? + s + 1;
    Some(&msg[s + 1..e])
}

// ----------------------------------------------------------- quick fixes

fn quickfix(title: impl Into<String>, edits: Vec<Edit>, preferred: bool, d: &Diagnostic) -> Fix {
    Fix { title: title.into(), kind: CodeActionKind::QUICKFIX, edits, preferred, diagnostic: Some(d.clone()) }
}

fn fixes_for(ctx: &ActionContext, pf: &Arc<ParsedFile>, d: &Diagnostic) -> Vec<Fix> {
    let src = pf.src.as_str();
    let msg = d.message.as_str();
    let start = ctx.document.position_to_byte(d.range.start);
    let end = ctx.document.position_to_byte(d.range.end);
    let Some(tok) = tok_at(pf, start) else { return vec![] };
    let mut out = Vec::new();

    if d.source.as_deref() == Some("zzls") {
        if let Some(f) = deprecated_builtin_fix(ctx, pf, tok) {
            out.push(Fix { diagnostic: Some(d.clone()), kind: CodeActionKind::QUICKFIX, ..f });
        }
        return out;
    }

    if msg.starts_with("unused local constant") || msg.starts_with("unused local variable") {
        if !pf.is_ident(tok) {
            return out;
        }
        let name = pf.text(tok);
        let stmt_end = pf.skip_to(tok, pf.len(), &[";"]);
        if pf.is(stmt_end, ";") {
            let ind = indent_at(src, start);
            out.push(quickfix(
                format!("Discard `{name}` with `_ = {name};`"),
                vec![Edit::insert(pf.toks[stmt_end].end, format!("\n{ind}_ = {name};"))],
                true,
                d,
            ));
            // Removing is only safe when the initializer has no side effects.
            let decl_kw = tok.checked_sub(1).filter(|&k| pf.is(k, "const") || pf.is(k, "var"));
            if let Some(k) = decl_kw {
                let has_call = (tok..stmt_end).any(|i| pf.is(i, "(") || pf.tag(i) == Some(Tag::Builtin));
                if !has_call {
                    let (s, e) = removal_range(src, pf.toks[k].start, pf.toks[stmt_end].end);
                    out.push(quickfix(format!("Remove unused `{name}`"), vec![Edit::replace(s, e, "")], false, d));
                }
            }
        }
    } else if msg.starts_with("unused function parameter") {
        if !pf.is_ident(tok) {
            return out;
        }
        let name = pf.text(tok);
        if let Some(open) = fn_body_open(pf, tok) {
            let close = pf.matching(open);
            let ind = indent_at(src, pf.toks[open].start).to_string();
            let same_line = close < pf.len() && !src[pf.toks[open].end..pf.toks[close].start].contains('\n');
            let edit = if same_line {
                // `{}` -> `{\n    _ = x;\n}`
                Edit::replace(
                    pf.toks[open].end,
                    pf.toks[close].start,
                    format!("\n{ind}    _ = {name};\n{ind}"),
                )
            } else {
                Edit::insert(pf.toks[open].end, format!("\n{ind}    _ = {name};"))
            };
            out.push(quickfix(format!("Discard `{name}` with `_ = {name};`"), vec![edit], true, d));
        }
        out.push(quickfix(
            format!("Rename `{name}` to `_`"),
            vec![Edit::replace(pf.toks[tok].start, pf.toks[tok].end, "_")],
            false,
            d,
        ));
    } else if msg.starts_with("unused capture") {
        if pf.is_ident(tok) {
            out.push(quickfix(
                format!("Rename `{}` to `_`", pf.text(tok)),
                vec![Edit::replace(pf.toks[tok].start, pf.toks[tok].end, "_")],
                true,
                d,
            ));
        }
    } else if msg.starts_with("local variable is never mutated") {
        if tok > 0 && pf.is(tok - 1, "var") {
            let v = pf.toks[tok - 1];
            out.push(quickfix("Change `var` to `const`", vec![Edit::replace(v.start, v.end, "const")], true, d));
        }
    } else if msg.starts_with("pointless discard of") {
        // `_ = x;`
        if tok >= 2 && pf.is(tok - 1, "=") && pf.is(tok - 2, "_") && pf.is(tok + 1, ";") {
            let (s, e) = removal_range(src, pf.toks[tok - 2].start, pf.toks[tok + 1].end);
            out.push(quickfix("Remove pointless discard", vec![Edit::replace(s, e, "")], true, d));
        }
    } else if msg.starts_with("switch must handle all possibilities") {
        out.extend(switch_fixes(pf, tok, d));
    } else if msg.starts_with("error union") && msg.contains("is ignored") {
        out.push(quickfix("Add `try`", vec![Edit::insert(start, "try ")], true, d));
        out.push(quickfix("Add `catch unreachable`", vec![Edit::insert(end, " catch unreachable")], false, d));
    } else if msg.starts_with("value of type") && msg.ends_with("ignored") {
        out.push(quickfix("Discard value with `_ = `", vec![Edit::insert(start, "_ = ")], true, d));
    } else if msg.starts_with("use of undeclared identifier") {
        if let Some(name) = quoted(msg) {
            out.extend(import_fixes(ctx, pf, name, d));
        }
    }
    out
}

/// The `{` of the body of the fn whose parameter list contains token `param`.
fn fn_body_open(pf: &ParsedFile, param: usize) -> Option<usize> {
    // the `)` closing the parameter list, then its `(`, then `fn [name]`
    let close = pf.skip_to(param, pf.len(), &[")"]);
    let open = pf.matching_back(close)?;
    let fn_kw = if open >= 1 && pf.is(open - 1, "fn") {
        open - 1
    } else if open >= 2 && pf.is(open - 2, "fn") {
        open - 2
    } else {
        return None;
    };
    let (sym, _) = parse_fn(pf, fn_kw, pf.len());
    let body = sym?.body?;
    Some(body.0 - 1)
}

fn switch_fixes(pf: &ParsedFile, sw: usize, d: &Diagnostic) -> Vec<Fix> {
    let src = pf.src.as_str();
    if !pf.is(sw, "switch") || !pf.is(sw + 1, "(") {
        return vec![];
    }
    let open = pf.matching(sw + 1) + 1;
    if !pf.is(open, "{") {
        return vec![];
    }
    let close = pf.matching(open);
    if close >= pf.len() {
        return vec![];
    }

    let missing: Vec<String> = d
        .related_information
        .iter()
        .flatten()
        .filter_map(|r| {
            let m = r.message.as_str();
            if !(m.starts_with("unhandled") && m.contains("value:")) {
                return None;
            }
            let v = quoted(m)?;
            Some(if v.starts_with("error.") {
                v.to_string()
            } else if v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !v.starts_with(|c: char| c.is_ascii_digit()) {
                format!(".{v}")
            } else {
                format!(".@\"{v}\"")
            })
        })
        .collect();

    // A switch used as a value needs a body of the right type; `@panic`
    // coerces to anything. Statement switches get an empty block.
    let is_expr = sw > 0 && matches!(pf.text(sw - 1), "=" | "return" | "(" | "," | "=>" | "break" | ":");
    let body = if is_expr { "@panic(\"TODO\")" } else { "{}" };

    let close_start = pf.toks[close].start;
    let own_line = src[line_start(src, close_start)..close_start].trim().is_empty();
    let prongs = |pats: &[String]| -> Edit {
        if own_line {
            let ind = indent_at(src, close_start);
            let text: String = pats.iter().map(|p| format!("{ind}    {p} => {body},\n")).collect();
            Edit::insert(line_start(src, close_start), text)
        } else {
            let text: String = pats.iter().map(|p| format!("{p} => {body}, ")).collect();
            let prev_end = pf.toks[close - 1].end;
            Edit::replace(prev_end, close_start, format!(" {text}"))
        }
    };

    let mut out = Vec::new();
    if !missing.is_empty() {
        let title = if missing.len() == 1 {
            format!("Add missing prong `{}`", missing[0])
        } else {
            format!("Add {} missing prongs", missing.len())
        };
        out.push(quickfix(title, vec![prongs(&missing)], true, d));
    }
    out.push(quickfix("Add `else` prong", vec![prongs(&["else".to_string()])], missing.is_empty(), d));
    out
}

/// Where new top-level imports go: after the last leading import/alias
/// declaration, else after the file's `//!` doc comment.
fn import_insert_point(pf: &ParsedFile) -> usize {
    let src = pf.src.as_str();
    let mut at = pf
        .toks
        .iter()
        .take_while(|t| t.tag == Tag::ContainerDoc)
        .last()
        .map(|t| line_end(src, t.end) + 1)
        .unwrap_or(0);
    for m in pf.root_members() {
        let is_import = m.kind == SymKind::Const
            && m.value_range.is_some_and(|v| pf.is(v.0, "@import") || (pf.is_ident(v.0) && pf.is(v.0 + 1, ".") && v.1 - v.0 <= 7 && (v.0..v.1).all(|i| pf.is_ident(i) || pf.is(i, "."))));
        if !is_import {
            break;
        }
        let v = m.value_range.unwrap();
        let semi = pf.skip_to(v.1, pf.len(), &[";"]);
        at = line_end(src, pf.toks.get(semi).map(|t| t.end).unwrap_or(src.len())) + 1;
    }
    at.min(src.len())
}

fn import_fixes(ctx: &ActionContext, pf: &Arc<ParsedFile>, name: &str, d: &Diagnostic) -> Vec<Fix> {
    let mut out = Vec::new();
    let at = import_insert_point(pf);
    let has_std = pf.root_members().iter().any(|m| m.name == "std");

    if name == "std" {
        out.push(quickfix(
            "Add `const std = @import(\"std\");`",
            vec![Edit::insert(at, "const std = @import(\"std\");\n")],
            true,
            d,
        ));
        return out;
    }

    // `mem`, `ArrayList`, `Allocator`-style names from the std namespace
    let std_root = ctx.analyzer.import_path(pf, "std").and_then(|p| ctx.analyzer.load(&p));
    if let Some(std_root) = std_root {
        if std_root.root_members().iter().any(|m| m.is_pub && m.name == name) {
            let mut text = String::new();
            if !has_std {
                text.push_str("const std = @import(\"std\");\n");
            }
            text.push_str(&format!("const {name} = std.{name};\n"));
            out.push(quickfix(format!("Add `const {name} = std.{name};`"), vec![Edit::insert(at, text)], true, d));
        }
    }

    // a sibling file `name.zig`
    if let Some(dir) = pf.path.as_ref().and_then(|p| p.parent()) {
        for candidate in [format!("{name}.zig"), format!("{}.zig", to_snake(name))] {
            if Path::new(dir).join(&candidate).is_file() && out.iter().all(|f| !f.title.contains(&candidate)) {
                out.push(quickfix(
                    format!("Add `const {name} = @import(\"{candidate}\");`"),
                    vec![Edit::insert(at, format!("const {name} = @import(\"{candidate}\");\n"))],
                    out.is_empty(),
                    d,
                ));
            }
        }
    }
    out
}

fn to_snake(s: &str) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

// -------------------------------------------------- deprecated builtins

/// `(deprecated, replacement)` pairs with identical call shapes.
const DEPRECATED_BUILTINS: &[(&str, &str)] = &[("@intFromEnum", "@backingInt"), ("@enumFromInt", "@fromBackingInt")];

fn deprecated_builtin_fix(ctx: &ActionContext, pf: &ParsedFile, tok: usize) -> Option<Fix> {
    if !ctx.has_backing_int || pf.tag(tok) != Some(Tag::Builtin) {
        return None;
    }
    let name = pf.text(tok);
    let (_, new) = DEPRECATED_BUILTINS.iter().find(|(old, _)| *old == name)?;
    let t = pf.toks[tok];
    Some(Fix {
        title: format!("Replace deprecated `{name}` with `{new}`"),
        kind: CodeActionKind::REFACTOR_REWRITE,
        edits: vec![Edit::replace(t.start, t.end, *new)],
        preferred: true,
        diagnostic: None,
    })
}

/// zzls' own hint diagnostics for deprecated builtins (zig does not warn).
pub fn deprecation_diagnostics(doc: &Document, has_backing_int: bool) -> Vec<Diagnostic> {
    if !has_backing_int {
        return vec![];
    }
    let pf = ParsedFile::new(None, doc.get_text());
    pf.toks
        .iter()
        .filter(|t| t.tag == Tag::Builtin)
        .filter_map(|t| {
            let name = &pf.src[t.start..t.end];
            let (_, new) = DEPRECATED_BUILTINS.iter().find(|(old, _)| *old == name)?;
            Some(Diagnostic {
                range: Range { start: doc.byte_to_position(t.start), end: doc.byte_to_position(t.end) },
                severity: Some(DiagnosticSeverity::HINT),
                source: Some("zzls".to_string()),
                message: format!("`{name}` is deprecated since Zig 0.17; use `{new}`"),
                tags: Some(vec![DiagnosticTag::DEPRECATED]),
                ..Default::default()
            })
        })
        .collect()
}

// ------------------------------------------------------- source actions

/// Sort each contiguous block of single-line top-level `@import`
/// declarations: `std`, `builtin`, `root`, then packages, then files;
/// alphabetically within each group.
fn organize_imports(pf: &ParsedFile) -> Option<Fix> {
    let src = pf.src.as_str();
    let lines: Vec<&str> = src.split_inclusive('\n').collect();
    let mut offsets = Vec::with_capacity(lines.len());
    let mut o = 0;
    for l in &lines {
        offsets.push(o);
        o += l.len();
    }

    let import_key = |line: &str| -> Option<(u8, String)> {
        let l = line.trim_end();
        let rest = l.strip_prefix("pub ").unwrap_or(l);
        let rest = rest.strip_prefix("const ")?;
        let (name, value) = rest.split_once(" = ")?;
        let value = value.strip_suffix(';')?;
        let target = value.strip_prefix("@import(\"")?.split('"').next()?;
        if line.starts_with(char::is_whitespace) {
            return None;
        }
        let group = match target {
            "std" => 0,
            "builtin" => 1,
            "root" => 2,
            t if t.ends_with(".zig") || t.ends_with(".zon") => 4,
            _ => 3,
        };
        Some((group, name.to_string()))
    };

    let mut edits = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if import_key(lines[i]).is_none() {
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && import_key(lines[i]).is_some() {
            i += 1;
        }
        let block = &lines[start..i];
        if block.len() < 2 {
            continue;
        }
        let mut sorted: Vec<&str> = block.to_vec();
        sorted.sort_by_key(|l| import_key(l).unwrap());
        sorted.dedup();
        if sorted != block {
            let s = offsets[start];
            let e = offsets[i - 1] + lines[i - 1].len();
            let mut text: String = sorted.iter().map(|l| l.trim_end_matches('\n').to_string() + "\n").collect();
            if !src[s..e].ends_with('\n') {
                text.pop();
            }
            edits.push(Edit::replace(s, e, text));
        }
    }
    if edits.is_empty() {
        return None;
    }
    Some(Fix {
        title: "Organize imports".to_string(),
        kind: CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
        edits,
        preferred: false,
        diagnostic: None,
    })
}

/// Apply every preferred quick fix for the document's diagnostics plus the
/// deprecated-builtin rewrites, skipping overlapping edits.
fn fix_all(ctx: &ActionContext, pf: &Arc<ParsedFile>) -> Option<Fix> {
    let mut edits: Vec<Edit> = Vec::new();
    for d in ctx.all_diagnostics {
        if let Some(f) = fixes_for(ctx, pf, d).into_iter().find(|f| f.preferred) {
            edits.extend(f.edits);
        }
    }
    for i in 0..pf.len() {
        if let Some(f) = deprecated_builtin_fix(ctx, pf, i) {
            edits.extend(f.edits);
        }
    }
    edits.sort_by_key(|e| (e.start, e.end));
    edits.dedup();
    let mut kept: Vec<Edit> = Vec::new();
    for e in edits {
        if let Some(last) = kept.last() {
            // overlapping or touching-insert conflicts: keep the first
            if e.start < last.end || (e.start == last.start && e.start == e.end && last.start == last.end) {
                continue;
            }
        }
        kept.push(e);
    }
    if kept.is_empty() {
        return None;
    }
    Some(Fix {
        title: "Fix all auto-fixable problems".to_string(),
        kind: FIX_ALL_KIND,
        edits: kept,
        preferred: false,
        diagnostic: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(src: &str, actions: &[CodeActionOrCommand], title_prefix: &str) -> String {
        let a = actions
            .iter()
            .find_map(|a| match a {
                CodeActionOrCommand::CodeAction(c) if c.title.starts_with(title_prefix) => Some(c),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no action {title_prefix:?} in {:?}", actions.iter().map(|a| match a { CodeActionOrCommand::CodeAction(c) => c.title.clone(), _ => String::new() }).collect::<Vec<_>>()));
        let uri = Uri::from_file_path("/tmp/zzls_ca_test.zig").unwrap();
        let doc = Document::new(uri.clone(), src.to_string(), 1);
        let mut edits = a.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri].clone();
        edits.sort_by_key(|e| std::cmp::Reverse((e.range.start.line, e.range.start.character)));
        let mut out = src.to_string();
        for e in edits {
            let s = doc.position_to_byte(e.range.start);
            let en = doc.position_to_byte(e.range.end);
            out.replace_range(s..en, &e.new_text);
        }
        out
    }

    fn diag(src: &str, needle: &str, nth: usize, len: usize, msg: &str) -> Diagnostic {
        let off = src.match_indices(needle).nth(nth).unwrap().0;
        let uri = Uri::from_file_path("/tmp/zzls_ca_test.zig").unwrap();
        let doc = Document::new(uri, src.to_string(), 1);
        Diagnostic {
            range: Range { start: doc.byte_to_position(off), end: doc.byte_to_position(off + len) },
            message: msg.to_string(),
            source: Some("zig".into()),
            ..Default::default()
        }
    }

    fn run(src: &str, diags: Vec<Diagnostic>, only: Option<Vec<CodeActionKind>>) -> Vec<CodeActionOrCommand> {
        let uri = Uri::from_file_path("/tmp/zzls_ca_test.zig").unwrap();
        let doc = Document::new(uri, src.to_string(), 1);
        let a = Analyzer::new(None);
        let range = diags.first().map(|d| d.range).unwrap_or_default();
        code_actions(ActionContext {
            document: &doc,
            range,
            diagnostics: &diags,
            all_diagnostics: &diags,
            only: only.as_deref(),
            analyzer: &a,
            has_backing_int: true,
        })
    }

    #[test]
    fn unused_and_never_mutated() {
        let src = "pub fn main() void {\n    var a: u32 = 1;\n    const b = 2;\n}\n";
        let d = diag(src, "a:", 0, 1, "local variable is never mutated");
        assert_eq!(apply(src, &run(src, vec![d], None), "Change `var`"), src.replace("var a", "const a"));

        let d = diag(src, "b =", 0, 1, "unused local constant: b");
        let acts = run(src, vec![d], None);
        assert_eq!(apply(src, &acts, "Discard"), src.replace("const b = 2;", "const b = 2;\n    _ = b;"));
        assert_eq!(apply(src, &acts, "Remove unused"), src.replace("    const b = 2;\n", ""));
    }

    #[test]
    fn unused_param_and_pointless_discard() {
        let src = "fn p(x: u32) void {}\nfn q(y: u32) u32 {\n    _ = y;\n    return y;\n}\n";
        let d = diag(src, "x:", 0, 1, "unused function parameter: x");
        assert_eq!(
            apply(src, &run(src, vec![d], None), "Discard"),
            src.replace("void {}", "void {\n    _ = x;\n}")
        );
        let d = diag(src, "y;", 0, 1, "pointless discard of function parameter");
        assert_eq!(apply(src, &run(src, vec![d], None), "Remove pointless"), src.replace("    _ = y;\n", ""));
    }

    #[test]
    fn switch_prongs() {
        let src = "fn f(e: E) void {\n    switch (e) {\n        .a => {},\n    }\n}\n";
        let mut d = diag(src, "switch", 0, 6, "switch must handle all possibilities");
        let loc = Location { uri: Uri::from_file_path("/x.zig").unwrap(), range: Range::default() };
        d.related_information = Some(vec![
            DiagnosticRelatedInformation { location: loc.clone(), message: "unhandled enumeration value: 'b'".into() },
            DiagnosticRelatedInformation { location: loc, message: "unhandled enumeration value: 'c'".into() },
        ]);
        let out = apply(src, &run(src, vec![d], None), "Add 2 missing");
        assert_eq!(out, src.replace("        .a => {},\n", "        .a => {},\n        .b => {},\n        .c => {},\n"));
    }

    #[test]
    fn imports_and_ignored_values() {
        let src = "pub fn main() void {\n    f();\n    std.debug.print(\"\", .{});\n}\n";
        let d = diag(src, "f()", 0, 3, "error union of type 'error{A}!void' is ignored");
        assert_eq!(apply(src, &run(src, vec![d], None), "Add `try`"), src.replace("f();", "try f();"));
        let d = diag(src, "std", 0, 3, "use of undeclared identifier 'std'");
        assert!(apply(src, &run(src, vec![d], None), "Add `const std").starts_with("const std = @import(\"std\");\npub fn"));
    }

    #[test]
    fn organize_and_deprecated() {
        let src = "const z = @import(\"z.zig\");\nconst std = @import(\"std\");\nconst a = @import(\"a\");\n\nfn f(e: E) u8 { return @intFromEnum(e); }\n";
        let acts = run(src, vec![], Some(vec![CodeActionKind::SOURCE]));
        assert_eq!(
            apply(src, &acts, "Organize"),
            "const std = @import(\"std\");\nconst a = @import(\"a\");\nconst z = @import(\"z.zig\");\n\nfn f(e: E) u8 { return @intFromEnum(e); }\n"
        );
        assert!(apply(src, &acts, "Fix all").contains("@backingInt(e)"));
        // source actions are hidden from the plain lightbulb list
        assert!(run(src, vec![], None).is_empty());
    }
}
