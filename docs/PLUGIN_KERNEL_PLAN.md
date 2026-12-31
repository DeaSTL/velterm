# Velterm Plugin Kernel Architecture — Engineering RFC & Plan

> **Status: LIVING DRAFT / RFC — Most Architectural Decisions Are `[UNSETTLED]`**
>
> This document captures the architectural plan for evolving `velterm-v2` into the **"Neovim of agent managers"**: a minimal native Rust + Vellum GPU empty shell driven by a programmable State Machine, sandboxed WASM plugins, a unified Harness ABI, P2P split execution, Project Directory Fingerprinting, and a centered composable Uni-Bar.
>
> **Interactive Architecture Explorer (v5 — 7 Tabs + Live Uni-Bar Prototype):**
> Open [`velterm-plugin-kernel-architecture.html`](./velterm-plugin-kernel-architecture.html) locally in a browser to inspect the interactive microkernel topology, hook trace simulator, empty-shell slot morpher, unified harness matrix, P2P split-execution diagram, and working Uni-Bar prototype.
>
> **Decision Status Tags:**
> - `[SETTLED]` — Agreed invariant or baseline constraint; changes require an explicit ADR.
> - `[TENTATIVE]` — Current working hypothesis with a preferred direction, but still open to revision.
> - `[UNSETTLED]` — Open design choice with multiple viable options; must be resolved before the listed blocking phase begins.

---

## 1. Vision & Core Invariants

The goal is not to build a monolithic AI IDE with a bolt-on extension sidebar, but a tiny, deterministic native kernel that exposes **every** UI surface, workflow automation, and agent harness as hot-swappable plugins—so users own and live-morph their environment the way Neovim users own theirs.

### Core Invariants

| Invariant | Status | Specification |
| --- | --- | --- |
| **Tiny native empty shell** | `[SETTLED]` | The native binary owns GPU rendering (Vellum), the Kernel FSM, SQLite WAL, P2P mTLS (`velterm-p2p`), PTYs, git primitives, and the WASM host. Without plugins mounted, it boots into an empty slot shell. |
| **Zero privileged UI** | `[TENTATIVE]` | First-party base plugins (`core.*`) use the exact same public Kernel API, capability broker, and `UiNode` protocol as third-party user plugins. *(Open: whether Uni-Bar's core input chrome stays native or moves to `slot.unibar`; see §7.)* |
| **120 Hz zero-WASM frame budget** | `[SETTLED]` | Plugins emit declarative `UiNode` trees only on state mutations. Scroll, hover, cursor blink, text selection, and PTY rendering run 100% natively in Vellum with zero WASM calls per frame. |
| **Sub-millisecond live morphing** | `[TENTATIVE]` | Saving a plugin `.wasm` or `init.toml` snapshots live state, swaps the slot atomically between frames, and rolls back on trap or fuel exhaustion without interrupting active agent turns. |
| **Single-owner portable setup** | `[SETTLED]` | User config (`init.toml`) and compiled `.wasm` plugins sync across macOS, Linux, and iOS peers over existing E2EE P2P without per-architecture recompilation. |
| **Release binary size ceiling** | `[UNSETTLED]` | Keep `velterm-v2` lean (target `< 10–12 MB` total). Exact ceiling depends on the WASM runtime choice in §2. |

### Current Release Binary Baseline (`v2/sdk-p2p`)

Measured with the workspace release profile (`opt-level = "s"`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`):

| Binary | Crate | Current Release Size | Role |
| --- | --- | --- | --- |
| `velterm-v2` | `crates/v2-ui` | **6.0 MB** | Desktop Vellum GPU client + local host orchestration |
| `velterm-hostd` | `crates/v2-host` | **3.9 MB** | Headless daemon owning sessions, harnesses, git, and SQLite WAL |
| `velterm-peer` | `crates/peer` | **1.1 MB** | Zero-knowledge Tier 1 pairing mailbox & Tier 2 blind WebSocket relay |

---

## 2. WASM Runtime & Sandboxing `[UNSETTLED]`

Choosing the embedded guest runtime sets the binary footprint, hot-reload latency, ABI ergonomics, language ecosystem, and iOS App Store viability.

### Runtime Comparison (Against 6.0 MB `velterm-v2` Baseline)

| Runtime Option | Binary Delta (Total `velterm-v2`) | Memory Overhead (RSS) | Hot-Reload Latency | Execution Speed | ABI / Ecosystem | iOS / App Store (No JIT) |
| --- | --- | --- | --- | --- | --- | --- |
| **`wasmi`** *(current leaning)* | **+0.8–1.8 MB** (~7–8 MB) | ~1–2 MB base + 0.5–2 MB/plugin | **< 1 ms** | ~5–15× slower than native (register VM) | Core Wasm 2.0 + custom `postcard` ABI | **Yes** (pure interpreter) |
| **`wasmtime` + Pulley** | **+4–7 MB** (~10–13 MB) | ~4–8 MB base + 1–3 MB/plugin | ~1–5 ms | ~5–12× slower than native (bytecode VM) | Full **WIT Component Model** + WASI 0.2 | **Yes** (portable interpreter) |
| **`wasmtime` + Winch** | **+5–9 MB** (~11–15 MB) | ~6–10 MB base + 1–3 MB/plugin | ~2–10 ms | ~2–4× native (single-pass JIT) | Full WIT Component Model + WASI 0.2 | **No** (JIT disallowed on iOS) |
| **`wasmtime` + Cranelift** | **+12–18 MB** (~18–24 MB) | ~15–25 MB base + 2–4 MB/plugin | 20–100 ms cold / < 2 ms `.cwasm` cache | **1.2–1.6× native** | Full WIT Component Model + WASI 0.2 | **No** (JIT disallowed on iOS) |
| **`wasmtime` AOT-only** | **+2–4 MB** (~8–10 MB) | ~3–6 MB base + 1–2 MB/plugin | < 2 ms (precompiled) | **1.2–1.6× native** | Loses drop-in portable `.wasm` (per-arch `.cwasm` required) | **Partial** (must bundle signed code) |
| **`mlua` (Lua 5.4)** *(contrast)* | **+0.3–0.5 MB** (~6.3–6.5 MB) | < 1 MB base + ~0.2 MB/plugin | < 0.2 ms | Fast scripting (Lua) | Single language (Lua only); weaker memory/capability sandboxing | **Yes** |

### Expected Runtime Overhead Breakdown

Because Velterm's hot paths (glyph shaping, 120 Hz scroll/hover, fuzzy matching, PTY parsing, git diffing, TLS) remain in native Rust, plugin compute stays tiny:

- **Host ↔ Guest call boundary:** ~0.5–5 µs per dispatch (`wasmi` / `wasmtime` Pulley).
- **300-node `UiNode` tree serialization (`postcard`):** ~20–350 µs, executed **only when a slot is marked dirty** by a state transition.
- **Idle / scroll / hover / 120 Hz paint:** **0 WASM calls** (0 µs guest overhead; Vellum diffs and paints the retained tree natively in 0.4–1.2 ms).
- **Fuel watchdog & memory cap:** Each call allocates a bounded fuel budget (e.g., `5_000_000` ops ≈ ~2 ms hard cap) and linear memory ceiling (e.g., 16–32 MB/plugin) so a runaway plugin traps cleanly without stalling the UI thread.

### Open Questions to Resolve

1. **`wasmi` + custom `postcard` ABI vs `wasmtime` + Pulley (WIT Component Model):** Is the +3–5 MB binary savings and <1 ms reload of `wasmi` worth maintaining a small custom guest SDK (`velterm-sdk` in Rust/Zig/TS), or does WIT Component Model's multi-language bindings justify `wasmtime` + Pulley?
2. **iOS execution parity:** Should `veltermapp` (iOS) run the exact same WASM plugins locally via a non-JIT runtime (`wasmi` or `wasmtime` + Pulley), or stay a thin native Swift client that only consumes remote host-side plugins?
3. **Fuel & memory defaults:** What default per-call fuel limit and per-plugin linear memory cap prevent UI jank without spuriously trapping large timeline/diff tree builds? Should headless host-side plugins receive a higher fuel budget than UI plugins?

---

## 3. Native Microkernel & Programmable State Machine `[UNSETTLED]`

### What Stays Native (Layer 1)

Only subsystems with hard real-time, GPU, OS, or cryptographic requirements live in the native binary:

1. **Vellum GPU + Retained `UiNode` Engine:** Metal / Vulkan 1.3 single-draw-call renderer, glyph atlas, retained tree diffing, layout, hit-testing, native smooth scroll, and `NativeMount` views (PTY grid, syntax-highlighted diff, streaming markdown).
2. **Kernel State Machine (FSM) & Event Bus:** Canonical application state, modal keymap trie, command registry, deterministic reducer, and Pre/Post hook dispatcher.
3. **SQLite WAL Store:** Authoritative local/host persistence for threads, turns, events, usage ledger, checkpoints, prompt history, and plugin KV.
4. **P2P mTLS & Blind Relay Transport (`velterm-p2p`):** Bilateral P-256 mTLS peer federation and `velterm-peer` fallback per [ADR 0001](./adr/0001-dual-gate-mtls-peer-federation.md).
5. **Native PTY Pool:** `alacritty_terminal` / `vte` emulation and native OS PTY attachment.
6. **Git Checkpoint & Worktree Engine:** Fast baseline snapshots, worktree creation/teardown, and unified diffs.
7. **WASM Host & Capability Broker:** Module loader, fuel metering, explicit capability token enforcement, `notify` file watcher, and snapshot/rollback lifecycle.

### Neovim-Inspired Dispatch Pipeline

Every keystroke, CLI command, harness event, or remote P2P action flows through a single typed pipeline:

```text
Input / Event
  └─▶ Keymap Trie / Command Parser
        └─▶ PreHooks (plugin chain: Continue(action) | Rewrite(action') | Veto(reason))
              └─▶ Deterministic Native Reducer (mutates CanonicalState + persists WAL)
                    └─▶ PostHooks / Autocmds (async reactions, secondary dispatches, dirty flags)
                          └─▶ Dirty Slot Render (only invalidated slots re-emit UiNode → Vellum)
```

### Extensible Modes & Thread Turn Lifecycle

- **App UI Modes** (extensible via `kernel.register_mode`):
  - `Normal` (navigation, leader keymap trie)
  - `Compose` (prompt editor, `@file` / Tab completion)
  - `Command` / `UniBar` (`:` / `Cmd+K` / `<Space><Space>` palette)
  - `Overlay` (modal surfaces such as `core.usage` or pickers)
  - `Plugin(PluginId)` (arbitrary plugin-defined modal states, e.g., Vim visual diff review)
- **Thread Turn Lifecycle FSM** (hookable at every edge via `on_turn_pre`, `on_event`, `on_approval_pre`, `on_quota_threshold`, `on_turn_post`):
  ```text
  Idle ─▶ PreSnapshot (git baseline) ─▶ Streaming (tokens/tools) ⇄ Approval (gated/auto) ─▶ Checkpoint (pre..post) ─▶ Done
  ```

### Open Questions to Resolve

1. **Hook priority & ordering semantics:** Should `PreHook` / `PostHook` execution order be explicit numeric priority (e.g., `-100..100`), load order from `init.toml`, or DAG dependencies (`before = ["core.checkpoints"]`)?
2. **Veto conflict resolution & loop guards:** When a `PreHook` rewrites or vetoes an action, are downstream `PreHooks` notified? What max dispatch depth prevents infinite `PostHook → dispatch → PostHook` cascades?
3. **Retained `UiNode` primitive set vs `NativeMount` escapes:** How rich should `UiNode` be (`Row`, `Col`, `Card`, `Text`, `Button`, `Input`, `Ring`, `BarChart`, `Sparkline`, `ScrollList`) versus delegating heavy surfaces (PTY, large syntax-highlighted diffs, streaming Markdown) to `UiNode::NativeMount { kind }`?

---

## 4. Empty Shell Slots & First-Party Base Plugin Catalog `[UNSETTLED]`

### Named Layout Slots

The native shell knows only about named layout slots and never hardcodes widget semantics:

| Slot ID | Region / Role | Default Base Plugin |
| --- | --- | --- |
| `slot.rail` | Left navigation tree (hosts, projects, threads, accounts) | `core.rail` |
| `slot.stage` | Primary central workspace (conversation timeline / transcript) | `core.timeline` |
| `slot.composer` | Prompt input area below stage (optional when Uni-Bar suffices) | `core.composer` |
| `slot.inspector` | Right contextual inspector (turn diffs, review comments, PR checks) | `core.diff` |
| `slot.overlay` | Modal full/floating overlay surface | `core.usage` (on demand) |
| `slot.statusline` | Bottom 1-line status bar (mode, branch, quota ring, P2P RTT) | `core.statusline` |
| `slot.bottom_drawer` | Collapsible lower drawer (native GPU PTY pane) | `core.pty_drawer` |
| `slot.unibar` | Centered floating command & prompt palette *(native vs plugin TBD)* | `core.unibar` / native |

Any slot can be unmounted (empty shell), swapped to a user plugin (e.g., `user.telescope-picker` replacing `core.rail`, or `user.dense-log` replacing `core.timeline`), or stacked via `init.toml`.

### Complete First-Party Base Plugin Catalog (12 Plugins)

All 12 base plugins ship as standard `.wasm` modules using the public Kernel API:

| Plugin ID | Kind / Slot | Est. `.wasm` | Capabilities Requested | Hooks & Commands |
| --- | --- | --- | --- | --- |
| `core.rail` | UI · `slot.rail` | ~65 KB | `state.read`, `action.dispatch` | Thread/Host/Account tree, `:new`, `:switch` |
| `core.timeline` | UI · `slot.stage` | ~120 KB | `state.read`, `clipboard.write` | Markdown + tool disclosures + inline approval cards |
| `core.composer` | UI · `slot.composer` | ~80 KB | `state.read`, `clipboard.read`, `action.dispatch` | Prompt input, model/account pills, paste image |
| `core.diff` | UI · `slot.inspector` | ~95 KB | `git.diff`, `action.dispatch` | Unified diff viewer, line review comments |
| `core.usage` | UI · `slot.overlay` | ~75 KB | `usage.query`, `action.dispatch` | Cost/token KPIs, bar/donut charts, `:usage` |
| `core.statusline` | UI · `slot.statusline` | ~35 KB | `state.read` | Mode badge, branch, quota ring, host RTT |
| `core.pty_drawer` | UI · `slot.bottom_drawer` | ~45 KB | `pty.attach` | Native GPU terminal pane mount, `:term` |
| `core.accounts` | Headless FSM | ~70 KB | `secrets.account`, `state.write` | Multi-account isolation, quota ring, `:handoff` |
| `core.checkpoints` | Headless FSM | ~55 KB | `git.checkpoint` | Pre/post-turn baseline diffing, safe rewind, `:fork` |
| `core.worktrees` | Headless FSM | ~50 KB | `git.worktree` | Isolated per-thread worktrees, `:worktree`, `:ship` |
| `core.queue` | Headless FSM | ~40 KB | `store.kv`, `action.dispatch` | Persistent prompt queue & steer, `:queue` |
| `core.autocomplete` | Headless + Popover | ~60 KB | `fs.list_workspace`, `state.read` | Slash commands, `@file` fuzzy match, Tab ghost text |

### Zero-Downtime Live Hot-Reload Sequence

```text
1. File Change (notify watches plugins/*.wasm)
2. Validate ABI & Capabilities (< 0.6 ms with wasmi)
3. Snapshot State: old.snapshot() -> postcard bytes
4. Hydrate & Render: new.hydrate(bytes) -> new.render() -> UiNode
5. Atomic Slot Swap: commit slot + hooks between frames
   └─ On trap / fuel exhaustion / schema mismatch: auto-rollback to old instance + surface toast
```

### Open Questions to Resolve

1. **Plugin packaging format:** Single `.wasm` + sidecar `plugin.toml` manifest, embedded custom WASM metadata section (`velterm.manifest`) inside a single `.wasm` file, or OCI/zip bundle (with optional assets/icons)?
2. **State schema versioning across hot-reloads:** When a user edits a plugin and changes its internal `State` struct, how should `hydrate(bytes)` handle version mismatches—explicit `schema_version` prefix with automatic fallback to `init()` fresh state, or self-describing CBOR/JSON for snapshots only?
3. **Bundling base plugins:** Should the 12 `core.*` `.wasm` files be embedded into the release binary (`include_bytes!`) as read-only defaults that `~/.config/velterm/plugins/` can override, or unpacked to disk on first launch?

---

## 5. Unified Harness Interface (`velterm:harness@v1`) & Future First-Party Harness `[UNSETTLED]`

The Kernel, UI plugins, P2P relay, usage ledger, and checkpoint engine never import a vendor SDK. External agent CLIs and any future first-party agent loop implement one normalized ABI.

### Interface Contract (`velterm:harness@v1`)

```rust
// Host -> Harness Plugin calls
interface HarnessPlugin {
  fn capabilities() -> DriverCapabilities;
  fn discover_accounts(host: HostCtx) -> Vec<AccountSpec>;
  fn list_models(account_id: &str) -> Vec<ModelSpec>;

  fn open_session(acct: &str, cwd: Path, resume_id: Option<String>) -> SessionId;
  fn start_turn(sid: SessionId, req: TurnRequest) -> TurnId;
  fn steer_turn(sid: SessionId, turn: TurnId, text: String);
  fn interrupt_turn(sid: SessionId, turn: TurnId);
  fn respond_approval(sid: SessionId, req_id: &str, reply: ApprovalReply);
  fn fork_session(sid: SessionId, checkpoint: &str) -> SessionId;
}

// Harness Plugin -> Kernel FSM async event stream
enum NormalizedEvent {
  SessionReady { native_id },
  TurnStarted { turn_id, model, account_id },
  ThinkingDelta { chunk },
  TextDelta { chunk },
  ToolCall { item_id, name, target, input, status },
  CmdOutputDelta { item_id, chunk },
  ApprovalRequested { req_id, kind, summary, detail },
  UsageUpdated { input, output, cached, cost_usd },
  TurnCompleted { outcome, error },
}
```

### Harness Capability Matrix

| Harness Plugin | Transport | Live Steer | Native Approvals | Exact USD Cost | True Fork | P2P Remote Host |
| --- | --- | --- | --- | --- | --- | --- |
| `harness.claude` | CLI NDJSON stream | Interrupt + Resume | Yes (incl. `AskUser`) | Yes (`total_cost_usd`) | Via Handoff | Yes (`velterm-hostd`) |
| `harness.codex` | JSON-RPC stdio | Yes (native) | Yes | Estimated | Yes | Yes |
| `harness.opencode` | `opencode run --format json` | Interrupt + Resume | No (auto) | Yes (`part.cost`) | Via Session | Yes |
| `harness.acp` | ACP JSON-RPC | Driver-dependent | Yes | Driver-dependent | Via Handoff | Yes |
| **`harness.velterm`** *(Future)* | Direct Rust/WASM HTTP | **Native Mid-Turn** | **Granular Policy** | **Exact + Live Meter** | **DAG Native** | **Native P2P** |

### Future First-Party Harness: `harness.velterm`

Because `harness.velterm` targets the exact same `velterm:harness@v1` contract, it coexists cleanly with Claude/Codex/OpenCode while unlocking capabilities external CLIs cannot offer:

1. **Provider-Agnostic Direct HTTP Streaming:** Anthropic, OpenAI, Gemini, and local endpoints without CLI wrapper overhead; sub-100 ms TTFT, mid-turn model hot-swap, and exact token/cache accounting.
2. **Plugin-Registered Tools (No Separate MCP Servers):** Any Velterm plugin can register tools directly into `harness.velterm` (git, SQLite, Linear, browser, internal DBs) over the Kernel's capability broker.
3. **First-Class Context DAG & Compaction:** Tree-structured conversation history tied directly to Velterm git checkpoints and P2P thread sync.
4. **Guarded Agent Self-Morphing:** With explicit user approval, `harness.velterm` can inspect active slots, compile a bespoke `.wasm` UI plugin (e.g., a live benchmark or PR-checklist panel), and hot-mount it into a slot without risking native shell stability.

### Open Questions to Resolve

1. **Out-of-proc CLI proxy for WASM harnesses:** External harnesses (`claude`, `codex`, `opencode`, `acp`) must spawn local binaries and stream stdin/stdout. Should `crates/plugin-host` expose a tightly scoped `proc.spawn` capability (allowlisted binary names + cwd bound to thread worktree), or should external CLI transports remain thin native adapters that feed WASM protocol normalizers?
2. **Tool schema format for `harness.velterm`:** Adopt JSON Schema (MCP-compatible so existing MCP tools bridge trivially) or a typed binary schema with automatic JSON Schema projection?
3. **Self-morphing permission UX:** What approval gate and sandboxing defaults apply when an agent proposes compiling and mounting a `.wasm` plugin (e.g., read-only `state.read` capability by default, diff preview of source, ephemeral `tmp.*` slot quarantine until user pins it)?

---

## 6. P2P Cluster Integration & Portable Setup `[UNSETTLED]`

Velterm's plugin architecture builds directly on the symmetric mTLS peer mesh and zero-knowledge blind relay (`velterm-peer`) defined in [ADR 0001](./adr/0001-dual-gate-mtls-peer-federation.md).

### Split Execution Affinity (`client` | `host` | `both`)

Every plugin declares an execution affinity in its manifest:

- **`client` (120 FPS Local):** UI plugins (`core.rail`, `core.timeline`, `core.diff`, `core.usage`, `core.statusline`, custom overlays) always run locally on the viewing MacBook, Linux desktop, or iOS device for zero key/scroll latency.
- **`host` (Lid-Close Continuity):** Harness drivers (`harness.*`), `core.checkpoints`, `core.worktrees`, `core.queue`, and policy plugins (e.g., `user.auto-approve`) run on the owning `velterm-hostd` next to the repository and keep running when a laptop sleeps or disconnects.
- **`both`:** Utility plugins (e.g., `core.accounts`, custom formatters/classifiers) that participate on both sides.

### Location-Transparent Kernel FSM

- Every thread has a canonical `owner_host_id`. When a user dispatches an `Action` locally, the Kernel checks `owner_host_id`: local threads reduce immediately; remote threads forward the typed `Action` over direct LAN/Tailscale mTLS (1–3 ms RTT) or the blind `velterm-peer` relay.
- Each owning `velterm-hostd` is the **single writer** for its threads' SQLite WAL, assigning monotonically increasing `seq` numbers. Reconnecting clients perform instant `seq > last_seen` catch-up with zero split-brain conflicts.

### E2EE Content-Addressed Cluster Profile Sync

- User configuration (`init.toml`) plus content-addressed plugin binaries (`sha256:<digest>.wasm`, ~400 KB total for a typical setup) sync across paired peers over direct mTLS or via the E2EE `velterm-peer` mailbox.
- Because plugins are portable WASM bytecode, the **exact same `.wasm` digest** executes on macOS ARM64, Linux x86_64/ARM64, and iOS with zero cross-compilation.
- Bundles carry cryptographic signatures (proposed: Ed25519 cluster signing key) verified before load, and each host enforces a local capability ceiling via `host-policy.toml` (e.g., disallowing `proc.spawn` or `secrets.account` on an untrusted build box even if a synced plugin requests it).

### Cluster-Wide Plugins

Because plugins can observe aggregated state across all paired online peers, multi-machine workflows become ordinary plugins:

- **Cross-host quota failover:** Detect an exhausted account on one box and hand off to an available peer/account.
- **Heavy-build thread offloading:** Automatically route `cargo build` / large test threads to `&linux-64c` while keeping UI local.
- **Cluster usage aggregation:** `core.usage` queries spend and token telemetry across every paired host in one dashboard.

### Open Questions to Resolve

1. **Conflict resolution for concurrent `init.toml` edits:** If two offline devices edit `init.toml` and reconnect, should sync use last-writer-wins with timestamped backup files, a 3-way TOML merge, or a CRDT/key-level overlay (shared `init.toml` + per-host `local.toml`)?
2. **Offline plugin pinning & revocation:** How are compromised or broken `.wasm` digests revoked across intermittently connected peers, and can a host pin a known-good digest (`pin = "sha256:..."`) to opt out of auto-morph?
3. **Cluster signing key algorithm (Ed25519 vs P-256):** ADR 0001 chose NIST P-256 ECDSA for node identity so iOS `CryptoKit.P256` / `Network.framework` works with zero FFI. Should cluster bundle signing use Ed25519 (standard in Rust) or standardize on P-256 (or `CryptoKit.Curve25519.Signing`) to keep iOS verification zero-FFI as well?

---

## 7. The Uni-Bar, Project Fingerprinting & Terminal-Style Prompt History `[UNSETTLED]`

The **Uni-Bar** replaces the legacy bottom command bar and five separate popovers with a single centered GPU floating palette (`Cmd+K` / `:` / `<Space><Space>`), unifying navigation, command execution, context selection, and prompt dispatch.

### Composable Inline Sigils & Micro-Widgets

Users compose structured intents inline using sigils that snap into editable chips on `Tab` and peel back into raw editable text on `Backspace`:

| Sigil | Target Entity | Example | Source |
| --- | --- | --- | --- |
| `%` | Project / repository | `%velterm-v2` | Project Fingerprinter |
| `@` | Directory, file, or git worktree | `@crates/p2p` | Workspace indexer / `core.worktrees` |
| `/` | Command or auto-extracted repo task | `/usage`, `/ship`, `/clippy` | Command registry + `ProjectFingerprint.tasks` |
| `&` | Target P2P host peer | `&linux-64c` | `velterm-p2p` peer table |
| `$` | Account / provider profile | `$claude-work` | `core.accounts` |
| `#` | Existing thread | `#fix-wal-breaks` | SQLite thread index |
| Custom | Plugin-registered sigils | `!linear`, `?docs` | User/third-party plugins |

- **Inline Micro-Widgets:** Matching commands or sigils can render a compact live `UiNode` strip directly inside the Uni-Bar without leaving it (e.g., `/usage` shows a 14-day spend sparkline, `$` renders SDF quota rings per account, `&` shows live P2P RTT & load).
- **120 FPS Keystroke Budget:** The Uni-Bar runs a native pre-indexed fuzzy matcher (Nucleo) with **0 WASM calls per keystroke** and `< 0.1 ms` intent parsing into a typed `UniBarIntent`. Plugins push/invalidate index items asynchronously rather than executing on every keypress.

### Project Directory Fingerprinting (`ProjectFingerprint`)

To eliminate boilerplate setup and make cross-host context switching seamless, a native background fingerprinter maintains a `< 5 ms` cached summary per workspace (invalidated by directory `mtime` + `.git/HEAD`):

```rust
struct ProjectFingerprint {
    repo_hash: String,        // deterministic git root/remote hash — matches across P2P hosts!
    stack_tags: Vec<String>,  // e.g. ["rust:workspace", "swift:ios", "ts:next", "docker"]
    vcs: VcsSignals,          // dirty_files, ahead_behind, recent_hot_dirs
    tasks: Vec<TaskDef>,      // auto-extracted from Cargo.toml, package.json, Justfile, Makefile
}
```

- **Cross-Host `repo_hash` Matching:** Selecting `%velterm-v2` + `&linux-64c` resolves the matching checkout path on the remote Linux peer even when local and remote filesystem paths differ.
- **Composite Ranking Formula:** Candidate results inside the Uni-Bar are ranked by:
  $$\text{score} = 0.45 \cdot \text{fuzzy} + 0.35 \cdot \text{fingerprint} + 0.20 \cdot \text{frecency}$$
  For example, a dirty Rust repo automatically boosts `/ship`, `/clippy`, and `recent_hot_dirs` above generic actions.
- **Neovim `ftplugin`-Style Lazy Plugin Activation:** Plugins declare `activate_on = ["rust:*"]` or `activate_on = ["swift:ios"]` in their manifest so language/toolchain plugins stay completely unloaded (0 MB RSS) until a matching project is entered.

### Terminal-Style Prompt History & Focus State Machine

Inspired by shell history (`↑`/`↓` in zsh/fish) combined with structured chips:

- **Blank-Canvas Recent Prompts:** Opening the Uni-Bar with an empty input shows recent prompts carrying their **full chip sets** (e.g., `%velterm-v2` `&linux-64c` `$claude-work` `"fix SQLite paragraph breaks"`), ready to re-run or tweak.
- **Strict Focus Separation (`selIdx` FSM):**
  - `selIdx == -1` (**Text Box Focus**): Cursor is in the input box. Pressing `↑` / `↓` cycles through **scoped prompt history** (filtered by currently pinned chips, preserving any in-progress typed draft when returning past index 0).
  - `selIdx >= 0` (**Results List Focus**): Entered via `↓` from an active query/results list (or `Tab`/navigation). Pressing `↑` / `↓` moves selection strictly within the results list; pressing `↑` from row `0` cleanly returns focus to the text box (`selIdx = -1`) without unexpectedly overwriting the input with history.

### Open Questions to Resolve

1. **Native chrome vs `slot.unibar` plugin:** Should the Uni-Bar input, chip editor, and Nucleo matcher remain native kernel chrome (with plugin-contributed providers and inline micro-widgets), or be fully replaceable via `slot.unibar`?
2. **Exact sigil characters & escape syntax:** Are `%`, `@`, `/`, `&`, `$`, `#` ergonomic for prompts containing literal paths, URLs, shell variables (`$HOME`), or percentages (`50%`)? What escape rule (e.g., only trigger at token boundary + `Tab` required to commit a chip, never auto-commit on space) prevents false positives?
3. **`Ctrl+R` global history search UX:** How should `Ctrl+R` interact with the Uni-Bar—switch into a dedicated fuzzy prompt-history submode ignoring currently pinned chips, or filter globally while highlighting scope mismatches?
4. **Remote P2P fingerprint refresh cadence:** Should `velterm-hostd` push `ProjectFingerprint` diffs reactively via `notify` / git hooks, or refresh lazily on Uni-Bar open + periodic TTL (e.g., 30 s) to avoid background I/O on large remote monorepos?

---

## 8. Incremental 4-Phase Migration Roadmap & Known Pre-Work `[UNSETTLED]`

Everything already built in `vellum`, `velterm-harness`, `velterm-p2p`, and SQLite stays intact. Migration proceeds in four incremental phases with zero big-bang rewrite.

### Pre-Work / Known Issues on `v2/sdk-p2p` (Address Early)

Before extracting the plugin seam, three existing issues on `v2/sdk-p2p` should be resolved so they are not cemented into the new ABI:

1. **Pre-turn baseline git checkpoint capture (`pre..post` diff):** Capture a clean baseline tree/index snapshot in `PreSnapshot` before invoking `start_turn`, so per-turn diffs reflect true `pre..post` changes rather than bleeding dirty working-tree edits from prior turns.
2. **SQLite hydration paragraph breaks across tool steps:** Fix timeline hydration from SQLite so assistant prose before and after interleaved `ToolCall` steps preserves clean paragraph boundaries instead of concatenating blocks on reload.
3. **Color emoji atlas vs monochrome stripping in Vellum `[UNSETTLED]`:** Decide whether Vellum adds a BGRA color-emoji glyph atlas layer or explicitly strips/maps emoji to monochrome glyphs/icons before `UiNode::Text` stabilizes.

### Phased Rollout

| Phase | Target Crates / Deliverables | Exit Criteria |
| --- | --- | --- |
| **Phase 1: Kernel Seam & Native Uni-Bar** | • Add `crates/kernel` (`CanonicalState`, `Action`, `Mode`, keymap trie, `PreHook`/`PostHook` bus).<br>• Route existing `input_handlers.rs` & `commands.rs` through `kernel.dispatch(Action)`.<br>• Build declarative retained `UiNode` renderer atop Vellum `Ui<'_, H>`.<br>• Ship native Uni-Bar + `ProjectFingerprint` cache + SQLite prompt history with strict `selIdx` focus FSM. | All UI inputs flow through `kernel.dispatch`; Uni-Bar replaces legacy bottom bar & popovers at 120 FPS; existing harnesses unchanged. |
| **Phase 2: WASM Host Proof** | • Add `crates/plugin-host` (selected WASM runtime + fuel watchdog + capability broker + `notify` watcher + snapshot/rollback).<br>• Extract `core.usage` (`slot.overlay`) and `core.statusline` (`slot.statusline`) into standalone `.wasm` plugins. | Live-editing `core.usage` or `core.statusline` morphs the running desktop window in `< 1 ms` with state preservation and automatic trap rollback. |
| **Phase 3: Empty Shell, Harness ABI & P2P Sync** | • Extract remaining 10 base plugins (`core.rail`, `core.timeline`, `core.composer`, `core.diff`, `core.pty_drawer`, `core.accounts`, `core.checkpoints`, `core.worktrees`, `core.queue`, `core.autocomplete`).<br>• Finalize `velterm:harness@v1` for Claude, Codex, OpenCode, ACP.<br>• Ship `~/.config/velterm/init.toml`, `:plugin` CLI/commands, and E2EE P2P `init.toml` + `sha256.wasm` sync with `host-policy.toml`. | `velterm-v2` boots as an empty shell when `init.toml` disables all slots; editing a plugin on macOS live-morphs a paired Linux host seamlessly. |
| **Phase 4: First-Party `harness.velterm` & Self-Morphing** | • Build provider-agnostic `harness.velterm` over `velterm:harness@v1` (direct HTTP streaming, WASM tool registry, DAG context branching/compaction).<br>• Add guarded `velterm.compile_and_mount_plugin` workflow for agent-authored UI panels. | `harness.velterm` runs side-by-side with external harnesses; an agent can build and hot-mount a sandboxed read-only slot widget upon user approval. |

---

## 9. Master Decision Checklist (Unsettled Questions Summary)

Use this table to track sign-off before each phase locks in public contracts or ABIs.

| # | Decision | Status | Options | Default Leaning | Blocking Phase |
| --- | --- | --- | --- | --- | --- |
| 1 | **Embedded WASM runtime** | `[UNSETTLED]` | `wasmi` (+0.8–1.8 MB, `postcard`) vs `wasmtime` + Pulley (+4–7 MB, WIT) vs `wasmtime` Winch/Cranelift vs `mlua` | `wasmi` + `postcard` (size, `<1 ms` reload, iOS non-JIT) | Phase 2 |
| 2 | **iOS plugin execution model** | `[UNSETTLED]` | Run non-JIT WASM locally on iOS vs thin native Swift client consuming host plugins only | Run non-JIT WASM locally if `wasmi` fits; otherwise host-only | Phase 2 |
| 3 | **Fuel & linear memory caps** | `[UNSETTLED]` | Fixed global cap vs separate UI (`~5M ops`, 16 MB) and headless host (`~50M ops`, 64 MB) tiers | Tiered UI vs host budgets with watchdog auto-rollback | Phase 2 |
| 4 | **Hook ordering & veto semantics** | `[UNSETTLED]` | Explicit numeric priority vs `init.toml` load order vs DAG (`before`/`after`); veto notification & recursion limit | Explicit priority + `init.toml` tie-break; max dispatch depth `16` | Phase 1 |
| 5 | **`UiNode` surface vs `NativeMount`** | `[UNSETTLED]` | Minimal layout/widget `UiNode` + `NativeMount` (PTY, Diff, Markdown) vs richer retained widget library | Minimal `UiNode` + `NativeMount` for heavy views | Phase 1 |
| 6 | **Plugin packaging & state versioning** | `[UNSETTLED]` | Single `.wasm` + sidecar `plugin.toml` vs embedded custom WASM section vs zip/OCI; `schema_version` fallback | Single `.wasm` with embedded manifest section + `schema_version` | Phase 2 |
| 7 | **External CLI harness proxy boundary** | `[UNSETTLED]` | Scoped `proc.spawn` host capability for WASM harnesses vs native transport shim + WASM protocol normalizer | Scoped `proc.spawn` allowlist bound to thread worktree | Phase 3 |
| 8 | **Uni-Bar ownership & sigil escaping** | `[UNSETTLED]` | Native kernel Uni-Bar chrome + plugin providers vs fully replaceable `slot.unibar`; token-boundary + `Tab` commit | Native chrome/Nucleo index with `slot.unibar` escape hatch later | Phase 1 |
| 9 | **Remote P2P fingerprint cadence & `Ctrl+R`** | `[UNSETTLED]` | Push via host `notify`/git hooks vs lazy-on-open + 30 s TTL; dedicated `Ctrl+R` global history submode | Lazy-on-open + 30 s TTL; `Ctrl+R` toggles global history mode | Phase 1 / 3 |
| 10 | **Multi-device `init.toml` conflict & revocation** | `[UNSETTLED]` | LWW + backup vs 3-way TOML merge vs shared `init.toml` + `local.toml`; digest pinning/revocation list | Shared `init.toml` + per-host `local.toml` + `host-policy.toml` pins | Phase 3 |
| 11 | **Cluster bundle signing key** | `[UNSETTLED]` | Ed25519 signing key vs P-256 ECDSA (matching ADR 0001 for zero-FFI iOS `CryptoKit`) | P-256 or `Curve25519.Signing` if zero-FFI iOS verification is required | Phase 3 |
| 12 | **Vellum color emoji vs monochrome & self-morph UX** | `[UNSETTLED]` | Color BGRA emoji atlas vs monochrome stripping in Vellum; read-only quarantine + source diff before agent self-mount | Decide Vellum emoji strategy in Pre-Work; quarantine self-morph in Phase 4 | Pre-Work / Phase 4 |
