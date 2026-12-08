# ZZLS - Zig Language Server

A fast Zig language server written in Rust, targeting Zig 0.17.x.

## Disclaimer;
This is AI slop. Do not be fooled by the readme that this is actually functioning, it is slop and should not be taken seriously nor used by anyone in any real context.

## Features

- **Diagnostics** via `zig ast-check` on the live buffer (fast syntax) and `zig build-obj -fno-emit-bin` (full semantic, works for library files without `main`), with precise ranges from zig's caret spans and notes attached as related information
- **Format on save** via `zig fmt --stdin`
- **Format on demand** via `textDocument/formatting` and `textDocument/rangeFormatting`
- **Completion**
  - `@` builtins of the *installed* Zig version, with signatures and docs read from its `langref.html` / `std/zig/BuiltinFn.zig`, and deprecations flagged (`@intFromEnum` → `@backingInt` in 0.17)
  - member access on anything resolvable: `std.mem.`, `@import("file.zig").`, aliases, nested containers, `@This()`, instances (`list.` for `var list: std.ArrayList(u8)`), generic type constructors, function return types, optionals/pointers (`p.?.`), payload captures (`if (x) |v|`, `for (xs) |x|`)
  - methods with snippet arguments (receiver omitted) and doc comments
  - enum literals and decl literals (`.empty`, `.init(...)`) inferred from type annotations, `==`, `switch`, call arguments, `return` and assignments; struct-init fields for `Foo{ .` / `.{ .`
  - locals, parameters and captures in scope, container declarations, keywords, primitive types, `std` auto-import
  - `@import("` paths: `std`, `builtin`, `root`, modules from `build.zig`/`build.zig.zon`, relative `.zig`/`.zon` files
  - snippets (`main`, `test`, `for`, `if`, `switch`, ...) when the client supports them
- **Hover**: declaration signature, doc comments, inferred type for unannotated declarations and captures (`const p = Point.init(1)` → type `Point`), builtin docs, import targets
- **Go to definition**: follows aliases and imports to the real target (`const Allocator = std.mem.Allocator` → `mem/Allocator.zig`), including into std
- **Go to declaration**: jumps to the binding itself (the `const` that introduces the name)
- **Document symbols** (`fn`, `struct`, `enum`, `const`, `var` declarations)
- **Code actions**
  - quick fixes for zig's errors: discard or remove unused locals/parameters/captures, `var` → `const` when never mutated, remove pointless discards, add missing `switch` prongs (or an `else` prong), add `try` / `catch unreachable` to ignored error unions, `_ = ` for ignored values, and imports for undeclared identifiers (`std`, `const mem = std.mem;`, sibling `.zig` files)
  - deprecated builtins (`@intFromEnum` → `@backingInt`, `@enumFromInt` → `@fromBackingInt`) are reported as hints and rewritten with one action (only when the installed Zig has the replacements)
  - `source.organizeImports`: sorts blocks of top-level `@import`s (`std`, `builtin`, `root`, packages, files)
  - `source.fixAll` (`source.fixAll.zzls`): applies every preferred fix at once
- Not implemented yet: find references, rename
- **Pretty terminal diagnostics** via [ariadne]([https://github.com/ariadne-lang/ariadne](https://codeberg.org/zesterer/ariadne)) (CLI mode)

## Installation

```bash
cargo install --path .
```

Make sure `zig` is in your PATH, or configure the path in your editor settings.

## Usage

### LSP Server (default)

```bash
zzls --stdio
```

### CLI Check

```bash
zzls check path/to/file.zig
```

### CLI Format

```bash
# Format a file in-place
zzls format path/to/file.zig

# Check if formatting is needed (exit code 1 if changes needed)
zzls format --check path/to/file.zig
```

## Neovim Setup

ZZLS works with Neovim's native LSP client (`vim.lsp`). Add the config file `lsp/zzls.lua` to your Neovim config directory:

```lua
-- ~/.config/nvim/lsp/zzls.lua
---@type vim.lsp.Config
return {
  cmd = { 'zzls', '--stdio' },
  filetypes = { 'zig', 'zon' },
  root_markers = { 'build.zig', 'build.zig.zon', '.git' },
  settings = {
    zzls = {
      zig_path = nil, -- auto-detect from PATH
      format_on_save = true,
      diagnostics_on_save = true,
      diagnostics_debounce_ms = 200,
    },
  },
}
```

Then in your LSP setup:

```lua
vim.lsp.enable({ 'zzls' })
```

### Keymaps

ZZLS integrates with your existing LSP keymaps:

| Key | Mode | Action |
|-----|------|--------|
| `K` | n | Hover documentation |
| `<C-k>` | i | Signature help |
| `gd` | n | Go to definition |
| `gD` | n | Go to declaration |
| `<leader>rn` | n | Rename symbol |
| `<leader>la` | n | Code actions |
| `<leader>lf` | n | Format document |
| `gr` | n | Find references |
| `<leader>ls` | n | Document symbols |

## Configuration

Settings are read from `initializationOptions`, from `workspace/configuration` (section `zzls`) after startup, and from `workspace/didChangeConfiguration`, so changing them takes effect without restarting. Keys that are not given take their defaults. In Neovim, set them via `vim.lsp.config('zzls', { settings = { zzls = { ... } } })`:

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `zig_path` | string? | nil | Path to zig binary (auto-detect from PATH if nil) |
| `format_on_save` | bool | true | Format file on save |
| `diagnostics_on_save` | bool | true | Run diagnostics on save |
| `diagnostics_on_change` | bool | false | Run the syntax check (`zig ast-check`) on unsaved changes while typing; semantic checks still run on save |
| `diagnostics_debounce_ms` | number | 200 | Delay after the last keystroke before `diagnostics_on_change` runs |

## Architecture

```
src/
├── main.rs           # CLI entry point (server/check/format subcommands)
├── server.rs         # LSP server implementation (LanguageServer trait)
├── document.rs       # Document/buffer management with ropey
├── workspace.rs      # Workspace/project detection
├── config.rs         # Configuration handling
├── analysis/
│   ├── mod.rs        # `zig env` detection (std/lib dir, version)
│   ├── tokenizer.rs  # Error-tolerant Zig tokenizer
│   ├── parse.rs      # Declaration/scope scanner
│   ├── resolve.rs    # Cross-file name and type resolution
│   └── builtins.rs   # Builtin list + docs from the installed Zig
├── features/
│   ├── code_actions.rs # Quick fixes, organize imports, fix-all
│   ├── completion.rs # Completion provider
│   └── navigation.rs # Hover, go to definition/declaration
├── bridge/
│   ├── mod.rs
│   ├── compiler.rs   # Zig compiler integration (ast-check + build-exe)
│   └── formatter.rs  # zig fmt integration
└── diagnostics/
    ├── mod.rs        # Diagnostic types and LSP conversion
    └── pretty.rs     # Ariadne-based pretty printing
```

## Dependencies

- [tower-lsp-server](https://github.com/Calastrophe/tower-lsp-server) - LSP framework
- [ls-types](https://github.com/nicorusti/ls-types) - LSP type definitions
- [ropey](https://github.com/cessen/ropey) - Rope data structure for text editing
- [tokio](https://tokio.rs/) - Async runtime
- [ariadne](h[ttps://github.com/ariadne-lang/ariadne](https://codeberg.org/zesterer/ariadne)) - Pretty error reporting
- [clap](https://docs.rs/clap) - CLI argument parsing

## License

MIT
