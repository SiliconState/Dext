# Usage

## Installation

Linux and macOS:

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://raw.githubusercontent.com/SiliconState/Dext/main/scripts/install.sh | sh
```

Windows PowerShell 5.1 or PowerShell 7:

```powershell
irm https://raw.githubusercontent.com/SiliconState/Dext/main/scripts/install.ps1 | iex
```

The Windows installer derives the native architecture from Windows environment values instead of nullable modern-.NET runtime metadata, so the same in-memory script works under Windows PowerShell 5.1 and PowerShell 7. The installers query the latest GitHub release, require an exact `vX.Y.Z` tag, select Linux x86_64 GNU, macOS x86_64/arm64, or Windows x86_64 as appropriate, verify the archive against the release `SHA256SUMS`, validate that the candidate starts and reports the selected version, and replace `dext` for the current user from a same-directory staged file. The Unix rename is atomic within the destination filesystem. Windows uses `File.Replace` when available; if that API is unsupported before mutation, it falls back to same-directory renames, restores the previous binary if installing the staged candidate fails, and retains the backup with a recovery path in the error if rollback itself fails. The default destination is `~/.local/bin` on Linux/macOS and `%LOCALAPPDATA%\Dext\bin` on Windows; the Windows installer adds its directory to the user `PATH`. Override the destination with `DEXT_INSTALL_DIR` and select a tag with `DEXT_VERSION=vX.Y.Z`. `latest` resolves the newest published release and downloads its prebuilt archive, so it does not require Rust. If no tagged release is available, the installer can resolve and pin the current `main` commit before running `cargo install --git ... --rev ... --locked`; set `DEXT_SOURCE_FALLBACK=0` to refuse that fallback. The source fallback requires stable Rust with edition 2024 support. Set `DEXT_REQUIRE_ATTESTATION=1` (and install GitHub CLI) to require build-provenance verification in addition to the default checksum verification; this also disables source fallback because source builds have no release attestation.

A one-line installer executes repository code. For a review-first installation, download [`../scripts/install.sh`](../scripts/install.sh) or [`../scripts/install.ps1`](../scripts/install.ps1), inspect it, and run the local file. The installers verify release checksums; use [`RELEASING.md`](RELEASING.md#verify-published-assets) to additionally verify GitHub build provenance and the release SBOM. Windows shell-backed tools also require a real Bash such as Git for Windows; use `DEXT_BASH_PATH` when automatic discovery is not suitable.

Source checkout installation remains available:

```bash
git clone https://github.com/SiliconState/Dext.git
cd Dext
cargo install --path . --force --locked
```

## Local sudo authentication

Sudo remains a separately approved privileged operation. Dext validates authorization inside the bash session that will run the command; it does not ask for a password when that validation succeeds without one. Otherwise sudo's askpass request opens the local masked prompt. Enter the password there, never in chat. A rejection can open a fresh prompt, up to three prompts per tool call; host sudo/PAM policy can stop sooner. Escape cancels in the TUI. Console input uses a no-echo terminal line (an empty line or EOF cancels). Timeout and interrupt still stop the tool while it waits for input. Console cleanup discards partial/pasted input before restoring echo. TUI submission does not block rendering, and delayed cancellation cannot close a newer prompt. Multiline/NUL or oversized sudo pastes are rejected without changing the current input; a trailing line ending still submits. The macOS fallback provides an explicit Cancel button.

The request/response bridge uses private FIFOs, not regular password files or argv. Local responses must be nonempty, at most 500 UTF-8 bytes, and contain no CR/LF/NUL. Cancellation or invalid input does not fall through to desktop dialogs. When local input is unavailable, askpass can use zenity, kdialog, or macOS osascript. The payload starts only after successful validation. Bare sudo, `command sudo`, and `env sudo` use an executable PATH shim that execs real sudo with `-n`. Bare and `env sudo` pipeline forms preserve the shell parent. Bash 3.2 (including macOS's system Bash) adds a parent process for `command sudo` inside a pipeline, so parent-scoped authorization cannot be reused there; use bare `sudo`, `env sudo`, or a non-pipeline `command sudo` invocation instead. Modern Bash's `command sudo` pipeline is covered separately. Absolute sudo paths bypass that shim; include `-n` explicitly when using them. Preauth helper variables are cleared before payload execution. A disconnected TUI cancels instead of launching desktop fallback. Arbitrary multi-factor PAM conversations, command-specific timestamp exceptions, nested-shell parent scopes, and expired authorization during long-running payloads are not supported.

Automated regression tests cover cached authorization, fresh authentication, rejected-password retry, cancellation, the attempt limit, invalid input, timeout/interrupt, and FIFO cleanup using fake sudo. These are not proof that a particular host PAM policy accepts a real password. For live acceptance, use a harmless `sudo id -u` through Dext and confirm `0`; check fresh authentication and cancellation separately. Do not deliberately submit bad real passwords without checking the host's account-lockout policy. A successful command alone does not prove the password was consumed if authorization was already available.

## CLI overview

```text
dext [TASK...]        run one-shot with TASK
dext -p               read task from stdin
dext                  interactive TUI/REPL
dext --resume         resume the project-scoped latest session
dext --seat NAME      start a new session with a durable project identity
dext --seat NAME --resume  resume that seat's latest session
dext seat list|show NAME  inspect project seats
dext --fork           resume latest into an isolated unsaved branch
dext sessions         list project latest + named sessions
dext session ...      brief/export/analyze/grep/failures/verify-log/decisions/prune
dext auth ...         provider/model/auth management
dext undo ...         list, preview, or restore Dext Git checkpoints
dext --eval [NAME] [--sandbox PROFILE]  run eval harness under the selected profile
```

Run `dext --help` for the exact options supported by the installed binary.

By default, Dext autosaves session state under a project-specific key, but a new invocation does not silently load the previous transcript. A no-argument run uses approval `always` and sandbox profile `danger-full-access`, equivalent to passing both flags explicitly. Full access means ambient authority inside the current host, container, VM, namespace, WSL environment, CI worker, remote shell, or service account; Dext does not attempt to escape an existing boundary. Use `--approval ask|auto-read|auto-write|never` and `--sandbox read-only|workspace-write` for stricter task-specific controls. Use `dext --resume` (or `/resume` in an interactive session) to restore prior state. Optional `recall.md` is bounded agent working memory maintained according to human-authored `DEXT.md` policy; Seat summaries are user-authored context. Neither automatically restores a previous transcript. `--no-session` disables durable session/log writes.

Bare `/resume` in the TUI shows the first page of saved sessions. Use End, then Enter on **Load more sessions…** to browse older saves, or use `/resume NAME` or `/resume PATH` to load directly. Without a Seat, the CLI `dext --resume` skips the picker and loads the latest regular session file by modification time; ties prefer a per-session autosave over the legacy file, then sort by path. With a Seat, resume uses that Seat’s recorded latest save. If the destination session is already open in another process, a failed resume leaves the current workspace and session active.

Resume keeps the current resolved model when a nonempty `DEXT_PROVIDER`, `DEXT_PROFILE`, `DEXT_API_PROVIDER`, `DEXT_MODEL`, or active-provider `DEXT_MODEL_<PROVIDER>` override is present, a session model pin exists, or the saved provider/API differs. Otherwise it restores the saved model, applying Codex replacement aliases before binding the resumed route. Reasoning-bearing sessions use format v7 and bind canonical provider id, request contract, endpoint, exact model id, and auth mode in a lowercase SHA-256 route hash. Same-route resume preserves the active tool loop; a changed route gets a fresh continuation boundary before the first provider request. Legacy sessions without the hash fail closed with the same boundary when they contain Anthropic thinking/signatures or Responses encrypted reasoning. Provider/model switching preserves the conversation history; no session deletion or manual editing is needed.

## Seats

A Seat is a durable project-scoped agent identity, while a session is one disposable incarnation of that identity. Start a new seated session with `dext --seat planner`; resume that identity's latest durable session with `dext --seat planner --resume`; inspect records with `dext seat list` or `dext seat show planner`; maintain context with `dext seat set planner --label "Planning role"` and `dext seat set planner --summary-file ./planner-context.txt`. Clear fields with `--clear-label` or `--clear-summary`; `--summary-file -` reads bounded UTF-8 from stdin.

Seat records contain bounded identity metadata and the latest session id under `~/.dext/projects/<project-key>/seats/<seat-id>/seat.json`. Seat ids are portable lowercase 1–128 byte components; trailing dots and Windows device names are rejected. Selection alone is contextual and does not persist an empty record: the first successful durable session save or explicit `seat set` creates it. Plain unseated text/tool-only writes remain format v3, Seat-only writes use v4, runtime-bearing writes use v5, transcripts containing image references use v6, and transcripts carrying provider-bound reasoning use v7 so older binaries fail safely instead of ignoring newer state. The highest required format wins. Valid transitional v3 Seat headers remain loadable and fully validated, then upgrade on the next Seat-only save; Seat metadata is rejected in v1–v2. Headers are bounded at 256 KiB on save, review, and restore. A session attached to one Seat cannot be resumed under another id or a same-named Seat from another project; malformed metadata and seated headers without project sandbox provenance also fail before state mutation. Explicitly resuming an unseated legacy session while a Seat is selected attaches identity on the next durable save. `--no-session --seat NAME` neither creates a record nor advances a pointer. Prompt-visible labels and summaries are privacy-redacted single-line JSON marked as user-authored non-instruction data. Switching projects clears active identity. `/reset` serializes pointer update and transcript removal; failed removal preserves history and attempts pointer rollback.

Crew maps directly portable role names to `crew.<agent>` and passes them to child Dext processes with `--no-session`. Existing valid custom role names outside the portable Seat grammar receive deterministic `crew.agent-<hash>` ids rather than becoming invalid. The child receives identity context but cannot update durable Seat state; crew's trusted parent remains authoritative. Project-scoped roles may read an existing summary; isolated roles intentionally use a private temporary project's context. Captured, detached-systemd, and tmux-pane workers use one effective absolute Dext state root even when supervisor home variables are stale.

## Authentication

List providers:

```bash
dext auth providers
```

Login with browser OAuth for ChatGPT/Codex or a Claude Pro/Max subscription:

```bash
dext auth login chatgpt
dext auth login anthropic
```

Anthropic subscription login is unofficial and version-pinned to the emulated Claude Code wire contract. It uses Dext's own OAuth storage and request transport; API-key requests and non-Anthropic providers do not receive subscription request shaping. `ANTHROPIC_API_KEY` remains the non-subscription path for an Anthropic Console API key. Re-run `dext auth login anthropic web` to replace an existing Anthropic OAuth credential.

For Antigravity CLI (`agy`), Dext reuses your existing local `agy` sign-in over the official `agy acp --stdio` bridge:

```bash
dext auth login agy       # verify agy binary or run `agy acp --login`
dext auth provider agy    # select agy as the active provider
```

For console/API-key providers, open the provider console and paste the key at Dext's prompt:

```bash
dext auth login kimi
```

`dext auth login kimi` opens `https://www.kimi.com/code/console`. Create or copy the API key associated with the Kimi coding plan, then paste it into Dext. Dext stores it as an API key and uses the isolated `https://api.kimi.com/coding` profile; it does not use Kimi device OAuth.

For other API-key providers, run the login command without putting the secret in the shell command, then paste the key at Dext's interactive prompt:

```bash
dext auth login glm
dext auth login openai
dext auth login kimi
dext auth login deepseek
```

Passing a credential as a command argument remains supported for API-key automation, but shell history and process listings may retain it. In an interactive Dext session, `/login <provider>` opens the corresponding key or OAuth flow and accepts a manual OAuth callback directly in Dext; prefer that route when a CLI login remains incomplete. A web re-login retains the existing credential until replacement succeeds. `/login cancel` stops waiting for the browser or token exchange; it cannot retract a request already received by the provider.

Transient upstream failures are retried automatically. Retryable HTTP statuses (408, 425, 429, 500, 502, 503, 504, 520-525, 527) and retryable transport errors get up to six attempts per foreground request round with jittered exponential backoff, and an explicit `Retry-After` is honored exactly. Without that header, the five waits total 16–27 seconds plus request time. This can absorb short 5xx bursts, but recovery is not guaranteed; the size-dependent ChatGPT failure described below is handled before sending. An outage that outlasts the budget surfaces as an error. Exhausted HTTP retries show the route and attempts used alongside the original response. Retry later, or explicitly choose another configured route with `/provider` or `/model`; Dext does not silently switch providers. Status-only controls do not shorten the retry deadline, while route/effort changes and cancellation remain responsive. Cancellation is checked before each request, including after a zero-second wait; authentication/schema errors fail fast. Stream restarts and compaction summaries retain their separate four-attempt budgets. GLM/z.ai and GPT mid-stream transient failures now recover even after visible text: Dext marks the partial answer incomplete, retains it in history with text-block boundaries, and requests continuation without replaying completed work. Already completed display blocks are not printed twice, and text explicitly discarded by a Responses terminal is not retained. All tool calls and reasoning from the failed response are discarded; earlier completed tool results remain valid. The four-attempt stream budget includes these continuations and special-case context/malformed-call/workaround retries; exhaustion is an error, not a successful partial answer. Auth/quota/permanent failures and cancellation still stop, even when an error message suggests trying again. Clean EOF without Messages `message_stop` or Chat Completions `finish_reason`/`[DONE]` is an interrupted response, not successful text or executable tool output. Body timeouts report that either a request deadline or connection timeout fired, rather than assuming a total deadline was configured. Reasoning-only/text-only Messages `max_tokens` and Chat Completions `length` responses use the existing three-continuation truncation budget. Transport recovery does not change effort, timeouts, or provider automatically; billing for unfinalized failed streams can remain unknown.

For OpenAI and ChatGPT Responses, a successful final message fills missing streamed text or restores the correct order of interleaved parts. Incomplete responses do not supply replacement text. The TUI, final machine output, and saved history use the corrected answer; plain stdout cannot retract a preview already printed.

Large ChatGPT requests are compressed automatically with gzip, without changing their JSON or compacting history. Live synthetic tests reproduced the reported upstream-connection 503 exactly above a 1 MiB wire-body boundary, independently of token count or session/cache identity; restarting with the same history therefore does not help. Foreground and summary JSON over 1 MiB now use gzip. If the compressed body still exceeds 1 MiB, Dext stops locally without sending/retrying it and recommends `/compact` or fewer/smaller images. This transport limit is separate from the model context window and the general 100-image/20 MiB admission budget. Small ChatGPT requests and other provider contracts remain unchanged. Ordinary upstream outages can still produce 503s; the synthetic reproduction does not establish that every past 503 had this cause.

For official Anthropic subscription OAuth only, Dext uses Bearer authentication and the pinned Claude Code-compatible billing/system blocks, checksum, beta headers, request/session identifiers, and optional installation/account identity metadata. Identity is read in memory from `${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json` only when it is a bounded regular non-symlink file with the expected validated fields; Dext does not copy or persist those identifiers. Subscription shaping is enabled only for an OAuth credential on the built-in `anthropic` profile at `https://api.anthropic.com`; `ANTHROPIC_API_KEY`, GLM, Kimi, and custom Anthropic-compatible profiles retain their existing request forms. OAuth exchange and refresh use bounded, no-redirect HTTP requests and bounded JSON responses. Long-running sessions re-check OAuth expiry before each user turn; refresh-token rotation is persisted without replacing a newer concurrently stored credential. The local callback page reports success only after token exchange and credential storage complete, sends no credential data, and uses no-store/CSP response headers.

The bundled Kimi provider also accepts `KIMI_API_KEY`, using a key created at `https://www.kimi.com/code/console`. Kimi coding-plan API keys are separate from the independently billed Moonshot Open Platform and its `MOONSHOT_API_KEY`; Dext does not substitute one for the other. Custom Kimi-compatible catalog profiles remain API-key based and must use an ID other than the reserved built-in IDs `kimi`, `kimi-code`, `kimi-coding`, and `kimi-membership`. If an older catalog already uses one of those IDs, rename that custom profile before upgrading; Dext rejects the collision rather than silently converting it.

An API-key value in `~/.dext/auth.json` may intentionally use `ENV_VAR_NAME` to resolve from the process environment (an unset or blank uppercase reference containing `_` is not sent as a key) or `!command` to resolve from command stdout. The command form runs through `bash -lc`; treat write access to `auth.json` as code-execution authority and use command references only when explicitly intended.

Import credentials from an external auth file (`~/.dext/external-auth.json` or `DEXT_EXTERNAL_AUTH_FILE`):

```bash
dext auth login chatgpt import
```

The external auth file is a JSON object mapping provider identifiers to credential objects. Dext tries candidate keys for each provider and imports the first match.

Switch providers/models:

```bash
dext auth provider local
dext auth models all
```

Inside the interactive session, the matching slash commands are:

```text
/providers
/provider chatgpt
/models all
/login chatgpt
/logout chatgpt
/model Qwen3.8
```

Credentials are stored in Dext state, not in the repository. Do not commit project `.env`, `.dext/`, exported sessions, or auth stores. Dext never auto-loads a project `.env` or searches parent directories; optional Dext dotenv settings belong in the user-owned `~/.dext/.env` (or `$DEXT_HOME/.env`).

### Provider catalog metadata

`~/.dext/providers.json` is normalized in memory to catalog v4 while accepting v1–v3 files; loading does not rewrite the file, and an explicit save writes v4. The v2-to-v3 migration refreshes exact retired generated Anthropic prices. The v3-to-v4 migration refreshes retired DeepSeek selections and exact generated limits/prices/reasoning metadata while preserving nonmatching user overrides; current-version explicit overrides remain intact. A provider may set `request_contract` to `anthropic-messages`, `openai-chat-completions`, `openai-responses`, `chatgpt-responses`, or `acp-stdio`; this controls request and response routing independently of the provider id. Optional `model_aliases`, `model_defaults`, and per-model `model_specs` supply canonical ids, context/output limits, effort levels, reasoning modes, capabilities (`tools`, `reasoning`, `image_input`, and `prompt_cache`), and pricing. Explicit per-model metadata takes precedence; a selected effort uses an exact advertised level when available and otherwise clamps to the nearest supported level. Responses main turns and summaries both use the selected model's resolved levels; Off sends `none` only when advertised, otherwise the reasoning object is omitted. Context hints embedded in model names (such as `-128k` or `[1m]`) take precedence over provider-wide context defaults. Built-in metadata only fills omitted values. Legacy `context_window`, `model_context_windows`, and `model_effort_levels` fields remain accepted. Stored per-model legacy maps fill missing stored modern fields before built-in metadata is merged, across every built-in provider; explicit modern fields win. Model aliases normalize before merging metadata, alias fields fill omissions, and exact canonical keys deterministically win collisions. Chat Completions also sends `none` at Off only when declared, omits effort when reasoning capability is false, and never falls through to an unadvertised legacy level after resolving explicit model levels. Required-thinking Sonnet/Kimi/GLM main turns and summaries still enable thinking, but clamp effort to the model's declared levels; official Kimi retains its low/high/max fallback when effort metadata is absent. `DEXT_PROMPT_CACHE=on|off` overrides catalog prompt-cache capabilities for Anthropic-style requests; auto mode uses catalog metadata.

The built-in Antigravity (`agy`, aliases `antigravity`, `agy-acp`, `acp`) provider uses the `acp-stdio` contract to drive `agy acp --stdio` inside an isolated `0o700` temporary working directory while exposing Dext's native tools over an authenticated loopback `127.0.0.1` HTTP MCP server (per-session 256-bit Bearer token + loopback `Host` validation). Calls are confined to the active ACP prompt and capped at 128 tool batches per prompt, and Dext does not pass its provider credential environment to `agy`. The working directory isolates project discovery, not OS permissions: only use a trusted `agy` binary. All built-in `agy` tool permission requests are denied; only advertised Dext MCP tools execute through Dext's native `execute_tool_round` (retaining previews, approvals, Git checkpoints, sandbox profiles, privacy redaction, and `read_image`). Models default to `gemini-4-neon` (1M context, 65,536 max output) alongside `gemini-4-carbon`, `gemini-4-hydrogen`, `gemini-pro-orchestrator-neon`, `gemini-pro-orchestrator`, `gemini-pro-orchestrator-argon`, and Antigravity-hosted Claude (`/model agy/claude-opus-5-5`, `/model agy/claude-sonnet-5-5`; aliases `neon`, `carbon`, `hydrogen`, `agy-claude-opus-5-5`, `agy-claude-sonnet-5-5`). Incremental dollar cost is tracked as `$0.00`, and compaction runs through `SummaryTransport::Acp`. Set `DEXT_AGY_PATH` to override `agy` binary discovery.

The built-in GLM catalog includes `glm-5.3-flash` and the Coding Plan spelling `glm-5.3-flash[1m]`. Both declare a 1,000,000-token context window, a 131,072-token output limit, model-specific multimodal capability metadata, stable list pricing, and `low`/`high`/`max` reasoning metadata. Vision-capable models expose the explicit `read_image(path)` tool described below; text-only models receive a local capability error rather than a malformed multimodal request. They remain on Dext's ZAI Anthropic-compatible route and always send enabled thinking: Dext Off/Minimal/Low map to `low`, Medium/High to `high`, and XHigh/Max to `max`. Compaction summaries use enabled low-effort thinking because this model rejects thinking-disabled requests. The GLM 5.2 variants retain their existing 1M context metadata and remain the default.

The GLM catalog also includes `glm-5.3`, `glm-5.3-flashx`, and `glm-5.3-flashx-legal`, each with a `[1m]` spelling, 1M context, 131,072 output tokens, and always-enabled low/high/max thinking for main turns and compaction summaries. FlashX supports image input; GLM-5.3 and FlashX-Legal remain text-only. Standard input/cache-read/output rates per million tokens are $1.40/$0.26/$4.40 for GLM-5.3 and $0.37/$0.075/$1.25 for FlashX and FlashX-Legal; cache storage is currently free. Sources: [GLM-5.3](https://docs.z.ai/guides/llm/glm-5.3), [Flash/FlashX](https://docs.z.ai/guides/vlm/glm-5.3-flash), and [pricing](https://docs.z.ai/guides/overview/pricing), checked November 2, 2026. Listing is not proof of Coding Plan entitlement for every variant; endpoint and credentials remain unchanged.

GPT-6.2 Astra (`gpt-6.2-astra`, or `gpt62astra`) and Sol (`gpt-6.2-sol`, or `gpt62sol`) are listed on both OpenAI Platform and ChatGPT/Codex. Sol is the new built-in Codex default. Codex uses the documented default context of 500K for Sol and 272K for Astra; the Platform models declare 1.05M total context and 128K maximum output, with a provider-enforced 922K input limit. They support images, tools, and low through max effort (including xhigh), but reject `none`. Tool turns use Responses; Off omits the effort rather than disabling thinking. On Platform Responses, stable system text is the first developer message, so it precedes the conversation and can be cached. Codex's retired `gpt-5.4` and `gpt-5.4-mini` selections resolve to `gpt-6-sol` and `gpt-6-luna`; these aliases do not change the Platform route. Standard input/cache-read/30-minute cache-write/output prices per MTok: Astra $8/$0.40/$10/$40 and Sol $2/$0.10/$2.50/$10, with the existing long-context tier. See [OpenAI models](https://developers.openai.com/api/docs/models) and [Codex models](https://developers.openai.com/codex/models).

GPT-6.1 Sol is available as `gpt-6.1-sol` (alias `gpt61sol`) on both providers: `/model openai/gpt-6.1-sol` selects Platform API authentication; `/model chatgpt/gpt-6.1-sol` retains ChatGPT authentication and uses the documented 500K Codex context default. The model supports text/image input, 1,050,000 context tokens, 922,000 maximum input tokens, and 128,000 output tokens. Dext retains its existing compaction budgeting; the separate input ceiling is provider-enforced. Supported efforts are low/medium/high/xhigh/max; Minimal maps to low and Off omits reasoning, leaving the provider default active rather than disabling it. Tool calling requires Responses: custom Chat Completions routes reject tool-bearing requests instead of sending unsupported tools or `none` effort. Main and summary requests omit GPT-5.6 reasoning mode. Standard input/cached-input/cache-write/output prices are $2/$0.10/$2.50/$10 per million tokens, with the documented >272K long-context multipliers. Fast/regional/batch/flex pricing is not automatically inferred. Sources checked September 30, 2026: [OpenAI model reference](https://developers.openai.com/api/docs/models/gpt-6.1-sol) and [Codex models](https://developers.openai.com/codex/models).

GPT-6.1 Terra is available as `gpt-6.1-terra` (alias `gpt61terra`) in both catalogs: `/model openai/gpt-6.1-terra` uses Platform API authentication and `/model chatgpt/gpt-6.1-terra` retains ChatGPT authentication. Like Sol it supports text/image input, 1,050,000 context tokens, a provider-enforced 922,000-token input ceiling, and 128,000 output tokens. Terra supports none/low/medium/high/xhigh/max effort (Minimal maps to low; Off sends none), requires Responses for tool calling, and never sends GPT-5.6 reasoning mode. Standard input/cached-input/cache-write/output rates are $1/$0.05/$1.25/$5 per million tokens, with the same >272K long-context multipliers. The [official model list](https://developers.openai.com/api/docs/models) and [Terra reference](https://developers.openai.com/api/docs/models/gpt-6.1-terra) checked November 2, 2026 list Sol and Terra as the only GPT-6.1 models; no speculative Astra/Luna 6.1 ids are added. Account entitlement is provider-enforced.

The built-in ChatGPT and OpenAI API catalogs include `gpt-6-astra`, `gpt-6-sol`, and `gpt-6-luna` alongside `gpt-5.6-sol`, `gpt-5.6-terra`, and `gpt-5.6-luna`; OpenAI also retains the official unsuffixed `gpt-5.6` Sol id, while ChatGPT normalizes it to `gpt-5.6-sol`. GPT-6 shorthands are `gpt6astra`, `gpt6sol`, and `gpt6luna`; GPT-5.6 shorthands remain `gpt56`/`gpt56sol`, `gpt56terra`, and `gpt56luna`. These GPT-6 and GPT-5.6 variants declare a 1,050,000-token context window and 128,000-token output metadata.

On the official API-key `openai` provider at `api.openai.com`, the listed GPT-6.2, GPT-6.1, GPT-6 and GPT-5.6 ids use `/v1/responses`; unknown suffixes do not silently inherit that route. GPT-6 Sol and Luna advertise `none`, `low`, `medium`, `high`, `xhigh`, and native `max` effort; Astra advertises `low` through `max`, so Dext Off omits its reasoning object rather than sending an unsupported `none`. If a custom endpoint keeps Sol or Luna on Chat Completions, tool-bearing requests force `reasoning_effort:none` as required by the model contract; tool-free requests retain the selected supported effort and use `max_completion_tokens`. GPT-5.6 keeps its existing `none` through `max` effort and independent Standard/Pro execution mode. Normal requests and compaction summaries use the selected model's resolved effort metadata and `max_output_tokens`; only GPT-5.6 sends `reasoning.mode`. Function tools use the flat Responses shape with `strict:false`, and tool-bearing stateless requests on the official OpenAI route request opaque `reasoning.encrypted_content` even at Off so Dext can replay it within the current tool turn. Custom Responses routes do not inherit that include flag. GPT-6 fallback efforts remain valid without custom per-model metadata, and GPT-6.1 Sol/Terra's Chat Completions tool guard is case-insensitive. Content-filter terminals discard visible output, function calls, and opaque reasoning state instead of replaying it. `DEXT_COMPACT_MODEL` is normalized through the active provider; its request contract, reasoning capability, effort levels, mode, and usage pricing are based on the resolved summary model rather than the main conversation model.

The OAuth-backed `chatgpt` provider remains on the Codex Responses contract. Catalog metadata advertises the documented GPT-6 efforts, including native `max`; GPT-5.6 retains `none`, `low`, `medium`, `high`, and `xhigh`, with Dext `max` mapping to `xhigh`. Dext does not send the Platform-only GPT-5.6 `reasoning.mode` or any `max_output_tokens` field to that backend. A selected reasoning mode remains visible but inactive after switching to ChatGPT, GPT-6, a non-GPT-5.6 model, a custom endpoint, or any other provider.

Built-in GPT-6 input/cached-input/output prices per million tokens are Astra `$10/$1/$50`, Sol `$2/$0.20/$10`, and Luna `$0.10/$0.01/$0.50`; GPT-5.6 remains Sol `$5/$0.50/$30`, Terra `$2.50/$0.25/$15`, and Luna `$1/$0.10/$6`. Cache-write metadata uses 1.25× input. Above 272,000 input tokens, Dext applies the documented 2× input/cache and 1.5× output tier unless explicit pricing overrides are set.

The built-in Anthropic catalog includes Opus 5.5 and enables adaptive thinking for Sonnet 4.6, Sonnet 5, Opus 4.6/4.7/4.8, Opus 5/5.5, Fable 5.1, and Fable 5. These requests carry the selected output effort and omit `thinking.display`, allowing the provider stream to include thinking deltas. Exact family matching keeps similarly prefixed future model ids on their own metadata instead of inheriting Opus 5.5/Fable 5.1 behavior. Opus 5.5 and Fable 5.1 always use adaptive thinking—even when Dext effort is Off, which maps to provider `low`—and support `low`, `medium`, `high`, `xhigh`, and `max`. Sonnet 5, Opus 5.5, and Fable 5.1 declare 1,000,000-token context windows and 128,000-token output limits; Opus 5 and Fable 5 retain their 1M context metadata. Built-in Opus 5.5 input/cache-read/output prices are `$4/$0.20/$20` per million tokens; Fable 5.1 uses `$10/$0.25/$50`, while Fable 5 retains `$10/$1/$50`. The official Claude Pro/Max OAuth compatibility path now identifies as Claude Code 2.1.280, satisfying Anthropic's minimum-client check for Opus 5.5. An active-turn runtime provider/model switch adds a fresh continuation boundary before the replacement request, so current-turn Anthropic signatures or Responses encrypted reasoning remain behind that boundary and are not replayed to a different model. V7 reasoning-bearing sessions bind provider, contract, endpoint, exact model id, and auth mode; changed-route resume is fenced while same-route resume preserves a valid tool loop, and legacy unbound reasoning fails closed behind a boundary. Anthropic-compatible streams may emit empty or whitespace-only `input_json_delta` fragments for a tool call whose start event already carries `{}`; Dext preserves that empty object, allowing no-argument tools to execute and required-argument tools to return their normal validation error, while a later nonempty fragment still replaces the placeholder and remains subject to strict object, size, completion, and malformed-JSON checks. Displayable Anthropic thinking text shares the uniform 4 MiB reasoning bound. In verbose TUI mode, newline-terminated thinking is sealed provisionally into native scrollback with transactional discard/retry handling; `stream-json` emits thinking events, and console text/final JSON omit thinking content.

[Claude Fable 5.2](https://platform.claude.com/docs/en/models/fable-5-2/overview) adds 1M context, 128K output, image input, tool calls, and all five adaptive efforts. Off and compaction summaries use low because adaptive thinking cannot be disabled. Standard input/cache-read/5-minute cache-write/output prices are $8/$0.20/$10/$40 per MTok. Anthropic documents 30-day data retention unless authorized otherwise; the catalog does not establish subscription entitlement.

Sonnet 5.5 (`claude-sonnet-5-5`) and Haiku 5.5 (`claude-haiku-5-5`) are also included, verified against the official Models API on November 2, 2026: both support images, 1M context, 128K output, and low/medium/high/xhigh/max effort. Sonnet 5.5 always uses adaptive thinking (Off maps to low); Haiku 5.5 defaults to adaptive thinking when the field is omitted, so Off and thinking-free compaction summaries explicitly send `thinking.type:disabled` plus `output_config.effort:low` (or a declared medium/high level when low is unavailable); profiles allowing no disabled-compatible effort fail locally rather than sending an invalid request. Disabled requests omit prior thinking blocks without changing saved history. Sonnet input/cache-read/cache-write/output rates are $2/$0.10/$2.50/$10 per MTok; Haiku rates are $0.10/$0.01/$0.125/$0.50 up to 100,000 total input tokens and 5× those rates above that threshold. All input buckets, including cache reads and writes, count toward Haiku's per-request threshold. Nonmatching explicit catalog prices and environment overrides are preserved. Foreground requests and blocking/background summary attempts use the same Haiku tier; accumulated priced session costs are preserved rather than applying a per-request tier to session totals or repricing them after model switches. Source: [Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing).

The built-in Kimi Code catalog uses Anthropic Messages semantics at `https://api.kimi.com/coding`, retains K3 as its default, and includes `k3.1-pro`, `k3.1-pro-highspeed`, and `k3-256k`. K3.1 Pro/Highspeed and the current `kimi-for-coding` alias declare 1,048,576 context tokens; `k3-256k` declares 262,144. These models and K3 use 131,072-token output metadata, adaptive low/high/max effort, and empty-signature thinking replay scoped to the official Kimi Code route. Off/Minimal/Low map to low, Medium/High/XHigh to high, and Max to max; compaction summaries use low adaptive thinking. Existing explicit catalog metadata still takes precedence. The Platform spellings `kimi-k3.1-pro` and `kimi-k3.1-pro-highspeed` normalize to the corresponding Code ids, without changing endpoint or credentials. Dollar cost remains zero incremental because access uses the coding plan, but Highspeed consumes 2× plan usage. `KIMI_API_KEY` remains distinct from separately billed `MOONSHOT_API_KEY`. Sources: [K3.1 Pro guide](https://platform.kimi.ai/docs/guide/kimi-k3-1-pro-quickstart), [model list](https://platform.kimi.ai/docs/models), and the authenticated Code `/v1/models` response checked November 2, 2026. Live Code inference was blocked by a subscription-access HTTP 403; model listing and local request tests do not establish live inference or image acceptance.

### DeepSeek

The built-in DeepSeek provider defaults to `deepseek-flash` (DeepSeek-V4.1-Flash) and also offers `deepseek-v4-pro` (DeepSeek-V4-Pro-0813). Both declare 1,000,000 context tokens and a 393,216-token output ceiling. Flash supports images; Pro does not. Authentication remains `DEEPSEEK_API_KEY` or `dext auth login deepseek`.

```text
/model deepseek/deepseek-flash
/effort max
```

One-shot: `DEXT_PROVIDER=deepseek DEXT_MODEL=deepseek-flash dext --effort max "Read README.md and summarize it"`. Use `deepseek-v4-pro` for Pro. Retired `deepseek-chat` and `deepseek-reasoner` selections migrate to Flash and Pro respectively; retired V4 Flash aliases migrate to `deepseek-flash`, including resumed model selections. Custom alias targets and case-varied retired metadata normalize too. Alias metadata fills omissions; exact canonical keys win conflicting metadata deterministically. Explicit legacy per-model context/effort maps remain effective unless modern `model_specs` overrides the same field. Current names are used on the wire. Oversized output overrides are clamped to 393,216; `DEXT_MAX_OUTPUT_TOKENS` may select a smaller cap.

Thinking is explicitly enabled unless effort is Off. Minimal/Low map to `low`, Medium/High/XHigh to `high`, and Max to native `max`, then clamps to explicitly declared model effort levels when provided; Off sends `thinking.type:disabled`. Dext captures bounded streamed `reasoning_content`, stores it in route-bound v7 sessions, and replays it from all retained same-route turns when tools are present, including assistant answers without tools. Tool-free requests omit replay. Reasoning contributes to compaction pressure, and route changes plus compaction fence prior-route reasoning. Tool-free summary requests disable thinking for a bounded digest, not as a foreground API-error workaround. DeepSeek vendor fields require the built-in identity or exact parsed `api.deepseek.com` host on Chat Completions; other cloud endpoints remain unchanged. DeepSeek identity takes precedence over loopback detection, preventing llama.cpp-only templates, grammar, zero-cost pricing, and context probes on local test gateways.

Intermediate streamed `usage:null` is a valid placeholder and never clears known usage. Final counts may accompany DeepSeek's terminal choice or arrive in a separate OpenAI-compatible usage-only chunk. Non-null non-object usage remains a protocol error.

Peak input/output/cache-hit estimates per million tokens are Flash `$0.30/$1.20/$0.006` and Pro `$1.32/$3.96/$0.044`; off-peak rates are half. Dext uses conservative peak estimates rather than infer holiday-dependent billing periods, while provider-reported cost and explicit price overrides retain existing precedence. Sources checked October 6, 2026: [models/pricing](https://api-docs.deepseek.com/quick_start/pricing), [Chat Completions](https://api-docs.deepseek.com/api/create-chat-completion), and [thinking/tool replay](https://api-docs.deepseek.com/guides/thinking_mode). These supersede the older model/pricing snapshot in the community integration checklist. Deterministic request/stream and multi-turn tool regressions are not a live-provider certification.

## Image understanding

`read_image(path)` is the only path from an uploaded workspace image to a provider request; merely mentioning a path does not transmit pixels. It accepts signature-verified, non-animated PNG, JPEG, and WebP files inside the active workspace. Inputs are capped at 20 MiB and 40 million decoded pixels; the decoder has an allocation limit, EXIF orientation is applied, transparency is composited onto neutral light gray before resizing so hidden transparent RGB cannot bleed into visible pixels, the longest side is reduced to 1568 px, and the result is metadata-free adaptive JPEG capped at 1.5 MiB. Up to 100 images can succeed in one user turn, subject to a 20 MiB aggregate budget for sanitized JPEG bytes (about 26.7 MiB after base64, excluding text/tool JSON). Count and byte budgets are shared across sequential and batched calls, reset at the next user turn, and charge only admitted successes. Image approval, digest capture, and the approved pre-tool hook run at each sequential dispatch after checking remaining capacity, rather than prompting for the entire batch first; exhausted budgets or interruption stop later image prompts. The sanitized size is known only after decoding, so a byte-overflow attempt may still require approval; it does not prevent a later smaller image from fitting. An over-budget call returns a local error without adding an image reference; smaller images/crops or another turn remain available. Each provider request independently rechecks both budgets before base64 encoding; rejected references become explicit text placeholders. Provider/model context and request limits still apply and can be lower; these are Dext safety ceilings, not a compatibility guarantee.

Compressed pixels are decoded and re-encoded in a one-shot child of the running Dext binary, not in the agent process. Only bounded source bytes cross stdin; the worker receives no image path or inherited credentials and bypasses dotenv, provider state, crash artifacts, and the async runtime. Workers are serialized per agent process, with a cancellable 15-second slot-wait limit, 10 CPU seconds, and a separate 15-second parent-enforced execution deadline. Interruption is checked during approval digest reads, tool source reads, slot waits, worker execution, and provider-request image rebuilding; approval reads run on a blocking task and live-image request construction yields the production multi-threaded executor through `block_in_place` so interrupt handling stays schedulable; cleanup kills/reaps the worker before pipe threads are joined. Parent output checks validate the encoder's metadata-free baseline JPEG framing and match its dimensions to the worker header without decoding pixels. Linux launches `/proc/self/exe`, so an already-running agent can still launch its original worker after binary replacement. Linux enforces a 768 MiB address-space ceiling; Windows uses a 768 MiB process-memory Job Object limit; macOS checks resident memory against 768 MiB every 5 ms (a sampled bound, not a hard allocation ceiling). Missing process-info samples allow at most a 50 ms worker-exit/reap window; persistent inspection failure still refuses the image, and a measured limit breach fails immediately. Stricter inherited Unix limits remain in force. Worker crashes, limit failures, malformed output, and oversized output fail closed without sending original bytes; process-tree cleanup closes inherited pipes. This is resource/crash isolation, not a separate filesystem or network security sandbox. Canonical path checks and digest fences are not descriptor-relative containment against a hostile local process concurrently replacing ancestor directories; that filesystem-race risk remains open.

Image pixels are a sensitive disclosure that textual privacy redaction cannot scrub. Under `ask`, `auto-read`, and `auto-write`, each call prompts unless `/allow read_image` explicitly grants it. `never` denies, `always` approves, and a headless frontend without a permission reply fails closed. The read-only sandbox permits an approved call because no file is mutated. Text-only models fail locally with OCR/conversion guidance.

Session JSONL stores only canonical workspace path, sanitized media type and dimensions, and source SHA-256. Dext binds the resolved source path before the permission reply and rechecks it after approval and before decoding, including when another file has identical bytes. Privacy path checks run again at sequential dispatch. Dext captures the source digest after approval, rechecks it before local decoding, and rechecks it plus sanitized dimensions/media type immediately before current-turn serialization. Wide inputs are rotated for the separable resize pass and rotated back, preventing extreme aspect ratios from allocating a full-width float intermediate. Anthropic's explicit conversation cache breakpoint stays strictly before the first live image, including when later text or tool results follow it; provider-side implicit caching/retention is not controlled by Dext. Approval is bound in memory to the current user-turn epoch and exact workspace, provider, endpoint, wire contract, and model; the epoch advances before authentication refresh or any other fallible turn setup, so even an early failed new turn invalidates prior image grants. V6 restore rejects malformed reference metadata, and pre-v6 sessions cannot carry image-reference blocks. Anthropic Messages receives a base64 image source, OpenAI Chat Completions receives a user `image_url` data URL, and OpenAI/ChatGPT Responses receives a user `input_image`. Restored or older-turn references become textual placeholders; another visible `read_image` call is required to disclose pixels again.

Custom gateways are supported only to the extent that their selected contract implements those exact image shapes and their model supports vision. `capabilities.image_input=true` is a capability declaration, not a compatibility probe or certification. Unknown models default to non-vision unless profile metadata declares otherwise. Before enabling a custom route, test it with a non-sensitive fixture and verify its response; Dext does not automatically probe an endpoint by uploading an image or switch image contracts after a rejection. Contract tests cover complete bodies for all four routes, and a real-binary/local-mock-gateway test covers approval, worker sanitization, and the subsequent Chat Completions request. These are not evidence of live third-party gateway compatibility.

Expanded-budget Linux release tests cover 100/101 admission through the real agent and worker across two mock-gateway batches, checking sanitized JPEG dimensions/order, byte bounds, and a local limit error without pixels for the 101st call. A bounded live `chatgpt/gpt-6.1-sol` smoke on October 11, 2026 completed 12 distinct non-sensitive image calls and correctly identified all 12 fixture colors in order. This establishes that tested route's 12-image behavior, not 100-image acceptance, byte-ceiling acceptance, or cross-provider/native-platform compatibility.

## Local Qwen / llama.cpp

Dext includes a `local` provider for an OpenAI-compatible llama.cpp server at `http://127.0.0.1:8080`. Local behavior is selected by the built-in `local` provider identity or an OpenAI-compatible endpoint whose parsed URL host is `localhost` or a loopback IP; URL path/query substrings do not classify a cloud endpoint as local. Local providers use frugal context by default unless you explicitly select `standard`. On startup and provider/model switches, Dext probes llama.cpp (`/props`, `/slots`, then model endpoints) and uses the live runtime context window for whichever model alias the server exposes. You can select any local alias; no model-specific context value is built into the local provider. For reasoning-capable local profiles, Dext also consumes streamed `choices[].delta.reasoning_content` as thinking up to the 4 MiB aggregate stream bound, stores it in the session, replays only current-turn reasoning to llama.cpp across tool-result rounds, and counts that active replay toward context-pressure compaction while excluding prior-turn thinking. In verbose TUI mode, newline-terminated local reasoning is sealed provisionally into native scrollback and rolled back if the stream is discarded; `stream-json` exposes the existing thinking events, while plain console and final JSON omit them. Local requests explicitly send `chat_template_kwargs.enable_thinking`; `/effort off` disables template thinking, while every non-Off effort enables it and continues to use any declared `reasoning_effort` level. These local-only fields are not added to cloud Chat Completions requests. Start one server first, then select its alias:

```bash
dext auth provider local
# or inside Dext; the built-in alias keeps the exact llama.cpp server id on the wire:
# built-in shorthand for the configured qwen3.8-27b-ud-q5_k_xl server id:
/model Qwen3.8
# explicit provider form: /model local/Qwen3.8
/effort off
```

Example local GGUF launch commands:

```bash
cd /path/to/llama.cpp
# Qwen3.6
./build/bin/llama-server \
  -m /path/to/models/Qwen3.6-35B-A3B-UD-Q5_K_M.gguf \
  --alias qwen3.6-35b-a3b-mtp-ud-q5_k_m -ngl 99 -c 131072 -t 24 \
  --flash-attn on --spec-type draft-mtp --spec-draft-n-max 2 \
  --host 127.0.0.1 --port 8080
```

Use `--frugal --effort off` or `/context frugal` plus `/effort off` for the lowest local token/compute pressure. To preserve local reasoning across llama.cpp tool rounds, start a build/template that supports reasoning preservation (for current llama.cpp, `--reasoning-preserve`). Dext stores the returned reasoning but omits it from compaction transcripts and later fresh-user-turn requests.

## Background compaction (per session)

Background compaction is enabled by default and overlaps one speculative summary with foreground model/tool work. Its preference is saved per session; existing transcripts without a preference use the startup default. The soft trigger is 80% of the existing active blocking threshold; that threshold is unchanged. A bounded, pair-closed prefix is snapshotted at a safe boundary, while later tool results and steering keep appending. A separate summary worker owns its parser, retries, cancellation and immutable provider/auth/pricing request; it never clones or concurrently mutates the Agent.

Use `/compact background off` to use regular compaction only, `/compact background on` to re-enable speculation, and `/compact background status` to inspect the preference and any budget/hook suspension. Change it between foreground turns; an idle background job does not prevent disabling. Turning it off cancels/reaps the worker, accounts known usage once, and saves the preference before reporting success; the cancelled candidate is never installed. A save failure reports an error and leaves speculation safely off when disabling or newly enabling. The preference survives resume and is copied to kept forks without copying a job. `--no-session` and unsaved forks keep it only in memory.

For startup, `dext --background-compact=off` or `--background-compact=on` explicitly overrides the saved preference and persists it in a durable session. Precedence is explicit CLI, saved `background_compact` Boolean, then `DEXT_BACKGROUND_COMPACT` startup default (unset means on; `0` means off). The environment does not override an existing saved session choice. `/compact` still runs manual blocking compaction; automatic regular compaction remains the fallback when speculation is disabled, stale, failed, suspended or insufficient. Hosts receive `ready.background_compact` and `background_compaction_setting {enabled}`; a graphical UI toggle requires host support for this new contract.

Application revalidates session/config/history epochs, prefix SHA-256 and tool pairing, requires a useful reduction, and splices onto the current tail. History is saved before publishing an application event. At headroom exhaustion the existing job gets a cancellable 10-second wait, followed by the normal blocking recovery if needed; an insufficient result cannot authorize an oversized foreground request. Speculation has a 60-second total deadline, four-attempt transient summary retry ceiling across provider contracts, 4 MiB prefix/request/response bounds and a 30-second cooldown. Rate-limited speculation is not retried; the same prefix is not repeatedly resubmitted. Configured budgets and `pre_request` hooks disable speculation rather than guessing spend reservations or bypassing a hook gate.

Persistent TUI and NDJSON loops apply completions while idle without requiring new input. Background status does not mark a user turn working or disable input. Esc/interrupt, manual compaction, session/route/privacy/context/threshold changes and exit cancel or invalidate the job. One-shot exit applies a ready candidate and settles unfinished speculation within 100 ms before aborting/reaping it. Jobs and credentials are never persisted or inherited by kept forks. Known summary usage is added once after worker termination, including discarded attempts; synchronous session switches save best-known old accounting before replacing identity/root or installing restored totals. Save failure blocks the switch and preserves a retry fence without double charging; current-file reload retains newly retired usage, rejected load preflight preserves the live job, and successful retirement clears prefix deduplication. Unfinished billing remains unknown. Missing provider usage and remote billing on cancellation are explicitly unknown, not claimed zero. A successful retry cannot erase uncertainty from an earlier unobserved attempt; usage decoded before terminal validation fails is still counted. TUI idle completion and shutdown checkpoint accumulated usage even when a summary is discarded or fails. Both blocking and background summaries, fallback warnings and failure details are privacy-redacted before installed history, events, observers and saving. Blocking compaction saves a pair-closed candidate before reporting success or invoking `post_compact`; save failure keeps the original history. `post_compact` runs only after application.

## Interactive workflow

Start Dext:

```bash
dext
```

Planning is conversational, not a mode. A request for a plan or an explicit hold-off (“review this for bugs, don’t change anything”) adds advisory guidance; merely mentioning review or analysis does not lock the turn. Requested read-only documentation research remains available under ordinary tool permissions. Direct implementation requests, including “review and configure”, proceed without a second conversational approval. Approvals such as “Sure go. Also review the process” remain approvals even with additional instructions, including when queued during work. Dext records agreed steps as todos and executes them. Advisory guidance does not impose an answer template or override clear user authorization; actual tool permissions and `/sandbox-profile read-only` remain the enforcement layers. Classification preserves multiline approval boundaries and ignores quoted command text. Global hold-offs (“go, but no changes yet”) override approvals without overriding scoped requests (“fix it but don’t change anything else”). Polite implementation requests (“Can you configure the model?”) work identically in normal input and queued steering; advice questions alone do not authorize edits.

Useful slash commands:

```text
/help                         show commands
/status                       runtime diagnostics
/tools                        list exposed/approval/auto-approved tools
/tools full                   expose specialized tools for this session
/allow <tool>                  auto-approve a native or active runtime tool
/allowed                       list native and active-runtime grants
/approval ask                 ask before privileged tools
/sandbox-profile read-only    prevent write operations
/context frugal               low-token context mode
/effort max                  select maximum model effort
/reasoning-mode pro          select GPT-5.6 Pro mode; active only on official OpenAI Responses
/compact status               inspect compaction threshold/history size
/preview simple              show direct file-tool mutation previews
/undo                        preview latest Dext Git checkpoint
/undo --apply                restore latest checkpointed worktree paths
/tokens                       approximate token-heavy messages
/save name                    save a named session
/export html session.html     export transcript
/sessions analyze             inspect latest session
/sessions brief               render a distilled continuation packet
/pack list                    list discovered packs
/pack run my-pack <task>      invoke a shelf pack in-session
/quit                         exit
```

## Terminal UI

The interactive interface uses an inline Ratatui viewport in the regular terminal buffer, preserving native scrollback. Enter submits; Shift+Enter or Alt+Enter inserts a newline; Ctrl+D quits; `?` opens the complete keymap when the input is empty. Input remains editable while a turn streams.

Dext pins the terminal stack and uses unmodified upstream Ratatui core and Crossterm backend at revision `7767679c138b383933fef4227e7fbf077b7cfeca`, containing the merged cursor-save and inline-resize fixes. There is no vendored dependency source; transcript reset/replay uses a Dext-owned backend adapter and public Ratatui APIs. See [`TUI.md`](TUI.md) for the behavior contract, source-pin tradeoff, regression coverage, and release migration procedure.

## One-shot and automation

```bash
dext "inspect this repo and list missing tests"
printf 'summarize stdin\n' | dext -p
dext --output json "return a short answer"
dext --output stream-json "run a small diagnostic"
DEXT_PROVIDER=openai DEXT_MODEL=gpt-5.6-terra dext --effort max --reasoning-mode pro "solve this"
dext --preview simple "make a small documented edit"
dext undo --list
dext pack create personal/my-pack
dext pack run my-pack "run its workflow"
```

Use `--no-session` for disposable runs that should not write project session/log state. Because no durable state or tool journal is written, side-effect crash recovery is unavailable in this mode:

```bash
dext --no-session "quick answer only"
```

Likewise, `--fork` resumes into an unsaved branch without a durable tool journal; export or save the branch explicitly if it must be retained.


## Packs

See [`PACKS.md`](PACKS.md) for the full packs and shelves reference.

Dext packs are regular source directories inside shelves. Discovery checks, in precedence order:

1. project `.dext/shelves/<shelf>/packs/<pack>`
2. `DEXT_SHELVES_DIR` entries (`<shelf>/packs/<pack>` or a shelf root containing `packs/<pack>`)
3. user `~/.dext/shelves/<shelf>/packs/<pack>`

Create a reusable user pack with `dext pack create <shelf>/<name>`, or add `--project` for an explicitly project-local pack. Dext creates a minimal `PACK.md`, refuses overwrite, and discovers the new pack through the same shelf path immediately. Dext ships no pack content; shelf repositories are owned, reviewed, versioned, and distributed separately.

Direct `packs/`, `.dext/packs`, `~/.dext/packs`, `DEXT_PACKS_DIR`, and `DEXT_PACK_<NAME>_DIR` locations are not discovery roots. The latter per-pack environment names are still exported after selection so a pack can locate its own helpers.

This is the stable extension contract: packs act as modular battery packs without expanding Dext's provider-visible tool list. Optional `shelf.json` manifests are loaded into `ShelfRegistry`, resolved by scope precedence, shown by `dext shelves` / `/shelves`, and summarized to the model as typed ability metadata rather than executable provider tools.

Inspect typed shelf manifests:

```bash
dext shelves
```

Inside a session:

```text
/shelves
```

Use:

```bash
dext pack create personal/my-pack
dext pack inspect my-pack
dext pack run my-pack "run its workflow"
```

Inside a session:

```text
/pack create personal/my-pack
/pack inspect my-pack
/pack run my-pack run its workflow
```

Conversational invocation also works when the message clearly asks to run or use a known pack, for example: `run my-pack on this task`. Conversational project-pack activation and project `shelf.json` metadata require one first-use confirmation for the active repository. Explicit `/pack` or `dext pack` invocation confirms only the selected project workflow; unrelated project shelf metadata remains unapproved. Choosing `Always` stores a bounded owner-private, single-link project-scoped approval marker on Unix; unsafe/permissive markers are ignored, and `/project-extensions reset` refuses unsafe marker shapes while removing a safe marker or clearing a session denial. Before approval, project metadata is omitted and cannot shadow a same-named user or run-shelf pack. Dext accepts `PACK.md` and `shelf.json` only as regular non-symlink files no larger than 1 MiB; the selected workflow is then capped to 32 KiB for model context.

A running pack stays active for the current session. Dext passes `DEXT_PACK_DIR` and `DEXT_PACK_<NAME>_DIR` to subsequent `bash` tool commands and pack hook processes, so workflows can invoke their own helpers. A pack from a user or `DEXT_SHELVES_DIR` shelf may declare exact names in the inline `credential-env` front-matter list; matching inherited values are available only to a simple direct invocation of that active pack's own native `bin/` helper. On Windows, only `.exe`/`.com` helpers qualify for this direct credential path; script helpers run through Bash with declared credentials removed. Project-local declarations are ignored and reported by `pack inspect`, so repository content cannot enable parent credential inheritance. Credential values are not exposed to hooks, arbitrary bash, pipelines/redirections, external tools, prompts, logs, or sessions, and provider-auth names remain excluded. A pack's `phooks.json`, when present, is added to the session hook set; changing the sandbox root clears active pack environment and hooks.

A reviewed pack may also declare `runtime.json` protocol version 1. Its regular, non-symlink, pack-contained native executable receives one bounded JSON request on stdin for each activation, dynamic tool call, or idle event and must return one bounded JSON response on stdout. Runtime activation has separate executable-code approval; `always` proceeds automatically, `never` disables it, and a prompt-level `Always` decision under another profile applies only to the exact canonical pack-directory/source identity, manifest digest, and executable digest. Dext rehashes executable bytes before every call. Changing approval or sandbox policy revokes the active runtime, dynamic grants/denials, and queued callbacks; while active, dynamic tools participate in `/allow`, `/revoke`, and `/allowed`. Activation, idle, and every declared tool use the selected sandbox profile consistently. Tools declared `write` or `danger` keep normal per-call approval, durable side-effect journal, and fail-closed Git checkpoint controls. Runtime helpers receive no inherited credentials. A present malformed timeout override fails closed; the configured timeout bounds stdin delivery and root execution, and output drain after process-tree cleanup has a separate one-second cap. Bounded state, continuation counts, and queued prompts persist in session headers. Resume preserves current-run approval and sandbox policy, discards saved grants, and preflights project trust, exact source/directory identity, manifest/hash/state accounting, and current executable approval before applying saved sandbox/model/session fields; a changed, missing, shadowed, denied, or malformed runtime cannot partially mutate the live agent. Interrupted delayed prompts are canceled and refunded. Responses may return tool content, state, steering, a delayed bounded continuation, and a Markdown view. Content/effects and surfaced lifecycle errors are privacy-redacted; opaque bounded state is not rewritten and must not contain secrets. See [PACKS.md](PACKS.md#optional-executable-runtime-protocol) for the supported schema subset and exact caps.

## Git checkpoints, undo, and mutation previews

When Dext is running inside a Git repository, approved write-risk tool calls can
create lightweight recovery checkpoints immediately before each sequential dispatch. This means a
later call in one tool round captures state produced by earlier calls. Direct
file mutations receive path-specific restore hints. Checkpoints use hidden refs
under `refs/dext/checkpoints/` and owner-private local manifests and sidecars
under `.dext/checkpoints/` on Unix. Storage containers must be real directories;
on Unix they must be current-user-owned, `.dext` must not be group/world-writable,
and managed checkpoint, sidecar, and blob directories are owner-private. Locked
Unix mutations may repair modes only on current-user-owned managed directories;
inspection does not repair them, restore rejects unsafe sidecar/blob containers,
and prune retains unsafe artifact directory trees with bounded warnings while unlinking only
an orphan top-level sidecar symlink without following it. Dext adds
`/.dext/` to the repository-local
Git exclude file and automatically retains at most 20 checkpoints for no longer
than seven days. They are intended for Dext write recovery, not as a replacement
for commits. Write-risk `bash`/`awk`/`csvkit` calls inventory up to 500 existing
untracked paths, preserve regular files up to 8 MiB each and 32 MiB total, and
preserve bounded UTF-8 symlink targets without following them. Non-UTF-8 names,
unsupported types, and path/type/size bounds are reported as explicit partial-recovery gaps.
Regular-file content is stored once in owner-private SHA-256-addressed blobs shared by retained
checkpoints; unchanged source paths reuse a session cache only while source and blob metadata
fingerprints remain stable, preview/restore rehash blobs before trusting them, and prune or failed
checkpoint creation removes valid unreferenced/new blobs. Malformed or unsafe blob entries and
sidecar directory trees remain untouched and produce bounded warnings without stopping other
retention cleanup; an orphan top-level sidecar symlink with a valid checkpoint ID is unlinked
without following it. Owner execute state is retained in metadata. Current manifests record exact
direct-sidecar membership; older manifests that lack that field fail conservatively before mutation
when a missing artifact is ambiguous rather than deleting current path content. A recognized retired
8/9-field pre-JSON row is skipped with a warning rather than failing the whole listing, so one stale
row cannot disable `/undo` or block write-risk tools. Recognition requires an intact header and valid
retired field grammar, and its recorded OID must match any live checkpoint ref; mismatches and other
corrupt or tampered rows fail closed. Normal retention writes the compacted manifest before deleting
expired or integrity-matched retired refs, so a later ref-cleanup failure leaves only harmless orphan
refs rather than a manifest naming an already-deleted recovery point. Untracked
preview entries with unsafe host-native targets are omitted; a malformed field fails its row rather
than degrading it. Runtime manifest reads are capped at 16 MiB. If path/type/size limits make
untracked recovery partial, Dext asks
separately before the command and caches approval for the current repository and
session; approval keeps tracked/staged recovery and the bounded untracked subset,
while denial blocks the command. Other checkpoint failures remain fail-closed. In
a Git repository without an initial commit, Dext also blocks writes that would
overwrite existing worktree/index state because there is no normal Git restore
base. Native writes to new, unstaged paths can still proceed. Session todos and
read-only HTTP requests skip Git checkpoints. A workspace with no `.git` marker remains a non-Git no-op unless ambient
`GIT_DIR`, `GIT_WORK_TREE`, or `GIT_COMMON_DIR` routing is set; routed-without-marker
and malformed-marker cases fail loudly because Dext-owned Git commands scrub those
variables. Never mirror-push `refs/dext/*`.

Dirty-state checkpoints use `git stash create`, which cannot snapshot an unmerged Git index. If an agent-started merge leaves conflicts, required-checkpoint tools (including edits, write-risk Bash, and commits) stop before execution. Resolve and stage the conflicted files in an external terminal/editor before resuming the agent; `dext checkpoint repair` repairs manifest metadata, not Git merge conflicts. Approval `always` does not bypass this recovery failure.

CLI undo commands:

```bash
dext undo --list
dext undo --preview [checkpoint-id]
dext undo --diff [checkpoint-id]
dext undo --apply [checkpoint-id]
dext undo --prune
dext undo --repair
# equivalent explicit recovery command:
dext checkpoint repair
```

Interactive undo commands:

```text
/undo --list
/undo                 # preview latest checkpoint
/undo --diff [id]      # expand the tracked patch without applying it
/undo --apply         # restore latest checkpointed worktree paths
/undo <id>
/undo <id> --apply
/undo --prune
/undo --repair
```

Preview shows a bounded diffstat and untracked-file recovery notes without restoring files or updating the Git index or checkpoint metadata. `--diff` also shows up to 16 KiB of redacted unified diff, limited to the checkpoint's restore paths when specified. It does not invoke external diff or text conversion, and withholds the patch if any changed path is sensitive or cannot be verified. Normal undo restores checkpointed worktree paths with literal Git pathspecs and does not move `HEAD`. Sidecar files and symlinks are revalidated and atomically replaced on supported platforms.

Checkpoint manifest/lock ownership, symlink, hardlink, and group/world-write defects remain fail-closed. Owner-owned files that are only group/world-readable are recoverable: startup and the pre-mutation checkpoint boundary normalize them to mode `0600` on Unix and report the repair. `dext checkpoint repair` or `/undo --repair` is checkpoint-free: it validates the storage path, quarantines an invalid manifest byte-for-byte as `manifest.txt.quarantine-<timestamp>-<nonce>`, creates a new empty private manifest, and leaves hidden refs intact until ordinary prune removes orphans. Doctor reports observed modes and whether mutating tools are blocked, with the repair command only for manifest validation failures; a manifest between the 256 KiB doctor inspection ceiling and 16 MiB runtime limit is reported as bounded-but-uninspected rather than corrupt.
Moving `HEAD` requires the CLI-only `dext undo --reset-head [checkpoint-id]`; it resets the index and tracked worktree as well. Use one undo action at a time: unknown arguments and conflicting flags are rejected before checkpoint access. Preview prints the exact checkpoint ID for follow-up, so applying that checkpoint cannot accidentally select a newer one.

Mutation previews are shown before permission prompts for `write_file`,
`edit_file`, and `multi_edit` when preview mode is enabled. These text tools
require UTF-8 and cap both the existing file and the resulting text at 16 MiB,
even when previews are disabled.

```bash
dext --preview off|simple|git
DEXT_MUTATION_PREVIEW=simple
```

Inside a session:

```text
/preview
/preview simple
/preview off
```

`git` is accepted as a preview mode but currently uses the same in-memory preview implementation as `simple`. The display is capped at 4 KiB, while added/removed counts cover the full proposed change. Final-newline and carriage-return differences are shown explicitly. Large changes use a bounded fallback without indexing every line.

## Context and cost controls

```bash
dext --frugal
dext --context-mode frugal
dext --tool-profile lean    # default schema verbosity
dext --toolset full
DEXT_TOOLSET=full dext
dext --budget '$2'
dext --budget 200000t
dext --budget '$2 + 200000t'  # stop at either dimension
```

Frugal mode uses lean schemas by default, keeps explicit toolset/schema selections, applies smaller context/result/raw-capture caps, and compacts context more aggressively. `/context` applies the selected mode immediately to subsequent native reads and tool-result shaping in both sequential and parallel tool rounds. Frugal mode also uses the stricter pseudo-tool-protocol sanitizer for assistant text: serialized or multiline tool-call-like payloads are replaced with a redaction marker in partial-stream recovery, transcript rendering, and the inspector while surrounding prose is retained. An explicit context selection remains pinned across provider switches and is persisted on session save/restore; without one, local providers select frugal and cloud providers select standard automatically. The retired `tiny` mode and `--tiny` alias are rejected rather than silently mapped to frugal. Standard mode also uses a compact invariant-driven built-in prompt: universal workflow and safety rules remain there, while tool-specific syntax lives in the default lean schemas instead of being repeated. Explicit `--toolset` and `--tool-profile` choices remain available in both context modes and are order-independent; a valid CLI context mode overrides `DEXT_CONTEXT_MODE`, while an invalid environment value still fails when no CLI override is supplied. The default toolset hides specialized tools (`jq`, `fzf`, `awk`, `git_log`, `csvkit`); set `DEXT_TOOLSET=full`, run `dext --toolset full`, or use `/tools full` when you need them. Non-JSON startup prints `[tools] toolset full` whenever that opt-in catalog is selected, including in frugal mode.

Budget caps accept the documented compact `t` suffix as well as `tok`, reject duplicate dollar or token dimensions in combined caps instead of silently keeping one value, and reject empty combined components. An invalid `DEXT_BUDGET_CAP` fails startup instead of silently disabling the guard.

Native `read_file` windows require positive integer offsets/limits, stop once they detect additional data beyond an explicit limit, and check cancellation between bounded input chunks, including within very long lines. `read_symbol` validates its line/context selectors, checks cancellation while loading, and rejects source files above 8 MiB; use `rg` plus focused `read_file` windows for larger files. For Rust, set `outline: true` instead of `symbol` or `line` to list qualified symbols with line ranges. The outline is bounded and reports partial syntax parses. Non-Rust files still accept heuristic symbol or line lookup. Python symbol lookup follows logical indentation across comment-only lines, bracketed expressions, and multiline strings.

`/usage`, `/status`, JSON output, and session headers report provider token usage after each completed model request. Anthropic-family responses use input/output/cache counters, OpenAI-compatible streaming requests ask for usage chunks, and local llama.cpp uses streamed `timings.cache_n/prompt_n/predicted_n` so cached-prefix reuse is counted separately from new prompt tokens. Dollar estimates use provider/model price tables or the `DEXT_*_USD_PER_MTOK` environment overrides listed below; local defaults to zero dollar cost.

## Permission and sandbox controls

```bash
dext --approval ask
dext --approval never
dext --approval auto-read
dext --approval auto-write
dext --trust       # explicit alias for the default `approval=always`
dext --no-trust    # explicitly select the `ask` profile
dext --sandbox-profile read-only
dext --sandbox-profile workspace-write
dext --sandbox-profile danger-full-access
# --sandbox accepts the same profile names, or a directory as the sandbox root
```

Dext starts with the `always` approval profile. Gated tools and host operations therefore proceed without a frontend prompt by default; select `ask`, `auto-read`, `auto-write`, or `never` when a task needs stricter approval behavior. Under prompting profiles, interactive frontends request confirmation while non-interactive and JSON runs deny calls that require a prompt instead of waiting for input. Startup policy precedence is the last CLI safety flag (`--trust`, `--no-trust`, `--approval`, or `--approval-profile`), then a valid `DEXT_APPROVAL`, then true `DEXT_TRUST`, then `always`. `DEXT_TRUST=1` remains an alias for `approval=always`; false values leave the default unchanged. An invalid approval environment value warns and selects `ask` unless a valid higher-precedence choice or true `DEXT_TRUST` supplies a policy. An invalid `DEXT_SANDBOX_PROFILE` fails normal startup rather than falling through to full access; a valid CLI sandbox override takes precedence. Resuming a session never restores its saved trust grants over the current-run policy. Destructive Git worktree/ref/stash changes, per-command config overrides, and unknown aliases/subcommands remain gated. Because repository configuration can execute pagers, filters, fsmonitor, diff/textconv drivers, hooks, or aliases, shell Git is Danger unless it uses explicit `git --no-pager` and matches a narrow helper-free metadata-inspection allowlist; commands such as `grep`, `diff-tree`, `ls-files`, `check-ignore`, and `check-attr` remain gated because they can invoke fsmonitor. Prefer Dext’s hardened native Git tools for review operations. Recognized dynamic/wrapper command paths and inline/stdin code—including shell input redirections and heredocs—through common versioned Python/PyPy/Perl/Node/Ruby/PHP launchers are Danger too. Dynamic command words include variable/command, glob, brace, tilde, and attached-redirection expansion forms. Actual shell curl/wget/HTTPie/XH requests are gated because startup configuration and request bodies are not safely inferable; use Dext’s native `http` tool for read requests. Approval and filesystem sandboxing are independent, and filesystem sandboxing does not restrict outbound network access. Dext keeps the launch directory as command cwd and project-context root, while mutation path guards and workspace-write confinement use the canonical containing Git top-level when one exists so file tools, native Git tools, and checkpoints agree on repository scope, including Windows verbatim-path normalization. `/sandbox` prints both cwd and effective write scope and can change them in-session; outside-scope denials include the active scope and that remedy.

For durable sessions, approved side-effect-capable tool calls receive a bounded, redacted start/terminal journal under the private session state directory. On resume, pending transcript calls are reconciled without replay: built-in replay-safe reads are marked `replay_safe` with “safe to call again”; other absent starts are marked `not_started`, unresolved starts are `uncertain`, and terminal entries recover their status without claiming unavailable output. Replay-safe reads are `read_file`, `read_symbol`, `fd`, `rg`, `jq`, `fzf`, `git_diff`, `git_status`, `git_log`, and `todo_read`; sensitive pixel reads, HTTP, shell commands, unknown tools, and pack-runtime tools remain conservative. Recovery results carry `is_error=true` because the original output is missing. No tool is automatically rerun. `--no-session` and `--fork` deliberately omit this journal, so side-effect crash recovery is unavailable in those modes.

Agent-invoked bash receives `DEXT_TOOL_CALL_ID` (the exact provider call id) and `DEXT_SESSION_ID` (the core session identity), including direct approved pack helpers. Ambient identities are removed before per-call values are installed. These identifiers are not credentials or automatic replay authorization; side-effect calls remain journal-fenced and are never silently replayed. A host may separately supply `DEXTUI_SESSION_ID` for its own timer target identity; it does not replace core session ownership.

## Hooks

`hooks.json` (or `DEXT_HOOKS_FILE`) and active-pack `phooks.json` accept arrays for `user_prompt`, `pre_tool`, `post_tool`, `pre_request`, `post_compact`, and `turn_end`, each with `{command, match?}` entries. Hook execution retains explicit approval, credential scrubbing, bounded capture/timeouts and the current sandbox. A nonzero `pre_request` blocks the provider request; successful output is privacy-redacted request context. `post_compact` fires once after actual history application, with `DEXT_COMPACT_SUMMARY`. At a successful yield, exit 2 and nonempty stdout from the first matching `turn_end` hook continue the same turn; stderr is not a prompt. Eight hook continuations per turn plus the normal budget/iteration/interrupt controls bound this opt-in behavior.

Durable tool hooks receive core `DEXT_SESSION_ID`, provider `DEXT_TOOL_CALL_ID`, private per-call `DEXT_HOOK_MEMO_DIR`, and `DEXT_HOOK_MEMO_BIN`. `"$DEXT_HOOK_MEMO_BIN" hook-memo KEY [VALUE]` reads or atomically publishes a first-writer-wins value and prints the winning value. Keys are bounded at 256 bytes, values at 4 KiB and privacy-redacted. Memo paths hash call/key identifiers and reject symlinks and unsafe Unix ownership/modes. Confined hooks gain only their own memo directory as an additional write root. No-session/unsaved forks expose no memo. Hooks must read their memo before repeating a decision; arbitrary hook side effects are not automatically replay-safe.

## Safety diagnostics

```bash
dext doctor
dext doctor --approval auto-write --sandbox read-only --cd /path/to/project
```

Doctor reports `ok`, `info`, and `warn` findings for the effective approval profile and source, effective sandbox profile, kernel enforcement, provider catalog/auth integrity and versions, auth-file permissions, bounded latest session/todo/settings/tool-journal state, unresolved journal calls, and Git checkpoint support/latest metadata. Checkpoint findings name unsafe or recoverable modes, distinguish the 256 KiB doctor inspection ceiling from the 16 MiB runtime manifest limit, say when mutating tools are blocked, and point to `dext checkpoint repair` only for repairable manifest validation failures. It inspects only active/latest state and preserves the existing exit status 0 when warnings are present.

Doctor does not repair or rewrite state, resolve environment or `!command` credential references, invoke provider/local-model APIs, or print credential-bearing JSON. Use the explicit flags to inspect the posture that those startup choices would produce.

## Session commands

Seats select identity; sessions remain transcript and crash-recovery units:

```bash
dext --seat planner
dext --seat planner --resume
dext --fork-to experiment --seat planner --at 8 # keep a pair-safe prefix on a new Seat, then exit
dext seat list
dext seat show planner
```

```bash
dext sessions
dext session brief latest
dext session export latest jsonl latest.jsonl
dext session export latest html latest.html
dext session analyze latest
dext session grep "error" latest
dext session failures latest
dext session verify-log latest
dext session decisions latest
dext session prune --days=7          # dry run
dext session prune --days=7 --apply  # remove stale locks and stale lock-only project dirs; all other state is preserved
```

Session commands can surface prompts, tool output, work-ledger entries, failure details, local paths, and credentials accidentally pasted by a user. Briefs omit the raw transcript but can still contain sensitive distilled data. Treat all session command output and exports as private unless reviewed.

Verification command records and structured artifacts are session-private evidence. Cache/self-install authorization is limited to the current Dext process and expires after six hours; resumed records remain visible to `verify-log` but cannot satisfy gates. Artifacts use nonce-unique names, apply the active privacy policy to command/output text, use mode `0600` on Unix, and record the effective command directory plus selected sandbox root. Treat them as private despite redaction because local paths and non-secret output remain. A local Cargo `--path` install targeting Dext must be the standalone `cargo install --path . --force --locked` command from the checkout top level after all required gates pass in the same process; dynamic/aliased/wrapped/directory-changing or unresolved local targets fail closed, while a precisely resolved non-Dext package remains outside this self-install fence.

## Environment variables

Provider/model:

```bash
DEXT_PROVIDER=local
DEXT_MODEL=qwen3.6-35b-a3b-mtp-ud-q5_k_m
DEXT_BASE_URL=http://127.0.0.1:8080
DEXT_THINKING_EFFORT=off
# cloud examples:
DEXT_PROVIDER=glm
DEXT_MODEL=glm-5.2[1m]
# Antigravity CLI binary override (defaults to `agy` on PATH):
DEXT_AGY_PATH=/path/to/agy
# provider key env fallbacks: ZAI_API_KEY, CHATGPT_ACCESS_TOKEN, OPENAI_API_KEY,
# ANTHROPIC_API_KEY, KIMI_API_KEY, DEEPSEEK_API_KEY
DEXT_MODEL_FORCE=1
DEXT_BASE_URL=https://api.example.test
DEXT_API_KEY=...
# Provider transport deadlines: positive values override all cloud/local defaults.
# Defaults: connect 15s; first headers 180s cloud / 600s local;
# stream or response-body idle 90s cloud / 300s local.
DEXT_PROVIDER_CONNECT_TIMEOUT_SECS=15
DEXT_PROVIDER_FIRST_BYTE_TIMEOUT_SECS=180
DEXT_PROVIDER_STREAM_IDLE_TIMEOUT_SECS=90
# Optional total time per inference/compaction HTTP attempt, including body reads.
# Independent cloud/local settings; unset or 0 disables. Range: 0..86400 seconds.
# Invalid values reject the request. Retries get fresh budgets; not a turn deadline.
DEXT_PROVIDER_TOTAL_TIMEOUT_SECS=0
DEXT_LOCAL_PROVIDER_TOTAL_TIMEOUT_SECS=0
# ChatGPT/Codex only: model to switch to when a codex implementation model
# stalls on repeated no-mutation turns (default: the provider's default model).
DEXT_IMPL_FALLBACK_MODEL=gpt-5.4
```

Provider-specific credential fallbacks:

```bash
ZAI_API_KEY=...
ANTHROPIC_API_KEY=...
OPENAI_API_KEY=...
KIMI_API_KEY=...  # Kimi Code plan key; MOONSHOT_API_KEY is separate
DEEPSEEK_API_KEY=...
CHATGPT_ACCESS_TOKEN=...
```

Provider credentials are available to Dext's own HTTP client, but credential-shaped environment variables (`*_API_KEY`, `*_TOKEN`, `*_PASSWORD`, client secrets, cloud credentials, SSH agent variables, and related known names) are removed from agent-run subprocesses by default. Set `DEXT_INHERIT_TOOL_CREDENTIALS=1` only for a trusted model-invoked bash or external tool that explicitly requires the parent credential environment. Hooks, diagnostics, evals, checkpoints, browser launchers, and other Dext-owned subprocesses remain scrubbed even with that opt-in.

Privacy redaction is enabled by default while user-readable files remain readable. Pixel content cannot be meaningfully text-redacted, so `read_image` uses its separate sensitive-read approval and workspace-only path gate; strict privacy also blocks sensitive-looking image paths. Before approved hooks run, `DEXT_TOOL_INPUT` is privacy-redacted for both `pre_tool` and `post_tool`, and `DEXT_TOOL_RESULT` is redacted for `post_tool`. Before tool results enter model context or session logs, Dext replaces private-key blocks, real secret assignments, and explicitly labeled SSNs, payment-card numbers, and account identifiers. Unquoted secret-named assignments whose value is source code are left intact so code review stays legible: calls, indexing, blocks, `::` paths, member-access chains such as `record.token`, bare identifiers in `let`/`const`/`var` declarations, and common generic type annotations such as `Option<String>`; quoted values, env-style `KEY=value` lines, and dotted tokens with a long segment (JWT, OAuth) still redact. Ordinary unlabeled long numbers and decimal market/HTTP values are not treated as cards. A compact redaction note is appended only when a value was actually replaced. Set `DEXT_PRIVACY=strict` or use `/privacy strict` to additionally block sensitive-looking native read paths and hidden, ignored, symlink-following, or sensitive-glob search scopes, including compact/combined ripgrep forms such as `-g.env` and `-ig .env` plus wildcard-prefixed sensitive globs such as `*.env`. Set `DEXT_PRIVACY=0` or use `/privacy off` only when raw, unredacted local data is intentionally required. The default `danger-full-access` profile adds no kernel confinement and preserves ambient temp/cache configuration. On supported Linux/macOS hosts, optional `read-only` and `workspace-write` profiles preserve reads available to the Dext process user while confining writes: `read-only` permits only required scratch/device writes, and `workspace-write` additionally permits writes to the sandbox and common toolchain caches, including existing Cargo lock and global-cache files at their standard home paths. Dext warns when an optional confined profile cannot apply kernel enforcement and continues with native path guards.

The complete release suite can run through the default full-access Dext process without a special escape profile. If an invocation explicitly selects `workspace-write` or `read-only`, shared `/tmp`, arbitrary PTYs, and Cargo install metadata may remain unwritable. An already-confined child cannot relax parent container, VM, namespace, seccomp, Seatbelt, service-account, or host policy.

The built-in `http` tool always blocks IPv4 current-network (`0.0.0.0/8`), IPv4 broadcast, IP multicast, selected reserved/special-use IPv4 ranges, IPv6 unspecified/discard-only, and selected IPv6 tunneling/translation prefixes. Embedded IPv4 in well-known NAT64 and IPv4-mapped addresses is checked against the IPv4 policy. It blocks loopback, RFC1918, CGNAT, IPv6 unique-local, link-local, and cloud-metadata destinations by default after DNS resolution and on redirects. It connects directly and ignores proxy environment variables so these destination checks cannot be bypassed through proxy-side DNS. The entire DNS answer is validated before at most 32 addresses per host are retained in one bounded 256-entry cache for 60 seconds; libc queueing plus lookup has one five-second deadline and at most eight lookups may remain in flight. Connect and 15-second idle-read timeouts sit inside a total request deadline capped at 10 minutes, including defaults inherited from `DEXT_EXTERNAL_TIMEOUT_SECS`. The client supports HTTP/2 plus gzip response decoding, refuses declared bodies above 8 MiB, stops unknown-length raw bodies at exactly 8 MiB, and reads at most 128 KB of source for `--extract-text` before extraction. Raw model output remains capped to its smaller head/tail window. Model-supplied duplicate headers and transport/framing or method-override headers such as `Host`, `Content-Length`, `Transfer-Encoding`, `Connection`, `Upgrade`, and `X-HTTP-Method-Override` are rejected; ordinary headers, including one `User-Agent` override, remain supported. URL-embedded credentials are rejected and transport errors omit URLs. Automatic `Referer` emission and HTTPS-to-HTTP redirect downgrades are disabled. Headerless/bodyless GET and HEAD requests may follow validated cross-origin redirects; requests with custom headers, bodies, or other methods remain same-origin so arbitrary credential headers and 307/308 bodies cannot be replayed across origins. GET, HEAD, or OPTIONS requests carrying raw stdin/data are Danger-class rather than read-only; `--ignore-stdin` keeps an otherwise bodyless request read-only. Provider, OAuth, and local-context clients retain their previous HTTP/1 and no-auto-decompression behavior. Trusted local-network use can opt in narrowly with `DEXT_HTTP_ALLOW_LOOPBACK=1`, `DEXT_HTTP_ALLOW_PRIVATE=1`, or `DEXT_HTTP_ALLOW_LINK_LOCAL=1`. Destinations that are both metadata and private/CGNAT require both overrides. These controls apply only to the built-in tool, not provider transport or arbitrary network clients run through `bash`.

State and logs:

```bash
DEXT_HOME=~/.dext
DEXT_SESSIONS_DIR=~/.dext/sessions
DEXT_LOGS_DIR=~/.dext/logs
DEXT_LOG_ARCHIVES=4
DEXT_SHELVES_DIR=~/.dext/shelves:/path/to/shared-shelves
DEXT_EXTERNAL_AUTH_FILE=~/.dext/external-auth.json
```

Runtime controls:

```bash
DEXT_NO_TUI=1
DEXT_APPROVAL=always  # default approval policy; use ask for prompts
DEXT_TRUST=1  # explicit alias for DEXT_APPROVAL=always
DEXT_PRIVACY=1  # default: redact detected secrets; reads remain available
# DEXT_PRIVACY=strict  # also block sensitive-looking native read paths
# DEXT_INHERIT_TOOL_CREDENTIALS=1  # high-trust model-invoked tool opt-in
DEXT_SANDBOX_PROFILE=danger-full-access  # default: ambient environment authority
# DEXT_SANDBOX_PROFILE=workspace-write  # opt-in sandbox + scratch + toolchain cache writes
# Built-in http tool only; trusted-network opt-ins, all disabled by default.
# This client ignores proxy environment variables so DNS/IP checks stay local:
# DEXT_HTTP_ALLOW_LOOPBACK=1
# DEXT_HTTP_ALLOW_PRIVATE=1
# DEXT_HTTP_ALLOW_LINK_LOCAL=1
DEXT_CONTEXT_MODE=standard
DEXT_TOOLSET=default
DEXT_TOOL_PROFILE=lean
DEXT_MUTATION_PREVIEW=simple
DEXT_THINKING_EFFORT=off
DEXT_REASONING_MODE=standard
# Optional same-provider compaction model; aliases are normalized and usage is
# priced against the resolved summary model.
# DEXT_COMPACT_MODEL=gpt56luna
DEXT_BUDGET_CAP='$5'
# Optional pricing overrides in USD per million tokens (local defaults to zero
# cost unless these are set):
DEXT_INPUT_USD_PER_MTOK=1
DEXT_OUTPUT_USD_PER_MTOK=5
DEXT_CACHE_READ_USD_PER_MTOK=0.1
DEXT_CACHE_CREATE_USD_PER_MTOK=1.25
# Max output tokens requested per streaming completion (default 8192). The
# Anthropic thinking budget is always clamped below this to satisfy the API.
DEXT_MAX_OUTPUT_TOKENS=8192
# External tool deadline includes writing piped stdin.
DEXT_EXTERNAL_TIMEOUT_SECS=60
DEXT_BASH_TIMEOUT_SECS=60
# Optional shell override. On Windows, Dext skips WSL app aliases and selects a
# real bash.exe from PATH (normally Git for Windows).
# DEXT_BASH_PATH='C:\Program Files\Git\bin\bash.exe'
DEXT_HOOK_TIMEOUT_SECS=60
# cargo-check workflow diagnostics timeout (default 120)
DEXT_DIAGNOSTICS_TIMEOUT_SECS=120
# eval-harness shell command timeout (default 15)
DEXT_EVAL_TIMEOUT_SECS=15
```

## Development commands

```bash
cargo fmt --all -- --check
cargo clippy -p dext --all-targets --all-features --locked --no-deps -- -D warnings
cargo audit --deny warnings
cargo test --release --locked --bin dext tui::tests::
cargo build --release --locked
cargo test --release --locked
cargo test --release --locked --test tui_smoke -- --nocapture
cargo bench
```

After changing Dext itself, reinstall the interactive binary:

```bash
cargo install --path . --force --locked
```
