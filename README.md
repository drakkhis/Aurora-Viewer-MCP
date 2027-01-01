<div align="center">

# Aurora MCP Viewer

**A Second Life & OpenSim viewer with an integrated Rust Model Context Protocol (MCP) server, in-viewer Agent Chat, and headless/offscreen-GPU automation.**

[![License: GPLv3](https://img.shields.io/badge/license-GPLv3-4F46E5)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-5EEAD4?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-070B1F)](#quick-start)
[![Issues](https://img.shields.io/github/issues/drakkhis/Aurora-Viewer-MCP?color=8B5CF6)](https://github.com/drakkhis/Aurora-Viewer-MCP/issues)

<sub>Independent, unofficial GPLv3 fork of <a href="https://github.com/Aurora-Viewer/Aurora-Viewer">Aurora Viewer</a>. Not affiliated with or endorsed by the Aurora Viewer team or Linden Lab.</sub>

[What This Fork Adds](#what-this-fork-adds) · [In-Viewer Agent Chat](#in-viewer-agent-chat) · [Safety & Control](#safety--control-defaults) · [Quick-Start](#quick-start) · [Command Line](#command-line) · [Issues & Support](#issues-support--upstream-sync) · [License](#license--attribution)

</div>

---

> **Upstream attribution & base viewer documentation:**
> **Aurora MCP Viewer** is an independent **GPL-3.0-or-later** fork of [Aurora Viewer](https://github.com/Aurora-Viewer/Aurora-Viewer), modified starting in 2026 to add a native Rust MCP server (`crates/aurora-mcp`), cooperative Agent Control UI, In-Viewer Agent Chat, and `--headless` / `--offscreen-gpu` automation modes (per GPLv3 §5(a)).
>
> For complete documentation of the base viewer—Vulkan/Metal rendering, photo mode, LiveMesh, Bento Poser, RLVa, OpenSim/Hypergrid, and platform guides—see **[docs/UPSTREAM_README.md](docs/UPSTREAM_README.md)**, **[docs/FEATURES.md](docs/FEATURES.md)**, and **[docs/BUILDING.md](docs/BUILDING.md)**.

---

## What This Fork Adds

Aurora MCP Viewer embeds a local, native Rust **Model Context Protocol (MCP `2025-06-18`)** server directly inside the viewer so external AI agents and automation tools can inspect, build, script, navigate, and collaborate in Second Life and OpenSim without fragile screen scraping or external hacks.

- **164-Tool Native Rust MCP Server** ([`crates/aurora-mcp`](crates/aurora-mcp/src/lib.rs), [`aurora-mcp-stdio`](crates/aurora-mcp/src/bin/stdio_proxy.rs), [`crates/aurora-viewer/src/mcp_bridge.rs`](crates/aurora-viewer/src/mcp_bridge.rs)):
  - **161 core Second Life / OpenSim automation tools** (43 Legacy Viewer MCP parity tools + 118 Aurora-native tools) plus **3 local Agent Chat tools** (`human_ask`, `human_reply`, `human_messages_read`).
  - Supports `AURORA_MCP_PROFILE=compact` (54 core tools in `tools/list`) and `AURORA_MCP_PROFILE=full` (default; all 164 tools). `tools/call` dispatches all 164 tools in both profiles.
  - Exposes Streamable HTTP (`POST` / `GET` / `DELETE /mcp` with `Mcp-Session-Id` and `Last-Event-ID` replay), `/sse`, `/health`, MCP resources (`aurora://*`), prompts, and a standalone STDIO proxy (`aurora-mcp-stdio`) with background SSE push forwarding.
  - Main-thread viewer bridge drains requests within a best-effort **`1.5 ms` per-frame cooperative budget** so active automation avoids degrading interactive frame rate.
- **In-Viewer Agent Chat:** Local-only, two-way chat drawer inside the top-center Agent Control bar (`Ctrl+Shift+O` / `Cmd+Shift+O`) so the human operator at the keyboard can ask questions, guide, or redirect connected agents without leaving the viewer.
- **Headless & `--offscreen-gpu` Runtime Modes:**
  - `--headless` runs without a window or GPU renderer for lightweight CPU automation (implies `--mcp`).
  - `--offscreen-gpu` runs windowless with an offscreen GPU renderer for automated `viewport_capture`, `snapshot`, and `capture_orbit` workflows (implies `--mcp`).
  - Pairs with `AURORA_DEMO=1` to exercise all 164 tools offline in `DemoSim` without connecting to a live grid.

### Core Automation Workflows

| Domain | Capabilities |
| :--- | :--- |
| **Building, Materials & Assets** | Prim rezzing, transforms, linkset transforms, `build_transaction` (up to 128 batched ops with preflight + rollback), sculpt/flexi/light params, physics & Animesh toggles, legacy & glTF PBR materials, media-on-a-prim (MOAP), particle systems, `asset_upload` (stage/quote/upload), and `livemesh_control`. |
| **Scripting & Linkset Data** | Offline LSL + SLua/Luau static linter (`lsl_syntax_check`), script inspection/read/write/compile (`mono`, `lsl2`, `luau`, `lsl_luau`), reset/running toggles, live script output listening, task notecards & permissions, and the full 128 KiB Linkset Data (`lsd_*`) suite. |
| **Perception & Vision** | `viewport_capture` (`ColorRgb` / `DepthApprox` with calibration), `snapshot`, `capture_orbit`, `image_compare`, `raycast` (OBB/avatar/terrain + UV/ST), `object_inspect`, `radar_scan_*`, `world_objects`, `region_info`, `map_lookup`, `search_people`, `search_places`, and 13 event sources via `wait_for_event` / `/sse`. |
| **Navigation & Avatar Control** | Walking (`avatar_walk_to` / `nav_move_and_teleport` with `wait: true`, `stop_distance`, and `timeout_ms`), teleports, landmarks & home, seating (`avatar_sit`), `object_touch`, animations, 359-bone Bento Poser (`poser_*`), and camera control. |
| **Social, Land & Inventory** | Nearby chat, 1:1/group/conference IM sessions, social offers, spatial WebRTC voice controls, friends & groups, parcel properties/music/access/eject, EEP environment presets & time-of-day overrides, inventory browsing/organization/rezzing, appearance/COF mutation, and L$ payments. |

See **[docs/MCP.md](docs/MCP.md)** for the full 164-tool catalog, protocol details, resources, prompts, and event sources.

---

## In-Viewer Agent Chat

When launched with `--mcp`, Aurora MCP Viewer includes a **100% local, in-memory operator chat drawer** inside the top-center Agent Control bar:

- **Private & local-only:** Messages stay in memory between the viewer UI and `127.0.0.1` (bounded to 100 messages / 2048 bytes each) and are **never** sent to Nearby Chat, IMs, or any grid server.
- **Zero clutter when idle:** While no agent is actively interacting or subscribed to events, the top-center bar stays hidden—even with an idle `aurora-mcp-stdio` proxy connected. It appears automatically as a compact **`Agent`** pill once an agent interacts, or on demand via **`Ctrl+Shift+O`** (**`Cmd+Shift+O`** on macOS).
- **Works without a lease & during `Hold`:** Talk to connected agents before granting control or right after clicking **`Take back`** (`Hold`). Use **`To: All agents | <agent>`** when multiple agents are connected.
- **Dedicated agent tools:** Agents can ask and wait for input (`human_ask`), send non-blocking status replies (`human_reply`), read unread instructions (`human_messages_read`), and receive automatic `_human_inbox` notices on mid-task tool responses.

| Collapsed `Agent` pill (with unread badge) | Active Agent Control bar & `Agent chat` drawer |
| :---: | :---: |
| ![Compact Agent toggle pill in the top bar with an unread badge when an agent replies while collapsed](docs/screenshots/mcp-agent-chat-pill.webp) | ![Expanded Agent chat drawer inside the top-center Agent Control bar showing an active lease and an agent waiting for a reply](docs/screenshots/mcp-agent-chat-active.webp) |

---

## Safety & Control Defaults

The MCP server is designed for local-first operation with explicit guardrails, policy controls, and human override at any moment:

- **Loopback-only binding:** Binds exclusively to `127.0.0.1:3847` (override port with `--mcp-port` or `AURORA_MCP_PORT`).
- **Local bearer-token auth:** Generates a fresh 256-bit random token on every launch and writes it with mode `0600` (`$XDG_RUNTIME_DIR/aurora-mcp-<port>.token`, `%LOCALAPPDATA%\Aurora\` on Windows, or `~/.cache/aurora/` elsewhere). `aurora-mcp-stdio` reads the token automatically; only `/health` is unauthenticated (`AURORA_MCP_NO_AUTH=1` opts out for local development).
- **Policy modes (`AURORA_MCP_POLICY` or `mcp-policy.{toml,json}`):**
  - `autonomous` *(default)*: unattended execution within configured budgets, rate limits, and allowlists.
  - `supervised`: requires one-click in-viewer approval for high-risk actions (deletes, payments above threshold, asset uploads, RLVa commands, debit grants).
  - `locked`: refuses all mutating tools (read-only inspection).
- **Cooperative leases, `Hold` / `Take back` & automatic rollback:** The top-center Agent Control bar exposes **`Ask me`**, **`Let agents in`**, and **`Hold`** modes plus a one-click **`Take back`** override that immediately terminates the active lease, enters `Hold`, and automatically rolls back temporary setting, camera, Bento Poser, and environment overrides pushed during the lease.
- **Rate limits, L$ budgets & dry-run:**
  - Per-category token-bucket rate limiting (`AURORA_MCP_RATE_LIMIT`, `AURORA_MCP_RATE_MULTIPLIER`).
  - L$ caps: `AURORA_MCP_MAX_PAY_LINDENS=100` per payment, `AURORA_MCP_SESSION_PAY_LIMIT=500` per session, `AURORA_MCP_UPLOAD_BUDGET=1000` per session, and `AURORA_MCP_DEBIT_ALLOW=self` for `PERMISSION_DEBIT` prompts.
  - Preflight planning via `capabilities` and router-level previews via `dry_run: true`.
- **Audit logging (`AURORA_MCP_AUDIT_LOG`):** Optionally appends mode `0600` JSONL audit records on a non-blocking writer thread with SHA-256 hashed arguments (never raw tokens or passwords); inspect recent entries in-memory via `control_audit_read`.
- **Asset-root confinement:** `AURORA_MCP_ASSET_ROOTS` (alongside the working directory, live-mesh directories, and the private `0700` `AURORA_MCP_CAPTURE_DIR`) confines local filesystem reads for `asset_inspect`, `native_file_choose`, `asset_upload`, and `lsl_write_and_compile` (`@file:`).
- **RLVa, creator permissions & trust boundary:** All MCP actions enforce the same RLVa restrictions and creator permission boundaries (`asset_uuid_shown`, `agent_mask`, `task_agent_mask`, `perm::MODIFY` / `perm::COPY`, worn-attachment drop guards) as the viewer UI. In-world perception payloads are tagged `"trust": "untrusted_world_content"`, while local Agent Chat messages from the viewer UI carry `"trust": "trusted_human_operator"`.

Full environment variable reference: **[docs/MCP.md#security--autonomy-settings](docs/MCP.md#security--autonomy-settings)**.

---

## Quick-Start

### 1. Build `aurora-viewer` and `aurora-mcp-stdio`

Prerequisites: [Rust](https://rustup.rs) (`rustup` automatically selects the toolchain in `rust-toolchain.toml`) and a Vulkan-capable GPU (Metal on Apple Silicon). For OS-specific build dependencies, see [docs/LINUX.md](docs/LINUX.md#building-from-source) and [docs/MACOS.md](docs/MACOS.md#building-from-source).

```bash
git clone https://github.com/drakkhis/Aurora-Viewer-MCP.git
cd Aurora-Viewer-MCP
cargo build --release -p aurora-viewer -p aurora-mcp
```

This produces `target/release/aurora-viewer` and `target/release/aurora-mcp-stdio` (`.exe` on Windows).

### 2. Launch the Viewer with MCP Enabled

```bash
# Interactive viewer with MCP server on 127.0.0.1:3847
./target/release/aurora-viewer --mcp

# Offline DemoSim sandbox (test all 164 tools without a grid account)
AURORA_DEMO=1 AURORA_DEMO_POSER=1 ./target/release/aurora-viewer --mcp

# Windowless automation modes
./target/release/aurora-viewer --headless
./target/release/aurora-viewer --offscreen-gpu

# Optional: restrict tools/list to the 54-tool compact profile or enable supervised mode
AURORA_MCP_PROFILE=compact AURORA_MCP_POLICY=supervised ./target/release/aurora-viewer --mcp
```

Verify the server is listening:

```bash
curl -s http://127.0.0.1:3847/health
```

### 3. Connect an MCP Client via `aurora-mcp-stdio`

Point any STDIO-capable MCP client (Claude Desktop, Cursor, Windsurf, VS Code MCP hosts, Antigravity, etc.) at the built `aurora-mcp-stdio` binary:

```json
{
  "mcpServers": {
    "aurora": {
      "command": "/path/to/Aurora-Viewer-MCP/target/release/aurora-mcp-stdio",
      "args": [],
      "env": {
        "AURORA_MCP_PORT": "3847"
      }
    }
  }
}
```

- On the default port (`3847`), `aurora-mcp-stdio` automatically locates the per-launch token file—no manual token copy is required.
- Set `AURORA_MCP_PORT` to match `--mcp-port` if you run multiple viewer instances on different ports.
- Profile (`AURORA_MCP_PROFILE=compact|full`) and policy (`AURORA_MCP_POLICY`) are configured on the `aurora-viewer` process, not on `aurora-mcp-stdio`.

### 4. Documentation & Verification

- **[docs/MCP.md](docs/MCP.md)** — Complete MCP architecture, 164-tool catalog, Streamable HTTP / SSE / resources / prompts, Agent Chat usage, and security variables.
- **[docs/TESTING.md](docs/TESTING.md)** — All `AURORA_*` demo scenarios, capture switches, and profiling tools.
- **[docs/UPSTREAM_README.md](docs/UPSTREAM_README.md)** — Full upstream Aurora Viewer user guide and feature overview.
- Run workspace tests:
  ```bash
  cargo test --workspace
  ```

---

## Command line

Key MCP, headless, and automation CLI flags supported by `aurora-viewer`:

| Argument | Effect |
| :--- | :--- |
| `--mcp` | Starts the local Model Context Protocol (MCP) server on `127.0.0.1:3847`. |
| `--mcp-port <port>` | Sets the local MCP server port (implies `--mcp`). |
| `--headless` | Runs without a window or GPU renderer (implies `--mcp`). |
| `--offscreen-gpu` | Runs headless with a windowless offscreen GPU renderer for captures (implies `--mcp`). |
| `--grid <name>` | Selects login grid (`agni`, `aditi`, saved grid name, or `--loginuri <uri>`). |
| `--login <first> <last>` | Logs in automatically using the remembered password for that account (passwords are never accepted on the CLI). |
| `--autologin` | Logs in immediately using the active remembered account. |

For the complete list of base viewer command-line flags (`--title`, `--fps-limit`, `--vr`, `--language`, `--safe`, `--uninstall`, SLurl handling, etc.), see **[docs/COMMAND_LINE.md](docs/COMMAND_LINE.md)**.

---

## Issues, Support & Upstream Sync

- **Open issues here, not upstream:** Please report bugs, feature requests, and questions related to the **MCP server, `aurora-mcp-stdio`, In-Viewer Agent Chat, `--headless` / `--offscreen-gpu`, or fork builds** in **[drakkhis/Aurora-Viewer-MCP/issues](https://github.com/drakkhis/Aurora-Viewer-MCP/issues)** — **do not** open MCP or Agent Chat issues on upstream `Aurora-Viewer/Aurora-Viewer`.
- **Security reports:** Please report vulnerabilities privately following [SECURITY.md](SECURITY.md).
- **Upstream tracking:** Base upstream history (`upstream-main` / `upstream/main`) is kept separated from fork development on `main` so upstream viewer improvements can be synced cleanly over time.

---

## License & Attribution

Aurora MCP Viewer is free software licensed under the **[GNU General Public License v3 (or later)](LICENSE)**, continuing the license of upstream [Aurora Viewer](https://github.com/Aurora-Viewer/Aurora-Viewer).

- Upstream Aurora Viewer copyright notices, Second Life viewer / Firestorm Rust port attributions, and bundled asset credits are preserved in **[NOTICE.md](NOTICE.md)** and **[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md)**.
- Upstream trademark terms for the Aurora Viewer name and wolf logo are documented in **[TRADEMARKS.md](TRADEMARKS.md)**; official upstream releases are distributed only from [auroraviewer.com](https://auroraviewer.com) and [Aurora-Viewer/Aurora-Viewer](https://github.com/Aurora-Viewer/Aurora-Viewer/releases).
- Not affiliated with Linden Lab or the Firestorm project. Second Life® is a trademark of Linden Research, Inc.
