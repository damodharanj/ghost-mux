# Ghost-mux: GPUI-based Dashboard Builder

Ghost-mux is a high-performance GPUI-based desktop dashboard builder. The application provides a highly responsive workspace starting with a single panel that can be split horizontally or vertically to build arbitrary, resizable grid layouts. It is styled with a custom dark-mode theme inspired by premium IDE interfaces and includes full terminal emulation, file exploration, git diffing, and live-adjustable configurations.

![Ghost-mux Design Reference](assets/design/reference-theme1.png)

---

## Features

- **Dynamic Resizable Layouts**: Split any panel horizontally (`⬜→`) or vertically (`⬜↓`), resize layouts using draggable split dividers, or close panels. Built using a binary tree structure.
- **Embedded Terminal Emulator**: High-fidelity terminal integration powered by [libghostty-vt](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys) and `portable-pty`.
- **Integrated Git Panel**:
  - Displays current git branch.
  - Interactive changed files explorer (tree view or flat list toggles).
  - Built-in, side-by-side or unified interactive code diff views.
- **Integrated File Explorer**: Nested filesystem tree with collapsible and expandable directory nodes.
- **Live Settings Editor**:
  - Side-panel editor to adjust UI sizes, font families, font sizes, border radius, and terminal properties on-the-fly.
  - Automatically serializes to [settings.yaml](file:///Users/saranyadamo/Downloads/ghost-mux/settings.yaml).
- **State Persistence**:
  - Automatically persists the entire layout tree structure, active tabs, current directories, and custom resize ratios to [dashboard_state.yaml](file:///Users/saranyadamo/Downloads/ghost-mux/dashboard_state.yaml) so that the workspace state is restored seamlessly upon restart.

---

## Repository Structure

| File/Directory | Description |
|---|---|
| [src/main.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/main.rs) | Application entrypoint, GPUI window spawning, and theme initialization. |
| [src/dashboard.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs) | The main [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L161) containing the state, event listeners, and UI rendering logic. |
| [src/layout.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs) | Defines the binary tree layout structure ([PanelLayout](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L8)) and panel content enum ([PanelContent](file:///Users/saranyadamo/Downloads/ghost-mux/src/layout.rs#L124)). |
| [src/persist.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/persist.rs) | Implements state serialization / deserialization using [DashboardPersistedState](file:///Users/saranyadamo/Downloads/ghost-mux/src/persist.rs#L144). |
| [src/settings.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs) | Defines the deserialization and default structure for user preferences ([AppSettings](file:///Users/saranyadamo/Downloads/ghost-mux/src/settings.rs#L7)). |
| [src/terminal/mod.rs](file:///Users/saranyadamo/Downloads/ghost-mux/src/terminal/mod.rs) | Embeds PTY master/slave using `portable-pty` and runs rendering routines under [TerminalModel](file:///Users/saranyadamo/Downloads/ghost-mux/src/terminal/mod.rs#L39). |
| [patches/gpui-component](file:///Users/saranyadamo/Downloads/ghost-mux/patches/gpui-component) | Local patched version of `gpui-component` with support for exact ratio-based splits layout recovery. |
| [patches/libghostty-vt-sys](file:///Users/saranyadamo/Downloads/ghost-mux/patches/libghostty-vt-sys) | Vendored wrapper around Ghostty's vt emulator using local Zig compiler boots. |
| [settings.yaml](file:///Users/saranyadamo/Downloads/ghost-mux/settings.yaml) | Configuration options (fonts, sizes, border radii) loaded and updated dynamically. |
| [dashboard_state.yaml](file:///Users/saranyadamo/Downloads/ghost-mux/dashboard_state.yaml) | State file where dashboard layouts and tabs are saved automatically. |

---

## Architectural Overview

### Layout Representation (`PanelLayout`)

The workspace layout is represented as a binary tree managed inside [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L161):

```
            [VSplit]  (stacked panels)
            /      \
       [HSplit]    Leaf(2) (e.g. Git Panel)
       /      \
   Leaf(0)   Leaf(1)
 (Terminal) (Editor)
```

The split nodes can be dynamically adjusted by the user. When a split is resized, ratios are stored in [DashboardView](file:///Users/saranyadamo/Downloads/ghost-mux/src/dashboard.rs#L161)'s `resizable_states` and mapped back to the unique split node IDs.

---

## Getting Started

### Prerequisites

Ghost-mux uses `libghostty-vt-sys`, which requires a Zig compiler for vendored compilation. Zig is automatically managed repo-locally within `.tools/zig/toolchain/`, so **no system-wide Zig installation is required**.

### Build & Run Commands

You can use the helper shell scripts located in `tools/` depending on your operating system:

#### macOS Development & Production Build

- **Ensure local Zig is cached & loaded**:
  ```bash
  ./tools/macos/ensure-zig.sh
  ```
- **Typecheck code**:
  ```bash
  cargo check
  ```
- **Run in Development mode**:
  ```bash
  ./tools/macos/dev-run.sh
  ```
- **Build Production Release Bundle**:
  ```bash
  ./tools/macos/build-production.sh
  ```
  This script outputs a standalone executable with its dependency libraries to `dist/ghost-mux/`.
- **Launch Production Release Bundle**:
  ```bash
  ./tools/macos/run-production.sh
  ```

### Running downloaded Release Bundles (macOS)

If you download the pre-built application bundle (`ghost-mux-macos-arm64.zip`) directly from GitHub Releases, macOS Gatekeeper may block you from opening it, showing a message like **"Ghost-mux is damaged and cannot be opened. You should move it to the Trash."** or **"unidentified developer"**.

This occurs because the downloaded ZIP file is flagged with the macOS `com.apple.quarantine` extended attribute, and the application is ad-hoc signed rather than signed and notarized via a paid Apple Developer Account.

To fix this and run the app, you just need to clear the quarantine flag:

1. Open **Terminal**.
2. Run the following command (adjust the path if you didn't place the app in `/Applications`):
   ```bash
   xattr -cr /Applications/Ghost-mux.app
   ```
3. Launch **Ghost-mux** normally!


#### Linux Development & Production Build (including GitHub Codespaces)

- **Prerequisites**:
  Since Zig compiles C++ dependencies using its bundled Clang toolchain, it targets LLVM's `libc++`. You must install the LLVM C++ standard library development packages:
  ```bash
  sudo apt-get update
  sudo apt-get install -y libc++-dev libc++abi-dev
  ```

- **Ensure local Zig is cached**:
  ```bash
  ./tools/linux/ensure-zig.sh
  ```
- **Run in Development mode**:
  ```bash
  ./tools/linux/dev-run.sh
  ```
- **Build Production Release Bundle**:
  ```bash
  ./tools/linux/build-production.sh
  ```


#### Windows Development & Production Build (PowerShell)

- **Ensure local Zig is cached**:
  ```powershell
  .\tools\windows\ensure-zig.ps1
  ```
- **Run in Development mode**:
  ```powershell
  .\tools\windows\dev-run.ps1
  ```
- **Build Production Release Bundle**:
  ```powershell
  .\tools\windows\build-production.ps1
  ```
- **Launch Production Release Bundle**:
  ```powershell
  .\tools\windows\run-production.ps1
  ```

---

## Web Dashboard: Login, Face ID / Fingerprint, Notifications, Install

`ghost-mux-server` serves the web dashboard at `/` and now requires a login (it hands out shells).

- **Access key.** Generated on first start and printed on the console with a one-click link (`http://host:port/#key=…`). It is stored with the other server state in `~/.ghost-mux/server/server-state.json` (mode 0600). `--access-key <key>` / `GHOST_MUX_ACCESS_KEY` uses your own; `--reset-access-key` makes a new one and signs everyone out. Scripts and the desktop app send it as `Authorization: Bearer <key>` (the desktop app reads `GHOST_MUX_SERVER_KEY`; `dev-run-all` sets both for you).
- **Face ID / Touch ID / fingerprint.** After signing in with the key, the app offers to register a passkey (WebAuthn, platform authenticator, user verification required). Later visits unlock with one touch, and the app locks again after 5 minutes in the background (adjustable in **🔔 → Security & notifications**). Passkeys can be listed and removed there.
- **Agent notifications.** When an agent (Claude Code, Gemini, Cursor, OpenCode, Pi) in any server terminal finishes a turn or asks for permission/input, every open tab shows a toast and marks the terminal, and devices that turned on notifications get a Web Push, even with the app closed. Tapping it opens that terminal. On start the server installs the same lifecycle hooks the desktop app does (`--no-agent-hooks` skips that).
- **Install as an app.** The dashboard is a PWA: on Android/desktop Chrome use *Install app*; on iPhone/iPad use Safari's *Share → Add to Home Screen* (required on iOS before notifications can be enabled).

**HTTPS is required** for passkeys, push notifications and installing on a phone (browsers allow these only in secure contexts; `localhost` counts, a LAN IP does not). Put the server behind an HTTPS address, for example:

```bash
ghost-mux-server --port 3030
tailscale serve --bg 3030          # → https://<machine>.<tailnet>.ts.net
# or: cloudflared tunnel --url http://127.0.0.1:3030
```

Passkeys are tied to the host name you register them on. If Safari push fails with `BadJwtToken`, set `--vapid-subject mailto:you@your-domain` (a contact address you control). `--no-auth` turns login off entirely; use it only on a trusted network.

---

## Customizing Configuration

Configuration values are stored in [settings.yaml](file:///Users/saranyadamo/Downloads/ghost-mux/settings.yaml). A sample file might look like this:

```yaml
theme:
  font_family: .SystemUIFont
  font_size: 13.5
  mono_font_family: Menlo
  mono_font_size: 12.0
  radius: 13.5
  radius_lg: 10.5
layout:
  dashboard_title_height: 28.0
  sidebar_width: 260.0
  sidebar_min_width: 180.0
  sidebar_max_width: 420.0
terminal:
  font_family: Menlo
  font_size: 12.0
  line_height: 21.0
  char_width: 9.3
  resize_debounce_ms: 150
```

*Note: You can toggle and edit these settings directly within the app using the graphical Settings side-panel, which automatically updates this file.*
