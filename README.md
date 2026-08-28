
<div align="center">

![banner](banner.png)

**Fast, keyboard-first notes for your terminal — refined by local AI.**

No cloud. No account. No subscription. Your notes stay on your machine.

[Install](#install) · [Quick start](#quick-start) · [Keys](#using-memo) · [Configuration](#configuration) · [Releases](https://github.com/blackstardesigns/memo/releases)

![release](https://img.shields.io/github/v/release/blackstardesigns/memo?sort=semver&label=release)
![downloads](https://img.shields.io/github/downloads/blackstardesigns/memo/total?label=downloads)
![License](https://img.shields.io/badge/license-MIT-blue)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey)
![Local AI](https://img.shields.io/badge/AI-local%20only-green)

</div>

---

- **Keyboard-first terminal UI** — press `n`, type, done. Capture a thought before it escapes.
- **Command palette** — `/` at the start of a line, or `Ctrl+O` anywhere in it. Insert to-dos, callouts, links, and headings, or run actions like change title and refine.
- **Local AI refinement** — `Ctrl+R` cleans up grammar and adds Markdown structure using a model running on *your* machine (MLX or Ollama). The original is always kept, side by side with the refined version.
- **Offline dictation** — hold `F5` for push-to-talk, double-press for continuous listening. Speech-to-text runs locally via whisper.cpp.
- **Plain Markdown files** — YAML frontmatter, atomic saves, fully portable without the app.
- **Folders, search, export** — organize, find, and share notes without leaving the keyboard.
- **One Rust binary** — no Electron, no daemon, no account. Runs in whatever terminal you already use.

---

## Install

macOS / Linux:

```sh
curl -fsSL https://blackstardesigns.github.io/memo/install.sh | sh
```

Windows (PowerShell):

```powershell
powershell -c "irm https://blackstardesigns.github.io/memo/install.ps1 | iex"
```

or grab a [prebuilt binary](https://github.com/blackstardesigns/memo/releases). For the latest pre-release: append `-s -- --pre` to the curl command, or set `$env:MEMO_INSTALL_PRE = '1'` before the PowerShell one.

## Quick start

Open a new terminal and run:

```sh
memo
```

Press `n` for a new note, type your rough thought, then `Ctrl+R` to refine it with AI. `Tab` flips between your original and the refined version. `Esc` saves and takes you back to the list.

---

## Requirements

| Platform | AI backend |
|---|---|
| macOS Apple Silicon | MLX default, Ollama optional |
| macOS Intel | Ollama |
| Linux x86_64 / arm64 | Ollama |
| Windows x86_64 | Ollama |

For Linux dictation support (optional — `memo` installs and runs fine without it; only voice capture is unavailable), install ALSA:

```sh
sudo apt-get install libasound2t64  # Ubuntu 24.04+
sudo apt-get install libasound2     # older Debian / Ubuntu
sudo dnf install alsa-lib           # Fedora / RHEL
sudo pacman -S alsa-lib             # Arch
```

---

## Local AI setup

`memo` talks to a local OpenAI-compatible server — the installer sets one up for you.

| Backend | Best for | Default port |
|---|---|---|
| MLX | Apple Silicon Macs | `8080` |
| Ollama | macOS Intel, Linux, Windows, or Apple Silicon | `11434` |

### MLX on Apple Silicon

The installer can install `mlx-lm` for you. Default model: `mlx-community/Qwen2.5-0.5B-Instruct-4bit`. Run manually if needed:

```sh
mlx_lm.server --model mlx-community/Qwen2.5-0.5B-Instruct-4bit --port 8080
```

### Ollama

Install [Ollama](https://ollama.com), then pull a model:

```sh
ollama pull qwen2.5:0.5b
```

Set this in `~/.config/memo/config.toml`:

```toml
provider = "ollama"
base_url = "http://localhost:11434/v1"
model = "qwen2.5:0.5b"
```

With `auto_start_server = true`, `memo` starts `ollama serve` when needed. If Ollama is already running, `memo` leaves it alone.

---

## Using memo

`Ctrl+C` / `Ctrl+Q` quit immediately from anywhere — any screen, any modal — with no confirmation prompt (notes are already saved). `q` / `Esc` on the list view ask first.

### List view

| Key | Action |
|---|---|
| `n` | New note |
| `Ctrl+F` | New folder |
| `m` | Move note to a folder |
| `Enter` / `o` | Open note or enter folder |
| `/` | Search |
| `↑ ↓ ← →` | Move selection |
| `x` | Delete note or folder |
| `Ctrl+E` | Export to `.md` |
| `d` | Toggle drawer |
| `Ctrl+H` | Help |
| `q` / `Esc` | Quit |

### Editor

| Key | Action |
|---|---|
| `Ctrl+R` | Refine note with AI |
| `Ctrl+P` | Refine with a custom one-off prompt |
| `Ctrl+M` | Insert math symbol (∑ picker) |
| `/` | Command palette (to-do, callout, link, heading, comment, change title, refine) — at start of a line |
| `Ctrl+O` | Command palette — from anywhere in the line |
| `Ctrl+L` | Toggle to-do `[ ]` / `[x]` |
| `Tab` | Switch original/refined view |
| `Ctrl+T` | Rename note |
| `Ctrl+S` | Save |
| `Ctrl+E` | Export to `.md` |
| `Ctrl+H` | Help |
| `F5` | Dictation |
| `Esc` | Save & back to list |

Notes autosave after you stop typing, when you switch views, and when you leave the editor.

---

## Dictation

Press `F5` in the editor:

- Hold `F5` for push-to-talk
- Double-press `F5` for continuous listening
- Double-press again, or leave the editor, to stop

Dictation runs locally using `whisper.cpp`. The first use downloads the speech model to `~/.local/share/memo/models/`.

On macOS, `F5` may be reserved for system dictation. Disable the macOS shortcut, enable standard function keys, or change `dictation_key` in the config.

---

## Configuration

Config lives at `~/.config/memo/config.toml`:

```sh
memo config --edit   # open it in your editor
memo config --path   # print its path
```

See `config.example.toml` for all options — colors, spacing, model, backend, and shortcuts are configurable.

Full command-line reference: `memo --help`, `memo help`, or `man memo` (installed automatically by `install.sh`).

---

## Build from source

```sh
git clone https://github.com/blackstardesigns/memo.git
cd memo
cargo run
```

Requires, on every platform (`whisper-rs` compiles `whisper.cpp` at build time):

- Rust
- CMake
- C/C++ compiler

---

## Contributing

Issues and pull requests are welcome.

For larger changes, please open an issue first so the approach can be discussed.

---

## License

MIT
