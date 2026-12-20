# Relay Desktop

Relay is a local-first desktop workspace for coding projects, agent conversations, prompt queues, reviews, and design work.

**Status:** active development. The web workbench builds; the native Rust app and Windows installers still need a verified build before release.

## Stack

- Tauri 2 and Rust for desktop and local project operations
- React, TypeScript, Vite, and CodeMirror for the workbench
- SQLite for local project and prompt-queue state
- Markdown files for global and per-project memory

## Development prerequisites

- Rust 1.88+ and the Tauri prerequisites for your platform
- Node.js 20 or newer and pnpm
- On Windows: Microsoft C++ Build Tools and WebView2

## Run

```sh
pnpm install
pnpm tauri dev
```

The application is designed to use locally installed provider CLIs and FigCraft's MCP server. It does not claim a provider or design-tool connection until Relay can verify it.

