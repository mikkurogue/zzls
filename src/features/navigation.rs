//! Hover, go-to-definition and go-to-declaration.

use std::path::PathBuf;
use std::sync::Arc;

use tower_lsp_server::ls_types::*;

use super::completion::{chain_start, container_name, expected_type, signature};
use crate::analysis::parse::{ContainerKind, SymKind, Symbol, TokRange};
use crate::analysis::resolve::{Frame, Resolved};
use crate::analysis::tokenizer::Tag;
use crate::analysis::{Analyzer, Builtin, ParsedFile};
use crate::document::Document;

pub struct NavContext<'a> {
    pub document: &'a Document,
    pub position: Position,
    pub analyzer: &'a Analyzer,
    pub builtins: &'a [Builtin],
}

/// What the cursor is on.
enum Target<'a> {
    Symbol { file: Arc<ParsedFile>, sym: Symbol },
    File(PathBuf),
    Builtin(&'a Builtin),
}

const MAX_ALIAS_HOPS: u32 = 16;

pub fn hover(ctx: NavContext) -> Option<Hover> {
    let (pf, tok) = parse_at(&ctx)?;
    let target = target_at(&ctx, &pf, tok)?;
    let t = pf.toks[tok];
    let range = Some(Range {
        start: ctx.document.byte_to_position(t.start),
        end: ctx.document.byte_to_position(t.end),
    });

    let value = match target {
        Target::Builtin(b) => {
            let mut s = String::new();
            if let Some(sig) = &b.signature {
                s.push_str(&format!("```zig\n{sig}\n```"));
            } else {
                s.push_str(&format!("```zig\n{}\n```", b.name));
            }
            if let Some(d) = crate::analysis::builtins::deprecation(&b.name) {
                s.push_str(&format!("\n\n**{d}**"));
            }
            if let Some(d) = &b.doc {
                s.push_str(&format!("\n\n{d}"));
            }
            s
        }
        Target::File(path) => {
            let mut s = format!("`{}`", path.display());
            if let Some(doc) = ctx.analyzer.load(&path).and_then(|f| f.file_doc()) {
                s.push_str(&format!("\n\n{doc}"));
            }
            s
        }
        Target::Symbol { file, sym } => hover_symbol(ctx.analyzer, &file, &sym),
    };

    Some(Hover {
        contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value }),
        range,
    })
}

fn hover_symbol(a: &Analyzer, file: &Arc<ParsedFile>, sym: &Symbol) -> String {
    let mut s = format!("```zig\n{}\n```", signature(file, sym));

    // Inferred type for declarations without an annotation.
    if matches!(sym.kind, SymKind::Const | SymKind::Var | SymKind::Capture) && sym.type_range.is_none() {
        if let Some(r) = a.resolve_symbol(file, sym, 0) {
            if let Some(name) = container_name(&r) {
                let what = if r.instance { "type" } else { kind_word(r.container.kind) };
                s.push_str(&format!("\n\n{what}: `{name}`"));
            }
        }
    }

    // Docs: the symbol's own, else those of the import / alias target.
    let doc = sym.doc.clone().or_else(|| match follow(a, file, sym, 0) {
        Some(Target::Symbol { file: f, sym: t }) if t.name_tok != sym.name_tok || !Arc::ptr_eq(&f, file) => t.doc,
        Some(Target::File(p)) => a.load(&p).and_then(|f| f.file_doc()),
        _ => None,
    });
    if let Some(d) = doc {
        s.push_str(&format!("\n\n{d}"));
    }
    s
}

fn kind_word(k: ContainerKind) -> &'static str {
    match k {
        ContainerKind::Struct => "struct",
        ContainerKind::Enum => "enum",
        ContainerKind::Union | ContainerKind::TaggedUnion => "union",
        ContainerKind::Opaque => "opaque",
        ContainerKind::ErrorSet => "error set",
    }
}

/// Go to the binding of the name under the cursor.
pub fn declaration(ctx: NavContext) -> Option<Location> {
    let (pf, tok) = parse_at(&ctx)?;
    match target_at(&ctx, &pf, tok)? {
        Target::Symbol { file, sym } => symbol_location(&ctx, &pf, &file, &sym),
        Target::File(p) => file_location(&p),
        Target::Builtin(_) => None,
    }
}

/// Go to the definition, following `const x = a.b;` aliases and imports.
pub fn definition(ctx: NavContext) -> Option<Location> {
    let (pf, tok) = parse_at(&ctx)?;
    match target_at(&ctx, &pf, tok)? {
        Target::Symbol { file, sym } => match follow(ctx.analyzer, &file, &sym, 0) {
            Some(Target::Symbol { file: f, sym: s }) => symbol_location(&ctx, &pf, &f, &s),
            Some(Target::File(p)) => file_location(&p),
            _ => symbol_location(&ctx, &pf, &file, &sym),
        },
        Target::File(p) => file_location(&p),
        Target::Builtin(_) => None,
    }
}

fn parse_at(ctx: &NavContext) -> Option<(Arc<ParsedFile>, usize)> {
    let text = ctx.document.get_text();
    let cursor = ctx.document.position_to_byte(ctx.position);
    let path = ctx.document.uri().to_file_path().map(|p| p.into_owned());
    let pf = Arc::new(ParsedFile::new(path, text));
    // token containing the cursor; a cursor right after an identifier counts
    let idx = pf.toks.partition_point(|t| t.end < cursor);
    let t = *pf.toks.get(idx)?;
    if t.start > cursor {
        return None;
    }
    // `foo|.bar`: prefer the identifier ending at the cursor over the `.`
    if t.start == cursor && idx > 0 && pf.toks[idx - 1].end == cursor && pf.tag(idx) == Some(Tag::Punct) {
        return Some((pf, idx - 1));
    }
    Some((pf, idx))
}

fn target_at<'a>(ctx: &NavContext<'a>, pf: &Arc<ParsedFile>, tok: usize) -> Option<Target<'a>> {
    let a = ctx.analyzer;
    match pf.tag(tok)? {
        Tag::Builtin => {
            let name = pf.text(tok);
            ctx.builtins.iter().find(|b| b.name == name).map(Target::Builtin)
        }
        Tag::Str => {
            if tok >= 2 && pf.is(tok - 1, "(") && pf.is(tok - 2, "@import") {
                let name = pf.text(tok).trim_matches('"');
                return a.import_path(pf, name).filter(|p| p.exists()).map(Target::File);
            }
            None
        }
        Tag::Ident => {
            let name = pf.ident(tok).to_string();
            if tok > 0 && pf.is(tok - 1, ".") {
                let dot = tok - 1;
                let start = chain_start(pf, dot);
                let owner = if start < dot {
                    a.resolve_expr(pf, (start, dot), 0)?
                } else {
                    // enum / decl literal or `.{ .field = ...}`
                    expected_type(a, pf, dot, 0)?.0
                };
                let sym = owner.file.members(owner.container).into_iter().find(|m| m.name == name)?;
                return Some(Target::Symbol { file: owner.file.clone(), sym });
            }
            local_target(a, pf, tok, &name)
        }
        _ => None,
    }
}

/// Resolve a bare identifier: a use of a name in scope, or a declaration's own name.
fn local_target<'a>(a: &Analyzer, pf: &Arc<ParsedFile>, tok: usize, name: &str) -> Option<Target<'a>> {
    // Declaration sites first, so hovering a name shows *that* declaration
    // even if it shadows or is shadowed by something else.
    if let Some(sym) = declared_at(a, pf, tok) {
        return Some(Target::Symbol { file: pf.clone(), sym });
    }
    let sym = a.lookup(pf, tok, name)?;
    Some(Target::Symbol { file: pf.clone(), sym })
}

/// If token `tok` is the name in a declaration, return that symbol.
fn declared_at(a: &Analyzer, pf: &Arc<ParsedFile>, tok: usize) -> Option<Symbol> {
    // Candidate positions where the declared symbol is in scope.
    let mut probes = vec![tok];
    let stmt_end = pf.skip_to(tok, pf.len(), &[";", "{", "}"]);
    probes.push(stmt_end + 1);
    if pf.is(stmt_end, "{") {
        probes.push(stmt_end + 1);
    }
    let close_pipe = (tok + 1..pf.len().min(tok + 16)).find(|&i| pf.is(i, "|"));
    if let Some(cp) = close_pipe {
        probes.push(cp + 2);
    }
    for pos in probes {
        for f in a.scope_at(pf, pos) {
            let syms = match f {
                Frame::Locals(l) => l,
                Frame::Container(c) => pf.members(c),
            };
            if let Some(s) = syms.into_iter().find(|s| s.name_tok == tok) {
                return Some(s);
            }
        }
    }
    None
}

/// Follow aliases: `const X = a.b.C;` -> `C`, `const m = @import("m.zig");` -> file.
fn follow<'a>(a: &Analyzer, file: &Arc<ParsedFile>, sym: &Symbol, hops: u32) -> Option<Target<'a>> {
    if hops > MAX_ALIAS_HOPS {
        return None;
    }
    if !matches!(sym.kind, SymKind::Const) || sym.type_range.is_some() {
        return Some(Target::Symbol { file: file.clone(), sym: sym.clone() });
    }
    let Some(v) = sym.value_range else {
        return Some(Target::Symbol { file: file.clone(), sym: sym.clone() });
    };
    if !is_path(file, v) {
        return Some(Target::Symbol { file: file.clone(), sym: sym.clone() });
    }
    // `@import("x")` alone
    if v.1 - v.0 == 4 && file.is(v.0, "@import") {
        let name = file.text(v.0 + 2).trim_matches('"');
        return a.import_path(file, name).filter(|p| p.exists()).map(Target::File);
    }
    let (owner_file, target) = if v.1 - v.0 == 1 {
        (file.clone(), a.lookup(file, v.0, file.ident(v.0))?)
    } else {
        // `base.name`
        let base: Resolved = a.resolve_expr(file, (v.0, v.1 - 2), 0)?;
        let m = base.file.members(base.container).into_iter().find(|m| m.name == file.ident(v.1 - 1))?;
        (base.file.clone(), m)
    };
    if Arc::ptr_eq(&owner_file, file) && target.name_tok == sym.name_tok {
        return Some(Target::Symbol { file: file.clone(), sym: sym.clone() });
    }
    follow(a, &owner_file, &target, hops + 1)
}

/// `a.b.c` or `@import("x").b.c`: a plain reference with no calls/operators.
fn is_path(file: &ParsedFile, r: TokRange) -> bool {
    let mut i = r.0;
    if file.is(i, "@import") && file.is(i + 1, "(") && file.tag(i + 2) == Some(Tag::Str) && file.is(i + 3, ")") {
        i += 4;
    } else if file.is_ident(i) {
        i += 1;
    } else {
        return false;
    }
    while i < r.1 {
        if file.is(i, ".") && file.is_ident(i + 1) {
            i += 2;
        } else {
            return false;
        }
    }
    true
}

fn symbol_location(ctx: &NavContext, current: &Arc<ParsedFile>, file: &Arc<ParsedFile>, sym: &Symbol) -> Option<Location> {
    let t = *file.toks.get(sym.name_tok)?;
    let same = Arc::ptr_eq(file, current) || (file.path.is_some() && file.path == current.path);
    let uri = if same {
        ctx.document.uri().clone()
    } else {
        Uri::from_file_path(file.path.as_ref()?)?
    };
    // In the open buffer, positions come from the live document.
    let (s, e) = if same {
        (ctx.document.byte_to_position(t.start), ctx.document.byte_to_position(t.end))
    } else {
        let (sl, sc) = file.position(t.start);
        let (el, ec) = file.position(t.end);
        (Position::new(sl, sc), Position::new(el, ec))
    };
    Some(Location { uri, range: Range { start: s, end: e } })
}

fn file_location(path: &std::path::Path) -> Option<Location> {
    Some(Location {
        uri: Uri::from_file_path(path)?,
        range: Range::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(src: &str) -> (Document, Position) {
        let off = src.find('‸').unwrap();
        let text = src.replace('‸', "");
        let uri = Uri::from_file_path("/tmp/zzls_nav_test.zig").unwrap();
        let doc = Document::new(uri, text, 1);
        let pos = doc.byte_to_position(off);
        (doc, pos)
    }

    const SRC: &str = r#"
const Inner = struct {
    /// The value.
    pub const value: u32 = 1;
};
const Alias = Inner;
const v = Alias.va‸lue;
"#;

    #[test]
    fn definition_follows_alias_declaration_does_not() {
        let a = Analyzer::new(None);
        let (doc, pos) = at(SRC);
        let ctx = || NavContext { document: &doc, position: pos, analyzer: &a, builtins: &[] };
        // member through an alias resolves to the real declaration
        let def = definition(ctx()).unwrap();
        assert_eq!(def.range.start, Position::new(3, 14));
        let h = hover(ctx()).unwrap();
        let HoverContents::Markup(m) = h.contents else { panic!() };
        assert!(m.value.contains("const value: u32 = 1"), "{}", m.value);
        assert!(m.value.contains("The value."));

        let src = SRC.replace("Alias.va‸lue", "Al‸ias.value");
        let (doc, pos) = at(&src);
        let ctx = || NavContext { document: &doc, position: pos, analyzer: &a, builtins: &[] };
        assert_eq!(declaration(ctx()).unwrap().range.start, Position::new(5, 6));
        assert_eq!(definition(ctx()).unwrap().range.start, Position::new(1, 6));
    }

    #[test]
    fn hover_on_declaration_name_and_capture() {
        let a = Analyzer::new(None);
        let src = "const P = struct { x: u8 };\nfn f(o: ?P) void {\n    if (o) |pay‸load| { _ = payload.x; }\n}\n";
        let (doc, pos) = at(src);
        let h = hover(NavContext { document: &doc, position: pos, analyzer: &a, builtins: &[] }).unwrap();
        let HoverContents::Markup(m) = h.contents else { panic!() };
        assert!(m.value.contains("|payload|") && m.value.contains("type: `P`"), "{}", m.value);
    }
}
