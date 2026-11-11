# Pulse

An ultra-fast, autonomous terminal coding agent and vibe-coding CLI written in Rust.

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

---

## Binary target

`Cargo.toml` declares an explicit binary so the installed command is exactly `pulse`:

```toml
[[bin]]
name = "pulse"
path = "src/main.rs"
```

---

## Installation

### Linux release builds

The GitHub Actions workflow at `.github/workflows/build-linux.yml` builds the
`x86_64-unknown-linux-musl` release on `ubuntu-latest` and uploads
`pulse-linux-x86_64.tar.gz` as the `pulse-linux-x86_64` workflow artifact. Run it
manually from the Actions tab, or push a `v*` version tag to trigger it
automatically. Download the artifact from that workflow run and attach the
archive to the corresponding GitHub Release.

Arch Linux and Omarchy users can install the release asset with `makepkg -si`
using the repository's `PKGBUILD`. Before publishing it to AUR, replace
`sha256sums=('SKIP')` with the release archive's SHA-256 checksum.

### Option A — `cargo install` (recommended)

Installs the optimized binary directly into `$HOME/.cargo/bin`, which rustup already
puts on your `$PATH`:

```bash
git clone <this-repo> pulse && cd pulse
cargo install --path .
pulse --version
```

To install a different location:

```bash
cargo install --path . --root ~/.local
```

To update later:

```bash
cargo install --path . --force
```

### Option B — `install.sh` (GitHub Releases)

Downloads the matching prebuilt GitHub Release asset for Linux x86_64 or macOS
Apple Silicon, installs it to `~/.local/bin`, and prints a PATH export snippet
if that directory is not already on your PATH:

```bash
chmod +x install.sh
./install.sh
```

Set `PULSE_VERSION` or pass `--version 0.2.0` to choose a specific release.

### Option C — manual

```bash
cargo build --release
install -m 755 target/release/pulse ~/.local/bin/pulse
export PATH="$HOME/.local/bin:$PATH"
```

---

## Step-by-step: macOS

```bash
# 1. Rust toolchain (skip if already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 2. Build and install
cd /path/to/pulse
cargo install --path .

# 3. Make sure ~/.cargo/bin is on PATH (rustup does this by default)
echo "$PATH" | tr ':' '\n' | grep -q "$HOME/.cargo/bin" \
  || echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.zshrc

# 4. Reload and verify
source ~/.zshrc
cd ~ && pulse --version
```

macOS note: `zsh` is the default shell since Catalina; its rc file is `~/.zshrc`.

---

## Step-by-step: Linux

```bash
# 1. Rust toolchain (skip if already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 2. Build and install
cd /path/to/pulse
cargo install --path .

# 3. Make sure ~/.cargo/bin is on PATH
grep -q '.cargo/bin' ~/.bashrc \
  || echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.bashrc

# 4. Reload and verify
source ~/.bashrc
cd / && pulse --version
```

Linux note: most distros default to `bash` with `~/.bashrc`. If you run `fish`, use
`install.sh`, which writes `fish_add_path` into `~/.config/fish/config.fish`.

> Building from source needs a C linker (`build-essential` on Debian/Ubuntu,
> `base-devel` on Arch, `gcc` on Fedora).

---

## Verifying a global install

The binary must work from **any** directory — it resolves its project root from the
directory you launch it in (`std::env::current_dir()`), never from where it was
compiled:

```bash
cd /tmp && pulse --version
cd "$HOME" && pulse --help
```

> A real `cargo install --path .` writes to your `~/.cargo/bin`. Note that
> `cargo install --dry-run` is nightly-only and will fail on stable.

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

## Verification

The install and configuration paths are covered by the following checks:

| Check | Result |
| --- | --- |
| `install.sh --dir <tmp> --no-path` | Builds release, installs, `--version` runs |
| rc-file injection (zsh) | Writes the `export PATH=...` block |
| Re-run installer | Idempotent — marker count stays at 1 |
| fish branch | Writes `fish_add_path` to `config.fish` |
| `uninstall.sh` rc cleanup | Removes the marker block cleanly |
| Global config pickup | `model = global-model` resolved from `~/.config/pulse` |
| Local overrides global (field-level) | `local-model` + inherited global endpoint |
| History persistence | Commands written to `history.txt` |
| `cargo build` | Succeeds with 0 warnings |
| `cargo test` | 23/23 passing |

Run the suite yourself:

```bash
cargo test
```

---

## Uninstallation

```bash
chmod +x uninstall.sh
./uninstall.sh              # remove the binary + PATH snippet
./uninstall.sh --purge      # also delete ~/.config/pulse (keys + history)
./uninstall.sh --dry-run    # show what would happen, change nothing
```

The script removes `pulse` from `~/.local/bin`, `/usr/local/bin` and `~/.cargo/bin`,
strips the `# >>> pulse installer >>>` block from your rc files, and leaves
configuration alone unless `--purge` is passed.

If you installed with `cargo install`, you can also use:

```bash
cargo uninstall pulse
```

---

## License

MIT
