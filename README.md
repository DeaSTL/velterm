# `velterm`

A minimalist, bare-metal AI coding agent manager & terminal built on **`vellum`**.

- **1 Vulkan draw call per frame** (`ash` + Vulkan 1.3 dynamic rendering + persistently mapped SSBO via `vellum` with zero media deps)
- **Native in-daemon PTY multiplexer (zero `tmux` dependency)**: `veltermd` owns all Linux PTYs (`posix_openpt` + `setsid` + `TIOCSCTTY`) directly in its `epoll` loop with an in-memory `alacritty_terminal` screen + scrollback buffer per live session — agent sessions survive UI closes & restarts with single-hop terminal fidelity and instant attach replay
- **Full terminal fidelity**: `libxkbcommon` keyboard layouts/numpad/UTF-8, VT100/xterm query replies (`DA1`/`DA2`/`DSR`/`DECRQM`/`XTVERSION`/`XTGETTCAP`/`OSC 10-11`/`OSC 52`), bundled JetBrainsMono Regular/Bold/Italic/BoldItalic faces, pixel-perfect geometric box-drawing & block elements (`U+2500..=U+259F`), and mouse drag-to-select + `Ctrl+Shift+C` copy
- **Selective per-region transparency (`:op` / `:opacity`)**: independent alpha control for `terminal`, `rail`, `header`, `bar`, `overlays`, `scrim`, `cell_bg`, and `unfocused` with `solid`, `content-only`, `frosted`, and `glass` presets persisted to `~/.config/velterm/config.toml`
- **Dedicated Vim command dock**: bottom statusline + Ex command bar (`:spawn`, `:go`, `:send`, `:import`, `:diff`, `:theme`, `:op`, `:kill`, `:revive`, `:q`, `:qa`) with fuzzy drawer, filesystem directory autocomplete, and inline ghost completion
- **0.0 idle wakeups/sec** (`epoll` + disarmed `timerfd` in `veltermui`; event-driven PTY status classification with 0 polling forks in `veltermd`)
- **Featherweight CLI launcher + raw-mode attach + MCP stdio server** (`velterm`) with zero Vulkan/Wayland/Tokio dependencies

## Crates & Binaries

- `crates/core` (`velterm-core`): domain model, built-in CLI catalog (`claude`, `agy`, `opencode`, `codex`, `gemini`, `grok`, `shell`), fast zero-regex status classifier, zero-dep `~/.config/velterm/config.toml` parser, atomic JSON store (`~/.local/state/velterm/state.json`), and Unix JSON-lines + framed binary PTY attach protocol.
- `crates/daemon` (`velterm-daemon` -> **`veltermd`**): single-instance Unix socket (`$XDG_RUNTIME_DIR/velterm.sock`), native in-daemon PTY multiplexer (`AsyncFd` + `alacritty_terminal` screen/scrollback replay + zero-fork `/proc` foreground process tracking), event-driven status classifier, git worktree spawning (`<repo>-worktrees/<name>`, branch `ag/<name>`) & clean removal, auto-wiring `velterm mcp` into spawned sessions, `notify-send` desktop alerts on `Waiting`/`Finished`/`Errored`, unified git diff collection, fast Claude/Agy session history importer, and async `wait_session`.
  - Mirror attach (`"mirror": true`, protocol v4) for a second device such as a phone: watches and types into a session at the desktop's terminal size without resizing it, and receives daemon -> client `PTY_FRAME_RESIZE` size frames on attach and whenever the session's size changes.
  - Media previews (protocol v5): `veltermd` notices images a session references (image paths printed in its terminal output, and for Claude Code sessions the images in its transcript: image `Read`s, tool-result screenshots, pasted images). PNG, JPEG, GIF and WebP up to 25 MiB, identified by magic bytes. Every version is cached by content hash in `~/.cache/velterm/media/` and indexed per session in `~/.local/state/velterm/media/<session>.json`; `ListMedia` / `GetMedia` serve them (local sessions only for now), and `velterm media <session>` lists them.
  - Optional tailnet gateway (`[gateway]`, off by default): serves the same protocol over TCP on this machine's Tailscale addresses only (never `0.0.0.0`/`::`). Each connection is checked with `tailscale whois`; only untagged devices owned by the same Tailscale user are served, and they can't quit the daemon, show/hide the window, or add/remove/quit/auth hosts.
- `crates/ui` (`velterm-ui` -> **`veltermui`**): bare Vulkan 1.3 + Wayland frontend built on **`vellum`** (`../vellum`), featuring a resizable project/session rail with drag-to-reorder & cross-group drop, live embedded VT100/TrueColor terminal over `veltermd`'s binary attach stream, dedicated Vim bottom statusline + command/echo dock, selective per-zone transparency (`:op`), inline full-file git diff review modal (`Ctrl+Shift+D`) with line-anchored comments, and `Monolith` / `Atelier` / `Espresso` / `Paper` themes.
- `crates/ctl` (`velterm-ctl` -> **`velterm`**): instant CLI launcher & controller, native raw-mode `velterm attach <session>` (`Ctrl+]` to detach), and `velterm mcp` JSON-RPC 2.0 stdio MCP server.

## Build & Install

Requires [`vellum`](https://github.com/DeaSTL/vellum) cloned as a sibling directory (`../vellum`):

```bash
git clone https://github.com/DeaSTL/vellum ../vellum
cargo build --release
ln -sf "$(pwd)/target/release/velterm" ~/.local/bin/velterm
ln -sf "$(pwd)/target/release/veltermd" ~/.local/bin/veltermd
ln -sf "$(pwd)/target/release/veltermui" ~/.local/bin/veltermui
```

## Configuration (`~/.config/velterm/config.toml`)

```toml
theme = "monolith"
notifications = true
auto_mcp = true
default_tool = "claude"

[opacity]
content = 0.82
rail = 0.90
header = 0.92
bar = 0.94
overlays = 0.95
scrim = 0.85
cell_bg = 1.00
unfocused = 1.00

[[prompts]]
name = "review"
body = "Review git diff for bugs, edge cases, and missing tests."

[[prompts]]
name = "tests"
body = "Run the full test suite and fix any failures."

[gateway]
enabled = false   # serve veltermd to your own devices over Tailscale
port = 7681
```

## Quick Usage

```bash
# Open or focus the Vulkan window (auto-starts veltermd + veltermui)
velterm

# Spawn & steer sessions from CLI or scripts
velterm group add workspace --dir ~/projects
velterm spawn --tool claude --group workspace --name refactor-ui --worktree --saved review
velterm import --list                     # preview recent Claude Code + Agy sessions
velterm import --limit 10                 # import 10 most recent as dormant (0 RAM)
velterm import --tool claude --id 8c0c80  # import specific session by ID prefix
velterm ls
velterm send refactor-ui "Run cargo test"
velterm wait refactor-ui
velterm read refactor-ui -n 60
velterm attach refactor-ui                # native raw-mode attach (Ctrl+] to detach)
velterm quit                              # stop veltermd and close window

# Run as an MCP stdio server for agent-to-agent coordination
velterm mcp
```

## Keys (`veltermui`)

- **Universal Vim Host Layer (`Ctrl+Shift+*`, zero conflicts with embedded terminals)**:
  - `Ctrl+Shift+H` / `Ctrl+Shift+L` — step left out of `[TERM]` into the rail (`[NAV]`) / step right back into `[TERM]`
  - `Ctrl+Shift+J` / `Ctrl+Shift+K` — switch next/previous session directly while staying in `[TERM]`
  - `Ctrl+Shift+:` (or `Ctrl+Shift+P`) — docked Vim command bar (`:spawn <tool> [dir] [--wt]`, `:go`, `:send`, `:import`, `:diff`, `:theme`, `:op`, `:kill`, `:revive`, `:move`, `:q`, `:qa`) with fuzzy drawer, filesystem directory autocomplete (`./`, `~/`, `/`), and inline ghost autocomplete (`Tab` / `→` / `Ctrl+E`)
  - `Ctrl+Shift+/` — instant fuzzy jump across all sessions & groups
  - `Ctrl+Shift+D` — inline git diff review modal (`j/k` scroll, `c`/click line comment, `Shift+C` send review)
  - `Ctrl+Shift+B` — toggle rail even while in `[TERM]`
- **Normal / Navigation (`[NAV]`)**: `Space` toggle mark (+ step down, or toggle whole group on a header), `Ctrl+A` mark all visible, `Esc` clear marks, `Ctrl+Click` toggle mark, `:` command bar (`:kill`/`:x`, `:revive`/`:v`, `:restart`/`:R`, `:rm`, `:move`/`:mv`, `:rename`/`:rn`, `:prompt`/`:p` — all act on marked sessions when marks are active, or the focused row otherwise), `/` fuzzy jump, `>` prompt bar, `j/k` or `↑/↓` move, `Enter`/`l`/`i` focus live terminal, `n` new session (worktree & saved prompts), `I` import recent Claude Code & Antigravity (`agy`) sessions, `T` quick shell, `g` new group, `t` cycle theme, `?` help, `q` close window. Drag session rows in the rail to reorder or drop onto another group.
- **Terminal (`[TERM]`)**: Every plain `Ctrl+<key>`, `Alt+<key>`, and `Esc` passes 100% untouched to Claude/Agy/nvim/zsh. Drag mouse to select text, `Ctrl+Shift+C` copy, `Ctrl+Shift+V` paste Wayland clipboard, `Shift+PgUp/PgDn` scrollback.

## License

MIT — see [LICENSE](LICENSE).
