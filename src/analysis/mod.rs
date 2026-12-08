pub mod builtins;
pub mod parse;
pub mod resolve;
pub mod tokenizer;

use std::path::{Path, PathBuf};

pub use builtins::Builtin;
pub use parse::ParsedFile;
pub use resolve::Analyzer;

/// Information about the Zig installation, from `zig env`.
#[derive(Debug, Clone, Default)]
pub struct ZigEnv {
    pub zig_exe: Option<PathBuf>,
    pub lib_dir: Option<PathBuf>,
    pub std_dir: Option<PathBuf>,
    pub version: Option<String>,
}

/// The minor version this server targets.
pub const TARGET_ZIG_MINOR: u32 = 17;

impl ZigEnv {
    /// Run `<zig> env` (ZON output since 0.14) and pick out the paths.
    pub fn detect(zig: &Path) -> ZigEnv {
        let mut env = ZigEnv { zig_exe: Some(zig.to_path_buf()), ..Default::default() };
        let Ok(out) = std::process::Command::new(zig).arg("env").output() else {
            return env;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            let line = line.trim();
            let Some((key, value)) = line.split_once('=') else { continue };
            let key = key.trim().trim_start_matches('.');
            let value = value.trim().trim_end_matches(',').trim();
            // ZON string literal, or a JSON string in very old versions
            let value = value.trim_matches('"').replace("\\\\", "\\");
            match key.trim_matches('"') {
                "lib_dir" => env.lib_dir = Some(PathBuf::from(value)),
                "std_dir" => env.std_dir = Some(PathBuf::from(value)),
                "version" => env.version = Some(value),
                _ => {}
            }
        }
        if env.std_dir.is_none() {
            env.std_dir = env.lib_dir.as_ref().map(|l| l.join("std"));
        }
        env
    }

    /// `(major, minor)` of the detected version.
    pub fn major_minor(&self) -> Option<(u32, u32)> {
        let v = self.version.as_deref()?;
        let mut it = v.split(|c: char| c == '.' || c == '-');
        let major = it.next()?.parse().ok()?;
        let minor = it.next()?.parse().ok()?;
        Some((major, minor))
    }

    /// A warning to show when the installed Zig is not the targeted version.
    pub fn version_warning(&self) -> Option<String> {
        let (maj, min) = self.major_minor()?;
        if maj == 0 && min != TARGET_ZIG_MINOR {
            Some(format!(
                "zzls targets Zig 0.{TARGET_ZIG_MINOR}.x but found Zig {}; some features may not work",
                self.version.as_deref().unwrap_or("?")
            ))
        } else {
            None
        }
    }
}
