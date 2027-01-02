# AGENTS.md

Guidance for coding agents working in this repository. This file applies to the
entire tree unless a more specific `AGENTS.md` is added in a subdirectory.

## Project Overview

Anda Bot is a local-first Rust AI agent with long-term memory, subagents, a TUI,
voice support, browser integration, cron automation, and IM channel runtimes.
The main binary is `anda`, implemented by the Rust package `anda_bot`.

The repository also contains:

- `chrome-extension/`: Svelte + TypeScript Chrome Side Panel client.
- `desktop/`: Electron + Svelte desktop client.
- `website/`: SvelteKit marketing/support site.
- `docsite/`: Docusaurus documentation site with localized docs.
- `skills/`: runtime skill packages distributed with the project.
- `scripts/`: release/install helper scripts.

## Agent Workflow

- Work independently as the current agent. Do not spawn or delegate work to
  subagents.
- Before editing, run `git status --short`, confirm the current branch, and
  inspect existing diffs in the files you intend to change. Preserve the user's
  existing work; do not overwrite or revert unrelated files or changes.
- Use `rg` for search and focused reads before editing. Do not assume module
  boundaries from filenames alone.
- Before committing, review the final diff and stage only the files or hunks
  belonging to the requested task.
- At completion, briefly summarize the changes, the checks actually run and
  their results, and any checks not run or blocked. Never report an unrun check
  as passing. When committing, include the branch and commit ID in the summary.

## Development Rules

- Keep changes scoped to the subsystem requested. Avoid broad refactors unless
  they are necessary to make the requested behavior correct.
- Fix the root cause and keep the implementation direct and clear. Do not add
  complexity for extreme or speculative scenarios beyond the task's needs.
- Prefer existing project patterns over new abstractions. This codebase already
  has clear boundaries for config, daemon startup, engine tools, channels,
  transcription, TTS, cron, and the TUI.
- When refactoring, remove obsolete branches and abstractions in the affected
  code, and update the corresponding callers, comments, and tests.
- Never use `oneOf`, `anyOf` or `allOf` in a model-facing schema: tool
  parameters and structured-output schemas. Anthropic rejects them at the top
  level of a tool's `input_schema` and fails the whole request with a 400 (KIP's
  top-level `oneOf` once left Brain formations stuck "waiting to be organized"
  on Claude); strict modes reject them anywhere. Write nullable fields as
  `"type": ["string", "null"]`, tagged variants as one object with an `enum`
  discriminator, and check new tool schemas with
  `util::json_schema::assert_openai_strict_parameters`. Schemas we receive from
  Brain or Engine follow the same rule in their own repositories.
- Do not commit secrets, tokens, generated local state, or user data. Runtime
  state normally belongs under `~/.anda`; repository examples must use
  placeholders.
- When changing public behavior, update the relevant docs and examples. The
  top-level `README.md` and `README_cn.md` are paired and should stay in sync.
- If user-facing docs under `docsite/docs/` change, keep localized counterparts
  aligned where they already exist, especially `docsite/i18n/zh-Hans/...`.

## Rust Workspace

- Rust sources live under `anda_bot/src/` and the companion workspace crates
  `anda_brain_product/` (KIP 2.0 Memory Product layer), `anda_chatgpt/`
  (ChatGPT OAuth/OIDC/Responses API provider), `anda_code_mode/` (Python Code
  Mode sandbox & shell risk classifier), and `anda_mib/` (MIB evaluation
  adapter); the workspace root is `Cargo.toml`.
- The package uses Rust edition 2024 and workspace-managed dependencies.
- Put shared dependency versions in the root `Cargo.toml`, then reference them
  from `anda_bot/Cargo.toml`.
- Source builds track the KIP 2.0 stack (Brain 0.16 with its Memory Interface
  and `autonomous` runtime, DB 0.15, Nexus 0.18, KIP 0.17, Core 0.19, Engine
  0.23). Move Brain, Nexus and DB together: a mismatch compiles two copies.
  These crates resolve from crates.io. When using local Cargo patches for
  development, verify with `cargo metadata` that Brain, Engine and the server
  share the same types.
- With the embedded host, Formation windows are Memory Interface `observe`
  intents keyed by conversation, window and attempt; keep that key stable so a
  retry replays its receipt, and keep recall's barrier bounded. Brain refuses a
  source of more than 16 messages or 1 MiB, so longer turns go out as several
  windows (`engine/agent/formation.rs`).
- Brain HTTP accepts Engine `KipArgs` (no `kip`, top-level `dry_run`) and returns
  KIP 2.0 responses; native Rust execution uses `anda_kip::Request`. Application
  tools use `util::tool_response::ToolResponse` and preserve their existing wire
  format.
- Install optional `brain.runtime_config` before the first Space load. Preserve
  authenticated caller mappings for inbox access; do not proxy a user through
  the global Bot identity or expose independent outcomes as a model tool.
- `learning` and `mib` are separate optional features. Compiling either does not
  enable automatic learning or complete MIB cost accounting.
- Keep `RUST_MIN_STACK=16777216` on Rust test commands: unoptimized async
  frames of the embedded Brain can exceed Rust's default debug test-thread stack.
  Release code must fit the 2 MiB default worker stack: keep the
  `crate::util::boxed` inlining barriers where a subsystem is entered (WebSocket
  methods, nested agent runs, system-instruction building, side commands).
- The executable entrypoint is `anda_bot/src/main.rs`; daemon lifecycle is in
  `anda_bot/src/daemon.rs`; config parsing lives under `anda_bot/src/config/`.
- Engine-facing behavior is mostly under `anda_bot/src/engine/`; IM channel
  behavior is under `anda_bot/src/channel/`; cron is under `anda_bot/src/cron/`.
- Prefer typed structs, `serde`/`serde_saphyr`, and existing request metadata
  helpers instead of ad hoc JSON/string parsing.
- AndaDB writes are durable when they return. Do not flush after them: the daemon
  flushes the bot database periodically and closes it on shutdown. Use
  `save_extension*` for collection extensions; `set_extension*` alone waits for a
  flush.
- Open conversation collections with `conversation_index::connect_conversations`.
  Its index leaves out the latest tool steps until a message follows them;
  `Conversations::connect` alone indexes the whole conversation on every step.
- Declare `Tool::effect` on model-facing tools: the runner runs `Mutating` calls
  of one turn alone and in order. Tool wrappers must forward it, or the inner
  tool's declaration is lost. `util::tool_effect::effect_by_args` covers tools
  whose arguments decide.
- When adding persisted fields to DB-backed structs, check schema versions,
  indexes, compatibility defaults, and tests.

## Channel And Identity Invariants

Channel code has security and routing implications. Preserve these invariants:

- `ChannelMessage.external_user` is the runtime signal for untrusted external IM
  senders. External users must not be treated as the owner or a trusted partner.
- `ChannelRuntime` routes channel conversations by `(channel, reply_target,
  thread)`. Preserve `thread` when a platform has a conversation/thread/session
  identifier.
- A session turn runs with the permissions of one `Party`: the owner, external
  users, one cron job or one MCP event automation. The session runner never
  batches the inputs of two (`hold_other_party` in `engine/agent/runner.rs`), and
  the owner's request metadata applies again when another party's turn ends.
  Work that outlives its turn (background tasks, goals) records its `RunScope`
  and goes on with it.
- For WeChat, `session_id` is the safest available discussion-space marker in
  the current SDK boundary. Preserve it into `thread` and request metadata when
  maintaining family-mode or group-chat behavior.
- If `allow_external_users` is changed for any channel, review config structs,
  `anda_bot/assets/config.yaml`, README examples, docs, prompt wrapping, memory
  attribution, and targeted channel tests together.
- Replies must return to the original route. Keep `reply_target`, `thread`, and
  request metadata synchronized across channel receive, agent execution, cron
  follow-ups, and completion hooks.

## Frontend And Docs

- Use pnpm for JavaScript subprojects; the workspace is declared in
  `pnpm-workspace.yaml`.
- Prefer `pnpm --dir <subproject> ...` commands because package names may not be
  stable enough for filter-based commands.
- `website/`, `chrome-extension/`, and `desktop/` are Svelte projects. Follow existing
  component, store, and styling conventions.
- `docsite/` is Docusaurus. Keep install commands, release URLs, channel
  examples, and Brain terminology aligned with the top-level READMEs.
- For UI work, verify responsive behavior and keep localized strings in sync
  with existing `_locales` or Docusaurus `i18n` files.

## Useful Commands

Rust:

```bash
cargo fmt
RUST_MIN_STACK=16777216 cargo test -p anda_bot -- --nocapture
cargo clippy --workspace --all-targets --all-features
RUST_MIN_STACK=16777216 make test
make lint
```

Targeted Rust tests:

```bash
RUST_MIN_STACK=16777216 cargo test -p anda_bot external_user -- --nocapture
RUST_MIN_STACK=16777216 cargo test -p anda_bot wechat_thread -- --nocapture
```

Chrome extension:

```bash
pnpm --dir chrome-extension check
pnpm --dir chrome-extension test
pnpm --dir chrome-extension i18n
pnpm --dir chrome-extension build
```

Website:

```bash
pnpm --dir website check
pnpm --dir website test
pnpm --dir website lint
pnpm --dir website build
```

Desktop:

```bash
pnpm --dir desktop check
pnpm --dir desktop test
pnpm --dir desktop build
```

Docs:

```bash
pnpm --dir docsite typecheck
pnpm --dir docsite build
```

Run only the checks that match the files touched, then broaden verification when
the change crosses runtime boundaries or public contracts. For instruction-only
changes, review the content and run `git diff --check`; builds and runtime tests
are unnecessary unless the change also affects executable behavior.

## Known Environment Notes

- Full Rust tests may start local HTTP services. In sandboxed environments,
  failures like `PermissionDenied: Operation not permitted` during local bind
  setup can be environmental; preserve the exact failure text in reports.
- Some commands require network access or preinstalled dependencies. If
  dependency installation is needed, ask before changing the environment.
