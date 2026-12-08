//! A small, error-tolerant Zig tokenizer.
//!
//! It is not a full implementation of the Zig grammar: it only needs to be good
//! enough to find declarations, scopes and member-access chains, and it must
//! never fail on half-typed code.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tag {
    Ident,
    Builtin,
    Keyword,
    Str,
    Char,
    Num,
    /// `///` doc comment
    DocComment,
    /// `//!` container doc comment
    ContainerDoc,
    Punct,
}

#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub tag: Tag,
    pub start: usize,
    pub end: usize,
}

/// Keywords of Zig 0.17 (from `std/zig/tokenizer.zig`).
pub const KEYWORDS: &[&str] = &[
    "addrspace", "align", "allowzero", "and", "anyframe", "anytype", "asm", "break",
    "callconv", "catch", "comptime", "const", "continue", "defer", "else", "enum",
    "errdefer", "error", "export", "extern", "fn", "for", "if", "inline", "noalias",
    "noinline", "nosuspend", "opaque", "or", "orelse", "packed", "pub", "resume",
    "return", "linksection", "struct", "suspend", "switch", "test", "threadlocal", "try",
    "union", "unreachable", "var", "volatile", "while",
];

pub fn is_keyword(s: &str) -> bool {
    KEYWORDS.contains(&s)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub fn tokenize(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let n = b.len();
    let mut toks = Vec::with_capacity(n / 4);
    let mut i = 0;

    let line_end = |from: usize| -> usize {
        let mut j = from;
        while j < n && b[j] != b'\n' {
            j += 1;
        }
        j
    };

    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;

        // Comments
        if c == b'/' && i + 1 < n && b[i + 1] == b'/' {
            let end = line_end(i);
            let is_doc = i + 2 < n && b[i + 2] == b'/' && !(i + 3 < n && b[i + 3] == b'/');
            let is_cdoc = i + 2 < n && b[i + 2] == b'!';
            if is_doc {
                toks.push(Token { tag: Tag::DocComment, start, end });
            } else if is_cdoc {
                toks.push(Token { tag: Tag::ContainerDoc, start, end });
            }
            i = end;
            continue;
        }

        // Multiline string literal line
        if c == b'\\' && i + 1 < n && b[i + 1] == b'\\' {
            let end = line_end(i);
            toks.push(Token { tag: Tag::Str, start, end });
            i = end;
            continue;
        }

        // String / char literals
        if c == b'"' || c == b'\'' {
            let quote = c;
            i += 1;
            while i < n && b[i] != quote && b[i] != b'\n' {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            if i < n && b[i] == quote {
                i += 1;
            }
            let i2 = i.min(n);
            toks.push(Token {
                tag: if quote == b'"' { Tag::Str } else { Tag::Char },
                start,
                end: i2,
            });
            i = i2;
            continue;
        }

        // Builtins and @"quoted identifiers"
        if c == b'@' {
            if i + 1 < n && b[i + 1] == b'"' {
                i += 2;
                while i < n && b[i] != b'"' && b[i] != b'\n' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                if i < n && b[i] == b'"' {
                    i += 1;
                }
                let i2 = i.min(n);
                toks.push(Token { tag: Tag::Ident, start, end: i2 });
                i = i2;
                continue;
            }
            i += 1;
            while i < n && is_ident_char(b[i]) {
                i += 1;
            }
            toks.push(Token { tag: Tag::Builtin, start, end: i });
            continue;
        }

        if is_ident_start(c) {
            while i < n && is_ident_char(b[i]) {
                i += 1;
            }
            let tag = if is_keyword(&src[start..i]) { Tag::Keyword } else { Tag::Ident };
            toks.push(Token { tag, start, end: i });
            continue;
        }

        if c.is_ascii_digit() {
            i += 1;
            while i < n {
                let d = b[i];
                if is_ident_char(d) {
                    // exponent sign: 1e+5, 0x1p-3
                    if (d == b'e' || d == b'E' || d == b'p' || d == b'P')
                        && i + 1 < n
                        && (b[i + 1] == b'+' || b[i + 1] == b'-')
                    {
                        i += 2;
                        continue;
                    }
                    i += 1;
                } else if d == b'.' && i + 1 < n && b[i + 1].is_ascii_alphanumeric() {
                    i += 1;
                } else {
                    break;
                }
            }
            toks.push(Token { tag: Tag::Num, start, end: i });
            continue;
        }

        // Punctuation. Only the multi-char operators that matter for analysis are
        // combined; everything else is a single-char token.
        let two = if i + 1 < n { Some(b[i + 1]) } else { None };
        let len = match (c, two) {
            (b'.', Some(b'.')) => {
                if i + 2 < n && b[i + 2] == b'.' { 3 } else { 2 }
            }
            (b'=', Some(b'=')) | (b'=', Some(b'>')) => 2,
            (b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^', Some(b'=')) => 2,
            (b'|', Some(b'|')) | (b'+', Some(b'+')) | (b'*', Some(b'*')) => 2,
            _ => {
                // skip invalid UTF-8 continuation bytes as part of one token
                let mut l = 1;
                while i + l < n && (b[i + l] & 0xC0) == 0x80 {
                    l += 1;
                }
                l
            }
        };
        toks.push(Token { tag: Tag::Punct, start, end: i + len });
        i += len;
    }

    toks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(src: &str) -> Vec<&str> {
        tokenize(src).iter().map(|t| &src[t.start..t.end]).collect()
    }

    #[test]
    fn basic() {
        assert_eq!(
            texts("const x: u32 = @as(u32, 1..2); // hi"),
            vec!["const", "x", ":", "u32", "=", "@as", "(", "u32", ",", "1", "..", "2", ")", ";"]
        );
    }

    #[test]
    fn strings_and_docs() {
        let src = "/// doc\nconst s = \"a\\\"b\"; \\\\ multi\n'x'";
        let toks = tokenize(src);
        assert_eq!(toks[0].tag, Tag::DocComment);
        assert_eq!(toks[4].tag, Tag::Str);
        assert_eq!(&src[toks[4].start..toks[4].end], "\"a\\\"b\"");
        assert_eq!(toks[6].tag, Tag::Str);
        assert_eq!(toks[7].tag, Tag::Char);
    }

    #[test]
    fn field_access_after_number_range() {
        assert_eq!(texts("a.b.?.*"), vec!["a", ".", "b", ".", "?", ".", "*"]);
        assert_eq!(texts("x[0..]"), vec!["x", "[", "0", "..", "]"]);
        assert_eq!(texts("1.5e+3"), vec!["1.5e+3"]);
    }
}
