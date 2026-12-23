# Ghost-mux — Dashboard Builder

## Overview

Ghost-mux is a GPUI-based desktop **dashboard builder**. The app starts with a single full-screen panel. The user can split any panel horizontally or vertically to create arbitrary grid layouts. All splits are resizable via drag handles.

Additionally, a headless server is included that hosts a lightweight, mobile-responsive **Web Dashboard** served at `/`. The web client mirrors the desktop app's layout splitting capabilities and provides file exploration, text editing, terminal sessions, and Git operations over a custom JSON-RPC API.

## Design Reference

- Theme, colors, and font reference image: [assets/design/reference-theme1.png](file:///Users/saranyadamo/Downloads/ghost-mux/assets/design/reference-theme1.png)
- Preview:

![Ghost-mux design reference](file:///Users/saranyadamo/Downloads/ghost-mux/assets/design/reference-theme1.png)

---

## Architecture

### Layout Tree ([PanelLayout](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L8))

The entire UI is represented as a **binary tree** stored via [DashboardState::layout](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L56) inside [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L306):

```
Leaf(id)                     — a single panel with content
HSplit { left, right, id }   — two panels side-by-side (resizable)
VSplit { top, bottom, id }   — two panels stacked (resizable)
```

- [Leaf](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L9): a single panel with content.
- [HSplit](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L10): two panels side-by-side (resizable).
- [VSplit](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L15): two panels stacked (resizable).

Every node has a unique `usize` ID managed by [DashboardView::next_id](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L345).

### State — [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L306)

`DashboardView` maintains a map of [DashboardState](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L53) objects:

| Struct | Field | Type | Purpose |
|---|---|---|---|
| [DashboardState](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L53) | [layout](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L56) | [PanelLayout](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L8) | Root of the layout tree for the dashboard |
| [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L306) | [next_id](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L345) | `usize` | Monotonically increasing ID counter for nodes and tabs |

Mutations:
- **Layout Splits/Closes**:
  - [split_panel](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2690) — replace [Leaf](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L9) with an [HSplit](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L10) or [VSplit](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L15)
  - [close_panel](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2734) — remove [Leaf](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L9); sibling fills the space
- **Tab Management**:
  - [add_panel_tab](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2334) — add a new tab to a panel
  - [remove_panel_tab](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2363) — remove a tab from a panel
  - [switch_panel_tab](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2432) — activate a different tab in a panel
  - [set_panel_tab_content](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2474) — set a tab's component content
- **Dashboard CRUD**:
  - [add_dashboard](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L1131) — add a new dashboard
  - [switch_dashboard](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L1140) — switch active dashboard
  - [remove_dashboard](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L1322) — delete a dashboard

Mutations trigger `cx.notify()` so GPUI re-renders.

### Rendering — [render_layout](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2778)

Recursively traverses the tree:
- [Leaf](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L9) → [render_panel](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L2870) — shows panel content + toolbar
- [HSplit](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L10) → [h_resizable](file:///Users/saranyadamo/Downloads/ghost-mux/patches/gpui-component/crates/ui/src/resizable/mod.rs#L15)(...) with two [resizable_panel](file:///Users/saranyadamo/Downloads/ghost-mux/patches/gpui-component/crates/ui/src/resizable/mod.rs#L25) children
- [VSplit](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L15) → [v_resizable](file:///Users/saranyadamo/Downloads/ghost-mux/patches/gpui-component/crates/ui/src/resizable/mod.rs#L20)(...) with two [resizable_panel](file:///Users/saranyadamo/Downloads/ghost-mux/patches/gpui-component/crates/ui/src/resizable/mod.rs#L25) children

Resizable split IDs are formed as `"h-{id}"` / `"v-{id}"` and must be unique across the whole tree (guaranteed because [DashboardView::next_id](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L345) is monotonic).

### Panel Toolbar

Each leaf panel shows a floating toolbar (top-right corner, absolute position) with:
- `⬜→` — split panel horizontally (side by side)
- `⬜↓` — split panel vertically (stacked)
- `✕` — close panel (hidden when only one panel remains)

Buttons dispatch mutations via `cx.listener(move |this, _, _, cx| { ... })`.

---

## Panel Content & Components

Dashboard panels can load different components represented by the [PanelContent](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L124) enum. Rendering is routed by [render_panel_content](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L7530) to the respective rendering functions:

- **Terminal**: Handled via [TerminalModel](file:///Users/saranyadamo/Downloads/ghost-mux/src/terminal/mod.rs#L41) which manages the PTY stream, terminal mouse tracking ([send_mouse_event](file:///Users/saranyadamo/ghost-mux/src/terminal/mod.rs#L650), [scroll_wheel](file:///Users/saranyadamo/ghost-mux/src/terminal/mod.rs#L726)), and shell lifetime via [ShellProcess](file:///Users/saranyadamo/ghost-mux/src/shell_process.rs#L14). Rendered via [render_terminal](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L8800) using `libghostty-vt` for terminal emulation.
- **FileExplorer**: Built-in tree explorer rendered via [render_explorer](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L7203) supporting file tree actions (create, delete, rename).
- **Git**: Sidebar/split component rendered via [render_git](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L8119) to track file diffs and tree changes.
- **Browser**: Integrates Cocoa's WKWebView wrapper [WebViewHandle](file:///Users/saranyadamo/Downloads/ghost-mux/src/browser.rs#L79) for macOS environments.
- **Editor**: Text/code file editor rendered via [render_panel_editor](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L9990) with file state management, file save/editing, and diff modes (supporting [render_modal_editor](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L9387), [render_side_by_side_line](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L9797), and [render_inline_diff_line](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L9943)). LSP-backed autocompletion, definitions, and hover actions are powered by [LspClient](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L31) using [GhostCompletionProvider](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L351), [GhostHoverProvider](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L405), and [GhostDefinitionProvider](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L443).
- **Diagnostics**: Workspace diagnostics panel rendered via [render_diagnostics_panel](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L7743) displaying code compilation warnings and errors.

---

## Supported AI Agents & Integrations

Ghost-mux provides first-class support and integration for LLM and coding CLI agents. It includes automatic lifecycle hook configuration via [src/hook_server.rs](file:///Users/saranyadamo/ghost-mux/src/hook_server.rs), process hierarchy detection via [is_llm_cli_agent](file:///Users/saranyadamo/ghost-mux/src/dashboard.rs#L6061), dynamic tab badge icons, and attention/prompt notifications.

### Supported Agents Matrix

| Agent | Commands / Process Names | Integration Type & Config | System Status | Features |
|---|---|---|---|---|
| **Antigravity** | `antigravity`, `agy` | Built-in / Native (`~/.antigravity`, `~/.antigravitycli`) | Installed (`/Users/saranyadamo/.local/bin/agy`) | Custom icon, prompt detection, skill & rules loading (`AGENTS.md`) |
| **OpenCode** | `opencode`, `open-code` | Plugin auto-configured at `~/.config/opencode/plugin/ghost-mux-notify.js` | Installed (`/opt/homebrew/bin/opencode`) | Custom icon, session lifecycle hooks (`Start`, `Stop`, `PermissionRequest`), idle notifications |
| **Pi CLI** | `pi`, `pi-coding-agent`, `earendil-works/pi` | Extension auto-configured at `~/.pi/agent/extensions/ghost-mux-hooks.ts` | Installed (`/opt/homebrew/bin/pi`) | Custom icon, session start/end and turn tracking |
| **Copilot CLI** | `copilot`, `copilot-cli`, `gh-copilot` | CLI process tracker (`~/.copilot`) | Installed (`/opt/homebrew/bin/copilot`) | Custom icon, prompt & input attention alerts |
| **Gemini CLI** | `gemini` | Nested hook config (`~/.gemini/settings.json`) | Installed (`/opt/homebrew/bin/gemini`) | Process detection, lifecycle hooks, attention prompts |
| **Claude Code** | `claude`, `claude-code` | Nested hook config (`~/.claude/settings.json`) | Config present (`~/.claude`) | Custom icon, lifecycle hooks, waiting-for-input alerts |
| **Cursor** | `cursor` | Flat hook config (`~/.cursor/hooks.json`) | Config present (`~/.cursor`) | Hook events via local TCP server |
| **Aider** | `aider` | CLI process tracker | Compatible | Custom icon, prompt and completion detection |
| **Mentat** | `mentat` | CLI process tracker | Compatible | Custom icon, prompt and completion detection |

### Agent Lifecycle Hooks Architecture

1. **TCP Hook Server** ([start_hook_server](file:///Users/saranyadamo/ghost-mux/src/hook_server.rs#L11)): Binds an ephemeral local TCP port to receive JSON-RPC / HTTP lifecycle events (`SessionStart`, `Start`, `Stop`, `PermissionRequest`).
2. **Auto-Patching** ([setup_agent_hooks](file:///Users/saranyadamo/ghost-mux/src/hook_server.rs#L111)): On startup, Ghost-mux inspects configured agent profiles from [AppSettings::agents](file:///Users/saranyadamo/ghost-mux/src/settings.rs#L12) and delegates to [agent_hooks::install](file:///Users/saranyadamo/ghost-mux/src/agent_hooks.rs#L29) to install/update runner scripts and plugins (`notify.sh`, OpenCode plugin, Pi extension).
3. **Prompt & Attention Alerts** ([line_looks_like_prompt](file:///Users/saranyadamo/ghost-mux/src/dashboard.rs#L6120)): When an agent becomes idle or requests user approval/input, Ghost-mux raises an attention alert and triggers system desktop notifications.
4. **Server notifications**: in `ghost-mux-server`, each PTY gets `GHOST_MUX_HOOK_URL=http://127.0.0.1:<port>/hook/<pty_id>/<token>`; `SessionStart` marks the agent present but idle; a turn that ends (`Stop` after `Start`) or a `PermissionRequest` becomes a `notify` message on `/events` and a Web Push to subscribed devices ([ServerState::notify](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/main.rs#L390), via [Notifier::deliver](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/main.rs#L305); chats continued in a terminal deliver under `chat_id`).
5. **Agent Sessions Combobox**: Automatically detects the active agent running in any terminal panel and renders a sessions combobox on top. Clicking the combobox lists historical sessions (with workspace folders and relative timestamps) and enables 1-click resume/switching.

---

## Key Files

| File | Role |
|------|------|
| [src/main.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/main.rs) | App entry point — window setup, reference theme application via [apply_reference_theme](file:///Users/saranyadamo/Downloads/ghost-mux/src/main.rs#L21), and GPUI runner in [main](file:///Users/saranyadamo/Downloads/ghost-mux/src/main.rs#L105) |
| [src/dashboard.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs) | Main view [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L306) holding [DashboardState](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L53) elements, handling pane splits/tabs, and core layout rendering |
| [src/layout.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs) | Layout binary tree model [PanelLayout](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L8) and panel component enum [PanelContent](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L124) |
| [src/lsp.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs) | Language Server Protocol (LSP) integration: [LspClient](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L31) manages process and JSON-RPC lifecycle, while [GhostCompletionProvider](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L351), [GhostHoverProvider](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L405), and [GhostDefinitionProvider](file:///Users/saranyadamo/Downloads/ghost-mux/src/lsp.rs#L443) hook IDE functions into editor buffers |
| [src/settings.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs) | Application configurations: [AppSettings](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs#L7), [ThemeSettings](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs#L65), [LayoutSettings](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs#L89), [TerminalSettings](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs#L125), and [LspSettings](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs#L155) |
| [src/persist.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/persist.rs) | Layout serialisation/deserialisation via [DashboardPersistedState](file:///Users/saranyadamo/Downloads/ghost-mux/src/persist.rs#L152), [SerDashboard](file:///Users/saranyadamo/Downloads/ghost-mux/src/persist.rs#L136), [SerPanelLayout](file:///Users/saranyadamo/Downloads/ghost-mux/src/persist.rs#L62), and [SerPanelContent](file:///Users/saranyadamo/Downloads/ghost-mux/src/persist.rs#L19) |
| [src/browser.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/browser.rs) | WKWebView wrapper [WebViewHandle](file:///Users/saranyadamo/Downloads/ghost-mux/src/browser.rs#L79) integrating macOS Cocoa webview with GPUI |
| [src/hook_server.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/hook_server.rs) | TCP Server ([start_hook_server](file:///Users/saranyadamo/Downloads/ghost-mux/src/hook_server.rs#L11)) for routing agent lifecycle notifications; [setup_agent_hooks](file:///Users/saranyadamo/Downloads/ghost-mux/src/hook_server.rs#L111) delegates config auto-patching to [agent_hooks::install](file:///Users/saranyadamo/ghost-mux/src/agent_hooks.rs#L29) |
| [src/remote_api.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/remote_api.rs) | Synchronous JSON-RPC API client ([call_remote_api](file:///Users/saranyadamo/Downloads/ghost-mux/src/remote_api.rs#L5)) over HTTP/HTTPS to headless server for remote filesystem mutations; attaches `Authorization: Bearer` when `GHOST_MUX_SERVER_KEY` is set |
| [ghost-mux-server/src/main.rs](file:///Users/saranyadamo/Downloads/ghost-mux/ghost-mux-server/src/main.rs) | Headless Server — processes JSON-RPC requests (such as [pty.list](file:///Users/saranyadamo/Downloads/ghost-mux/ghost-mux-server/src/main.rs#L840), `fs.browse`, and `chat.*`), serves embedded static files for the Web Dashboard, routes `/ws`, `/events`, `/chat`, `/auth/*`, `/push/*`, and `/hook/*`, and enforces auth unless started with `--no-auth` |
| [ghost-mux-server/src/sessions.rs](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/sessions.rs) | Server-owned PTY sessions ([PtySession](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/sessions.rs#L392), [EventBus](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/sessions.rs#L259), [Scrollback](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/sessions.rs#L149), [ModeTracker](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/sessions.rs#L69)) with byte-offset replay (new viewers or those >`REPLAY_BYTES` behind get the last `REPLAY_BYTES`; `replay=<bytes>` requests older output, `history_start`/`history_bytes` report kept range, and `replay_to` suppresses stale terminal query replies), DEC private mode tracking, notification queue & agent attention tracking (`hook_token`, `CLOSE_UNAUTHORIZED`), and active-viewer resize ownership via [serve_terminal](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/sessions.rs#L818) |
| [ghost-mux-server/src/auth.rs](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/auth.rs) | Access key, origin-bound session cookies and WebAuthn passkeys (ES256, user verification required) via [Auth](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/auth.rs#L211); persists state (also push subscriptions and the VAPID key) to `~/.ghost-mux/server/server-state.json` |
| [ghost-mux-server/src/push.rs](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/push.rs) | Web Push: VAPID JWT ([Vapid](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/push.rs#L38)) and RFC 8291 `aes128gcm` payload encryption, delivered with `ureq` |
| [ghost-mux-server/src/crypto.rs](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/crypto.rs) | Random tokens, base64url, SHA-256 and a minimal CBOR decoder for WebAuthn |
| [src/agent_hooks.rs](file:///Users/saranyadamo/ghost-mux/src/agent_hooks.rs) | Agent hook installer (`notify.sh`, Claude/Gemini/Cursor configs, Pi/OpenCode plugins) shared by the desktop app and the server |
| [web/src/AuthGate.jsx](file:///Users/saranyadamo/ghost-mux/web/src/AuthGate.jsx) | Login / biometric unlock screen, auto-lock, and the Security & notifications dialog wrapping the web app |
| [web/src/security.js](file:///Users/saranyadamo/ghost-mux/web/src/security.js) | Web client helpers for key login, passkeys (WebAuthn), service worker and push subscription |
| [web/public/sw.js](file:///Users/saranyadamo/ghost-mux/web/public/sw.js) | PWA service worker: offline app shell (excluding live routes including `/chat`), push notifications, notification clicks that open the terminal or chat |
| [ghost-mux-server/src/chat.rs](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/chat.rs) | Agent chat sessions ([ChatSession](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/chat.rs#L352)): runs Claude Code (stream-json control protocol, as the Agent SDK uses), Antigravity (`agy acp`, Agent Client Protocol) and Pi (`pi --mode rpc`) headless per [Agent](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/chat.rs#L43), translates each into one event log (`user`, `text`, `thinking`, `tool`, `permission`, `plan`, `turn_end`, …) and serves it over `/chat` via [serve_chat](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/chat.rs#L1969) with seq-based resume; `chat.*` RPC methods. `chat.switch` hands a chat to the agent's own TUI in a server PTY (`claude --resume`/`--session-id`, `agy --conversation`, `pi --session-id`) and back, importing the turns made there from the agent's transcript as `via:"terminal"` events ([hand_to_terminal](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/chat.rs#L868), [return_from_terminal](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/chat.rs#L945)); `GHOST_MUX_CLAUDE_BIN` / `GHOST_MUX_AGY_BIN` / `GHOST_MUX_PI_BIN` override the executables |
| [ghost-mux-server/src/ws.rs](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/ws.rs) | Minimal RFC 6455 WebSocket server ([WsConn](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/ws.rs#L32), [WsReader](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/ws.rs#L38), [accept](file:///Users/saranyadamo/ghost-mux/ghost-mux-server/src/ws.rs#L46)) with separate read/write halves |
| [src/shell_process.rs](file:///Users/saranyadamo/ghost-mux/src/shell_process.rs) | PTY child lifetime wrapper [ShellProcess](file:///Users/saranyadamo/ghost-mux/src/shell_process.rs#L14) — reaps exited shells in a background thread and sends `SIGHUP` + delayed `SIGKILL` to the shell and foreground process group on drop |
| [src/terminal/mod.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/terminal/mod.rs) | PTY stream wrapper [TerminalModel](file:///Users/saranyadamo/Downloads/ghost-mux/src/terminal/mod.rs#L41) implementing terminal emulation and mouse tracking via `libghostty-vt` bindings |
| [.github/workflows/build.yml](file:///Users/saranyadamo/Downloads/ghost-mux/.github/workflows/build.yml) | GitHub Actions CI build, test & release workflow for `ghost-mux-server` |
| [.devcontainer/devcontainer.json](file:///Users/saranyadamo/ghost-mux/.devcontainer/devcontainer.json) | VS Code devcontainer configuration for development environment |
| [Cargo.toml](file:///Users/saranyadamo/Downloads/ghost-mux/Cargo.toml) | Cargo workspace manifest |
| [rust-toolchain.toml](file:///Users/saranyadamo/Downloads/ghost-mux/rust-toolchain.toml) | Workspace Rust compiler version override |
| [settings.yaml](file:///Users/saranyadamo/Downloads/ghost-mux/settings.yaml) | Runtime fonts, styling boundaries, radius configurations |
| [dashboard_state.yaml](file:///Users/saranyadamo/Downloads/ghost-mux/dashboard_state.yaml) | Auto-generated persistence of layouts, tab mappings, and ratios |
| [Todo.md](file:///Users/saranyadamo/Downloads/ghost-mux/Todo.md) | Ongoing roadmap goals (LSP support, Mobile, Syntax highlight, etc.) |
| [README.md](file:///Users/saranyadamo/ghost-mux/README.md) | User overview, instructions, macOS Gatekeeper troubleshooting, Web Dashboard auth/passkey/notification/PWA docs, and Linux / Codespaces build guidelines |
| [Wasm_Compilation_Guide.md](file:///Users/saranyadamo/Downloads/ghost-mux/Wasm_Compilation_Guide.md) | Guide for client-server WebAssembly (Wasm) compilation, blockers, and architecture |
| [patches/libghostty-vt-sys](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys) | Vendored bindings of `libghostty-vt` with a custom Zig-based [build.rs](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys/build.rs#L337) detecting the repo-local Zig compiler and applying a [macOS SDK overlay](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys/build.rs#L172) when needed |
| [patches/gpui-component](file:///Users/saranyadamo/Downloads/ghost-mux/patches/gpui-component) | Local component toolkit fork modifying panel restoring behavior |
| [patches/gpui-component.patch](file:///Users/saranyadamo/Downloads/ghost-mux/patches/gpui-component.patch) | Git patch applied to upstream gpui-component repository |
| [tools/setup-patches.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/setup-patches.sh) | Shell script to clone and patch gpui-component on Unix/macOS |
| [tools/setup-patches.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/setup-patches.ps1) | PowerShell script to clone and patch gpui-component on Windows |
| [tools/linux/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/ensure-zig.sh) | Zig installer tool for Unix systems |
| [tools/macos/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/ensure-zig.sh) | macOS wrapper script checking for Zig |
| [tools/windows/ensure-zig.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/ensure-zig.ps1) | PowerShell script installing local Zig |
| [tools/windows/ensure-zig.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/ensure-zig.cmd) | Windows Command Prompt wrapper for Zig setup |
| [tools/linux/build-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/build-production.sh) | Production build pipeline for Linux/Git Bash |
| [tools/macos/build-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/build-production.sh) | macOS packaging script for release bundles, including ad-hoc code signing |
| [tools/windows/build-production.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/build-production.ps1) | Windows PowerShell release bundle compilation script |
| [tools/windows/build-production.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/build-production.cmd) | Command wrapper triggering release compile |
| [tools/linux/run-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/run-production.sh) | Launch script for production build targets under Linux |
| [tools/macos/run-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/run-production.sh) | Release app launch wrapper for macOS environments |
| [tools/windows/run-production.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/run-production.ps1) | PowerShell wrapper targeting release executable launch |
| [tools/windows/run-production.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/run-production.cmd) | CMD launcher shim for production |
| [tools/linux/dev-run.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/dev-run.sh) | Quick development runner on Unix systems |
| [tools/linux/dev-run-server.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/dev-run-server.sh) | Quick development server runner on Unix systems |
| [tools/linux/dev-run-all.sh](file:///Users/saranyadamo/ghost-mux/tools/linux/dev-run-all.sh) | Combined GUI and server dev runner on Unix systems (shares `GHOST_MUX_SERVER_KEY` with `--access-key`) |
| [tools/macos/dev-run.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/dev-run.sh) | Development runner command on macOS |
| [tools/macos/dev-run-server.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/dev-run-server.sh) | Development server runner command on macOS |
| [tools/macos/dev-run-all.sh](file:///Users/saranyadamo/ghost-mux/tools/macos/dev-run-all.sh) | Combined GUI and server dev runner on macOS (shares `GHOST_MUX_SERVER_KEY` with `--access-key`) |
| [tools/windows/dev-run.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/dev-run.ps1) | PowerShell debug dev runner on Windows |
| [tools/windows/dev-run-server.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/dev-run-server.ps1) | PowerShell debug dev server runner on Windows |
| [tools/windows/dev-run-all.ps1](file:///Users/saranyadamo/ghost-mux/tools/windows/dev-run-all.ps1) | Combined PowerShell GUI and server dev runner on Windows (shares `GHOST_MUX_SERVER_KEY` with `--access-key`) |
| [tools/windows/dev-run.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/dev-run.cmd) | CMD shim for developer run command |
| [tools/windows/dev-run-server.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/dev-run-server.cmd) | CMD shim for developer server run command |
| [web/index.html](file:///Users/saranyadamo/Downloads/ghost-mux/web/index.html) | HTML entrypoint template for the mobile-responsive Web Dashboard (PWA manifest, app title, and icons) |
| [web/src/main.jsx](file:///Users/saranyadamo/ghost-mux/web/src/main.jsx) | React entrypoint mounting [AuthGate](file:///Users/saranyadamo/ghost-mux/web/src/AuthGate.jsx) |
| [web/src/App.jsx](file:///Users/saranyadamo/ghost-mux/web/src/App.jsx) | React source for the Web Dashboard, subscribing to `/events` for live session updates and agent `notify` events, displaying attention indicators/toasts, and mounting terminal, chat, and workspace folder-picker UI |
| [web/src/ChatTab.jsx](file:///Users/saranyadamo/ghost-mux/web/src/ChatTab.jsx) | Agent chat tab: agent picker, streamed messages (light Markdown), tool cards, permission/question cards, mode selector, Stop, composer, and the `Chat \| Terminal` toggle (Ctrl+`) that shows the chat's PTY in place |
| [web/src/FolderPicker.jsx](file:///Users/saranyadamo/ghost-mux/web/src/FolderPicker.jsx) | Modal folder picker for adding server workspaces via `fs.browse` and `fs.create_dir` |
| [web/src/chatSession.js](file:///Users/saranyadamo/ghost-mux/web/src/chatSession.js) | Per-chat `/chat` WebSocket store that reduces server events into items and resumes with `since=` after reconnects |
| [web/src/icons.jsx](file:///Users/saranyadamo/ghost-mux/web/src/icons.jsx) | Shared stroke icon set (`Icon`, `GhostLogo`) used across the Web Dashboard |
| [web/src/tabIcons.js](file:///Users/saranyadamo/ghost-mux/web/src/tabIcons.js) | Icon name for each workspace tab type |
| [web/src/workspaceContext.js](file:///Users/saranyadamo/ghost-mux/web/src/workspaceContext.js) | Shared React context for workspace panels |
| [web/src/terminalSession.js](file:///Users/saranyadamo/ghost-mux/web/src/terminalSession.js) | Web terminal WebSocket client ([createTerminalSession](file:///Users/saranyadamo/ghost-mux/web/src/terminalSession.js#L176)) with byte-offset reconnect/replay (suppressing query replies before `replay_to`), loading older output on scroll to top, touch-scroll handling, `4401` unauthorized handling, and `reconnectAllSessions` |
| [web/src/index.css](file:///Users/saranyadamo/ghost-mux/web/src/index.css) | Source styles for the Web Dashboard (flex viewport sizing, touch-scroll, xterm clipping, history-reload hiding, auth gate/dialogs, attention dots/badges, and toasts) |
| [web/public/manifest.webmanifest](file:///Users/saranyadamo/ghost-mux/web/public/manifest.webmanifest) | PWA web app manifest (standalone display, theme colors, and app icons) |
| [web/dist/app.js](file:///Users/saranyadamo/ghost-mux/web/dist/app.js) | Bundled JavaScript for the Web Dashboard |
| [web/dist/style.css](file:///Users/saranyadamo/ghost-mux/web/dist/style.css) | Bundled CSS for the Web Dashboard |
| [AGENTS.md](file:///Users/saranyadamo/Downloads/ghost-mux/AGENTS.md) | Core repository documentation index (this file) |
| [.gitignore](file:///Users/saranyadamo/Downloads/ghost-mux/.gitignore) | Git ignore specifications |

---

## Framework Notes

- **GPUI** (zed-industries/zed) — reactive UI framework
- **gpui-component** (longbridge/gpui-component) — resizable panels, theme tokens
- **Theme**: always use `cx.theme()` tokens (`theme.background`, `theme.secondary`, `theme.foreground`, `theme.muted_foreground`, `theme.border`, `theme.accent`, `theme.muted`). Never hardcode colors except intentional palette values like green `rgb(0x57c994)` and red `rgb(0xf47067)`.
- **`AnyElement`**: every helper returns `.into_any_element()` for composability
- **`cx.listener`**: use `cx.listener(move |this, _, _window, cx| { ... })` for event handlers in render — captures by move, `this` is `&mut` [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L306)
- **Build**: `cargo run` (or `~/.cargo/bin/cargo run` if cargo is not on PATH)
- **Zig toolchain**: pinned at **0.15.2**, cached repo-locally at `.tools/zig/toolchain/` (gitignored). Auto-bootstrapped by [tools/linux/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/ensure-zig.sh) (or [tools/macos/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/ensure-zig.sh)) and [tools/windows/ensure-zig.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/ensure-zig.ps1) — no global Zig install required.

---

## Build & Tooling

### Zig (required for `libghostty-vt-sys` vendored build)

Zig is managed **inside this repo** — no system-wide install needed.

| Script | Purpose |
|---|---|
| [tools/linux/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/ensure-zig.sh) | Install/reuse Zig 0.15.2 in `.tools/zig/toolchain/` |
| [tools/macos/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/ensure-zig.sh) | macOS wrapper → [tools/linux/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/ensure-zig.sh) |
| [tools/windows/ensure-zig.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/ensure-zig.ps1) | Same, for Windows PowerShell |
| [tools/windows/ensure-zig.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/ensure-zig.cmd) | Windows cmd shim → [tools/windows/ensure-zig.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/ensure-zig.ps1) |

- Called automatically by [tools/linux/build-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/build-production.sh) / [tools/windows/build-production.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/build-production.ps1).
- For plain `cargo check` / `cargo build`, the [build.rs](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys/build.rs#L337) in [patches/libghostty-vt-sys](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys) walks up from `CARGO_MANIFEST_DIR` to find `.tools/zig/toolchain/zig[.exe]` automatically — no env var needed. On macOS, [macos_sdk_overlay](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys/build.rs#L172) also builds a symlinked SDK overlay with patched `.tbd` stubs (`arm64-macos`), `math.h` (`INFINITY`/`NAN`), and an `xcrun` shim when the host SDK omits `arm64-macos` from `libSystem.tbd`.
- Pin a different version: `ZIG_VERSION=0.16.0 [./tools/linux/ensure-zig.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/ensure-zig.sh)`

### Production Bundle

The build scripts compile a `--release` binary, collect non-system runtime dylibs, and package the output:
- **macOS**: Generates a native self-contained app bundle at `dist/Ghost-mux.app` complete with `Info.plist`, compiled `AppIcon.icns`, and ad-hoc code signs all libraries and binaries if the `codesign` tool is available.
- **Linux**: Outputs a self-contained directory to `dist/ghost-mux/`.
- **Windows**: Outputs to `dist/ghost-mux/`.

| Script | OS |
|---|---|
| [tools/linux/build-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/build-production.sh) | Linux, Git Bash on Windows |
| [tools/macos/build-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/build-production.sh) | macOS |
| [tools/windows/build-production.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/build-production.ps1) | Windows PowerShell |
| [tools/windows/build-production.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/build-production.cmd) | Windows cmd (delegates to ps1) |

macOS: packages the executable, libraries, settings, web client files, and icon into `dist/Ghost-mux.app`. If the `codesign` tool is available, it performs ad-hoc code signing on all libraries and binaries (including the overall bundle). On startup, if launched as a bundle (or from `/`), it pivots working directory to `~/Library/Application Support/ghost-mux` where it copies `settings.yaml` and saves layout state.
Linux: uses `ldd` + `patchelf` (or `chrpath`, or a `run.sh` wrapper as fallback).  
Windows: no bundling needed; PE binaries link against system DLLs.

### Running the Bundled Executable

| Script | OS |
|---|---|
| [tools/linux/run-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/linux/run-production.sh) | Linux, Git Bash |
| [tools/macos/run-production.sh](file:///Users/saranyadamo/Downloads/ghost-mux/tools/macos/run-production.sh) | macOS |
| [tools/windows/run-production.ps1](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/run-production.ps1) | Windows PowerShell |
| [tools/windows/run-production.cmd](file:///Users/saranyadamo/Downloads/ghost-mux/tools/windows/run-production.cmd) | Windows cmd |

macOS: launches the `Ghost-mux.app` bundle via macOS `open`. Note that for pre-built release bundles downloaded directly from GitHub Releases, macOS Gatekeeper may block execution. The user can clear the quarantine attribute via `xattr -cr /Applications/Ghost-mux.app` to resolve this (see [README.md](file:///Users/saranyadamo/ghost-mux/README.md#L96-L109) for more details).
Linux: prefers `run.sh` wrapper inside the bundle (Linux fallback) over calling the binary directly.

---

## Development Workflow

### macOS

```bash
# Install repo-local Zig (first time or to update)
./tools/macos/ensure-zig.sh

# Quick type check (Zig auto-detected — no env var needed)
cargo check

# Dev run GUI app
./tools/macos/dev-run.sh

# Dev run GUI and server separately
./tools/macos/dev-run-server.sh

# Dev run GUI and server together (exports/reuses GHOST_MUX_SERVER_KEY and passes --access-key)
./tools/macos/dev-run-all.sh

# Production bundle → dist/<bin>/
./tools/macos/build-production.sh

# Launch bundled binary
./tools/macos/run-production.sh
```

### Linux (including GitHub Codespaces)

For Linux environments and GitHub Codespaces, install the LLVM C++ standard library prerequisites before setup:

```bash
# Install LLVM C++ prerequisites
sudo apt-get update
sudo apt-get install -y libc++-dev libc++abi-dev

# Install repo-local Zig (first time or to update)
./tools/linux/ensure-zig.sh

# Quick type check
cargo check

# Dev run GUI app
./tools/linux/dev-run.sh

# Dev run server separately
./tools/linux/dev-run-server.sh

# Dev run GUI and server together (exports/reuses GHOST_MUX_SERVER_KEY and passes --access-key)
./tools/linux/dev-run-all.sh

# Production bundle → dist/<bin>/
./tools/linux/build-production.sh

# Launch bundled binary
./tools/linux/run-production.sh
```

### Windows (PowerShell)

```powershell
# Install repo-local Zig (first time or to update)
.\tools\windows\ensure-zig.ps1

# Quick type check
cargo check

# Dev run GUI app
.\tools\windows\dev-run.ps1

# Dev run server separately
.\tools\windows\dev-run-server.ps1

# Dev run GUI and server together (sets/reuses GHOST_MUX_SERVER_KEY and passes --access-key)
.\tools\windows\dev-run-all.ps1

# Production bundle → dist\<bin>\
.\tools\windows\build-production.ps1

# Launch bundled binary
.\tools\windows\run-production.ps1
```

### Windows (cmd)

```cmd
tools\windows\ensure-zig.cmd
tools\windows\dev-run.cmd
tools\windows\dev-run-server.cmd
tools\windows\dev-run-all.cmd
tools\windows\build-production.cmd
tools\windows\run-production.cmd
```
