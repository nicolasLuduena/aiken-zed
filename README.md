# aiken-zed

Modern **Aiken** language extension for the [Zed](https://zed.dev) editor, built for current Zed versions and Aiken v1.1+, with full **multi-project / monorepo LSP support**.

## Features

- **Outline & Navigation**
  - File Outline, breadcrumbs, and sticky scroll (`outline.scm` + LSP `textDocument/documentSymbol`) covering `validator` blocks and nested handlers (`spend`, `mint`, `withdraw`, `publish`, `vote`, `propose`, `else`), `fn`, `test`, `bench`, `type` structs (with fields), `type` enums (with variants), `type` aliases, `const`, and doc comments (`///`).
  - Project-wide symbol search (`workspace/symbol`, `Cmd+T` / `Ctrl+T`) across every Aiken project in your workspace.
  - Tree-sitter text objects (`textobjects.scm`) for functions, validators, types, and comments.
- **Go to Definition & Full LSP**
  - Type-checked Go to Definition (`textDocument/definition`), Go to Type Definition (`textDocument/typeDefinition`), Hover (with source/doc fallback for type annotations, imports, and `build/packages/*`), Live Diagnostics, Formatting, and Code Actions / Quickfixes powered by your installed `aiken lsp`.
  - **Autocompletion (`textDocument/completion`)** for `use` module paths, unqualified `{...}` exports, qualified `alias.member` accesses, local bindings, and Aiken v1.1+ keywords.
  - **Signature Help (`textDocument/signatureHelp`)** with active parameter tracking, labeled arguments, and `|>` pipeline support.
  - **Find All References (`textDocument/references`)** across the owning project and **Document Highlights (`textDocument/documentHighlight`)**.
  - **Rename Symbol (`textDocument/rename` + `prepareRename`)** across files (updating definitions, call sites, and `use` imports while respecting Aiken casing and read-only dependencies).
  - **Inlay Hints (`textDocument/inlayHint`)** for both positional call parameter names (with `|>` pipeline awareness) and compiler-inferred `: Type` hints on untyped `let` / `expect` bindings (lazily queried from `aiken lsp` and cached between saves).
  - **Smart Selection (`textDocument/selectionRange`) & Folding Ranges (`textDocument/foldingRange`)** for import blocks, doc/line comment blocks, and nested expressions/blocks.
  - **Call Hierarchy (`textDocument/prepareCallHierarchy`, `incomingCalls`, `outgoingCalls`)** tracing callers and callees across validators, handlers, functions, tests, benchmarks, and dependencies.
  - **Auto-Import Code Actions (`textDocument/codeAction`)** merging cleanly into existing `use` statements or inserting new imports.
  - Fixes `aiken lsp`'s quadruple-slash `file:////` URI bug on Linux/macOS so cross-module and dependency jumps work reliably in Zed.
  - Standalone formatting for scratch `.ak` files outside any project via `aiken fmt --stdin`.
- **Multiple Projects Support (Monorepo + Multi-Root Workspaces)**
  - Powered by `aiken-lsp-mux` (in [`lsp-mux/`](lsp-mux/)), a lightweight Rust LSP multiplexer that wraps your installed `aiken lsp`.
  - Walks up from every opened `.ak` file to find its nearest `aiken.toml` (skipping `build/packages/*`), lazily spawns and supervises one `aiken lsp` per project with the correct working directory, namespaces compilation progress tokens per project, and watches `**/aiken.toml` for project reloads.
- **Aiken v1.1+ Syntax & Tasks**
  - Uses [`grammar-grove/tree-sitter-aiken`](https://github.com/grammar-grove/tree-sitter-aiken) with full Aiken v1.1+ syntax (`bench`, `via`, `error`, `todo`, `and`/`or`, `<-`, `@tag`/`@list`, variadic `trace`, `if ... is`, record spread updates, `fail once`, binary/octal ints).
  - Granular syntax highlighting (`highlights.scm`), auto-indentation, bracket matching, and comment injections.
  - Gutter Run buttons (`runnables.scm` + `tasks.json`) to run individual `test` and `bench` items with automatic nearest-`aiken.toml` discovery.

## Installation

### Prerequisites

Install the [Aiken toolchain](https://aiken-lang.org/installation-instructions) so `aiken` is available on your `PATH`.

### Local / Dev Extension

1. Build and install `aiken-lsp-mux` on your `PATH`:

   ```bash
   cargo install --path lsp-mux
   ```

2. Build the WASM extension (optional — Zed also builds it when installing as a dev extension):

   ```bash
   rustup target add wasm32-wasip1
   cargo build --target wasm32-wasip1 --release
   ```

3. In Zed, open the Command Palette and run **`zed: install dev extension`**, then select this repository directory.

> When prebuilt GitHub Releases are published, the extension also automatically downloads `aiken-lsp-mux` if it isn't found on `PATH`, and falls back to `aiken lsp` directly if offline.

## Configuration

Optional settings in Zed's `settings.json`:

```json
{
  "lsp": {
    "aiken": {
      "settings": {
        "aiken_path": "/custom/path/to/aiken",
        "direct_lsp": false
      }
    }
  }
}
```

Or override the language server binary directly:

```json
{
  "lsp": {
    "aiken": {
      "binary": {
        "path": "/path/to/aiken-lsp-mux",
        "arguments": ["--stdio"]
      }
    }
  }
}
```

## Testing

```bash
# Run unit and real multi-project integration tests (requires `aiken` on PATH)
cargo test --manifest-path lsp-mux/Cargo.toml

# Verify the Zed WASM extension compiles cleanly
cargo build --target wasm32-wasip1 --release
```

## License

Apache-2.0
