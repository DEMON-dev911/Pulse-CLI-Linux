# Pulse

An ultra-fast, autonomous terminal coding agent and vibe-coding CLI written in Rust.

Created by **Virat Kumar**.

`pulse` talks to any OpenAI-compatible `/v1/chat/completions` router, streams tokens
live, and drives a full filesystem/shell tool suite on its own.

```text
pulse                                              # interactive REPL
pulse "add a retry wrapper around the HTTP client"
pulse --vibe --model gpt-4o-mini
pulse --permission strict --theme "Neon Amber"
```

The startup banner is a clean typographic wordmark (no block glyphs) that reports the
resolved model/endpoint, a live `[online]`/`[offline]` gateway probe, the working
directory, git branch, detected stack, and active theme:

```text
  PULSE  v0.2.0 · Autonomous Coding Runtime
  auto   FreeLLMAPI Gateway (http://127.0.0.1:31415/v1) [online]
         /Users/you/project
         branch main · stack Rust · theme Electric Cyan
```

---

## Features

**Tools** — dispatched autonomously by the agent:

| Tool | Purpose |
| --- | --- |
| `read_file` | Windowed reads (`offset_line` / `limit_lines`); rejects binary files, capped by the read ceiling |
| `write_file` | Atomic writes (temp file + rename); auto-creates parent directories |
| `edit_file` | Exact whitespace-preserving search/replace; prints a colored unified diff |
| `delete_file` | Confirmation-gated removal |
| `list_dir` | Gitignore-aware tree crawl via the `ignore` crate |
| `file_search` | Glob matching across the codebase |
| `grep_search` | Regex/string search with line numbers |
| `run_command` | `sh -c` / `cmd.exe` with timeout and live output capture |
| `view_git_diff` | Summarizes staged + unstaged changes |
| `inspect_ui` | Headless Chrome/Chromium screenshots + DOM/CSS metrics, saved to `.pulse/snapshots/` |

`inspect_ui` closes the visual feedback loop: if a page overflows, fails a WCAG contrast
check or breaks layout, the agent reads the injected metrics and fixes the CSS/HTML
itself — no prompting required.

**Slash commands** — the full suite is grouped in `/help`:

| Category | Commands |
| --- | --- |
| Workspace & agents | `/add-dir` `/agents [name\|next]` `/ask` `/clear` `/new` |
| Files & context | `/artifact [save <n>]` `/context` `/compact` `/copy` `/diff` `/open` `/rename` |
| Tasks & self-correction | `/planning` `/goal` `/rewind` `/undo` `/tasks` `/schedule` `/grill-me` |
| Settings, system & MCP | `/config` `/model` `/mcp list\|add\|remove\|test` `/permissions` `/theme` |
| Skills & self-improvement | `/skills [add <name> <path>]` `/practice` `/optimize` `/review` `/code-review` `/remember` |
| Git & utilities | `/status` `/commit` `/push` `/pull` `/doctor` `/usage` `/cost` `/init` `/vibe` `/exit` |

**Personas** — `/agents` switches the sub-agent brief: `General`, `Architect`,
`Frontend/UI Designer` (anti-generic UI rules) and `Auditor` (adversarial review).

**Skills** — modular markdown rule packs live in `~/.config/pulse/skills/` and
`.pulse/skills/`. A skill's `triggers` (project markers / stack keywords) auto-activate
it and inject its rules into the system prompt. `/remember <rule>` appends to a
project-local `learned.md`, so the more you use Pulse the better it fits your project.

**MCP** — register STDIO MCP servers with `/mcp add <name> <command> [args...]`. Pulse
performs the `initialize` handshake, polls `tools/list`, and merges every external tool
into the native catalogue under a `<server>__<tool>` name.

**Themes** — `/theme` cycles `Electric Cyan`, `Neon Amber` and `Emerald`; the choice
can be pinned with `--theme` or the `theme` config key.

**Keybindings**: `Enter` submits, `↑`/`↓` walk input history, `←`/`→` move the cursor,
`Ctrl+C` cancels the in-flight turn, `Ctrl+D` exits.

**Guardrails**: every path is sandboxed inside the project root (plus `/add-dir`
mounts); destructive operations (`delete_file`, `rm -rf`, `git reset --hard`,
`DROP TABLE`) prompt `[y/N/always]`. Permission modes tune the gate — `strict`
confirms every edit *and* every shell command, `balanced` (default) auto-approves edits
and confirms destructive commands, `full-vibe` never prompts. `.pulserules`,
`CLAUDE.md`, `AGENTS.md` and `.pulse/rules.md` are auto-ingested into the system prompt.

## Installation

Pulse is distributed as a prebuilt binary; installing it does not require Rust or
Cargo.

### Linux and macOS (`bash` / `zsh`)

```bash
curl -fsSL https://raw.githubusercontent.com/DEMON-dev911/Pulse-CLI/main/install.sh | bash
```

The installer places `pulse` at `~/.local/bin/pulse`. Arch Linux and Omarchy are
supported; make sure `~/.local/bin` is on your `PATH`.

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/DEMON-dev911/Pulse-CLI/main/install.ps1 | iex
```

---

## Configuration

### Precedence

Highest first:

| Layer | Source | Notes |
| --- | --- | --- |
| 1 | CLI flags | `--api-key`, `--base-url`, `--model`, `--permission`, `--theme` |
| 2 | Project-local `.pulse/config.json` | In the directory you launch `pulse` from |
| 3 | Global user config `~/.config/pulse/config.json` | Standard OS user directory |
| 4 | Environment variables | See the table below |
| 5 | Built-in defaults | `auto` model, local FreeLLMAPI endpoint, bundled demo key |

Project-local and global configs are **merged field by field**, not replaced wholesale.
A repo can pin just the model and still inherit your global endpoint and key:

```jsonc
// ~/.config/pulse/config.json
{ "base_url": "http://127.0.0.1:31415/v1", "api_key": "sk-..." }

// my-project/.pulse/config.json
{ "model": "gpt-4o-mini" }        // → model from local, endpoint + key from global
```

### Global config (standard OS user directory)

Stored via the `directories` crate at the platform config location:

| Platform | Location |
| --- | --- |
| macOS / Linux | `~/.config/pulse/config.json` (honors `$XDG_CONFIG_HOME`) |
| Windows | `%APPDATA%\pulse\config.json` |
| Fallback | `~/.pulse/config.json` |

The same directory holds cross-session REPL **history** (`history.txt`), loaded on
start and saved on exit.

```bash
mkdir -p ~/.config/pulse
cat > ~/.config/pulse/config.json <<'JSON'
{
  "api_key": "sk-your-key",
  "base_url": "http://127.0.0.1:31415/v1",
  "model": "auto"
}
JSON
```

> `directories`' `config_dir()` returns `~/Library/Application Support/pulse` on
> macOS, which is not what most CLI users expect. Pulse therefore routes unix through
> the XDG path (`$XDG_CONFIG_HOME/pulse` → `~/.config/pulse`) and keeps `ProjectDirs`
> as the Windows branch and final fallback.

Project-local overrides are created by `/init`:

```bash
cd my-project
pulse
❯ /init          # writes .pulse/config.json and .pulserules
```

### Environment variables

| Variable | Purpose |
| --- | --- |
| `PULSE_API_KEY` → `FREELLMAPI_KEY` | API key |
| `PULSE_BASE_URL` → `FREELLMAPI_URL` | Router endpoint |
| `PULSE_MODEL` | Model id |
| `PULSE_TIMEOUT_SECS` | Per-request timeout (default 180) |
| `PULSE_PRICE_IN` / `PULSE_PRICE_OUT` | USD per 1M tokens, for the cost readout |
| `NO_COLOR` | Disable colored output in the install scripts |

Run `/help` inside Pulse to see the resolved configuration and the global config path.

---

## Development checks

```bash
cargo test
```

---

## Uninstallation

```bash
curl -fsSL https://raw.githubusercontent.com/DEMON-dev911/Pulse-CLI/main/uninstall.sh | bash
```

This removes `~/.local/bin/pulse`; configuration and history are left intact.

---

## License

MIT
