# agent_Kuibysheff

[![CI](https://github.com/gazalievtimur/Agent-Kuibysheff/actions/workflows/ci.yml/badge.svg)](https://github.com/gazalievtimur/Agent-Kuibysheff/actions/workflows/ci.yml)

Minimal and reliable CLI agent worker in Rust.

## What it does

- Takes `--project-root` + `--agent`, a prompt, read-only input files, and an
  isolated home workspace (profile under `.kuibysheff/protected/agents/<id>/`).
- Runs an iterative agent loop against an OpenAI-compatible `/chat/completions` endpoint.
- Uses MCP servers over `stdio` or Streamable HTTP when the model requests tools.
- Can invoke MCP tools as ordered Event-MCP middleware around context and response stages.
- Serves ACP over stdio for IDE/bridges, and A2A 1.0 over HTTP for peer agents.
- Enforces hard stop limits: iterations, tokens, max duration, and optional max cost.
- Enforces an optional fail-closed `access` policy (tools, paths, `home.run`
  programs) and runs `home.run` inside an OS sandbox (Linux namespaces /
  Windows AppContainer) with outbound network. User-profile secrets stay
  outside the sandbox.
- Keeps skill instructions in the agent profile next to the master prompt.
  The model sees a catalog, then reads `skill.md` and companion files on demand.
- Produces a final JSON result with per-request token/cost accounting and optional
  AI/MCP logs.

The CLI is a worker, not an orchestrator. It never applies generated files to a
target repository. See [CONTRACT.md](CONTRACT.md) for the stable interface and
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for architecture.

## Install

Prebuilt **Windows x86_64** and **Linux x86_64** binaries are on
[GitHub Releases](https://github.com/gazalievtimur/Agent-Kuibysheff/releases).
macOS and Linux aarch64 are **unsupported**. Archive names, checksums, glibc
baseline, and how to cut a release: [docs/RELEASING.md](docs/RELEASING.md).
Install / upgrade / uninstall (including user data under `.kuibysheff/`):
[docs/INSTALL.md](docs/INSTALL.md).

Or build from source (Rust MSRV **1.88**):

```powershell
git clone https://github.com/gazalievtimur/Agent-Kuibysheff.git
cd Agent-Kuibysheff
cargo build --release -p agent_Kuibysheff --bin kbshff
cargo build --release -p kbshff-studio --bin kbshff-studio
```

Breaking changes and migration notes (including required `access` in **0.2.0**):
[CHANGELOG.md](CHANGELOG.md). The VS Code extension is versioned independently
(see `extensions/vscode/package.json`).

## Quick start

```powershell
# Option A: interactive setup writes profile `.env` automatically
#   kbshff
# Option B: copy example and set OPENAI_API_KEY (or your api_key_env name)
Copy-Item .env.example .env
# edit .env

# Scaffold a protected profile, then import or edit via `config`
cargo run --bin kbshff -- init demo --project-root .
# Optional: import an existing YAML/settings bundle
# cargo run --bin kbshff -- config --project-root . --agent demo import --from ./settings --force

$env:OPENAI_API_KEY = "your_api_key"
cargo run --bin kbshff -- run `
  --project-root . `
  --agent demo `
  --prompt "Summarize the attached README into out/summary.md" `
  --files ./README.md
```

Or use the helper script (README summary template from
[`prompt-examples.md`](prompt-examples.md)):

```powershell
$env:OPENAI_API_KEY = "your_api_key"
.\run-demo.ps1
```

Runtime limit overrides:

```powershell
cargo run --bin kbshff -- run <required arguments> `
  --max-iterations 20 --max-tokens 25000 --max-duration-sec 180
```

See [`agent-config.example.yaml`](agent-config.example.yaml),
[`settings/`](settings/) (import sources), [`test-agents/`](test-agents/), and
[`prompt-examples.md`](prompt-examples.md). Profile storage is always under
`.kuibysheff/protected/agents/<id>/` — manage it with `config`, not by path flags.

## CLI

Interactive setup (no subcommand; TTY required):

```text
kbshff
```

Asks for the harness folder (default: current directory), checks or creates an
agent profile, prints connected/available resources, then offers further
configuration (MCP, provider, limits).

Worker (`run`):

```text
kbshff run \
  --project-root <DIR> \
  --agent <ID> \
  --prompt <TEXT> \
  [--home <REL_UNDER_KUIBYSHEFF>] \
  [--files <PATH>...] \
  [--run-id <ID>] \
  [--max-cost <CURRENCY:AMOUNT>]
```

Scaffold, probe, or manage settings (no storage path flags):

```text
kbshff init <agent-id> --project-root <DIR> [--force] [-i|--interactive]
kbshff check --project-root <DIR> --agent <ID> [--format json]
kbshff config --project-root <DIR> --agent <ID> import --from <PATH> [--force]
kbshff config --project-root <DIR> --agent <ID> show
kbshff agent list --project-root <DIR> [--format json]
kbshff mcp discover --project-root <DIR> --agent <ID>
kbshff mcp check --url <URL>
kbshff mcp check --project-root <DIR> --agent <ID> --server <NAME>
kbshff config --project-root <DIR> --agent <ID> mcp add --name <NAME> --url <URL> --header-env <HEADER=VAR>
kbshff ui --project-root <DIR> [--bind 127.0.0.1:8790] [--open]
kbshff-studio [--project-root <DIR>] [--bind 127.0.0.1:8790] [--no-open]
```

`kbshff-studio` with no flags serves the current directory and opens the browser
at `http://127.0.0.1:8790/`. `kbshff ui` only launches that binary (next to `kbshff`,
on `PATH`, or `KBSHFF_STUDIO`). The studio edits profiles by calling the CLI.
Orchestrator `run` still prints one `RunOutput` JSON on stdout. `--progress stderr`
adds NDJSON events on stderr and does not change that stdout document.
Handoff for GUI work: [docs/UI.md](docs/UI.md).

MCP setup, HTTP authorization checks, environment variable references, and OAuth
options are documented in [docs/ru/05-instrumenty.md](docs/ru/05-instrumenty.md).
The proposal for a protocol method that describes connection parameters is in
[MCP_FUTURE.MD](MCP_FUTURE.MD).

ACP stdio server (VS Code, messengers, mail bridges):

```text
kbshff acp \
  --agent <ID> \
  [--project-root <DIR>]
```

`stdin`/`stdout` are ACP JSON-RPC only; put diagnostics on `stderr`. Prefer one
long-lived process per agent. Full bridge contract:
[CONTRACT.md](CONTRACT.md#acp-ide-messengers-mail-bridges).
VS Code extension: [extensions/vscode/README.md](extensions/vscode/README.md).

A2A HTTP server (peer agents):

```text
kbshff a2a \
  --project-root <DIR> \
  --agent <ID> \
  [--bind 127.0.0.1:8787] \
  [--token-env A2A_TOKEN]
```

Serves Agent Card + JSON-RPC/REST for A2A 1.0. Loopback works without a token:

```text
kbshff a2a --project-root . --agent demo
```

Non-loopback addresses (including `0.0.0.0` and `::`) require a non-empty
token from the named environment variable:

```text
kbshff a2a --project-root . --agent demo --bind 0.0.0.0:8787 --token-env A2A_TOKEN
```

For externally protected deployments, `--allow-unauthenticated-external`
explicitly permits external access without a token and logs a warning.
It does not disable a configured token or bypass an invalid token variable.
The Agent Card stays public. Publishing a loopback listener through a proxy
or tunnel requires separate access protection. See
[CONTRACT.md](CONTRACT.md#a2a-peer-agents).

## Examples / live regressions

Standalone example repos (CLI orchestration around `kbshff`):

| Repo | Purpose |
| --- | --- |
| [kuibysheff-aoc](https://github.com/gazalievtimur/kuibysheff-aoc) | Offline AoC bank eval + live adventofcode.com (ACP) |
| [kuibysheff-swebench](https://github.com/gazalievtimur/kuibysheff-swebench) | SWE-bench Verified (Docker + official grade) |
| [kuibysheff-1c-live](https://github.com/gazalievtimur/kuibysheff-1c-live) | 1C CF/CFE four-stage live eval |

Clone them next to this repo (or set `KUIBYSHEFF_AOC_ROOT` / `KUIBYSHEFF_SWEBENCH_ROOT`). Opt-in from here:

```powershell
.\scripts\check.ps1 -Aoc        # delegates to kuibysheff-aoc
.\scripts\check.ps1 -Swebench   # delegates to kuibysheff-swebench
```

In-tree opt-in gates that still use local `workflows/` copy-units:

- Security sandbox: `scripts/security-regression.*` / `check.* -Security`
- Scale-FS: `scripts/scale-fs-regression.*` / `check.* -ScaleFs`

Agent profile templates: [test-agents/README.md](test-agents/README.md).
Local banks (security / Scale-FS / A2A): [local/README.md](local/README.md).

## Configuration

- Runtime config (including required `access` policy):
  [`agent-config.example.yaml`](agent-config.example.yaml). Prefer fail-closed
  tools, path grants, and program aliases; permissive FS only via explicit
  `access: { mode: legacy }`. Details: [CONTRACT.md](CONTRACT.md#access-policy-fail-closed).
- Billing / cost budgets: [docs/BILLING.md](docs/BILLING.md)
- Event-MCP ordered middleware on MCP `tools/call`:
  [docs/EVENT_MCP.md](docs/EVENT_MCP.md)
- Logging sinks and chat history: [docs/LOGGING.md](docs/LOGGING.md)
- `RunOutput` JSON and exit codes: [docs/OUTPUT.md](docs/OUTPUT.md)

Model context-window pruning lives under `provider.history` (defaults
`max_tail_messages: 30`, `max_chars: 200000`) and is independent of
`limits.max_tokens`. Optional `provider.effort` is sent as `reasoning_effort`,
and optional `provider.thinking` (`true` or `false`) is sent as `thinking`,
on every Chat Completions request. Unset fields are omitted.
`provider.vision` controls image input. It is off when omitted. Enabled
vision sends PNG, JPEG, and WebP as `image_url` data URLs; GIF is included
only when its media type is listed. PDF, ZIP, and other binaries are stored
for download and are not sent as provider file parts.

Studio Chat and `kbshff run --attachment <path>` copy files into
`.kuibysheff/homes/<agent>/attachments/<id>/`. `--files` is unchanged: it
still inlines UTF-8 text. A stored file, a file the home tool can read, and
a file the model can see are three different things. The history JSON is not
a self-contained archive of those bytes.

## Agent profile

Each agent lives under `.kuibysheff/protected/agents/<id>/`. `init` creates the
required files. Skill instruction packages are optional and live outside the
protected store so a sandbox can read them without a `protected/` grant.

```text
.kuibysheff/
  protected/agents/<id>/
    agent-config.yaml
    master_prompt.md
    rules.md                 # optional
    skills.dsl               # name, short policy, allowed tools
    .env                     # secrets; not part of the prompt
  runtime/skills/<id>/
    <name>/
      skill.md               # full instructions; required if the folder exists
      scripts/example.py     # companion files (optional)
```

`skills.dsl` is the tool allowlist. A built-in is available only when both
`access.tools.builtins` and some skill's `allowed_tools` list it. An MCP tool
is available only when a skill lists it. The `policy` string is a one-line
summary for the model and for the A2A Agent Card. It cannot hold a long
procedure: the DSL string cannot contain `"`.

Skill packages for a Kuibysheff profile are written under
`.kuibysheff/runtime/skills/<id>/<name>/`. `<name>` must match a skill in
`skills.dsl` and be one path segment of letters, digits, spaces, `_`, or `-`.
If the runtime directory is missing, load falls back to
`protected/agents/<id>/skills`. When both trees exist, the runtime tree wins.
A symlink or non-directory at the runtime path fails load. That layout lets
`home.run` read companion scripts without granting the protected store.

The system prompt lists each skill with `instructions=stored` or
`instructions=none` and a file count. It does not inline `skill.md`. When at
least one folder exists, the run grants `profile.list_skill` and
`profile.read_skill` without adding them to `allowed_tools`. Those tools accept
a skill name and, for a read, an optional relative path that was indexed at
startup. They do not read `master_prompt.md`, `rules.md`, config, or `.env`.

Companion scripts are not executed from the package tree. The model reads the
script text, writes a copy under home with `home.write`, and runs it with
`home.run` only when that tool is already allowed.

```powershell
kbshff config --project-root . --agent demo skill body set workspace --text "# Steps"
kbshff config --project-root . --agent demo skill file put workspace scripts/example.py --file .\example.py
kbshff config --project-root . --agent demo skill list
```

`skill body get|set|clear` edits `skill.md`. `skill file list|get|put|remove`
edits companion files. `config import --from <dir>` copies `skills/<name>/`
when the directory contains `skill.md` and `<name>` is declared in that
bundle's `skills.dsl`. The studio Configure tab edits `skill.md` for the
selected skill; companion files stay on the CLI or import path.
Allowlist formula: [CONTRACT.md](CONTRACT.md#access-policy-fail-closed).
Studio handoff: [docs/UI.md](docs/UI.md).

## Documentation

Russian guide for operators and integrators: [docs/ru/README.md](docs/ru/README.md).

Full index: [docs/README.md](docs/README.md).

Security reports: [SECURITY.md](SECURITY.md). Support policy: [SUPPORT.md](SUPPORT.md).
Contributing / CoC: [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

Engineering backlog notes (not product docs):
[docs/architecture-review/](docs/architecture-review/), [docs/FURTHER_FIXES.md](docs/FURTHER_FIXES.md).

## License

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE)
for copyright. Contributions are under the same terms; see
[CONTRIBUTING.md](CONTRIBUTING.md).

The names **Kuibysheff** and **agent_Kuibysheff** are not licensed for
trademark use beyond reasonable attribution of origin.

Canonical product / binary / repository names: **Kuibysheff**,
`agent_Kuibysheff` (crate), `kbshff` (CLI binary), and `Agent-Kuibysheff`.
Local folder spellings such as `Agent Kuibyshev` are legacy path aliases only
and must not be used for discovery.
