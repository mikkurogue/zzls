//! Builtin function (`@foo`) information, loaded from the installed Zig so it
//! always matches the compiler version in use.
//!
//! Sources, best first:
//! 1. `langref.html` shipped with Zig: signature + description
//! 2. `std/zig/BuiltinFn.zig`: names + parameter counts
//! 3. A static list of Zig 0.17 builtin names

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Builtin {
    /// Including the leading `@`
    pub name: String,
    pub signature: Option<String>,
    pub doc: Option<String>,
    /// `None` = variadic or unknown
    pub param_count: Option<u8>,
    pub param_names: Vec<String>,
}

impl Builtin {
    /// Snippet body for insertion, e.g. `@as(${1:comptime T: type}, ${2:expression})`.
    pub fn snippet(&self) -> String {
        let n = &self.name;
        if !self.param_names.is_empty() {
            let args: Vec<String> = self
                .param_names
                .iter()
                .enumerate()
                .map(|(i, p)| format!("${{{}:{}}}", i + 1, p.replace('}', "\\}").replace('$', "\\$")))
                .collect();
            return format!("{n}({})", args.join(", "));
        }
        match self.param_count {
            Some(0) => format!("{n}()"),
            Some(c) => {
                let args: Vec<String> = (1..=c).map(|i| format!("${i}")).collect();
                format!("{n}({})", args.join(", "))
            }
            None => format!("{n}($1)"),
        }
    }
}

/// Zig 0.17 builtins, used only when nothing can be read from the installation.
const FALLBACK: &[&str] = &[
    "@addWithOverflow", "@addrSpaceCast", "@alignCast", "@alignOf", "@as", "@atomicLoad",
    "@atomicRmw", "@atomicStore", "@backingInt", "@bitCast", "@bitOffsetOf", "@bitReverse",
    "@bitSizeOf", "@branchHint", "@breakpoint", "@byteSwap", "@call", "@ceil", "@clz",
    "@cmpxchgStrong", "@cmpxchgWeak", "@compileError", "@compileLog", "@constCast", "@cos",
    "@ctz", "@cVaArg", "@cVaCopy", "@cVaEnd", "@cVaStart", "@disableInstrumentation",
    "@disableIntrinsics", "@divCeil", "@divExact", "@divFloor", "@divTrunc", "@embedFile",
    "@Enum", "@EnumLiteral", "@enumFromInt", "@errorCast", "@errorFromInt", "@errorName",
    "@errorReturnTrace", "@exp", "@export", "@extern", "@field", "@fieldParentPtr",
    "@FieldType", "@floatCast", "@floatFromInt", "@floor", "@Fn", "@frame", "@Frame",
    "@frameAddress", "@fromBackingInt", "@hasDecl", "@hasField", "@import", "@inComptime",
    "@Int", "@intCast", "@intFromBool", "@intFromEnum", "@intFromError", "@intFromFloat",
    "@intFromPtr", "@log", "@max", "@memcpy", "@memmove", "@memset", "@min", "@mod",
    "@mulAdd", "@mulWithOverflow", "@offsetOf", "@panic", "@Pointer", "@popCount", "@prefetch",
    "@ptrCast", "@ptrFromInt", "@reduce", "@rem", "@returnAddress", "@round", "@select",
    "@setEvalBranchQuota", "@setFloatMode", "@setRuntimeSafety", "@shlExact",
    "@shlWithOverflow", "@shrExact", "@shuffle", "@sin", "@sizeOf", "@splat", "@SpirvType",
    "@sqrt", "@src", "@Struct", "@subWithOverflow", "@tagName", "@tan", "@This", "@trap",
    "@trunc", "@truncate", "@Tuple", "@typeInfo", "@typeName", "@TypeOf", "@Union",
    "@unionInit", "@Vector", "@volatileCast", "@wasmMemoryGrow", "@wasmMemorySize",
    "@workGroupId", "@workGroupSize", "@workItemId", "@abs",
];

/// Builtins the 0.17 release notes mark as deprecated, with their replacement.
pub fn deprecation(name: &str) -> Option<&'static str> {
    match name {
        "@intFromEnum" => Some("deprecated in Zig 0.17: use `@backingInt`"),
        "@enumFromInt" => Some("deprecated in Zig 0.17: use `@fromBackingInt`"),
        _ => None,
    }
}

/// Candidate locations of langref.html for a Zig install whose lib dir is `lib_dir`.
fn langref_candidates(lib_dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![
        // tarball layout: zig-x/lib, zig-x/doc/langref.html
        lib_dir.join("../doc/langref.html"),
        lib_dir.join("doc/langref.html"),
    ];
    // distro layout: /usr/lib/zig -> /usr/share/doc/zig/langref.html
    if let Some(prefix) = lib_dir.parent().and_then(|p| p.parent()) {
        v.push(prefix.join("share/doc/zig/langref.html"));
        v.push(prefix.join("share/doc/zig/html/langref.html"));
    }
    v
}

pub fn load(lib_dir: Option<&Path>, std_dir: Option<&Path>) -> Vec<Builtin> {
    let counts = std_dir
        .and_then(|d| std::fs::read_to_string(d.join("zig/BuiltinFn.zig")).ok())
        .map(|s| parse_builtin_fn_zig(&s))
        .unwrap_or_default();

    let langref = lib_dir
        .map(langref_candidates)
        .unwrap_or_default()
        .into_iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .map(|html| parse_langref(&html))
        .unwrap_or_default();

    // Names: the compiler's own list wins; langref fills in docs.
    let names: Vec<String> = if !counts.is_empty() {
        counts.iter().map(|(n, _)| n.clone()).collect()
    } else if !langref.is_empty() {
        langref.iter().map(|b| b.name.clone()).collect()
    } else {
        FALLBACK.iter().map(|s| s.to_string()).collect()
    };

    let mut out: Vec<Builtin> = names
        .into_iter()
        .map(|name| {
            let count = counts.iter().find(|(n, _)| *n == name).and_then(|(_, c)| *c);
            let doc = langref.iter().find(|b| b.name == name);
            Builtin {
                signature: doc.and_then(|d| d.signature.clone()),
                doc: doc.and_then(|d| d.doc.clone()),
                param_names: doc.map(|d| d.param_names.clone()).unwrap_or_default(),
                param_count: count.or(doc.and_then(|d| d.param_count)),
                name,
            }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name);
    tracing::info!(
        "Loaded {} builtins ({} documented)",
        out.len(),
        out.iter().filter(|b| b.doc.is_some()).count()
    );
    out
}

/// Parse `"@name", .{ ... .param_count = N|null ... }` entries.
fn parse_builtin_fn_zig(src: &str) -> Vec<(String, Option<u8>)> {
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(p) = rest.find("\"@") {
        let after = &rest[p + 1..];
        let Some(q) = after.find('"') else { break };
        let name = &after[..q];
        let tail = &after[q..];
        // param_count within this entry (before the next name)
        let entry_end = tail[1..].find("\"@").map(|e| e + 1).unwrap_or(tail.len());
        let entry = &tail[..entry_end];
        let count = entry.find(".param_count =").and_then(|k| {
            let v = entry[k + ".param_count =".len()..].trim_start();
            let num: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
            num.parse::<u8>().ok()
        });
        if name.len() > 1 && name[1..].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.push((name.to_string(), count));
        }
        rest = &after[q..];
    }
    out
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// `<code>` spans become markdown backticks, everything else is stripped.
fn html_to_md(s: &str) -> String {
    let s = s.replace("<code>", "`").replace("</code>", "`");
    let s = strip_tags(&s);
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_langref(html: &str) -> Vec<Builtin> {
    let mut out = Vec::new();
    let marker = "<h3 id=\"";
    let mut pos = 0;
    while let Some(p) = html[pos..].find(marker) {
        let start = pos + p;
        let section_end = html[start + marker.len()..]
            .find("<h2")
            .into_iter()
            .chain(html[start + marker.len()..].find(marker))
            .min()
            .map(|e| start + marker.len() + e)
            .unwrap_or(html.len());
        let section = &html[start..section_end];
        pos = section_end;

        // heading text must be a builtin
        let Some(h_end) = section.find("</h3>") else { continue };
        let heading = strip_tags(&section[..h_end]);
        let name = heading.trim().trim_end_matches('§').trim().to_string();
        if !name.starts_with('@') || name.contains(' ') {
            continue;
        }

        let body = &section[h_end..];
        let signature = body
            .find("<pre><code>")
            .and_then(|s| {
                let rest = &body[s + 11..];
                rest.find("</code></pre>").map(|e| strip_tags(&rest[..e]))
            })
            .filter(|sig| sig.trim_start().starts_with(&name));

        let mut paras = Vec::new();
        let mut rest = body;
        while let Some(s) = rest.find("<p>") {
            let r = &rest[s + 3..];
            let Some(e) = r.find("</p>") else { break };
            let text = html_to_md(&r[..e]);
            rest = &r[e..];
            if text == "See also:" {
                break;
            }
            if !text.is_empty() {
                paras.push(text);
            }
            if paras.len() >= 3 {
                break;
            }
        }

        let (param_names, param_count) = signature
            .as_deref()
            .map(params_from_signature)
            .unwrap_or((vec![], None));

        out.push(Builtin {
            name,
            signature: signature.map(|s| s.trim().to_string()),
            doc: if paras.is_empty() { None } else { Some(paras.join("\n\n")) },
            param_count,
            param_names,
        });
    }
    out
}

/// Extract parameter names from `@name(a: T, comptime b: U) R`.
fn params_from_signature(sig: &str) -> (Vec<String>, Option<u8>) {
    let Some(open) = sig.find('(') else { return (vec![], None) };
    let mut depth = 0;
    let mut close = None;
    for (i, c) in sig[open..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else { return (vec![], None) };
    let inner = &sig[open + 1..close];
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut cur = String::new();
    for c in inner.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    parts.push(cur);
    let mut names = Vec::new();
    let mut variadic = false;
    for p in parts {
        let p = p.trim();
        if p.is_empty() {
            continue;
        }
        if p.contains("...") {
            variadic = true;
            continue;
        }
        let p = p.trim_start_matches("comptime ").trim_start_matches("noalias ");
        let name = p.split(':').next().unwrap_or(p).trim();
        names.push(name.to_string());
    }
    let count = if variadic { None } else { Some(names.len() as u8) };
    if variadic {
        names.clear();
    }
    (names, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_builtin_fn_zig() {
        let src = r#"
        .{ "@as", .{ .tag = .as, .param_count = 2, }, },
        .{ "@compileLog", .{ .tag = .compile_log, .param_count = null, }, },
        "#;
        assert_eq!(
            parse_builtin_fn_zig(src),
            vec![("@as".to_string(), Some(2)), ("@compileLog".to_string(), None)]
        );
    }

    #[test]
    fn parses_langref_entry() {
        let html = r##"<h3 id="divCeil"><a href="#toc-divCeil">@divCeil</a> <a class="hdr" href="#divCeil">§</a></h3>
      <pre><code><span class="tok-builtin">@divCeil</span>(numerator: T, denominator: T) T</code></pre>
      <p>Ceiled division. Uses <code>x</code>.</p>
      <p>See also:</p><ul></ul>
      <h3 id="other">Other</h3>"##;
        let b = parse_langref(html);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].name, "@divCeil");
        assert_eq!(b[0].signature.as_deref(), Some("@divCeil(numerator: T, denominator: T) T"));
        assert_eq!(b[0].doc.as_deref(), Some("Ceiled division. Uses `x`."));
        assert_eq!(b[0].param_names, vec!["numerator", "denominator"]);
        assert_eq!(b[0].snippet(), "@divCeil(${1:numerator}, ${2:denominator})");
    }

    #[test]
    fn variadic_signature() {
        let (names, count) = params_from_signature("@compileLog(...) void");
        assert!(names.is_empty());
        assert_eq!(count, None);
    }
}
