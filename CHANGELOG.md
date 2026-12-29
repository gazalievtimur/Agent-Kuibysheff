# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Studio Chat and `kbshff run` can store PNG, JPEG, WebP, GIF, PDF, ZIP, and other files under the agent home. Images reach the model only when `provider.vision.enabled` is true. Other files stay available for download and for home tools when the access policy allows the read. Chat history records attachment metadata and does not embed file bytes.
- A reply that is a well-formed DeepSeek DSML tool-call block (`<｜｜DSML｜｜ calls>`) instead of the JSON directive now runs its tool calls. History keeps the equivalent JSON object. The AI log writes `directive_recovered`, and `run_summary` counts `native_markup_recovered`. Off-shape markup is still rejected.
- `provider_attempts` in `ai_usage.jsonl` record `finish_reason` and, when the provider parsed native calls, `native_tool_calls`.

### Changed

- Chat history compaction: after a successful `home.write`, file bodies leave the live transcript (model window and `chat_history.json`). When `provider.history` budgets are exceeded, older turns lose `thought` text, large tool results shrink, then the existing drop/truncate path runs. `--continue-from` applies the same policy before the first model call. `chat_history.json` is the compacted pruned window, not an unpruned archive.
- Source builds that construct `ChatMessage`, `ProviderConfig`, `AgentRunRequest`, `AgentPromptArgs`, or Studio `StartRunRequest` need the new attachment and vision fields. Saved YAML and JSON keep working: missing `provider.vision` means vision is off, and older chat history (schema 2) loads with no attachments.
- Source builds that construct `ProviderAttemptAccounting` need the `finish_reason` and `native_tool_calls` fields.

### Fixed

- A run no longer loops until `max_iterations` after a few malformed replies. A rejected reply used to leave a valid empty directive in history, and the model repeated it. Now it leaves only the parse error and the hint. A reply with no tool call and `done: false` gets a hint, the AI log writes `directive_idle`, and five such replies without a tool call in between stop the run with `error`.
- Rejected native tool-call markup and JSON objects with a repeated key get their own retry hint instead of the generic one. `directive_parse_failed` carries `kind` (`native_tool_markup`, `duplicate_field`, `missing_raw_body`, `truncated_raw_body`, `other`).
- Restore Rust 1.88 builds by locking `uuid` to 1.26.1 and preferring
  dependencies compatible with declared Rust versions during resolution.

### Security

- A2A now rejects non-loopback listeners without a non-empty Bearer token by
  default. Existing external deployments must configure `--token-env`, bind
  to loopback, or explicitly opt in with `--allow-unauthenticated-external`
  when access is protected externally. The exception logs a warning and
  never disables a configured token or bypasses an invalid token variable.

## [0.3.3] - 2026-12-10

### Added

- Release archives now ship `kbshff-studio` next to `kbshff`, so `kbshff ui` and
  the browser console work from a prebuilt download without a local build.
  The release workflow builds studio via `-p kbshff-studio` (workspace member).
- Studio Chat tab: talk to a saved agent from the browser. Optional MCP servers
  no longer abort the run, and legacy profile fields still load so provider
  edits can be saved.
- Safe agent-config tools: the model can help set up skills, MCP, and related
  profile fields on disk without controlling the running process or reading
  secrets.
- Russian operator and integrator guide under `docs/ru/`.

### Fixed

- `home.write` grants for concrete files (for example `coder_memory.md`) are no
  longer created as directories.
- Provider and MCP HTTP transport timeouts are reported as timeouts instead of
  generic decode errors.
- Studio tolerates stdin `BrokenPipe` when `kbshff` exits early, and the test
  stub matches the real CLI stdin contract.

### Changed

- Dependency refresh: `reqwest` 0.13, `a2a-lf` stack 0.4/0.6/0.3,
  `agent-client-protocol` 5.6, `url` 2.5.9 (RUSTSEC-2026-0592),
  `serde_json` 1.0.157, plus related Cargo and VS Code npm pins.

## [0.3.2] - 2026-11-16

### Added

- Agent As MCP: every run grants `agent.list_tools` and `agent.describe_tool`.
  The system prompt and the first user message tell the model to read that
  catalog before calling another tool. Denied tools are omitted, and
  `describe_tool` does not return their schemas.
- Optional provider `reasoning_effort` and `thinking`. They are sent only when
  those provider fields are set, and importing a profile keeps the live
  provider unless `--replace-runtime` is passed.
- The `home.run` sandbox contract is injected into runtime rules for every
  entry point.
- Allowlisted programs such as `git` run from their install tree inside the
  home sandbox. The working folder is granted, child processes are bounded,
  and `home.run` gets host network without mounting the user profile.

### Changed

- `home.write` puts the entire file in `arguments.content`. A raw `<<<FILE`
  body is only a retry after that path's JSON object was unterminated, and
  `mode: append` is only after a previous write of that path succeeded and
  returned `bytes_written`.
- Migrate `agent-client-protocol` from 3.x to 5.1 (`Agent.v1()` /
  `Client.v1()`, `v1::schema`). The wire protocol stays ACP schema v1.

### Fixed

- A missing raw `home.write` body is no longer treated as a truncated append.
  Three consecutive missing-marker failures stop the run.
- Default `home.read` windows stay visible to the model. The tool-result cap
  keeps both the head and the tail, so a marker near the end of a large window
  is not dropped.
- Sandboxed `git` can resolve, read, and list its working directory, open the
  null device, and fork. It runs through a ProgramData junction. `setrlimit`
  and junction ACL errors fail closed, and `max_processes: 0` is rejected.
- Remove redundant `#[must_use]` so the workspace builds with Clippy 1.100.

## [0.3.1] - 2026-11-04

### Added

- Resume interrupted worker runs from a saved chat transcript:
  `kbshff run --continue-from <chat_history.json>`. The engine seeds the model
  loop from that file, replaces the leading system message with the current
  profile prompt, and optionally appends a new user turn when `--prompt` is
  also set. Limits apply only to the continuation.
- Studio Test run **Продолжить** button next to **Start run**. It posts
  `continue_from_chat: true` on `POST /api/agents/:id/runs`, which spawns
  `kbshff run --continue-from {home}/logs/chat_history.json` and always
  enables `--save-chat-history`. A missing transcript returns HTTP 400.

### Changed

- Document resume semantics in `CONTRACT.md`, `docs/UI.md`, and
  `docs/LOGGING.md` (chat history is the full unpruned transcript used for
  resume, not the pruned model window).

## [0.3.0] - 2026-11-03

### Added

- Browser operator studio (`kbshff-studio` / `kbshff ui`): local HTTP console
  that drives `kbshff` as a subprocess for profile edit, check, MCP probe, and
  a single live run with SSE progress and cancel.
- Raw `home.write`, pinned context, progress/cancel events, and operator CLI
  paths that back the studio without changing the worker contract.
- Skill instruction packages: `skill.md` plus companion files. The system
  prompt keeps a catalog (`policy`, `instructions=stored|none`, file count).
  The model reads the folder with `profile.read_skill` and `profile.list_skill`.
  Manage the files with `config skill body`, `config skill file`, directory
  import, or the studio Configure tab (`skill.md` only).
- Skill packages for a Kuibysheff profile load from
  `.kuibysheff/runtime/skills/{agent}/` so sandboxed `home.run` can read
  companion scripts without a `protected/` grant. Missing runtime falls back
  to `protected/agents/{agent}/skills`; when both exist, runtime wins.

### Changed

- Migrate `agent-client-protocol` to 3.x with the `stdio` feature for
  `Stdio::new()`.
- Dependency bumps: `tokio` 1.54, `js-yaml` 5.5, `actions/setup-python` 7.1,
  `Swatinem/rust-cache` 2.9.3, and related pins.

### Fixed

- Bump `pulldown-cmark` to 0.13.6 for
  [RUSTSEC-2026-0414](https://rustsec.org/advisories/RUSTSEC-2026-0414).
- Bump `rustls` / `webpki` advisories that blocked Dependabot CI after 0.2.2.

## [0.2.2] - 2026-10-07

### Fixed

- Bump `rustls` to 0.23.45 for [RUSTSEC-2026-0285](https://rustsec.org/advisories/RUSTSEC-2026-0285).
- VS Code extension: binary fallback looks up `kbshff` after the CLI rename.
- Coverage ratchet: decode `git diff` output as UTF-8 on Windows.
- Apply rust-skills remediations for numeric casts, `spawn_blocking` joins, and
  tool-loop clones; add coverage for seccomp `bpf_prog_len` and home join mapping.
- A2A server loopback tests: bypass the system HTTP proxy via a typed client.

### Changed

- Split the MCP stdio client into process, registry, and executor modules.
- Dependency bumps: `rand` 0.10, `sha2` 0.11, `base64` 0.23, `clap`,
  `agent-client-protocol`, `thiserror`, `rust_decimal`, and related VS Code
  npm pins / GitHub Actions.

### Added

- Kuibyshev app icon assets and wiring in the VS Code extension.
- Architecture-review follow-ups from the 2026-09 rust-skills review.

## [0.2.1] - 2026-09-02

### Fixed

- Linux sandbox: fail closed when a timeout cannot reap the child (`waitid` /
  missing pidfd paths); bound waits so a D-state helper cannot hang CI.
- Windows sandbox: stop reclaim from deleting live AppContainer profiles.
- Serialize Linux namespace tests to one thread to avoid unshare deadlocks.
- Coverage ratchet: fetch `origin/<base>` so the changed-lines gate works on PRs.
- Nightly / release workflows: job timeouts so hangs fail in minutes.
- `run-demo` / demo config: grant `access.filesystem.input_roots` so attached
  project files (for example `README.md`) are allowed after protected import.
- Scale-FS probe example: raise `max_tokens` and tighten history so oversize
  windowed-read tasks are less likely to stop on the token budget.

### Changed

- Miri skips process-spawn sandbox unit tests that need real OS isolation.

## [0.2.0] - 2026-08-26

### Breaking

- The CLI executable is renamed from `agent_Kuibysheff` to **`kbshff`**. The
  Cargo package/crate name remains `agent_Kuibysheff`. Update `PATH`, scripts,
  and `kuibysheff.binaryPath` accordingly. Release archives still use the
  `agent_Kuibysheff-v…` zip name; the binary inside is `kbshff`.
- Agent config now **requires** an `access` policy. Omitting `access` fails
  closed at load time.
- Permissive home/workspace semantics are available only via an explicit
  opt-in: `access: { mode: legacy }`. Prefer fail-closed tools, path grants,
  and `home.run` program aliases in production. Details:
  [CONTRACT.md](CONTRACT.md#access-policy-fail-closed).

### Added

- Launching `kbshff` with **no subcommand** on a TTY opens an interactive setup
  wizard: choose harness folder (default: cwd), create or select an agent
  profile, run resource checks with a connected/available inventory, then
  optionally continue configuring (MCP, provider, limits).
- Agent ids may use Unicode letters/digits, spaces, `_`, and `-` (still a single
  path segment; path separators and reserved filename characters are rejected).
  The interactive wizard re-prompts on an invalid id instead of exiting.
- Interactive setup asks for the API key value once and writes it to the agent
  profile `.env` (alongside `api_key_env` in YAML). The key is not stored in
  `agent-config.yaml`. Dotenv is loaded before wizard `check` so the new key is
  visible immediately.
- **`kbshff a2a`**: Agent-to-Agent (A2A) Protocol 1.0 HTTP server via the
  official Linux Foundation Rust SDK (`a2a-lf` / `a2a-server-lf`). Exposes
  `/.well-known/agent-card.json`, JSON-RPC at `/jsonrpc`, and HTTP+JSON at
  `/rest`. Each `SendMessage` runs one worker turn (`run_agent_prompt`). Default
  bind is `127.0.0.1:8787`; optional `--token-env` requires Bearer on RPC/REST.

### Changed

- Product docs and script defaults use `OPENAI_API_KEY` / generic OpenAI-compatible
  URLs; Polza-specific branding was removed from examples.

### Migration

1. Add an `access` block to each agent config (see
   [`agent-config.example.yaml`](agent-config.example.yaml)).
2. If you temporarily need pre-0.2 permissive FS behavior, set
   `access: { mode: legacy }` and plan a move to strict grants.
3. Re-run `kbshff check --project-root <DIR> --agent <ID>`.
4. Rename the CLI binary on `PATH` from `agent_Kuibysheff` to `kbshff` (and update
   VS Code `kuibysheff.binaryPath` if used).

### Notes

- CLI / crate version: **0.2.0**.
- VS Code extension (`extensions/vscode`) is versioned independently and may
  remain at **0.1.0** while the CLI is 0.2.x.
- Security reports: [SECURITY.md](SECURITY.md) (`gazalievtimur@gmail.com`).

## [0.1.0] - 2026-07-01

Initial tagged release line (Windows/Linux x86_64 binaries).
