# Packs and shelves

Packs are Dext's modular “battery packs”: source-first workflows that add specialized behavior without expanding the provider-visible toolset or bloating the core binary. Dext provides the lifecycle—create, discover, inspect, maintain, and run—while users own the pack content.

Dext ships no packs. A Dext checkout and release binary contain only the pack and shelf infrastructure.

## Storage contract

Every pack lives inside a shelf:

```text
<shelf-root>/
└── <shelf>/
    ├── shelf.json              # optional typed metadata
    └── packs/
        └── <pack>/
            ├── PACK.md         # required workflow
            ├── phooks.json     # optional hook templates
            ├── bin/            # optional helpers
            ├── references/     # optional supporting context
            └── tests/          # optional pack tests
```

Dext discovers shelf roots in this precedence order:

1. Project `.dext/shelves/`
2. `DEXT_SHELVES_DIR` entries
3. User `~/.dext/shelves/` or `$DEXT_HOME/shelves/`

A `DEXT_SHELVES_DIR` entry may be one shelf directory containing `packs/`, or a root containing multiple shelf directories. The first pack name found wins.

Direct pack roots are intentionally unsupported: project `packs/`, project `.dext/packs/`, user `~/.dext/packs/`, `DEXT_PACKS_DIR`, and `DEXT_PACK_<NAME>_DIR` are not discovery inputs. `DEXT_PACK_DIR` and `DEXT_PACK_<NAME>_DIR` are still exported for an already selected pack so its helpers can locate their own files.

## Create

Create a reusable user pack:

```bash
dext pack create engineering/refactor-helper
```

This creates:

```text
~/.dext/shelves/engineering/packs/refactor-helper/PACK.md
```

Create an explicitly project-local pack:

```bash
dext pack create local/release-check --project
```

This creates:

```text
.dext/shelves/local/packs/release-check/PACK.md
```

The command validates lowercase shelf and pack identifiers, creates a small editable workflow, and refuses to overwrite an existing path. To fork an existing resolved pack into a new name, add `--from`:

```bash
dext pack create engineering/refactor-helper-mine --from refactor-helper
```

Forking recursively copies regular files and directories (16 MiB per-file, 256 MiB aggregate, 4,096-entry, and 32-level depth caps), rejects any symlink or other non-regular entry, skips `.env*`, other privacy-sensitive paths, and non-workflow files whose contents trigger the privacy redactor, rewrites the copied `PACK.md` `name:` field, and removes a partial destination if copying fails. A `PACK.md` whose contents trigger redaction fails the fork rather than creating a pack without its required workflow. A target nested inside its resolved source is rejected before creation. The source is never modified. `--project` may be combined with `--from` to select the project shelf root. The interactive equivalents are:

```text
/pack create engineering/refactor-helper
/pack create local/release-check --project
/pack create engineering/refactor-helper-mine --from refactor-helper
```

For a dedicated shelf repository whose root contains multiple shelves, run Dext with that repository as the sandbox and ask it to create or maintain `<shelf>/packs/<name>`. Then validate against that root:

```bash
DEXT_SHELVES_DIR="$PWD" dext pack inspect <name>
DEXT_SHELVES_DIR="$PWD" dext pack run <name> "test task"
```

Keep external shelf repositories separate from Dext. Review and audit them independently before enabling them through `DEXT_SHELVES_DIR`.

## PACK.md

`PACK.md` contains YAML front matter followed by the agent-facing workflow:

```markdown
---
name: refactor-helper
description: Guide a bounded refactor with tests and verification.
credential-env: [SERVICE_TOKEN]
ui-starter-prompt: Refactor the parser without changing behavior.
ui-artifact: markdown
ui-time-to-first-artifact: 30
ui-requires: [approval:auto-write]
ui-gallery: true
ui-tags: [engineering, refactor]
ui-icon: refactor
---

# Refactor Helper

## Use when

- The user requests a behavior-preserving refactor.

## Workflow

1. Inspect the affected code and tests.
2. Make one bounded change.
3. Run focused verification.
4. Report changes and gaps.
```

Front matter:

| Field | Required | Purpose |
|---|---|---|
| `name` | No | Pack identifier; defaults to the directory name. |
| `description` | No | Short text shown in listings and prompt summaries. |
| `credential-env` | No | Exact credential-shaped environment names required by the pack's own direct native helper. |
| `ui-starter-prompt` | No | Gallery/composer starter text, capped at 400 characters. |
| `ui-artifact` | No | Expected result: `html`, `chart`, `table`, `markdown`, `file`, or `none`. |
| `ui-time-to-first-artifact` | No | Non-negative seconds, rounded to an integer. |
| `ui-requires` | No | Up to 16 opaque host requirements, as `[a, b]` or `a, b`. |
| `ui-gallery` | No | Gallery eligibility; accepts true/false, yes/no, or 1/0. |
| `ui-tags` | No | Up to 16 UI tags. |
| `ui-icon` | No | Host icon hint, capped at 32 characters. |

Front-matter keys are case-insensitive and treat `_` and `-` alike. Invalid optional UI values are omitted rather than failing pack discovery. UI free-text fields are normalized through the existing terminal-safe metadata path, which removes escape, control, line-separator, and bidirectional-format hazards before inspection or JSON output. Packs without UI fields behave as before and have no `ui` object in machine-readable output.

Credential declarations are honored only for packs from user or `DEXT_SHELVES_DIR` shelves. Project-local declarations are ignored so repository content cannot opt into inherited credentials. Provider credential names are always excluded.

## Inspect and run

```bash
dext pack list
dext pack list --json
dext pack inspect refactor-helper
dext pack run refactor-helper "refactor the parser"
dext --pack refactor-helper "refactor the parser"
printf '%s\n' 'refactor the parser' | dext -p --pack refactor-helper
```

`dext pack list --json` emits one stable-key-order JSON array with absolute `path` and `pack_md` paths, optional `runtime` and `ui` fields, and an empty array when no packs are installed. `--json` is accepted before or after `list`; unrecognized list-flag combinations retain the human-readable form. In one-shot print mode, `-p --pack <name>` reads the task from stdin and wraps that task with the selected workflow exactly like a positional pack task.

Interactive equivalents:

```text
/pack list
/pack inspect refactor-helper
/pack run refactor-helper refactor the parser
```

A clear conversational request can also invoke a known pack, for example: `run refactor-helper on the parser`. Under approval `always`, conversational project-pack activation and project `shelf.json` metadata proceed automatically. Prompting profiles request one repository-scoped first-use confirmation. Explicit `/pack` or `dext pack` invocation confirms only the selected project workflow; unrelated project shelf metadata remains unapproved. Choosing prompt-level `Always` stores a bounded owner-private, single-link project-scoped approval marker on Unix; unsafe/permissive markers are ignored, and `/project-extensions reset` refuses unsafe marker shapes while removing a safe marker or clearing a session denial. Until approval under a prompting profile, project metadata cannot shadow a same-named user or run-shelf pack.

When selected, Dext reads `PACK.md` only when it is a regular non-symlink file no larger than 1 MiB, then caps invocation context to 32 KiB and keeps the pack active for the session. `shelf.json` manifests use the same 1 MiB regular-file/no-follow load boundary. Pack hooks and environment are activated only after workflow and optional runtime activation succeed. Dext exports `DEXT_PACK_DIR` and `DEXT_PACK_<NAME>_DIR` to subsequent `bash` calls and pack hook processes. Changing the sandbox root clears active pack state. For both explicit and inferred activation, `--output stream-json` emits `pack_start` after `turn_start` and before provider text, with the resolved pack `name` and the privacy-redacted first 80 characters of the task; `DEXT_NO_PACK`-suppressed inference emits no `pack_start`.

## Optional executable runtime protocol

A reviewed pack may add `runtime.json` to expose a small dynamic tool set and lifecycle effects without adding pack-specific code to Dext. This is optional; `PACK.md`-only packs continue to use the native Dext tools.

```json
{
  "version": 1,
  "command": "bin/my-pack-runtime",
  "args": [],
  "ui_protocol": 1,
  "max_continuations": 100,
  "tools": [
    {
      "name": "measure_target",
      "description": "Measure the configured optimization target.",
      "risk": "write",
      "input_schema": {
        "type": "object",
        "properties": {"note": {"type": "string"}},
        "additionalProperties": false
      }
    }
  ]
}
```

A manifest may additionally opt into `"tool_protocol": 1`. An opted-in helper may return an effect `{"type":"tools","tools":[{"name":"lookup","description":"Look up a key","risk":"write","input_schema":{"type":"object"}}]}` to propose session-local tools. Dext validates the complete proposed catalog against the native/host-reserved names, schema constraints, a combined 32-tool limit, and a 64 KiB serialized catalog ceiling. Tool descriptions are privacy-redacted before approval and provider disclosure. A proposal whose schema would change under privacy redaction is refused rather than registered with altered argument names or enum values. Prompting profiles approve each new batch using the existing runtime approval operation; `always` approves and `never` denies. Identical definitions are idempotent; changing any existing name's description, schema, or risk fails closed and requires reactivation. Approval denial or malformed proposals cannot partially commit state, continuations, views, or tools. New names receive no preexisting grants. Promoted tools use ordinary per-call approval, sandbox, checkpoint, input validation, and provider-neutral schemas. Deactivation or safety-policy changes remove them and their grants. Promotions are not serialized or restored on resume; the runtime must propose them again under the current policy. This is a generic pack capability, not MCP support in core.

The v1 boundary is fail-closed:

- `runtime.json` is a regular non-symlink file capped at 256 KiB. Unknown manifest fields, unsupported runtime or UI protocol versions, full-native-catalog/active-dynamic/host-approval-operation name collisions, invalid provider tool names, oversized descriptions/schemas/arguments, and malformed or unsupported nested schema keywords are rejected. Protocol v1 schemas require an explicit supported type at every node and implement only `type`, `properties`, `required`, boolean `additionalProperties`, `items`, `enum`, and bounded `description`. Dynamic tool schemas use the session's selected lean/full schema profile on every provider wire; lean removes schema annotation descriptions but retains the runtime tool's top-level action description and argument structure.
- `command` is a relative path to a regular executable inside the canonical pack root. Symlinked, non-executable, absolute, escaping, or larger-than-256-MiB commands are rejected. Approval identifies the executable SHA-256; Dext rehashes the regular no-follow file before every invocation and requires reactivation if bytes changed.
- Runtime activation validates executable identity separately from selecting `PACK.md`. Approval `always` proceeds automatically, approval `never` disables it, and prompting-profile `Always` decisions remain exact-identity scoped. Changing approval or sandbox policy revokes the active executable runtime, removes its dynamic grants/denials, and discards queued callbacks; invoking the pack again requires activation under the new policy. Activation, idle, and tool events all use the selected sandbox profile.
- Every declared tool has `read`, `write`, or `danger` risk (`write` by default). Read tools need no mutation checkpoint. Write/danger tools use durable side-effect fencing and a fail-closed Git checkpoint before execution when a repository is present.
- Runtime subprocesses inherit no credential-shaped environment values, including pack helper credential declarations and `DEXT_INHERIT_TOOL_CREDENTIALS`. They are one-shot process-group-contained calls, not daemons; timeout defaults to 120 seconds and bounds stdin delivery plus root execution, while output drain after process-tree cleanup has a separate one-second cap. A manifest may set `timeout_seconds` from 1–604800 for long-running helpers, and `DEXT_PACK_RUNTIME_TIMEOUT_SECS` overrides it within the same bound. A present malformed, non-Unicode, zero, or out-of-range override fails closed instead of falling back.

Dext sends one JSON object on stdin for each `activate`, `tool`, `idle`, or host-UI-response event:

```json
{
  "version": 1,
  "event": "tool",
  "pack": "my-pack",
  "session_id": "...",
  "cwd": "/active/project",
  "state": {},
  "context": {
    "turn_id": "turn-...",
    "iteration": 2,
    "history_messages": 8,
    "compacted": false
  },
  "tool": "measure_target",
  "input": {"note": "baseline"}
}
```

Dext includes `context.continuation_slots` when known: the smaller of the remaining session budget and available queue entries. A value of zero lets a runtime finish a durable operation without requesting another turn. This is an advisory count, not an override of host count and byte limits.

The helper writes exactly one JSON response object to stdout:

```json
{
  "version": 1,
  "content": "measurement complete",
  "is_error": false,
  "state": {"runs": 1},
  "effects": [
    {"type": "steer", "text": "Compare against the baseline."},
    {"type": "continue", "prompt": "Run the next bounded experiment.", "delay_ms": 100},
    {"type": "view", "title": "Experiments", "markdown": "# Results"}
  ]
}
```

### Live tool phases

A manifest can opt into `"progress_protocol": 1`. For a tool call with a live-output frontend, Dext adds `"progress_protocol": 1` to the request. The helper can then write `DEXT_PROGRESS benchmark`, `DEXT_PROGRESS checks`, `DEXT_PROGRESS git`, or `DEXT_PROGRESS saving` as exact LF- or CRLF-terminated stderr lines. Recognized markers are stripped from captured diagnostics. Unrecognized or overlong lines remain diagnostics only; duplicate and out-of-order phases are not emitted. Phases may be skipped. At most four updates are forwarded, with host-generated labels and elapsed time since capture started, as `tool_output_delta` with `stream: "progress"`. The terminal shows the current phase and its elapsed time in the existing live tool indicator. Raw stderr is not streamed by this channel.

Progress is display-only: it does not change approval or sandboxing, enter the model context, or publish a result or continuation. Stdout still carries exactly one final JSON response. Dext refuses an already-interrupted invocation before spawning the helper, suppresses further progress on interruption or timeout, and does not apply an interrupted tool response. Incomplete stdout capture cannot become a final response. Helpers that put descendants in a separate process group must forward termination to that group; progress does not add a subprocess supervisor.

### UI requests

The optional UI round trip uses the same protocol without turning Dext into a widget toolkit. It is available only through `dext --input ndjson --output stream-json`; other front ends report `unsupported` to the runtime. A runtime that can request UI must declare `"ui_protocol": 1` in `runtime.json`; returning `ui_request` without that opt-in fails closed. After `ready`, a host advertises the opaque method names it implements:

```json
{"type":"ui.capabilities","methods":["form","progress"]}
```

Each runtime request includes that sorted list as `context.ui_methods`. A helper may then add one request to its response:

```json
{
  "version": 1,
  "content": "",
  "effects": [],
  "ui_request": {
    "id": "profile",
    "method": "form",
    "params": {
      "title": "Profile",
      "fields": [
        {"id": "name", "label": "Name", "type": "text", "required": true}
      ]
    }
  }
}
```

Dext emits `ui.request {id, pack, request_id, method, params}`. The host correlates with the transport `id` and sends one of:

```json
{"type":"ui.response","id":"ui-123-1","status":"ok","value":{"name":"Ada"}}
{"type":"ui.response","id":"ui-123-1","status":"cancelled"}
{"type":"ui.response","id":"ui-123-1","status":"error","code":"unavailable","message":"No form renderer"}
```

Dext invokes the same helper again with `event:"ui_response"` and `ui:{request_id,method,response}`. The helper may finish normally or issue the next UI request. A chain is limited to 16 round trips. Portable method conventions are deliberately small:

- `form` params may use `title`, `description`, `submit_label`, and `fields[]`. Fields have stable `id`, `label`, `type` (`text`, `textarea`, `number`, `boolean`, `select`, or `multiselect`), and optional `required`, `default`, `options`, `placeholder`, and `description`; the successful value is an object keyed by id.
- `progress` params may use stable `id`, `title`, `message`, `current`, `total`, and `state` (`running`, `completed`, or `error`). Repeated ids update the same host presentation and each update is acknowledged with `ok`.

Method params and values are otherwise opaque, so hosts and packs may negotiate richer namespaced methods without a core change. Packs must check `context.ui_methods` and handle a structured `unsupported` response. Dext privacy-redacts object keys and string values, then revalidates the request before emitting it. Only the first response matching the one pending transport id is admitted; early, stale, duplicate, and non-matching responses are refused. Responses are delivered only to the approved local runtime invocation and are not logged, persisted, added to model history, or echoed as events by core; a helper that copies an answer into content, state, effects, or stderr assumes the ordinary exposure rules. Method lists, identifiers, payloads, the one-slot response channel, and waits are bounded; explicit host cancellation, EOF, and timeout become structured responses, while interrupt aborts the active chain.

Requests/responses are capped at 256 KiB, content and steering/continuation text at 128 KiB, state at 64 KiB, UI params and successful values at 64 KiB, markdown views at 128 KiB, effects at 16 per call, and continuation delays at 30 seconds. The subprocess capture path preserves the full response ceiling instead of applying ordinary external-tool output caps. Runtime-exposed content, effect text, view titles/Markdown, queued prompts, and UI strings reject unsafe terminal controls. Compact pack/shelf metadata is bounded and normalized to one safe line before prompt injection; shelf Context bodies preserve ordinary newlines/tabs but normalize terminal controls and Unicode line separators. Response state/effects and continuation accounting are validated and committed atomically. State, used continuation count, and up to 32 queued continuation prompts totaling 64 KiB persist in the owner-private session header; any runtime-bearing session uses format v5 so pre-runtime Dext binaries reject it rather than silently discard executable-runtime state. An interrupt while waiting for a delayed prompt cancels and refunds it. Resume preserves the current-run approval and sandbox policies and discards saved grants. Before changing the live agent, it preflights project-extension trust, the exact saved source plus canonical pack-directory fingerprint, manifest/hash/state accounting, and approval against the current executable digest; a shadowing same-name pack, changed/missing runtime, malformed snapshot, or denied approval cannot partially apply the saved sandbox/model/session state. Runtime content, steering, views, UI request params, and surfaced activation/idle errors pass through privacy redaction before model, log, or frontend exposure. Opaque structured state is bounded and owner-private but is not rewritten by privacy redaction, so helpers must not place secrets in state. A pack can request at most its declared `max_continuations` (hard cap 1,000) across the saved runtime state. While active, dynamic tools participate in `/allow`, `/revoke`, and `/allowed`; policy changes revoke those grants with the runtime.


## Maintain

Packs are ordinary files, so Dext maintains them with its normal read/edit/test tools and existing approval and sandbox policy. Outside the active project sandbox, the native mutation exception is limited to content inside a concrete user pack directory (`~/.dext/shelves/<shelf>/packs/<pack>/...`) containing a regular `PACK.md`; shelf manifests and loose files directly under `packs/` are not writable through that exception. Dext revalidates the destination and marker before atomic replacement. A practical loop is:

1. Inspect the shelf manifest, `PACK.md`, helpers, and tests.
2. State the behavior the pack should add.
3. Make the smallest workflow or helper change.
4. Run pack-local tests.
5. Run `dext pack inspect <name>`.
6. Exercise `dext pack run <name> ...` on a disposable task.
7. Review the shelf repository diff before publishing it.

Dext does not auto-update packs or fetch shelf repositories. Versioning, review, distribution, and security auditing belong to the shelf owner.

## Helpers and hooks

Optional ordinary helpers live under the pack's `bin/` directory and run through normal Dext execution policy. A reviewed native helper declared by `runtime.json` instead participates in the bounded one-shot runtime protocol above and may expose dynamic provider tools only while that pack runtime is active.

`phooks.json` contains pack hook templates and is distinct from a project's `hooks.json`. Dext adds these hooks for the active session; the pack should remain understandable and useful without them.

Credential handling is deliberately narrow:

- Declared values can reach only a simple direct invocation of the active pack's own native `bin/` helper.
- Hooks, arbitrary Bash, pipelines, redirections, prompts, logs, and sessions do not receive those values.
- On Windows, only native `.exe` and `.com` helpers qualify; scripts run through Bash with declared credentials removed.
- `DEXT_INHERIT_TOOL_CREDENTIALS=1` is a separate high-trust opt-in for trusted model-invoked tools and is not required for normal packs.

## Optional shelf.json

A shelf may include `shelf.json` to describe packs and typed abilities:

```json
{
  "id": "engineering",
  "name": "Engineering",
  "description": "Engineering workflow packs",
  "packs": [
    {
      "id": "refactor-helper",
      "name": "Refactor Helper",
      "version": "0.1.0",
      "description": "Behavior-preserving refactor workflow",
      "abilities": [
        {
          "ability": "command",
          "name": "refactor-helper",
          "usage": "refactor-helper <target>",
          "description": "Run the refactor workflow"
        }
      ]
    }
  ]
}
```

List typed shelf metadata with:

```bash
dext shelves
```

or:

```text
/shelves
```

Manifest abilities are provider-neutral metadata. They do not register executable provider tools or arbitrary slash commands. Packs still execute through Dext's normal tool surface.
