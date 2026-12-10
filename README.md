# Dext

<p align="center">
  <img src="docs/favicon.svg" alt="Dext" width="88" height="88">
</p>

<p align="center">
  <strong>A source-first coding agent that lives in your terminal.</strong><br>
  One Rust binary. Native tools. Project-scoped sessions. Guardrails you can inspect.
</p>

<p align="center">
  <a href="https://siliconstate.github.io/Dext/">Documentation</a> ·
  <a href="docs/USAGE.md">Usage</a> ·
  <a href="docs/PACKS.md">Packs</a> ·
  <a href="SECURITY.md">Security</a>
</p>

<p align="center">
  <img src="docs/dext-tui.png" alt="Dext inline terminal interface showing model, approval, context, and token details" width="900"><br>
  <sub>Inline TUI with native scrollback. The capture uses approval Always, which is now the default.</sub>
</p>

Dext is an interactive terminal agent and automation-friendly CLI. It supports ChatGPT/Codex, OpenAI, Anthropic, GLM, Kimi Code, DeepSeek, local OpenAI-compatible models, and Antigravity (`agy` via `agy acp --stdio`) without requiring a Dext-hosted service.

## Install

Linux and macOS:

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://raw.githubusercontent.com/SiliconState/Dext/main/scripts/install.sh | sh
```

Windows PowerShell 5.1 or PowerShell 7:

```powershell
irm https://raw.githubusercontent.com/SiliconState/Dext/main/scripts/install.ps1 | iex
```

The Windows installer uses native Windows environment values for architecture detection so the same in-memory script works under Windows PowerShell 5.1 and PowerShell 7. The installers select the matching release archive, require an exact `vX.Y.Z` tag, verify its SHA-256 checksum, and validate that it starts and reports the selected version before replacement. The default installers download the latest published release's prebuilt archive and do not require Rust. If no tagged release is available, the documented fallback resolves and pins the current `main` commit before running a locked Cargo build; that fallback requires [Rust](https://rustup.rs). Set `DEXT_SOURCE_FALLBACK=0` to refuse source fallback. Set `DEXT_REQUIRE_ATTESTATION=1` to additionally require [GitHub CLI](https://cli.github.com/) verification of release provenance; because source builds have no release attestation, that setting also disables source fallback.

Prefer to review before running? Download [`install.sh`](scripts/install.sh) or [`install.ps1`](scripts/install.ps1), inspect it, then execute it locally. Release provenance and manual verification are documented in [`docs/RELEASING.md`](docs/RELEASING.md).

<details>
<summary>Install from a checkout</summary>

```bash
git clone https://github.com/SiliconState/Dext.git
cd Dext
cargo install --path . --force --locked
```

</details>

> Windows tool calls need a real `bash.exe`, such as [Git for Windows](https://gitforwindows.org/). Dext ignores the WSL app alias; set `DEXT_BASH_PATH` to override discovery.

## Start

```bash
# Browser login for ChatGPT/Codex or a Claude Pro/Max subscription
# (Anthropic subscription compatibility is unofficial and version-pinned.)
dext auth login chatgpt
dext auth login anthropic

# Or use your existing local Antigravity (`agy`) CLI login
dext auth provider agy

# Anthropic Console API keys remain supported through ANTHROPIC_API_KEY.

# Work interactively in the current project
dext
```

One-shot and local-model use are just as direct:

```bash
dext "review this repository and find the riskiest bug"
dext auth provider local
dext --frugal --effort off
```

See [`docs/USAGE.md`](docs/USAGE.md) for provider setup, model routing, sessions, Seats, automation, and the CLI reference.

## Why Dext

- **Terminal-native.** Inline Ratatui UI with normal scrollback, streaming input, one-shot output, JSON, and stream-JSON.
- **Source-first.** Prompts, provider adapters, policies, state, tools, and UI are auditable in this repository.
- **Recoverable.** Git-native pre-mutation checkpoints, previews, side-effect journals, and explicit undo.
- **Bounded where it matters.** Credential scrubbing, privacy redaction, capped I/O, process cleanup, and recovery remain active without constraining the default agent runtime.
- **Provider-neutral.** Cloud and local providers share one compact native tool layer.
- **Extensible without core bloat.** User-owned [packs and shelves](docs/PACKS.md) can add workflows and reviewed runtime tools.
- **Explicit continuity.** By default, Dext autosaves session state under a project-specific key; `dext --resume` restores the latest session. Optional `recall.md` is bounded agent working memory maintained according to human-authored `DEXT.md` policy; [Seat](docs/USAGE.md#seats) summaries are user-authored context. Neither automatically restores a previous transcript.

## A small working surface

```text
dext                         interactive session
dext "fix the failing test"  one-shot task
dext --resume                resume this project's latest session
dext doctor                  inspect the active safety and state posture
dext undo --list             inspect recovery checkpoints
dext pack run NAME TASK      run a user-owned workflow pack
```

Inside Dext, type `/help` for commands and `?` on an empty prompt for the keymap.

## Safety, plainly

A no-argument Dext run is equivalent to `dext --sandbox-profile danger-full-access --approval always`: agent-selected privileged tools run without approval prompts and subprocesses use the ambient filesystem and network authority already granted by the host, container, VM, namespace, WSL environment, CI worker, remote shell, or service account. Dext neither adds confinement nor attempts to escape an existing boundary. Select `--approval ask|auto-read|auto-write|never` and/or `--sandbox read-only|workspace-write` when a task needs stricter controls; optional confinement remains best-effort and platform-dependent.

Git checkpoints are recovery aids, not a substitute for commits. Credentials are scrubbed from agent-run subprocesses unless you explicitly opt in. Run `dext doctor` to inspect the current posture, and read [`SECURITY.md`](SECURITY.md) plus the [risk register](docs/RISK_REGISTER.md) for exact boundaries.

## Documentation

- [Usage and configuration](docs/USAGE.md)
- [Packs and shelves](docs/PACKS.md)
- [Technical architecture](docs/ARCHITECTURE.md)
- [Third-party notices](THIRD_PARTY_NOTICES.md)
- [TUI behavior](docs/TUI.md)
- [Release verification](docs/RELEASING.md)
- [Contributing](CONTRIBUTING.md)
- [Canonical technical documentation](https://siliconstate.github.io/Dext/)

## Development

Dext requires stable Rust with edition 2024 support. The build, test, release, and reinstall workflow lives in [`CONTRIBUTING.md`](CONTRIBUTING.md); release-owner checks live in [`docs/RELEASING.md`](docs/RELEASING.md).

## License

[MIT](LICENSE)
