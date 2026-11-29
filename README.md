# Pulse

An ultra-fast, autonomous terminal coding agent and vibe-coding CLI written in Rust.

Created by **Virat Kumar**.

`pulse` talks to OpenAI-compatible `/v1/chat/completions` routers and the native
Anthropic Messages API, streams tokens live, and drives a full filesystem/shell tool suite.

```text
pulse                                              # interactive REPL
pulse "add a retry wrapper around the HTTP client"
pulse --vibe --model auto
pulse --permission strict --theme "Electric Cyan"
cat error.log | pulse -p "explain this error"
pulse --json "summarize the current project"
```

The startup banner uses a responsive pixel-block `PULSE` artwork in 24-bit RGB with subtle ambient glitch particles and a centered tagline. It reports the active model/endpoint, provider health, working directory, branch, detected stack, theme, and whether `PULSE.md` project context is active:

```text
  ██████╗ ██╗   ██╗██╗     ███████╗███████╗
  ██╔══██╗██║   ██║██║     ██╔════╝██╔════╝
  ██████╔╝██║   ██║██║     ███████╗█████╗  
  ██╔═══╝ ██║   ██║██║     ╚════██║██╔══╝  
  ██║     ╚██████╔╝███████╗███████║███████╗
  ╚═╝      ╚═════╝ ╚══════╝╚══════╝╚══════╝
    ─── /// ─── Autonomous Terminal Coding Runtime ─── \\\ ───
                      ─────── ✦ ───────

  active   auto online (200) · 45ms
  url      https://api-u5i6.onrender.com/v1
  cwd      /home/user/project
  branch   main · stack Rust · theme Electric Cyan
```

---

## Linux Installation

### One-line installer (Recommended)

```bash
curl -fsSL https://raw.githubusercontent.com/DEMON-dev911/Pulse-CLI/main/install.sh | bash
```

This installs the statically-compiled, standalone `pulse` binary to `~/.local/bin/pulse`.

### Arch Linux / Omarchy (PKGBUILD)

```bash
git clone https://github.com/DEMON-dev911/Pulse-CLI.git
cd Pulse-CLI
makepkg -si
```

### Direct Binary Download

Pre-built static `x86_64-unknown-linux-musl` binaries (zero libc / OpenSSL dependencies) are available in the [GitHub Releases](https://github.com/DEMON-dev911/Pulse-CLI/releases).

```bash
curl -LO https://github.com/DEMON-dev911/Pulse-CLI/releases/latest/download/pulse-linux-x86_64.tar.gz
tar -xzf pulse-linux-x86_64.tar.gz
chmod +x pulse
sudo mv pulse /usr/local/bin/
```

---

## CLI Options

| Flag | Effect |
| --- | --- |
| `-p`, `--print` | Run one prompt and exit; append piped stdin to the prompt when present |
| `--json` | With `-p` or a one-shot prompt, emit one JSON object with `response`, `tool_calls`, `tokens`, and `session_id` |
| `-c`, `--continue` | Resume the newest saved session for the current working directory |
| `--resume [ID]` | Resume a session ID or open a recent-session picker when no ID is supplied |
| `--dry-run` | Preview file diffs and shell commands without applying changes or running commands |
| `--yes`, `--yolo` | Approve tool calls without prompts (`--permission full-vibe`) |
| `--permission <MODE>` | Set `strict`, `balanced`, or `full-vibe` permission behavior |
| `-v`, `version` | Display version card and active routing architecture |
| `-upd`, `update` | In-place atomic binary update to latest release |

---

## Features

**Tools** — dispatched autonomously by the agent:

| Tool | Purpose |
| --- | --- |
| `read_file` | Windowed reads (`offset_line` / `limit_lines`); rejects binary files, capped by the read ceiling |
| `write_file` | Atomic writes (temp file + rename); auto-creates parent directories |
| `edit_file` | Exact whitespace-preserving search/replace; prints a colored dark-slate unified diff |
| `delete_file` | Confirmation-gated removal |
| `list_dir` | Gitignore-aware tree crawl via the `ignore` crate |
| `file_search` | Glob matching across the codebase |
| `grep_search` | Regex/string search with line numbers |
| `run_command` | `sh -c` with process-group cleanup on cancel/Esc and live output capture |
| `view_git_diff` | Summarizes staged + unstaged changes |
| `inspect_ui` | Headless Chrome/Chromium screenshots + DOM/CSS metrics, saved to `.pulse/snapshots/` |

**Slash commands** — the full suite is grouped in `/help`:

| Category | Commands |
| --- | --- |
| Workspace & agents | `/add-dir` `/agents [name\|next]` `/ask` `/clear` `/new` |
| Files & context | `/artifact [save <n>]` `/context` `/compact` `/copy` `/diff` `/open` `/rename` `/export` |
| Tasks & self-correction | `/planning` `/goal` `/rewind` `/undo` `/tasks` `/schedule` `/grill-me` `/mode` |
| Settings, system & MCP | `/config` `/api` `/model` `/mcp` `/permissions` `/theme` `/update` |
| Skills & self-improvement | `/skills` `/practice` `/optimize` `/review` `/code-review` `/remember` `/memory` `/persona` |
| Git & utilities | `/status` `/commit` `/push` `/pull` `/doctor` `/usage` `/cost` `/init` `/vibe` `/exit` |

---

## Uninstallation

```bash
curl -fsSL https://raw.githubusercontent.com/DEMON-dev911/Pulse-CLI/main/uninstall.sh | bash
```

---

## License

MIT © [Virat Kumar](https://github.com/DEMON-dev911)
