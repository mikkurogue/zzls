use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::diagnostics::{DiagnosticLevel, DiagnosticNote, ZigDiagnostic};

#[derive(Debug, Clone)]
pub struct ZigCompiler {
    zig_path: PathBuf,
}

impl ZigCompiler {
    pub fn new(zig_path: PathBuf) -> Self {
        Self { zig_path }
    }

    /// Check a file on disk.
    pub async fn check(&self, file: &Path) -> Result<Vec<ZigDiagnostic>, CompilerError> {
        let source = std::fs::read_to_string(file).map_err(|e| CompilerError::Io(e.to_string()))?;
        self.check_source(&source, file).await
    }

    /// Check source text: `zig ast-check` on the in-memory text for fast
    /// syntax/AstGen errors, plus `zig build-obj -fno-emit-bin` on the file on
    /// disk for semantic errors. Returns combined, de-duplicated diagnostics
    /// that belong to `file`.
    pub async fn check_source(&self, source: &str, file: &Path) -> Result<Vec<ZigDiagnostic>, CompilerError> {
        let (ast_result, build_result) = tokio::join!(self.ast_check(source, file), self.build_check(file));

        let ast = ast_result?;
        // Semantic analysis is only meaningful once the file parses; if the
        // buffer has syntax errors, those are what the user needs to see.
        let build = if ast.iter().any(|d| d.level == DiagnosticLevel::Error) {
            vec![]
        } else {
            build_result.unwrap_or_default()
        };

        let mut diagnostics = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for diag in ast.into_iter().chain(build) {
            let key = (diag.line, diag.column, diag.message.clone());
            if seen.insert(key) {
                diagnostics.push(diag);
            }
        }
        Ok(diagnostics)
    }

    /// Fast syntax/AstGen check of unsaved text only (no semantic analysis,
    /// which needs the file on disk).
    pub async fn check_syntax(&self, source: &str, file: &Path) -> Result<Vec<ZigDiagnostic>, CompilerError> {
        self.ast_check(source, file).await
    }

    /// `zig ast-check` reading the buffer from stdin.
    async fn ast_check(&self, source: &str, file: &Path) -> Result<Vec<ZigDiagnostic>, CompilerError> {
        let mut cmd = Command::new(&self.zig_path);
        cmd.arg("ast-check");
        // ZON files must be checked as ZON; ast-check picks the mode from the
        // file name, so pass the path for those.
        let use_stdin = file.extension().is_none_or(|e| e != "zon");
        if !use_stdin {
            cmd.arg(file);
        }
        let mut child = cmd
            .stdin(if use_stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| CompilerError::Process(e.to_string()))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(source.as_bytes()).await.map_err(|e| CompilerError::Io(e.to_string()))?;
            drop(stdin);
        }
        let output = child.wait_with_output().await.map_err(|e| CompilerError::Process(e.to_string()))?;
        if output.status.success() {
            return Ok(vec![]);
        }
        let combined = format!("{}\n{}", String::from_utf8_lossy(&output.stderr), String::from_utf8_lossy(&output.stdout));
        Ok(parse_zig_diagnostics(&combined, file, None))
    }

    /// `zig build-obj -fno-emit-bin <file>` for semantic errors.
    ///
    /// `build-obj` rather than `build-exe`: the latter requires a `main`, and
    /// on a library file reports a spurious error inside `std/start.zig`.
    async fn build_check(&self, file: &Path) -> Result<Vec<ZigDiagnostic>, CompilerError> {
        if file.extension().is_some_and(|e| e == "zon") {
            return Ok(vec![]);
        }
        let cwd = file.parent().map(Path::to_path_buf);
        let mut cmd = Command::new(&self.zig_path);
        cmd.arg("build-obj")
            .arg(file)
            .arg("-fno-emit-bin")
            .arg("--color")
            .arg("off")
            .arg("-fno-reference-trace");
        if let Some(dir) = &cwd {
            cmd.current_dir(dir);
        }
        let output = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| CompilerError::Process(e.to_string()))?;
        if output.status.success() {
            return Ok(vec![]);
        }
        let combined = format!("{}\n{}", String::from_utf8_lossy(&output.stderr), String::from_utf8_lossy(&output.stdout));
        Ok(parse_zig_diagnostics(&combined, file, cwd.as_deref()))
    }
}

/// Errors that come from compiling a file outside of its build graph and are
/// not real problems in the user's code.
fn is_standalone_artifact(msg: &str) -> bool {
    // `@import("some_module")` that build.zig wires up
    (msg.starts_with("no module named '") && msg.contains("available within module"))
        // build.zig.zon / root-relative imports outside the module path
        || msg.starts_with("import of file outside module path")
}

/// Messages that read better with the offending identifier appended.
const APPEND_NAME_MSGS: &[&str] = &["unused", "redundant", "shadow", "undeclared", "not defined"];

/// Parse zig's error output:
///
/// ```text
/// path:line:col: error: message
///     source line
///     ~~~~^~~~~
/// path:line:col: note: message
/// ```
///
/// Notes are attached to the preceding error. Diagnostics located in files
/// other than `target` are dropped (they cannot be shown in this buffer).
pub(crate) fn parse_zig_diagnostics(output: &str, target: &Path, cwd: Option<&Path>) -> Vec<ZigDiagnostic> {
    let target_canon = target.canonicalize().unwrap_or_else(|_| target.to_path_buf());
    let lines: Vec<&str> = output.lines().collect();
    let mut out: Vec<ZigDiagnostic> = Vec::new();
    // whether the last top-level error was kept (its notes follow it)
    let mut last_kept = false;

    let mut i = 0;
    while i < lines.len() {
        let Some(mut diag) = parse_zig_error_line(lines[i], target, cwd) else {
            i += 1;
            continue;
        };

        // source + caret lines
        if i + 2 < lines.len() && is_caret_line(lines[i + 2]) {
            let code = lines[i + 1];
            let caret = lines[i + 2];
            if let Some((s, e)) = caret_span(caret) {
                diag.column = s as u32 + 1;
                diag.end_line = Some(diag.line);
                diag.end_column = Some(e as u32 + 1);
                if APPEND_NAME_MSGS.iter().any(|m| diag.message.contains(m)) && !diag.message.contains('\'') {
                    if let Some(name) = code.get(s..e).map(str::trim).filter(|n| !n.is_empty()) {
                        diag.message = format!("{}: {}", diag.message, name);
                    }
                }
            }
            i += 2;
        }
        i += 1;

        let in_target = {
            let p = diag.file.canonicalize().unwrap_or_else(|_| diag.file.clone());
            p == target_canon
        };

        if diag.level == DiagnosticLevel::Note {
            if last_kept {
                if let Some(parent) = out.last_mut() {
                    parent.notes.push(DiagnosticNote {
                        message: diag.message,
                        file: Some(diag.file),
                        line: Some(diag.line),
                        column: Some(diag.column),
                    });
                }
            }
            continue;
        }

        last_kept = in_target && !is_standalone_artifact(&diag.message);
        if last_kept {
            out.push(diag);
        }
    }
    out
}

fn is_caret_line(l: &str) -> bool {
    let t = l.trim();
    !t.is_empty() && t.chars().all(|c| c == '^' || c == '~') && t.contains('^')
}

/// Byte span `[start, end)` of the `~~^~~` markers.
fn caret_span(l: &str) -> Option<(usize, usize)> {
    let s = l.find(['^', '~'])?;
    let e = l.rfind(['^', '~'])? + 1;
    Some((s, e))
}

/// Parse a single `file:line:col: level: message` header.
fn parse_zig_error_line(line: &str, default_file: &Path, cwd: Option<&Path>) -> Option<ZigDiagnostic> {
    // Split from the right of the location: paths may contain ':' (Windows drive letters).
    let (level, idx, tag_len) = [
        (DiagnosticLevel::Error, ": error: "),
        (DiagnosticLevel::Warning, ": warning: "),
        (DiagnosticLevel::Note, ": note: "),
        (DiagnosticLevel::Help, ": help: "),
    ]
    .into_iter()
    .filter_map(|(lvl, tag)| line.find(tag).map(|i| (lvl, i, tag.len())))
    .min_by_key(|(_, i, _)| *i)?;

    let location = &line[..idx];
    let message = line[idx + tag_len..].trim().to_string();

    let mut parts = location.rsplitn(3, ':');
    let col_num: u32 = parts.next()?.trim().parse().ok()?;
    let line_num: u32 = parts.next()?.trim().parse().ok()?;
    let file_str = parts.next()?.trim();

    let path = if file_str.is_empty() || file_str == "<input>" || file_str == "<stdin>" {
        default_file.to_path_buf()
    } else {
        let p = PathBuf::from(file_str);
        match (p.is_relative(), cwd) {
            (true, Some(dir)) => dir.join(p),
            _ => p,
        }
    };

    Some(ZigDiagnostic {
        file: path,
        line: line_num,
        column: col_num,
        end_line: None,
        end_column: None,
        level,
        message,
        notes: vec![],
    })
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum CompilerError {
    Io(String),
    Process(String),
    Parse(String),
}

impl std::fmt::Display for CompilerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompilerError::Io(e) => write!(f, "IO error: {}", e),
            CompilerError::Process(e) => write!(f, "Process error: {}", e),
            CompilerError::Parse(e) => write!(f, "Parse error: {}", e),
        }
    }
}

impl std::error::Error for CompilerError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spans_notes_and_filters_other_files() {
        let out = "\
/abs/lib.zig:2:11: error: unused local constant
    const unused = 3;
          ^~~~~~
/usr/lib/zig/std/start.zig:787:43: error: root source file struct 'lib' has no member named 'main'
    const fn_info = @typeInfo(@TypeOf(root.main)).@\"fn\";
                                      ~~~~^~~~~
/abs/lib.zig:1:1: note: struct declared here
pub fn add(a: u32, b: u32) u32 {
^~~
/abs/lib.zig:5:3: error: expected type 'u32', found 'bool'
  x = true;
  ~~^~~~~~
/abs/lib.zig:1:1: note: some note
x
^
referenced by:
    main: lib.zig:1:52
";
        let d = parse_zig_diagnostics(out, Path::new("/abs/lib.zig"), None);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].message, "unused local constant: unused");
        assert_eq!((d[0].column, d[0].end_column), (11, Some(17)));
        assert!(d[0].notes.is_empty(), "note of the dropped start.zig error must not attach");
        assert_eq!(d[1].column, 3);
        assert_eq!(d[1].notes.len(), 1);
    }

    #[test]
    fn stdin_and_relative_paths() {
        let out = "<stdin>:1:11: error: expected expression, found ';'\nconst a = ;\n          ^\nsub/i.zig:1:19: error: no module named 'mod' available within module 'i'\n";
        let d = parse_zig_diagnostics(out, Path::new("/x/a.zig"), Some(Path::new("/x")));
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].file, PathBuf::from("/x/a.zig"));
    }
}
