# Changelog

All notable changes to Anda Bot.

## [Unreleased]

## [0.19.0] — 2027-01-02

### Added

- **Built-in offline TTS (`anda_tts`) enabled by default**: bundled bilingual Mandarin + English neural speech synthesis (`anda_tts` 0.1.1 with `suqing`, `linxi`, and `luchuan` FiLM voices) now serves as the default `tts` provider out of the box, with live LLM turn prewarming, 24 kHz mono WAV synthesis, backpressure-aware 24 kHz PCM16 frame streaming with instant cancellation, and voice/speed/volume/Markdown-filter controls in Settings.
- **Built-in offline STT (`anda_tinyasr`) as default transcription provider**: added the zero-dependency pure-Rust `anda_tinyasr` workspace crate (INT4 Zipformer/Zapformer, Silero VAD, 78-language `tinylid`, and `tinypar` paragraphing) along with pure-Rust WAV/sinc 16 kHz decoding (plus optional `ffmpeg` decoding for Opus/MP3/M4A/FLAC/WebM) and a versioned singleflight model manager into `~/.anda/models/tinyasr` with air-gapped archive support and LRU caching. `transcription.default_provider` now defaults to `tinyasr` (keeping `enabled: false` until turned on), sharing one runtime across `transcribe_audio` and streaming `voice/asr_*` live captions with Aho-Corasick hotword biasing, stateful streaming caches, progressive language switching, and AVX2/AVX-512/NEON SIMD kernels.
- **Mid-paragraph `$skill` references, prompt chips, hovercards, and quote pills**: `$skill-name` mentions now work mid-paragraph (outside code blocks, inline code, math, and identifiers), can appear multiple times, and combine with `/goal`, `/steer`, `/new`, and `/skill` across the Rust engine, TUI, Anda Desktop, and Chrome extension. Desktop and the Chrome side panel add synchronized composer highlighting, inline prompt/skill chips with top-layer `popover="hint"` hovercards that jump straight into Skills, collapsible user quote pills, and inline composer quote chips with Backspace removal; the TUI highlights commands, `$skill-name` mentions, and quote lines.
- **Expanded Python Code Mode stdlib and typed registration**: exposed zero-I/O pure-compute stdlib modules (`base64`, `csv`, `decimal`, `difflib`, `fnmatch`, `fractions`, `gzip`, `hashlib`, `hmac`, `io`, `ipaddress`, `random`, `statistics`, `tomllib`, `unicodedata`, `urllib.parse`, `uuid`, `zlib`, and `zoneinfo` via bundled `jiff` tzdb), concurrent `read_files(paths, binary=False)`, extended `pathlib.Path` helpers, and `Literal[...]` / `Optional[T]` / `List[T]` parameter annotations in `code_register`.
- **Governed memory query filters and erasure inspection**: added optional `state`/`kind` filters on `RecordQuery`, `state`/`direction` filters on `EntityQuery`, `entity_type` filtering on `EntitySearchQuery`, and `Host::erasure_plan` / `MemoryService::erasure_plan` in `anda_brain_product`.

### Changed

- Bumped `anda_bot`, `anda_brain_product`, `anda_chatgpt`, `anda_code_mode`, `anda_mib`, Anda Desktop, the browser extension, and the Computer Use native helpers to `0.19.0`.
- Extracted `anda_chatgpt`, `anda_code_mode`, and `anda_brain_product` into dedicated Cargo workspace crates alongside `anda_tinyasr` and simplified core runtime, Office skill schemas, and Desktop Dynamic Island (rewritten in declarative Svelte 5 with extracted 6-locale JSON dictionaries).
- Accelerated Python Code Mode warm execution (~35.5 ms → ~0.71 ms) via build-time frozen `guest.py`/stdlib bytecode, a 4-slot pre-warmed standby worker pool, native Rust `native_json`/`_csv`/`base64`/streaming `hashlib`/`_stats` fast paths, separated read-only (32) vs mutating (4) `parallel()` lanes, and single-frame direct `open()` / `pathlib.Path` reads up to 4 MiB; hardened `shell_policy` against quote concatenation, POSIX backslash escapes, `cmd /C` / `powershell -Command` wrapping, clustered `sed`/`awk` flags, `awk` `|`/`>` pipes and `ENVIRON` access, git config/exec flags, unquoted subshells, sensitive `args.cwd` paths, and `args.env_keys` auto-allow while statically allowing simple read-only `|`/`&&` pipelines.
- Accelerated and hardened `anda_brain_product` memory hot paths: batched candidate entity claim lookups into one KIP request, pre-parsed static KIP ASTs, added bounded terminal-formation caching and bounded concurrency, switched gate/grant locks to `RwLock`, dropped deleted conversations during `ActivityStore` reconciliation, pruned settled receipts before `MAX_AFTER`, verified `input_digest` on `remember` idempotency keys, added a 30s default HTTP timeout, and serialized per-caller attention cursor reads.
- Hardened TinyASR `.tzf`/ONNX/`tinylid` header validation and non-finite PCM sanitization, improved unspaced-script (CJK/Thai/Khmer) live tail trimming and short voiced command rescue, and fed real inter-sentence pause durations to `TinyPar`.
- Updated Rust dependencies (`anda_brain` 0.16.1, `anda_engine` 0.23.1, `anda_db` 0.15.1, `anda_cognitive_nexus` 0.18.1, `anda_kip` 0.17.1, `anda_tts` 0.1.1, `jiff` 1.2.0, `jsonschema` 0.68.0) and frontend/docsite packages (Electron 45.8.3, Svelte 5.64.0, SvelteKit 3.7.1, Vite 8.4.6, `svelte-check` 4.8.2, `wrangler` 4.177.0), while keeping `website` on `@sveltejs/adapter-cloudflare` 8.x for Cloudflare Pages and keeping Svelte projects on TypeScript `~6.0.3` alongside `@typescript/native` `~7.0.2`.

### Removed

- Retired the legacy `anda_launcher` binary, pre-v0.10.5 workspace/token/skill migration shims, and the CLI local hardware voice stack (`anda voice`, `cpal`, `wasmi`, `ten_vad`).

### Fixed

- Re-aligned Code Mode's `pymath` with RustPython's `malachite-bigint` 0.12.0 in `Cargo.lock`, removing duplicate `malachite-{base,bigint,nz}` 0.14.0 entries after dependency updates.
- Fixed regressions from the runtime simplification and crate split: Windows `install.ps1` process stopping, pre-v0.17.1 WeChat token migration out of the channel workspace, owner `recall_memory` scoping in external-opened group chats, non-blocking `ask_user_choice`, extended-precision `math.sumprod`, and Dynamic Island elapsed timer, approval language refresh, caption end-scrolling, and keyboard Stop access.
- Fixed `shell_policy` gating for quoted `awk` pipes/redirects (`|` and `>`) and preserved visible entities in `anda_brain_product` when state/direction filters match zero claims.
- Kept Enter in the prompt command panel sending normally past disabled status rows (so mid-paragraph `$HOME` or `$100` at the caret does not block submit) and refreshed shared prompt skill lists when reopening the panel after an initial load failure.

## [0.18.2] — 2027-01-01

### Added

- **Multi-window Computer Use leases**: select up to three distinct windows in a single grant (via **Select multiple** in the floating bar or **Choose another window** in system dialogs), with the first selection as the primary window. Observations, confirmations, input receipts, the active outline overlay, and unverified write tracking stay scoped to each window slot as the task switches targets.

### Changed

- Bumped `anda_bot`, `anda_mib`, Anda Desktop, the browser extension, and the Computer Use native helpers to `0.18.2`.
- Separated idle display notch discovery (`displays`) from permission checks so starting or showing the idle Dynamic Island no longer probes macOS accessibility or capture permissions; **Settings → Runtime → Computer Use** now shows per-row permission actions, distinguishes pending helper Screen Recording access from Desktop's grant, and refuses foreground input without preflighted post/listen event permissions.
- Refined the floating pill and Dynamic Island layout, shared sizing constants, smooth transitions, and localized copy (including scope/modality summaries and model labels), and avoided reloading the HUD overlay when its ring markup is unchanged.
- Kept Anda's chat and detached panels hidden when a Computer Use task finishes or hands off so the target window remains in view until you reopen Anda from the bar, tray, or Dock; cancelling the picker leaves windows in place.
- Opening voice from the Dynamic Island / floating pill (via its microphone button or global shortcut) now enters hands-free continuous conversation mode by default; pressing the shortcut again, clicking **Hands-free**, or clicking cancel ends it.

### Fixed

- Kept a later unverified follow-up step from being cleared as verified when another window's pending write is confirmed by propagating the unverified taint to the remaining pending writes (`settle_confirmed_write`).

## [0.18.1] — 2027-01-01

### Added

- **Settings → Appearance → Keep visible when idle** (on by default) and new tray menu toggles keep the compact Dynamic Island / floating pill on screen even when no sessions are running, with one-click voice and open-window controls plus instant switching between top Dynamic Island and floating pill.
- **Settings → Runtime → Enable Computer Use** lets you toggle `computer_use.enabled` directly in `config.yaml` and restart the Anda daemon in one click, with live service/helper status and automatic permission refresh when returning from System Settings.
- **Settings → Appearance → Voice shortcut** adds an interactive global hotkey recorder with conflict detection and reset-to-default support (pausing the active global shortcut while recording).

### Changed

- Bumped `anda_bot`, `anda_mib`, Anda Desktop, the browser extension, and the Computer Use native helpers to `0.18.1`.
- Changed the default global island voice hotkey from `Cmd/Ctrl+Shift+Space` to `Alt+Shift+Space` (`⌥⇧Space` on macOS) to avoid conflicting with macOS system voice / AI shortcuts.

### Fixed

- Opening macOS Accessibility or Screen Recording settings from Desktop now triggers native macOS TCC registration prompts (`isTrustedAccessibilityClient(true)` / `CGRequestScreenCaptureAccess()`) only when not already granted, respawns an idle helper on manual permission checks so refreshed TCC status is read immediately, and re-registers updated capabilities with the daemon without restarting Desktop.

## [0.18.0] — 2026-12-31

### Upgrade notes

- **Back up `~/.anda` before upgrading.** Stop Anda first. The first start on `anda_brain` 0.16 installs the updated `cognitive-memory@2.0.0` schema package revision (`sha256:d28de430…`), after which older Anda releases cannot reopen the store.

### Added

- Added opt-in **Computer Use** (`computer_use.enabled: true` in `config.yaml`, `computer_task` / `computer_status`, and `anda computer doctor|status|stop|sandbox`). Tasks run through an isolated subagent with window-scoped owner leases, native macOS/Windows/Linux helpers, an accessibility → local OCR → hybrid screenshot → 1:1 zoom perception ladder, zero-copy `value_ref` text input, verified write readback with 24-hour WAL receipts, a `Cmd/Ctrl+Shift+Esc` emergency stop, and optional sandbox-only execution for unattended `/goal` and cron runs.
- While Computer Use works, Anda Desktop hides its own windows and floats a small bar over the desktop. The bar asks for the window and for confirmations, shows the current step, stops the task and opens Anda, without taking keyboard focus. **Settings → Runtime → Collapse window to floating pill bar** turns it off.
- **Dynamic Island for running sessions** in **Settings → Appearance** (on by default) keeps that bar on screen while sessions run, at the top edge or floating. It lists the sessions with their current step, stops or opens one, and answers approvals and choices in place, with the same details as the card in the chat.
- Talk to Anda from that bar: its microphone button or `Cmd/Ctrl+Shift+Space` records a message for the open chat, with live captions where the speech provider streams them, hands-free mode and spoken replies. The microphone stays off until then. **Settings → Appearance → Global shortcut for island voice** turns the shortcut off.

### Changed

- Bumped `anda_bot`, `anda_mib`, Anda Desktop, the browser extension, and the Computer Use native helpers to `0.18.0`.
- Synced the embedded KIP 2.0 stack to `anda_brain` 0.16, `anda_engine` / `anda_engine_server` 0.23, `anda_cognitive_nexus` 0.18, `anda_kip` 0.17 (KIP `3907db7`), and `mimalloc` 3.7.3.
- New sessions now start from a deterministic, model-free `recall({ mode: "resume" })` briefing (`KIP2-MIF-022`) combining pending memory attention with in-scope working state, constraints, open commitments, insights, skills, and core entity beliefs; the attention cursor advances only when every returned attention item fits in the briefing.
- Enabled periodic background Maintenance auto-sleep (`AutoSleepConfig::local_daemon_default()`) in the local daemon, configurable or disableable via `brain.auto_sleep` in `config.yaml`.
- Exposed `GET /health` and the Brain Memory Interface HTTP endpoints (`/v1/{space_id}/memory`, `/sources`, `/receipts/{receipt_ref}`, `/plans/{plan_ref}`, `/attention`, `/v1/{space_id}/memory_status`) on the embedded Brain router, rejected host-only `CONTROL` operations at the HTTP KIP boundary, and forwarded inline-media window pruning hooks through `LiveBrainCompleter`.

### Fixed

- Removed Chrome-specific wording from browser extension runtime error messages and store permission justifications for Microsoft Edge Add-ons compliance, and treated `edge:` and `extension:` URLs alongside `chrome:` URLs during page navigation checks.

## [0.17.1] — 2026-12-25

### Added

- `anda memory backfill` lists conversations whose past memory formation was refused, without calling a model, and `anda memory backfill run` (`--conversation`, `--limit` or `--all`) submits them on demand.

### Changed

- Bumped `anda_bot`, Anda Desktop, and the Chrome extension to `0.17.1`.
- Starting Anda no longer resubmits refused past memory formations in the background, avoiding unexpected model token use at startup.
- External IM users can chat, send voice messages and attachments, and use the MCP servers opened to them. Files, the shell, the browser, skills, `/goal`, scheduled tasks, memory and past conversations are for the owner only, and external users cannot `/stop`, `/cancel`, `/new`, `/steer` or `/side` an active session.
- When the owner and external users write in the same thread, Anda answers each sender in a separate turn with separate memory attribution, so no sender uses another's permissions or identity.
- Cron jobs and MCP event automations that report into an existing chat also run in turns of their own. A job no longer gives the owner's current turn full access, a message from the owner no longer gives an event run the owner's approval mode, and neither can replace another party's active `/goal`.
- `anda models reload` also changes Brain's model. Restart Anda if the new model has a smaller context window.
- WeChat sign-in tokens are kept under `~/.anda/credentials/channels`. Existing ones are moved there.
- File tools no longer write to the skills directory. The agent edits the `SKILL.md` of a personal skill through `skills_api`, and other files through the shell.
- Python Code Mode keeps a worker ready, so scripts start faster.
- Anda removes the empty folders that deleted records leave in its database directory. It does so at startup, at most once a week.

### Fixed

- Commands and MCP calls that need approval fail at once in IM chats, which cannot show approval cards, instead of waiting ten minutes.
- Lark and Feishu webhooks are acknowledged before attachments are downloaded.
- A cron job in a chat reports its own answer, and finishes even while the owner's background task or goal goes on there.
- Chats opened by an external user, a cron job or an MCP event automation return to the owner's session scope when that turn ends.
- Recovering from a failed tool turn keeps long-term memory boundaries aligned with later turns, including after a conversation is compacted.

## [0.17.0] — 2026-12-24

### Upgrade notes

- **Back up `~/.anda` before upgrading.** Stop Anda first. The new storage release opens existing databases without a migration step, but older Anda versions cannot open them afterwards. The first start converts text indexes and takes longer.
- `skills_read` replaces the `skills_manager` tool. Rename it in the `allowed-tools` of your own delegated skills and in saved Python tools. The bundled skills are updated.
- `read_file` takes a 1-based `start_line` instead of `offset` and returns `next_start_line`, and `edit_file` no longer accepts `limit`. Update saved Python tools that pass them.
- The gateway accepts only bearer tokens signed by a configured user. Signed `ic-auth-*` envelopes return `401`, even next to a valid token.

### Added

- The agent, side questions, delegated skills and attachment analysis can use `read_output` to page through or search the complete text of a shortened tool result instead of running the tool again. Outputs last for the current run.
- Python Code Mode reads and writes files with `open()` and `pathlib.Path`, under the same access rules as `read_file` and `write_file`, and supports `json.load` and `json.dump`. Appending works on the writable workspace and stops before writing when the existing content cannot be kept exactly, such as a file that is not UTF-8.
- Python Code Mode can import `bisect`, `calendar`, `copy`, `html`, `string`, `textwrap` and `typing`, and `datetime.strptime` works.

### Changed

- Bumped `anda_bot`, Anda Desktop, and the Chrome extension to `0.17.0`.
- Updated to Anda Core 0.19, Engine 0.22.1, Engine Server 0.22, Brain 0.15, AndaDB 0.15, Cognitive Nexus 0.17, KIP 0.16.3, `rmcp` 3.17, and `ic_auth_types` 0.11.1 without its default features.
- Removed `anda_web3_client` and with it the Internet Computer agent, Candid and canister crates. The bot's identity and existing principals stay the same.
- Tool calls that change state now run one at a time, in the order the model asked for them, while reads still overlap. This covers shell commands, file edits, browser input and navigation, IM messages, cron jobs, MCP settings and automations, bookmarks, local skills, resource downloads and Python Code Mode.
- Cron jobs, bookmarks, resources, channel history, MCP event automations and memory activity no longer flush the database after each write. The daemon flushes it every five minutes and closes it on shutdown.
- `tools_search` returns names with one-line descriptions, and `tools_select` returns the schemas. The agent's instructions follow this order.
- Saving a long conversation after each step no longer indexes all of it again. Tool calls and outputs of a running turn become searchable with the answer.
- Python Code Mode keeps no recovery receipts for calls that only read, so they no longer wait for the disk, and stopping such a script no longer holds back later tools. Receipts of other calls are appended to a log, which waits for the disk once per call instead of several times.
- The agent reads past conversations in parts. A search lists the matching messages of each conversation instead of returning all of them, and `GetConversation` reads one page at a time from a given message. `conversations_api` no longer offers the agent `GetConversationDelta` and `BatchGetConversations`; clients and saved Python tools can still call them.
- Python Code Mode parses JSON natively, accepts up to 8 MiB of tool results at a time and runs four to eight scripts at once instead of two.
- Removed search indexes on channel messages and resources that nothing queried, and limited the in-memory cache of newly created databases to 256 MiB each.
- Commands that name a path outside the workspace through an option, a variable or `~`, and Git or `rg` options that can write files or run programs, now need approval.
- The configured `https_proxy` also covers web page fetches and MCP connections, including MCP sign-in.

### Fixed

- Python Code Mode no longer loses results. A `parallel` result that is too large fails alone, a final result over 32 KiB comes back with its size and beginning, failed scripts report what they printed, and iterators such as `dict.values()` can be returned.
- Python Code Mode names the CPU or memory limit that ended a script, includes the expected parameters when a tool rejects its arguments, runs code under `if __name__ == "__main__":`, and returns the output that saved functions print.
- Turns with more than 16 messages reach long-term memory. Brain refused them whole, and a refused window also held back the rest of its conversation. Anda now sends them in parts and, on the first start, submits the refused ones again in the background; this uses the memory model and can take a while.
- Tools the agent called through `tools_call` stay usable after a long conversation is summarized. It no longer has to select each of them again.
- The `/goal` progress check sees which tool produced a result when the agent called it through `tools_call`.
- `/goal` works in conversations that do not write to memory, and no longer checks progress over and over while background tasks are still running. A new message still leads to a check once it is handled.
- Fetching web pages works behind a proxy whose DNS returns placeholder addresses.
- Conversations interrupted by a restart no longer stay marked as working, including IM chats interrupted before their first message was saved.
- A new conversation starts even when memory cannot be read. The agent is told that memory is unavailable.
- IM chats keep their conversation across a daemon restart. The route bindings were never stored, so each chat started a new conversation after every restart.

## [0.16.8] — 2026-12-22

### Added

- Added a one-click hands-free voice button in the empty text composer for Anda Desktop and the Chrome side panel to jump straight into continuous voice conversation with spoken replies enabled.
- Added inline setup warnings in Settings → Agent configuration whenever a speech-to-text or text-to-speech provider is configured while `enabled` is still `false`, with a one-click **Enable now** action (when `default_provider` matches a configured provider) and a **Restart Anda** footer button in Anda Desktop after saving changes.

### Changed

- Redesigned the voice input area in Anda Desktop and the Chrome side panel from a tall dark card into a compact single-row inline voice bar matching the composer's light and dark themes, featuring a live 5-bar level equalizer, inline recording status and transcript, responsive narrow-pane controls, and a setup link to Settings when Anda speech is disabled.
- Clarified enabling `transcription.enabled` and `tts.enabled` in `README.md`, `README_cn.md`, and the localized documentation configuration guides.
- Bumped `anda_bot`, Anda Desktop, and the Chrome extension to `0.16.8`.

### Fixed

- Disabled Chromium's non-functional `webkitSpeechRecognition` in Electron so Anda Desktop no longer falls back to offline browser speech errors or displays an unusable Browser/Anda provider toggle.
- Refreshed missing daemon speech capabilities before opening voice mode or starting hands-free recording, kept status notices (such as the 120-second cap) visible above live transcripts, and kept the disabled speaker tooltip readable on hover.
- Preserved deliberately stopped daemons when saving configuration offline in Anda Desktop, verified the new daemon instance on restart with inline error reporting, and ensured one-shot Settings navigation requests do not re-trigger on subsequent edits.

## [0.16.7] — 2026-12-21

### Added

- Added DeepSeek speech synthesis (`tts.deepseek`, `stella`/`tide` voices, optional Markdown filtering, WAV attachments, and 24 kHz PCM streaming) and speech recognition (`transcription.deepseek`, 16-bit PCM WAV or Ogg Opus up to 8 MiB / 120 seconds), defaulting to `DEEPSEEK_API_KEY` on `https://api.deepseek.com`.
- Added hands-free conversations in Anda Desktop, the Chrome side panel, and `anda voice --continuous`. TEN VAD detects speech locally, with an adaptive energy threshold as a fallback. Anda keeps 300 ms of audio before speech starts and caps each turn at 120 seconds.
- Added two-stage interruption. Playback volume drops when you start speaking and recovers after a brief noise. Sustained speech stops playback and redirects an active agent turn through `/steer`. Adaptive echo cancellation helps distinguish your voice from the speaker output.
- Added live captions through StepFun (`transcription.stepfun.stream_url`) and OpenAI Realtime Transcription (`transcription.openai.stream_url`). Hands-free mode adjusts the pause before submitting based on punctuation and hesitation. Desktop and Chrome also support live captions during manual recording. Only the final transcript reaches the agent, with a WAV retry if streaming fails.
- Streaming chat models can start speaking before the reply is complete. DeepSeek streams over WebSocket, OpenAI and StepFun stream PCM, and Desktop and Chrome prefetch encoded audio from Edge and Google. Live playback filters out reasoning tags, fenced code, URLs, and Markdown formatting.
- Added optional `tts.voice_effort` to adjust reasoning effort for spoken replies independently of text chat. The shared settings panel lets you configure speech providers, live transcription, and voice effort.

### Changed

- Updated `anda_engine` to `0.21.1` (adding provisional completion text observation), re-aligned `pymath` on RustPython's `malachite-bigint` `0.12.0` in `Cargo.lock`, and bumped `anda_bot`, Anda Desktop, and the Chrome extension to `0.16.7`.
- Reduced delays between turns by opening transcription connections early, starting playback with a shorter phrase, and preparing the next phrase while the current one plays. The CLI reuses its microphone and playback connection across turns and plays DeepSeek, OpenAI, and StepFun PCM directly.
- Desktop and Chrome convert recordings to 16 kHz mono when WAV is needed. Hands-free mode plays a brief cue when a turn ends. Manual live recording stops at 120 seconds and waits for **Send**.

### Fixed

- Aligned Anda Desktop sidebar chat titles flush left when no leading state icon is shown, preserving screen-reader state labels on the row button.
- Fixed long spoken replies cutting out when playback lagged behind generation or a keepalive ping arrived. Playback continues across tool calls, respects DeepSeek's idle timeout, and preserves ordinary `<` text and text after an unmatched `[`.
- Kept concurrent audio reads, uploads, and transcription commits in order. Uploads respect the 32 KB chunk limit. Interruptions release prefetched audio without evicting active reads on a shared connection.
- Updated OpenAI Realtime transcription to use `session.update` and preserve 24 kHz resampling across audio chunks. Late captions from a previous turn no longer shorten the next turn's pause.
- Fixed Chrome manual recording bypassing live transcription. Cancelling while awaiting microphone permission or a final transcript now releases the pending session. Microphone errors no longer display `[object Event]`.
- Fixed the CLI replaying an interrupted reply on the next turn or using a stale playback rate after reconnecting.

## [0.16.6] — 2026-12-20

### Added

- Desktop and the Chrome side panel support a composer message queue while a run is active. Submitting a follow-up (`Enter` or `Cmd/Ctrl+Enter`) adds it to a per-chat queue above the composer instead of colliding with the running turn, while immediate commands (`/stop`, `/cancel`, `/new`, `/clear`, `/steer`, `/side`, `/btw`) still send right away. Queued items can be edited back into the composer (preserving any current draft), removed, cleared, or sent immediately via `/steer`, and automatically dispatch in order when the active turn completes cleanly (pausing on stop, failure, or pending approvals, and staying active while a resumed follow-up is in flight).

### Changed

- Anda Desktop moves the sidebar's running-chat spinner into the right-hand menu button slot (showing the spinner while idle and switching to the three-dot menu icon on hover, keyboard focus, or when open).
- Refined the shared composer and Desktop toolbar: starts at a single-line textarea height with native `field-sizing: content` auto-growth, moves the Desktop workspace folder picker into the composer toolbar, harmonizes pill styling and narrow-pane responsive collapsing, focuses the input when clicking empty space inside the composer card, and smooths the memory toggle transition.
- Bumped `anda_bot`, Anda Desktop, and the Chrome extension to `0.16.6`.

### Fixed

- Kept UI-only `$action` approval and choice cards out of model `chat_history` (preserving them exclusively in persisted `Conversation::messages`), dropped obsolete runner action-history handling, and enforced immediate `ToolCall`/`ToolOutput` adjacency when restoring persisted conversations (merging consecutive tool messages and dropping orphaned outputs or reasoning-only remnants). This fixes model-switching failures after approval cards or interrupted tool rounds on providers with strict `tool_use`/`tool_result` adjacency checks.
- Stopped automatically prepending `/new ` in Desktop, the Chrome side panel, and `anda agent run --memory-mode`; `/new` is now sent only when explicitly typed by the user, and the composer's Anda Brain memory toggle locks once a conversation has started. Bare `/new` now persists a backward-compatible `fresh` marker on daemon `SourceState` so the next plain message starts a standalone conversation with the selected `meta.memory_mode` without restoring the detached session across refreshes, restarts, TUI, or voice.

## [0.16.5] — 2026-12-18

### Added

- Desktop and the Chrome side panel can quote conversation text. Select text and press Quote (`⌘L` / `Ctrl+L`) or Side Question (`⌘E` / `Ctrl+E`), or use a message's quote action. Quotes appear as expandable chips above the composer and are sent as Markdown blockquotes after any leading `/side`, `/new`, `/goal`, `/steer`, `/skill <name>` or `$skill` command. Desktop keeps unsent quotes in each chat's draft.
- `file://` links and inline code that clearly names a file show a file-type icon. Clicking one opens the file in the Desktop Files panel; the Chrome extension copies the path instead. Clicks that end a text selection are ignored. A Markdown image that points to a local `file://` path appears as a file link and is never loaded.

### Changed

- Updated to Anda Engine and Engine Server 0.21.0, Web3 Client 0.22.0, Brain 0.14.1 and `rmcp` 3.16.0. Recall uses Brain's strict parameter schema and validates budgets before waiting for pending memory processing.
- Added `search_content` to the read-only file tools for trusted users. Recursive search reaches additional project directories only in `full_access` mode. File searches respect `.gitignore` by default. `edit_file` now requires a unique match unless given a positive `limit` or `replace_all: true` with `limit: 0`.
- Long sessions fold older large tool outputs in model requests while preserving the host transcript. The terminal and goal supervisor use the text preview for media results. Code Mode still receives structured data. Brain keeps structured KIP results for citations across context handoffs.
- HTTP MCP servers accept an optional `oauth.expected_issuer`. Sign in again if a stored grant has no matching issuer. Only scopes granted by the same authorization server carry over when requesting additional access.

## [0.16.4] — 2026-12-15

### Added

- Anda Desktop introduces a Claude Code-style collapsible side panel (`Cmd/Ctrl+Shift+P`) with tabbed canvas panes, a launcher showing Changes (with repository diff line counts), Browser, Files, and Terminal, panel-level maximize and drag-to-split/tab controls, and a lazily loaded **Files** workspace tree with Git-ignored dimming, file filtering, and read-only previews.

### Changed

- Updated Rust dependencies to Anda Core 0.18, Engine and Engine Server 0.20, Web3 Client 0.21, Brain 0.14, `cose2` 1.0, `serde-saphyr` 3, `ic_auth_types` 0.11, `ic-ed25519` 0.7, and `rmcp` 3.14. Brain 0.14 moves the runtime API, Watch/attention scheduling, Recall receipts and the consequence loop behind its `autonomous` feature, which Anda Bot now enables. Without `brain.runtime_config`, Brain 0.14 no longer writes trace-only Recall receipts for free-form Recalls.
- Sped up runtime and Brain hot paths: embedded CWT Brain reads (`brain_status`, `execute_kip_readonly`, `formation_conversation`, `self_knowledge`, and existing `user_info`) now run in-process via `AppState::check_auth` and `Space`; session instruction building reads `AGENTS.md` outside the memory epoch lock and fetches self knowledge and user profile concurrently; `AndaBot` session reads use shared read locks; idle session runners wait on exact deadlines with instant wakeups; startup self-check skips stale terminal source bindings; MCP event ticks read in-memory server views instead of rehashing `mcp.json`; and release builds compile CPU-hot crates (`anda_bot`, `anda_db`, `anda_db_tfs`, `anda_cognitive_nexus`, `rustpython-vm`, `serde_json`) at `opt-level = 2`.
- Sped up Code Mode execution: `parallel()` batches prepare journal receipts in one atomic write, each worker VM compiles `guest.py` once and sends encoded IPC JSON frames without double serialization, and macOS workers close only open descriptors via `/dev/fd`.
- Sped up Desktop, TUI, and transcript rendering: Desktop opens `/ws/app/v1` directly with parallel `capabilities` and `initialize` negotiation (falling back to `/ws/engine/default` only for legacy daemons), fast-paths Git branch lookup to a single `rev-parse` call for normal and detached worktrees, lazy-loads locale message bundles, and memoizes `editedFiles` per stable conversation group; both clients add LRU caching for Markdown and Mermaid rendering and `content-visibility: auto` on settled messages; the TUI subscribes to WebSocket `state/changed` pushes for immediate refreshes alongside its 2-second poll.
- Consolidated atomic file writes in `util::fs::write_file_atomically`, derived `known_skill_tools` from `agent::base_tool_dependencies()`, shared daemon RPC/model/action helpers between Desktop and the Chrome extension, removed unused frontend devDependencies and bookmark tokenizer setup, and bumped `anda_bot` and Anda Desktop to `0.16.4`.

### Fixed

- Re-aligned Code Mode's `pymath` with RustPython's `malachite-bigint` 0.12.0 in `Cargo.lock` again after the dependency update pulled in 0.14.0.
- Fixed runtime lifecycle and durability gaps: `CompletionRunner` errors now cancel pending action cards and clear active goals; `AndaBot::spawn_idle_monitor` holds a weak reference; `ChannelRuntime` serializes route-extension writes and cancels deferred IM reply retries on shutdown; `ActivityStore::reconcile` skips no-op flushes while still flushing newly indexed mappings when status refresh fails; async writes flush before atomic rename; Code Mode dispatch journals and desktop submission receipts keep full crash durability across replacements; and idle runners wake immediately for background approval cards and silent subagent exits.
- Fixed Desktop edge cases: failed `/ws/app/v1` handshakes on modern daemons no longer silently downgrade to receipt-less `agent_run`; closing an individual desktop PTY terminal now falls back to `kill()` after 3 seconds; `BrowserService` cleans up tabs and contexts only when chats are actually deleted and tightens relative local-file path checks; `GitService::branch` distinguishes `.git` directories from worktrees; and tilde-fenced Mermaid diagrams re-layout on viewport width changes.

## [0.16.3] — 2026-12-07

### Changed

- Updated Rust dependencies to Anda Engine 0.19.1, Anda DB 0.14.4, Object Store 0.14.2, KIP and Cognitive Nexus 0.16.1, `rmcp` 3.12.1, and `process-wrap` 11.0.0. Anda Engine 0.19.1 parses nested OpenAI Responses SSE error objects alongside flat fields, checks both `code` and `type` (including `too_many_requests`) for retryability, includes model names in stream aggregation errors, and retries transient request-phase I/O disconnects such as TLS `UnexpectedEof` without `close_notify`.
- Bumped `anda_bot`, Anda Desktop, and the Chrome extension to 0.16.3.

### Fixed

- Anda Desktop now emits immutable `change` snapshots when intentionally disconnecting for stop, restart, or runtime update (`control`, `stopForUpdate`, `startRuntime`) and tracks `instanceId` on `DaemonView`, so the renderer refreshes `activeModel` and state instead of displaying a stale pre-restart model (such as after a tray restart).
- Included the active model name in `CompletionRunner` error logs to identify which provider failed when a session errors before producing a message.
- Re-aligned Code Mode's `pymath` with RustPython's `malachite-bigint` 0.12.0 in `Cargo.lock`, removing the duplicate `malachite-{base,bigint,nz}` 0.14.0 entries introduced during dependency updates.

## [0.16.2] — 2026-12-03

### Changed

- Updated the runtime to Anda Engine and Engine Server 0.19.0, Brain 0.13.8, KIP and Cognitive Nexus 0.16.0, and Web3 Client 0.20.0.
- Upgraded Anda Desktop to Electron 45.5.0, the website to SvelteKit 3.4.1, and the docs to Docusaurus 3.10.2. The website uses Cloudflare adapter 8.0.4 to retain Pages deployment and local preview.

### Fixed

- Locked Code Mode's Python math library and RustPython to the same `malachite-bigint` 0.12.0 so functions that exchange Python integers compile together.
- Restored frontend type checks after the TypeScript 7 upgrade. Svelte tooling uses the TypeScript 6 compiler API alongside the native TypeScript 7 checker. The docs use TypeScript 7 directly.
- Updated the macOS release signing hook to call the `@electron/osx-sign` 2.x API and preserve the outer app's designated requirement.

## [0.16.1] — 2026-11-28

### Changed

- Updated to Anda Engine 0.18.3 and `rmcp` 3.12, bringing Gemini 4 `thinkingLevel` (`XHIGH`) and tool-image support, MCP Streamable HTTP session-expiry detection on HTTP 404, and stable tool lists across repeated `tools_call` proxy selections.
- Updated the default Gemini presets in `config.yaml` to `gemini-4-neon` and `gemini-4-hydrogen` with `effort: high`, and aligned `gemini-flash-lite-latest` to `effort: high`.
- Steered runtime prompts, skills, and documentation to prefer `tools_search` for schema discovery while retaining `tools_select` for capability-group expansion and exact batch selection, and added `tools_search` to default skill tools and `auto-research`.
- Aligned the CLI, Anda Desktop, Chrome extension, and website versions to 0.16.1.

## [0.16.0] — 2026-11-27

### Added

- Anda Desktop can receive numbered beta releases from **Settings → Runtime → Receive beta updates** when it manages the shared runtime. Stable is the default. Opting in includes newer stable releases, and opting out keeps the installed version until a higher stable version is available.
- The bundled skill catalog adds MCP development, offline web guidance and standalone web artifacts. The Word and slide tools can process revisions and preview layouts without an office suite.

### Changed

- Yiwen AI Limited signs the macOS desktop app, CLI and launcher. Macs running a version below 0.15.0 receive the original LDC-signed 0.15.0 bridge, then the Yiwen release on the next update check.
- Windows desktop releases require a timestamped Yiwen Authenticode signature on the app and NSIS installer. The release workflow supports Certum SimplySign and verifies the signed package before publication.
- The main agent starts with `tools_search` available. Tool discovery uses native tool additions where available and the Engine’s `tools_call` proxy on other models. Chat activity shows the target tool.
- MCP resources now support directory browsing and in-call input. Enable remote skill reads per server with `anda mcp options <id> --skills on`. OAuth connections support confidential clients, client metadata documents and incremental consent.

## [0.15.1] — 2026-11-23

### Added

- Code Mode scripts can import `re`, `math`, `datetime`, `collections`, `functools`, `itertools`, `operator` and `heapq`, and a script that ends with an expression returns its value. Dates in results and tool arguments become ISO strings. `datetime.strptime` is not available.

### Changed

- Anda Desktop and the Chrome side panel show the plan in the conversation instead of above the composer. The transcript reads from top to bottom: finished messages, the plan, then the work in progress. Open the working line to follow the calls still running. They stay open when they settle into the transcript.
- Grouped work rows say what the work did, such as “Ran 3 commands, read 2 files, and updated the plan”, instead of counting tool calls. A row with a single call also shows its command or path.
- When you continue a stopped Code Mode task, Anda reports the tool calls the run completed or left uncertain. Anda waits for your next reply before making new tool calls.
- Anda uses one `code_exec` script for work that needs many tool calls whose intermediate results it does not need to read, such as paging, details for many items, filtering or counting.

### Fixed

- macOS 0.15.1 uses the LDC signing bridge introduced in 0.15.0. Release packaging checks the app and bundled runtime against the current 0.15.x version.
- Anda Desktop shows the running call on the working line when the newest conversation group is still empty.
- Code Mode runs started by subagents no longer leave receipts that are later reported as interrupted. Interrupted runs with no completed or uncertain calls no longer wait for your reply, and a script waits up to 30 seconds for a busy worker instead of failing at once.
- Code Mode honors JSON formatting and decoding options and supports writing `print` output to Python file-like objects.
- Batch approvals keep the user's selections when a response fails and can be retried. Chat activity counts successful file operations by full path.

## [0.15.0] — 2026-11-20

### Added

- Python Code Mode is enabled by default when worker isolation is available. Use `code_exec` to compose tool calls and `code_register` and `code_list` to save and reuse typed functions in a workspace. Each call uses the current caller’s permissions and approval settings.
- To disable Code Mode, set `code_mode: { enabled: false }` in `~/.anda/config.yaml` and run `anda restart`. Existing explicit settings are respected, and saved functions remain available when the mode is re-enabled.

### Changed

- macOS 0.15.0 bridges the move from LDC Labs Limited to Yiwen AI Limited. Install this LDC-signed version before the first Yiwen-signed desktop update. The bridge uses a separate macOS update manifest so older users can still receive the LDC package. The shared `anda` runtime retains its identifier and microphone entitlement.
- Anda Desktop and the Chrome side panel group consecutive reasoning, tool calls and background updates into one collapsed row. The row shows the number of tool calls and failures. Expand it to read the reasoning or inspect a call’s input and output.
- Plans collapse when all steps finish or an approval or choice needs a response. Select the plan header to review the steps. The pending request keeps its controls above the composer and a short record in the transcript.
- The CLI, Anda Desktop and the Chrome extension share version 0.15.0. Source builds use the published Anda Engine 0.18.1 and require Rust 1.96 or newer. Build with `--no-default-features` to omit the Python worker.
- Anda Desktop now uses Electron 45 and electron-vite 6. Both clients use Vite 8, Vitest 5 and markdown-it 15.

### Fixed

- Chat keeps your reading position when a new reply arrives while you are viewing earlier messages. **Jump to latest** returns to the end of the conversation and stays clear of the plan and approval controls.
- Copying a reply shows confirmation or a clipboard error beside the message. In right-to-left interfaces, replies and commands use their own text direction.
- The desktop and extension type checks use the declarations shipped with markdown-it 15. The website stays on SvelteKit 2, which its Cloudflare adapter requires.

## [0.14.10] — 2026-11-19

### Changed

- Anda Desktop and the Chrome Dashboard give the selected item the full workspace width in compact windows. A list button opens the available items. The Dashboard also supports Back and Forward between workspaces.
- The Chrome Dashboard’s **Connection settings** opens the gateway URL and token fields directly. **Test** checks the entered credentials and shows the result in the dialog. **Save** applies the connection to the browser profile.
- Desktop automation schedules now show the expected input for each schedule type and restore the value when you switch back.
- Deleting a bookmark folder in either client asks for confirmation and explains what happens to its subfolders and bookmarks.
- `anda memory evaluate` now plans all 16 synthetic cases by default. Use `--cases` to select a subset and `--recall-context-tokens` to set the recall planner’s input budget.
- The CLI, Anda Desktop and the Chrome extension share version 0.14.10. The runtime uses Anda Brain 0.13.7, Engine 0.18.0, KIP 0.15.0 and Cognitive Nexus 0.15.0.

### Fixed

- Both clients keep unsaved configuration edits when you visit another page in the same window. A failed load offers a retry before showing the editor, and invalid YAML stays available for correction with saving disabled.
- The approval menu fits within narrow chat panels and supports keyboard selection and Escape. Opening the Chrome channel list keeps the composer at its original width.
- Desktop history searches drop stale results when the query changes. Skill and MCP filters hide actions for items outside the results.
- Anda Desktop sends a voice transcript to the chat and workspace where it was submitted, even when you switch chats during transcription. A late folder registration can no longer overwrite the chat selection saved for the next launch.
- The Chrome extension updates the original approval card when its response arrives after you switch chats.
- Cron schedules follow the local clock across daylight-saving transitions, skipping nonexistent times and retaining valid runs on transition days.
- Memory evaluation supports models with fixed sampling settings, checks the answering request before forming memory, and records failure details, recalled items and raw answers for diagnosis.
- The installers check that a downloaded binary runs before replacing the installed copy. The Word and Excel helpers stage their output so a failed conversion preserves the original file.

## [0.14.9] — 2026-11-01

### Added

- **Brain memory controls in chat**: Anda Desktop and the Chrome extension share an enabled-by-default memory switch. Turning it off disables Brain reads and writes. The next message starts a new conversation with the selected policy, preserving existing history and the draft's attachments. Restored conversations display their saved policy, including recall without storage, and the controls and guidance are available in all six UI languages.

### Changed

- **Approval mode changes apply to the running session**: changing the composer's approval mode takes effect without another message. Pending approvals that depend on the session policy are re-evaluated, and shell risk checks in progress stop using the old mode. Explicit MCP `ask` rules still require approval, and operations already executing continue. Approval controls remain available while a pending card blocks the chat input.
- **KIP and Nexus 0.14.5**: the shared dependency graph uses KIP 0.14.5 and Cognitive Nexus 0.14.5, including the updated cognitive-memory and general-domain revisions bundled by Nexus.
- **Version 0.14.9**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.9.

### Fixed

- **Restricted memory survives restoration and retries**: sending a message, `/stop` or `/cancel` before history finishes loading leaves the saved memory policy to the daemon. A pending selection survives failed delivery and a bare `/new`; other commands cannot accidentally run against the previous policy. Responses superseded by a newer `/new` cannot restore the old chat or overwrite its memory selection while approval synchronization is waiting.
- **Approval changes reach sessions whose history is still loading**: the client now asks the daemon to resolve the current session by source when its conversation ID is not yet known. Previously the menu changed locally without updating the running session, so its previous approval policy remained in force.
- **ChatGPT catalogs tolerate unknown context windows**: a `null` context window no longer makes the whole catalog fail to load. Startup and model reload fetch each account's catalog at most once when resolving older model selections with missing windows, while retaining explicit configured budgets and the fallback for unknown windows.

## [0.14.8] — 2026-10-26

### Fixed

- **ChatGPT sessions use the model's actual context window**: model selection discarded the catalog's window and saved `0`, so the engine used its conservative 100,000-input-token threshold and could compact immediately after the first reply. Selection now saves the advertised window, and startup and model reload resolve missing windows in older configurations. Explicit nonzero budgets remain unchanged; unavailable or incomplete catalogs retain the conservative fallback.
- **Recent conversation excerpts cannot fill a new context unchecked**: background history previously limited message count but not text size. Excerpts now have a shared 32 KiB limit including JSON encoding and metadata, with at most 4 KiB of text per message. The conversation being continued and its newest messages take priority, runtime notices and tool traffic are excluded, and shortened text is marked. Stored conversations remain complete.
- **Internal agent notices stay in tool rows**: Desktop and the Chrome extension show goal evaluations, context compaction summaries and handoffs as collapsible tool rows, preserving their full detail content and keeping ordinary prompts and replies visible when conversation updates arrive incrementally.

### Changed

- **Version 0.14.8**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.8.

## [0.14.7] — 2026-10-22

### Fixed

- **Plan checks stay with the request they belong to**: checks are marked as runtime notices for chat display and memory attribution. They wait until the next idle tick so a new request can clear the old plan before any check is sent. Keepalive pings do not reset the one-check limit, and stopping a task suppresses its remaining check.
- **The plan no longer freezes on its last steps**: the tool told the model its final reply would check off the last step, but the runtime completes only the step in progress, and only when no step is left pending. A request that ended with two steps left, such as verifying and then committing, therefore kept showing the first as in progress and the second as pending after both were done, and nothing said so. The tool now states that rule, and a turn that ends with steps the model never marked gets one plan check: the model is asked once, inside the same request, to mark what it finished, or to leave the plan alone when it stopped to wait for the user. A new request clears the check together with the plan.
- **A plan update can no longer be lost between two calls**: a response that holds two `update_plan` calls runs them concurrently, and each one loaded the list, applied its own change and wrote the whole list back, so the later write silently dropped the earlier update; the publishes could also land in the other order, leaving the client on the older list. The session now holds one write lock, installed on the context the whole turn shares so every call takes that same one, and the turn-end completion takes it as well.
- **dMsg webhook subscriptions bind, renew and acknowledge correctly**: binding now uses the upstream's HTTPS URL for signature key discovery, the `refresh_before` deadline in milliseconds, and `through` cursors for acknowledgements. Plain-HTTP and stdio upstreams omit the key-discovery URL and keep shared-secret signature verification, so dMsg no longer rejects their binding. Binding and acknowledgement progress persist, failed operations retry after reconnect or restart, and acknowledgement receipts are checked before recording success. Relay-requested renewal runs without rolling back delivery cursors.
- **Failed event automations retain their pending events**: failed or interrupted batches stay pending, with retry budgets and backoff surviving daemon restarts. Resuming a paused automation resets its budget and schedules the waiting events again. Hourly limits account for the full supported range of 1–120 runs, and queue overflow or upstream gaps report lost events. Delivery is at least once: a retry can repeat an external action that completed before the failure.
- **Direct dMsg relay observers use stable endpoint selectors**: a `dmsg.relay.delivery` trigger requires an endpoint ID, endpoint IDs, or a stable endpoint session instead of relying on a process-local MCP session that changes at restart. Verification chatter is ignored, unverified business events are rejected, and loss, renewal and termination envelopes remain identifiable as control notices. The existing endpoint owner retains lifecycle and acknowledgement responsibility.

### Changed

- **README guides reflect the current runtime**: the English and Chinese READMEs now organize installation, model setup, memory, integrations, permissions and development around the current implementation, with detailed configuration linked to the relevant guides.
- **Version 0.14.7**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.7.

## [0.14.6] — 2026-10-20

### Added

- **Shell risk checks learn from the session**: the model that decides whether a shell command needs your approval judged every command on its own, so it asked again about the kind of operation you had just approved, and nothing it decided carried over. It now reads the session's earlier checks and how you answered their cards, and follows them: an operation you approved, or a narrower one, runs without asking again, while one you denied keeps asking, rewritten forms included. Pushes, publishes, releases, deploys and uploads ask every time, whatever you approved before. A card that expired or a task you stopped counts as no answer, not as a denial. The history only grows, one line per message after instructions that never change, so each check reuses the previous one's prompt cache; a new workspace or language adds a line rather than starting over, since one session often spans several. Past 48 commands or 24,000 characters it is compacted once, keeping the latest commands you answered and the latest others. Commands the fixed rules settle (read-only commands, an empty command, a secret-like path) never reach the model, as before.
- **A shell approval card can stop asking about that exact command**: besides Approve and Deny, the card offers "Allow this command for this session" (`a` in the terminal UI; localized like the approval reason). It approves, and the same command, with the same working directory, background flag and environment keys in the same workspace, then runs without a card until the session ends, in every approval mode, since you chose it yourself. Anything else still asks.
- **Mermaid diagrams in chat**: a closed ` ```mermaid ` fence in a chat message, thinking text or bookmark renders as a diagram in Anda Desktop and the Chrome extension (rendered with pele), instead of showing its source. A fence renders only once its closing marker arrives, so a streaming reply does not flip between code and diagram, and an invalid diagram falls back to the code block. Links in a diagram follow the markdown link policy: absolute URLs open in a new tab, relative ones do nothing. Labels are measured with the page font and laid out to the panel's width, so a wide flowchart turns vertical in the side panel instead of shrinking to unreadable text, and its colors follow the light or dark theme without rendering again.
- **A workspace can state its conventions in `AGENTS.md`**: a session that starts in a directory with an `AGENTS.md` at its root now reads it into the system instructions, so a repository's rules for an agent (which toolchain to use, what not to touch, how to verify) reach it without the user repeating them in the first message. The text follows a short note that it is workspace guidance rather than a message from the user, that it cannot grant a permission or approve an action, and that what the user asks now takes precedence. It is read once, when the session is created: an edit reaches the next session, and the agent can read the file again with `read_file`. A file longer than 64 KiB is cut at a character boundary and marked, and a link, a non-text file, or anything that resolves outside the workspace is skipped. Sessions in IM channels run in the default workspace and load the file there.

### Changed

- **Clearer rules for the shell risk check**: reading outside the active workspace (dependency and toolchain sources such as `~/.cargo/registry`, documentation, other projects) no longer needs approval; writing, moving or deleting anything outside the workspace and the temporary directories still does. A background command (a dev server, a watcher, a long build or test run) is no longer risky by itself; one that sets up something meant to outlive the session, such as a launch agent, system service, scheduled job or login item, is. The instructions now live in `anda_bot/assets/ShellRiskInstructions.md`.
- **Shell risk checks think a little again**: 0.14.5 had them ask for the least reasoning (`effort: minimal`), which turns DeepSeek's thinking off. Weighing a command against the session's history needs some, so they now ask for `effort: low`, and DeepSeek thinks briefly. Bookmark previews keep `minimal`.
- **Sessions compact only when the context fills up**: a session also compacted after 81 turns, even with most of its context left, often in the middle of a task and without the prompt cache. That backstop is gone: a session now compacts when its context reaches 80% of the model's window, or when the agent calls `compact_context` at a task boundary.
- **Anda Engine 0.17.4**: Anda Bot now requires Anda Engine 0.17.4, which drops the 81-turn backstop above.
- **Version 0.14.6**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.6.

### Fixed

- **Reopening Anda Desktop from the tray keeps focus where it was**: on macOS, showing a hidden window handed focus back through key-view selection, which Chromium treats as a Tab press, so the sidebar toggle took keyboard focus and showed its focus ring and tooltip. The page is now focused directly before the window is shown, so it keeps whatever it had focused.
- **Mermaid diagrams ignore the fence tag's case, and a streaming reply stops relaying them out**: a fence written `Mermaid` renders like `mermaid`, and a diagram that has already rendered keeps its layout while the rest of the reply streams in, instead of being laid out again on every token (a 120-node flowchart took about 4 ms each time). A changed diagram, or another window width, still renders again.

## [0.14.5] — 2026-10-17

### Changed

- **A tool that joins a DeepSeek conversation keeps the prompt cache**: on `deepseek-flash`, an attachment sent into a running conversation (which loads the tools that read it) or a `/skill` used mid-conversation added a tool, and because tools come first in the prompt DeepSeek caches, the next request re-read the whole conversation at the uncached price. DeepSeek can now activate the tool where it joins (Anda Engine's mid-conversation tool additions, the extension DeepSeek Harness uses), so everything before it stays cached. This happens only at `effort: max`, the default for `deepseek-flash`: below max, DeepSeek often answered that a tool added this way did not exist, so a model set to a lower effort adds tools as before and re-reads the conversation once. The capability belongs to `deepseek-flash` only; other models, `deepseek-v4-pro` included, add tools as before.
- **Shell risk checks and bookmark previews no longer think on DeepSeek**: both ask the model for the least reasoning it takes. DeepSeek thinks unless told not to, so these short checks spent time and tokens on reasoning they did not need; they now turn thinking off. On DeepSeek, `effort: minimal` turns thinking off; the other efforts are sent as before. Claude and GPT treat `minimal` as `low`, as before.
- **Anda Engine 0.17.3**: Anda Bot now requires Anda Engine 0.17.3 (with Anda Core 0.17.1), which carries the two changes above.
- **Version 0.14.5**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.5.

### Fixed

- **Desktop opens files from chats without a project**: a chat with no folder chosen runs in Anda's default workspace (`~/.anda/workspace`), but clicking a file it edited, or one its answer named, showed "Select a project folder to open its workbench." Resources now previews and reveals those files from the default workspace. Terminal and Changes still need a project.

## [0.14.4] — 2026-10-17

### Fixed

- **Claude conversations continue after a reply that used tools**: on Claude Opus 5.5, which thinks by default, the next message after a tool-using reply failed with "Completion failed … `thinking` or `redacted_thinking` blocks in the latest assistant message cannot be modified" (conversation #958). When a reply finishes, the session drops its finished tool calls and results from the history it replays to the model, to save context. It kept the thinking that came with each tool call, and Anthropic merged those thinking-only leftovers into the reply and rejected the request. Anda Engine 0.17.1 drops a tool call's thinking along with the call. The reply keeps its own thinking. The message that hit the error was not saved, so send it again.

### Changed

- **Anda Engine 0.17.1**: Anda Bot now requires Anda Engine 0.17.1, which carries the fix above.
- **Version 0.14.4**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.4.

## [0.14.3] — 2026-10-17

### Added

- **Multi-step work shows its plan above the message box**: since the session todo list was dropped in 0.13, nothing showed how far a long request had got, so the user had to read every message and tool row. A new `update_plan` tool lets the agent keep a short list of steps for the request it is working on (at most 12, each a short phrase, one in progress). Anda Desktop and the Chrome extension pin the list above the message box, and it can be collapsed to the step in progress. The agent sends the plan with its first tool call and moves to the next step with `advance` alongside the call that starts it, never in a round trip of its own; `done` and `start` reorder it, and a new list replaces it. The final reply checks off the last step when no step is left pending. The plan updates while a long command is still running: it travels the channel approvals use, so the conversation records it at once. It is kept in the session's task list, so a compaction hands the unfinished steps to the continuation and the child conversation shows the same plan. A new request to an idle session starts without a plan, and background results leave the current one alone. `GetConversation` and `GetConversationDelta` return it as `plan` beside `context_usage`. The tool is loaded only where a client shows the plan: not in IM channels, cron jobs or MCP event automations, and never for subagents.
- **The agent compacts its own context at a task boundary**: a session compacted only when its context reached 80% of the model's window or after 81 turns, often in the middle of a task, and the summary turn replayed the whole conversation without the prompt cache. Sessions now offer the agent `compact_context` (Anda Engine 0.17). Once the context is at least 30% full, the agent can compact at the end of a task or phase with a handoff it writes itself, and no summary turn is sent. From 50%, a short runtime note tells it how full the context is; the note is never saved. The handoff guidance keeps what Anda's compaction summary asks for: absolute paths, where each piece of state lives, open background work, and, under `/goal`, each requirement with its evidence. As with any compaction, the session continues in a linked conversation. If the agent compacts before answering a message, that message moves to the continuation, so it is shown and remembered once. Compaction at 80% stays as the backstop, and subagent sessions can compact themselves the same way.

### Changed

- **Anda Desktop's New chat page keeps the message box at the bottom**: a new chat centred its message box, with the suggestions and recent projects under it, so the box jumped to the bottom once the first message was sent. It now sits at the bottom from the start, where the conversation continues, and Anda, the suggestions and the recent projects share the middle of the page. Behind them, a faint dot grid unfolds from Anda. Dots brighten under the pointer and leave a slow trail, and a click on the background draws a heart, a paw print, a panda, bamboo leaves or a sparkle in dots, which breathes once and then drifts out into a ring as it fades; a tap on Anda always sends a heart. The grid is drawn only while something moves, and it stays still when the system asks for reduced motion.
- **Anda Engine 0.17**: Anda Core, Engine, Engine Server and Web3 Client move to 0.17, with Anda Brain 0.13.5 and serde-saphyr 2. Engine 0.17 removes remote engines, agents and tools, which Anda Bot never used.
- **Version 0.14.3**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.3.

## [0.14.2] — 2026-10-13

### Added

- **Other agents share Anda's memory over MCP**: Claude Code, Codex and other MCP clients on the same machine could not reach Anda's memory, except by reading the owner's full-access browser token or calling the CLI. `anda memory agents add <client> [--write] [--days N]` now gives each agent a token of its own and prints how to connect Claude Code (`claude mcp add --transport http …`) and Codex (`bearer_token_env_var`). The daemon serves a Streamable HTTP MCP endpoint at `/mcp/memory`: stateless, loopback host names only, no browser origins, a token on every request, and paused like the other memory routes while an update is prepared. Every token can use `recall_memory` (a question answered with Anda's memory model, after a short wait for the agent's own pending notes), `search_memory` and `read_memory_entity` (entities and their sourced claims, a page at a time while `next_cursor` is set, without a model); a `--write` token can also use `remember` and `memory_note_status`. A note is the agent's own statement: it is kept in an owner-owned conversation with the source `agent:<client>`, attributed to the agent as a named participant (a `$external_user:"agent/<client>"` Person named, for example, "Claude Code") and observed through the same journal as Anda's own windows, so it is never taken for the owner's words or `$self`'s, and the Memory workspace verifies, corrects and deletes what is formed from it like any other record. An `idempotency_key` makes a retry replay the first note. Tokens are shown once and kept only as digests; `anda memory agents` lists the grants with their last use (revoked or expired ones for 30 days), and `anda memory agents revoke <id|client>` stops them at once, whichever case the client is typed in. Tokens last 90 days by default (up to 3650), and at most 32 may be active. The owner API gained `GET`/`POST /daemon/memory/v1/agents` and `POST /daemon/memory/v1/agents/{id|client}/revoke`, with WebSocket `memory_agents`, `memory_agent_create` and `memory_agent_revoke`.

### Fixed

- **`read_file` and `search_file` reach the chat's project directory**: in a chat opened on a project with `anda` or Anda Desktop, the shell ran in the project, but `read_file` and `search_file` reached only Anda's own directories under `~/.anda`. Reading a project file failed with "Path is not accessible from any configured workspace", and the agent fell back to the shell (conversation #953, reading the repository's `CHANGELOG.md`). They now reach the directory the chat registered, ahead of the others, under the same grant the shell uses: only for the owner, never for an external IM user, and a scheduled run uses the directory saved with its job. They read it no more freely than the shell would without asking: under "Request approval" they leave the project to the shell, and under "Approve for me" `read_file` refuses files that look like secrets (`.env`, keys, tokens), which the shell asks about first. `edit_file`, `write_file` and `apply_patch` still reach only `~/.anda`.

### Changed

- **Version 0.14.2**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.2.

## [0.14.1] — 2026-10-12

### Added

- **Workbench panels share a canvas in Anda Desktop**: Resources, Changes, Terminal and Browser opened one at a time in the right-hand panel, each replacing the last. They now stay open together on a canvas with the chat. The first opens beside the chat, and the next stack in its column. Drag a panel by the grab bar along its top, or by its title, onto another panel or the chat. Near an edge, it splits that pane on that side; in the middle, the two swap places; outside the window, it opens there in a window of its own. Drag the space between two panes to resize them (a double-click shares it evenly). The layout button in a panel's header moves it along an edge of the canvas, fills the canvas with it, or opens it in its own window. A panel's own window follows the chat open in the main window, and its layout menu puts it back on the canvas. Panels float as cards, and the arrangement is kept across restarts, as is which panels open in their own windows. At 900px wide and below, panels open one at a time as a drawer over the chat.

### Changed

- **Windows desktop updates in the app without a signature**: Windows release packages had no in-app update feed unless they were signed, and Anda has no publicly trusted Windows certificate for now. They now always publish one, and each download is checked against the sha512 in the release's `latest.yml`, the same check as `anda update` and `install.ps1`. Windows may show a SmartScreen warning when an unsigned installer is first opened from a browser download. A configured certificate restores signing and signature checks, and macOS still needs a signed package for its feed. Windows installs of 0.14.0 or earlier need one manual install to pick up the feed.
- **Slimmer scrollbars in Anda Desktop**: scrollbars were Chromium's 15px bars. They are now a 6px thumb on a 10px gutter, the terminal's included. The chat list's scrollbar runs along the sidebar's border, and less space is left under the message box.
- **Version 0.14.1**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.14.1.

## [0.14.0] — 2026-10-11

### Added

- **`anda mcp` manages MCP servers**: `list` shows every server in `mcp.json` with its status, tool count and last error, entries that were skipped included, with the reason. `add` (a local command after `--`, or `--url` with `--header`), `add-json` (an entry copied from another client), `remove`, `enable`, `disable`, `tool <id> <tool> --hide|--show`, `reconnect`, `login`/`logout` for OAuth and `reload` cover the rest, and `--json` prints any result as JSON. With the daemon running, a change applies at once, without a restart: a server whose connection settings changed restarts, the others keep running. Without it, the command edits `mcp.json` and the change applies when the daemon starts. Edits keep the fields Anda does not read, raw `${VAR}` references and the root the file uses, and `remove` also deletes the server's stored sign-in.
- **The agent can look after MCP servers with `manage_mcp_server`**: it lists the servers with their status and last error, shows one with its tools, and reconnects one or every failed one. Enabling, disabling, removing or signing out of a server asks for approval first.
- **An owner-only MCP API for the apps**: WebSocket methods `mcp_list`, `mcp_get`, `mcp_tool_diff`, `mcp_test` (connect with draft settings and list the tools, saving nothing), `mcp_apply`, `mcp_reconnect`, `mcp_sign_in`, `mcp_sign_out` and `mcp_reload`, also served at `POST /daemon/mcp/v1` for the CLI, plus `mcp_secrets` (the secrets by name only) and the `set_secret` change, `mcp_import_scan` and `mcp_import`, `mcp_registry_search`, and the `set_options` change; an `add` change may say it came from the Registry (`source: "registry"`, `source_ref`). A change can carry the `mcp.json` revision it was made from and is refused when the file changed since. Secrets are never returned, to the owner either. The apps may wrap the parameters in a one-element list, as they send every RPC's.
- **An MCP page in Anda Desktop and the extension dashboard** (`#mcp`): each server's status, last error, usage and instructions; its tools with their approval policy, hints and what changed since review, with the change itself and Mark reviewed; showing and hiding tools; the server's default policy; sign-in and sign-out; the secrets it uses; external IM users; and its redacted entry. The Add dialog takes a URL with headers, a command with environment variables, or JSON pasted from another app (Claude, Cursor or VS Code), shows the full command line before anything runs, tests the connection, stores the credentials in it as secrets (header values, bearer tokens, and environment values whose names say they are keys or tokens; a value that refers to a variable stays as written), and signs in to a server that asks for OAuth. A one-time notice explains that MCP tools now ask, and an `mcp.json` edited by hand can be applied from the page.
- **"Always allow" on MCP tool approval cards**: a card for an MCP tool call offers a third answer, in Anda Desktop and the extension (a numbered row of the approval dock) and in the terminal UI (`a`), that approves the call and sets the tool to `allow` in `mcp.json`. The card carries `approval.remember_label` and the answer `remember: true` in `actions_api`; clients that do not know them show approve and deny as before, and only a card that offers it can be remembered.
- **MCP secrets**: `${secret:NAME}` in an `mcp.json` value expands to a secret kept in `~/.anda/mcp_secrets.json` (owner-only), so `mcp.json` holds no tokens. `anda mcp secret set NAME` reads the value without echo, or from a pipe, and `secret list` and `secret unset` go with it, also without the daemon; the MCP page sets them too, write only. A server whose secret is not set is skipped with a diagnostic that says which one, and starts once it is set; a new value restarts the servers that use it. Removing a server deletes the secrets only it used, unless `--keep-credentials`. `mcp_test` takes values for secrets that are not stored yet, used for that test only.
- **`${VAR:-default}` in `mcp.json`**: a value used when the environment variable (or `${secret:NAME:-default}`, the secret) is not set.
- **Import MCP servers from other apps**: `anda mcp import` and Import from other apps on the MCP page read the MCP settings of Claude Desktop, Claude Code (`~/.claude.json`, and the `.mcp.json` of its projects), Cursor, VS Code and GitHub Copilot's CLI, Windsurf and Codex (`~/.codex/config.toml`), plus the project files of the current directory or the daemon's workspace, without changing them. Each server is shown with what importing it does (new, renamed when its name is taken, already in Anda, the same server as one listed earlier, or why it cannot be imported), and the import reads the files again rather than taking entries from the client. Entries are translated on the way in: VS Code's `${env:…}`, `${userHome}` and `${workspaceFolder}`, Windsurf's `serverUrl`, Copilot's tool lists and Codex's tables become Anda's form; header values, tokens and keys move to secrets (`--keep-plaintext` keeps them); a VS Code `${input:…}` or an environment variable the daemon lacks becomes a secret, which the import asks for; and local servers get `"inherit_env": false`. `--dry-run`, `--from <app>`, `NAME=ID` and `--workspace` narrow it, and it works without the daemon too. Imported servers record the file they came from.
- **Install MCP servers from the MCP Registry**: Browse the MCP Registry on the MCP page searches the official registry through the daemon (its proxy settings apply), hiding deprecated entries. Installing takes the server's remote endpoint by default, or one of its npm (`npx`), PyPI (`uvx`), OCI (`docker run`) or NuGet (`dnx`) packages as a local command with `"inherit_env": false`; the form asks for the URL variables, headers, environment variables and arguments the server declares, stores the secret ones in the secret store, and can test the server first. The page says that the Registry proves a server was published, not that it is safe, and installed servers record their Registry name and version.
- **Advanced MCP server settings**: `mcp.json` entries take `timeouts` (`setup_secs`, `list_secs`, `request_secs`, `call_secs`, `elicitation_secs`, each 1 to 86400 seconds), `concurrency` (`serial`, `read_only_parallel` or `parallel`), `limits.output_text_bytes` (256 to 1048576) and, for local servers, `inherit_env`, which until now was always on: `false` gives the process only the platform's essentials and its own `env`. With `startup`, `lifecycle` and `tasks`, they are edited on the MCP page's Configuration tab and with `anda mcp options <id> [--call-timeout 900 …]` (`default` clears one; also without the daemon), and checked before they are saved.
- **`anda://mcp/install` links in Anda Desktop**: `anda://mcp/install?name=<id>&config=<base64url JSON>` opens the MCP page's Add dialog with that configuration and a warning to check what it runs. Nothing is saved until the owner adds it, and a link cannot change an existing server.
- **Approval policies for MCP tools**: `approval` on an `mcp.json` entry sets when the agent asks before calling the server's tools, as a `default` and per tool: `auto`, `ask` (always, even with full access) or `allow` (never, while the tool is unchanged). `anda mcp approval <id> <auto|ask|allow|inherit> [--tool <tool>]` sets it, also without the daemon, and the API takes it as the `set_approval` change. The policy is read when a tool is called, so changing it never reconnects the server.
- **MCP tool definitions are pinned for review**: Anda keeps each tool's definition as the server first served it, in `~/.anda/mcp_state.json`. A tool whose description or schema changes later, or that the server adds, loses what its old definition was granted (an `allow`, or the read-only hint that let it run unasked) until a call of it is approved or it is accepted with `anda mcp review <id> [<tool>...]`. `anda mcp diff <id> <tool>` shows what changed, and `anda mcp get` marks the tools that need review. The instructions a server gives the model are pinned the same way: when they change, the MCP page shows both versions and `anda mcp get` says so, until `anda mcp review <id>` accepts them. Each server's call and failure counts are kept there too.
- **MCP event automations**: servers that support the MCP Events extension report events, such as a new issue or comment, and an automation runs the agent on the owner's instructions when one arrives. Create one on a server's Events tab on the MCP page, with `anda mcp triggers add <server> <event> --instructions … [--args JSON] [--batch-window SECS]`, or through the agent's `create_event_trigger`, which asks for approval first (`list_mcp_events` reads the event types, `manage_event_trigger` lists, pauses, resumes, changes and deletes them; all but list, get and pause ask first). `anda mcp events <server>` lists what a server reports, and `anda mcp triggers` lists, shows, pauses, resumes and deletes automations; Anda Desktop's Automations page shows them next to the scheduled jobs. Events arriving within the batch window (30 seconds by default) are handled in one run, on the route the automation was created from: an app or CLI automation replies in a conversation of the owner's, one the agent created replies where it was asked. Event data is untrusted: runs mark it as server data and do not get full access, so they use read-only tools and tools set to `allow`, and refuse anything that needs approval. An automation pauses itself past its hourly run limit (12 by default) or after five failed runs in a row. Anda subscribes by push or poll, keeps its position across restarts and skips events it has seen; an automation waits while its server is disabled, removed or failing, says when it needs sign-in, and resumes when the server is back. Events delivered only by webhook arrive through dMsg: mark its `mcp.json` entry `"events": {"webhook_ingress": true}`, and Anda creates an endpoint there for each such automation, subscribes the upstream server to it and renews the subscription. The API gained `mcp_events_list`, `mcp_triggers_list`, `mcp_trigger_get` and `mcp_trigger_apply` (`create`, `update`, `set_enabled`, `delete`). Requires anda_engine 0.16.10, which adds the MCP Events client.
- **MCP resources**: servers that offer resources (files, records and other context by URI) can be read. The agent's `mcp_resources` lists a server's resources (every connected server's when it names none) and URI templates, and reads one: short text inline, long or binary contents as attachments. In Anda Desktop and the extension, the message box's + menu adds MCP resource, which lists the connected servers' resources and attaches the one picked to the message, through the new API methods `mcp_resources` and `mcp_resource_read`. A read changes nothing, so it follows the server's approval policy as a reviewed read-only tool does, and reaches external IM users only on servers that allow them.
- **MCP servers can ask you for input**: a server may ask for input while one of its tools runs (MCP elicitation, both the request inside a call's rounds and the one it sends on its own). Anda shows it above the message box of the conversation the call runs for: a form as one choice card per field, checking each answer (numbers and their range, lengths, email, URL and date formats, the options), and a request to open a page as a card whose Open the page opens the link. Decline answers the server; writing in chat, the server's deadline (`timeouts.elicitation_secs`, 300 seconds) or a run nobody can answer (an automation, a scheduled job, an IM chat) cancels the request, and its card closes with it. Choice options gained an optional `url`, which only the runtime sets and the apps open with the click, and card details with the `url` format render as links.
- **Settings for both**: `"resources": false` and `"elicitation": false` on an `mcp.json` entry turn either off (both are on otherwise); they are also on the MCP page's Configuration tab and in `anda mcp options <id> --resources on|off --elicitation on|off`.
- **Changing event automations**: an automation can now be changed on the MCP page's Events tab (the dialog that creates one also edits it) and with `anda mcp triggers update <id> [--instructions …] [--args …] [--name …] [--batch-window …] [--max-runs-per-hour …] [--delivery …]`. The dialog also sets the delivery and the hourly run limit, and names the server's tools the automation would be refused, since nobody approves anything in an automation. The MCP page's server list counts each server's automations (`mcp_list` gives `servers[].events`), and Anda Desktop's Automations page shows each one's delivery, last event and whether events were lost.
- **External IM users and MCP servers**: `allow_external_users` on an `mcp.json` entry (`anda mcp external-users <id> on|off`) lets requests from external IM users call that server's tools, except those that need approval, since an external user cannot approve on the owner's behalf. It is off by default.

### Changed

- **Anda stack updates**: Engine 0.16.10 from crates.io, which adds the MCP Events client (event types, poll and push subscriptions, webhook subscriptions, and calling a server's tool for the application).
- **MCP tool calls ask for approval**: the agent called every MCP tool without asking, whatever the session's approval mode, so a server's write tools (filing issues, sending messages, deleting files) ran unchecked, from IM chats too. Every call now passes a gate. With the default `auto` policy, a session without full access asks before any tool the server does not mark read-only, and before a read-only one whose definition changed. Scheduled jobs and goals run with full access, as they do for shell commands, so they keep working. Where nobody can answer the card (an IM chat, or a scheduled job meeting an `ask` tool), the call is refused, and the agent is told how the owner can allow it. For a server you trust, `anda mcp approval <id> allow` restores the old behavior. Requests from external IM users can no longer use MCP servers unless the server sets `allow_external_users`.
- **Event automations tell you when they stop**: an automation that pauses itself past its limits, whose server needs sign-in, or that the server ends now sends a short notice on the route its replies take, written by a brief unattended run that, like the automation's own runs, cannot use anything that needs approval; before, only its state on the MCP page said so. Runs of an automation name their content's source in the runtime message (`source="mcp:<server>/<event>"`), and Formation receives them as that external source's words (`$external_user:"mcp:<server>/<event>"`) rather than the runtime's, so event data is never kept as the owner's or as trusted runtime context.
- **Failed MCP servers are retried**: a server that could not connect, at startup or later, is retried in the background, from 30 seconds up to every 30 minutes, until it connects; one that needs a sign-in waits for it. The reason it failed is kept in `~/.anda/mcp_state.json`, with where the server came from, so `anda mcp list` can show it after a restart. Before, it stayed failed until the daemon restarted or the agent connected it again.
- **`add_mcp_server` refuses an id that `mcp.json` declares**, a disabled entry included, also with `persist: false`: the entry owns the id, and a runtime server under it would be dropped when the file is applied. Enable the entry instead.
- **MCP servers connect in the background**: the daemon used to wait for every MCP server's tool discovery before it started (up to 90 seconds), so a slow endpoint or a first `npx -y` download delayed Anda. Servers now connect once the daemon is up, and their tools appear when discovery finishes. Set `"startup": "eager"` on an `mcp.json` entry to keep waiting for it; an unreachable server is skipped either way.
- **`mcp.json` also accepts `type: "streamable-http"`**, the spelling the MCP Registry and Claude Code use.
- **Approvals and choices dock above the composer**: in the Chrome extension a pending approval or choice was answered only on its card in the transcript, which scrolled away as the chat went on, and Anda Desktop's dock above the composer answered approvals but sent a choice back to that card. Both apps now attach the open question to the composer, after Claude Code's question card. Its details scroll inside the card, and every answer is a numbered row that a click, its number key or Enter answers at once. A choice marks its recommended option and counts down to the automatic pick; a last free-text row replies in chat, which is the "Other" answer to a choice and, for an approval, denies it and then says what to do instead. Presses in the first moments after the next question appears are ignored, so a double-click cannot answer it too. The card collapses to its title, a new choice takes keyboard focus when nothing else holds it, and ⌘⇧↩ / ⌘⇧⌫ (Ctrl+Shift on Windows) still approve and deny in Anda Desktop. The transcript card is now the record: the question while it waits, then the status and the chosen answer, reading "Answered in chat" or "Selected by default" when that is what happened.
- **A livelier chat in Anda Desktop and the extension**: a prompt you send lifts off the message box and springs into the transcript, and an answer settles in block by block; history, chat switches and poll updates mount without replaying anything. While Anda works, a small Anda panda reads along at the end of the transcript next to the step it is on, the running tool row shimmers and spins until its result arrives (then shows a check for a moment), and a comet runs around the message box, whose stop button wears a spinning ring. Fenced code shows its language and gains a Copy code button; copying, bookmarking and saving a quick prompt confirm with a small burst. The message box glows when focused, lights its border near the pointer, shows a marching outline while files are dragged over it, and pops attachments in and out. A new chat greets you with the panda, whose eyes follow the pointer and which rolls when tapped. Motion follows the system's reduced-motion setting.
- **Memory and Automations pages in columns**: the Memory page, shared by Anda Desktop and the extension dashboard, gains a navigation column like the Skills and MCP pages: remembered claims, the memory inbox, entities with a name search, and the memory service's status. Claims sit beside the processing activity when the pane is wide enough, an entity page shows its relation graph beside its claims, and coming back to the claims refreshes the overview in place instead of clearing it. Anda Desktop's Automations page lists scheduled jobs and event automations beside the selected one's details: its schedule, next and last run, the full prompt or instructions, and recent runs; editing starts from the full job, never the list's preview.
- **Version 0.14.0**: the `anda_bot` crate, its lockfile entry, Anda Desktop, the Chrome extension, the website and the docs site advertise 0.14.0.

### Fixed

- **One broken `mcp.json` entry no longer stops the daemon**: an entry naming an environment variable the daemon did not have (a login service does not see variables exported in a shell profile), a `type` such as the deprecated `sse`, a repeated id, or one the engine rejected made the whole daemon refuse to start. Each entry now loads on its own: an unusable one is skipped with a warning in the daemon log that says why, and the other servers still connect. `add_mcp_server` with `persist: true` also writes past a broken entry instead of refusing the file, and leaves that entry as it was; `connect_mcp_server` refuses the id of a skipped entry before asking for consent, rather than writing the new grant onto it.
- **Stdio MCP servers find `npx` and `uvx` under a login service**: launchd and systemd start the daemon with a minimal `PATH`, so a server launched with `npx` or `uvx` failed with "No such file or directory". Stdio servers now get the same extended `PATH` as the shell tool (Homebrew, `~/.local/bin`, `~/.cargo/bin` and the system directories, after any `PATH` the entry sets).
- **Signing in to an MCP server that was added without its OAuth**: `connect_mcp_server` on a configured server that turned the unauthenticated connection away reported it as unreachable. It now asks the endpoint whether it signs in with OAuth and, if so, runs the authorization; `anda mcp login <id>` does the same.
- **Skills that use the MCP event tools are no longer flagged**: `list_mcp_events`, `create_event_trigger` and `manage_event_trigger` were missing from the tools a skill may name, so a skill listing them was reported as depending on an unknown tool; they and `mcp_resources` are now known, and part of the main agent's tools.
- **Skills that name MCP tools the way other agents do reach them**: a subagent skill listing `mcp__github__create_issue` in `allowed-tools` ran without that tool, since Anda names it `mcp_github_create_issue`, and its diagnostics said nothing; while a correct `mcp_<server>_<tool>` name was reported as unknown. Anda now resolves `mcp__<server>__<tool>` to the same tool. Only names a delegated skill cannot call are flagged, with the name to use: a wildcard such as `mcp__github__*`, or a name that is not a valid tool name. Anda-form MCP names, which connect after skills load, are no longer flagged.
- **Anda Desktop's approval mode menu opens again**: clicking the approval mode button in the message box showed nothing, because the toolbar clipped the menu that opens above it. The menu now opens, and in a narrow chat column the button's label truncates while the microphone and send buttons keep their size, in the extension's side panel too.
- **The update dialog shows the step you started**: Restart to update in Anda Desktop's status bar opened the dialog on "Checking for updates…" content. Each update run now reports its operation (check, download or install), and the dialog takes its title and progress from it; a download or restart that did not go through offers that step again rather than a check.

## [0.13.6] — 2026-10-10

### Changed

- **Anda Desktop's composer shows the context in use**: its token count added up every request of the conversation, Brain recall runs included, so a figure like 882k read as a full context window when the latest request held 47k. The composer now shows how much of the model's context window the latest request filled (`47k / 400k`, with a ring that turns amber from 80%, where Anda compacts), and its tooltip adds the conversation's totals: input with the share read from the prompt cache, output and requests. The daemon records this as `context_usage` in the conversation and returns it with `GetConversation` and `GetConversationDelta`; a conversation that has made no request since this change shows no count.
- **Anda stack updates**: Engine 0.16.9 on Core 0.16.3 from crates.io, plus `tokio-util` 0.7.20 and `zstd` 0.14.1. The fixes the Engine brings are listed below.
- **Version 0.13.6**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.13.6.

### Fixed

- **Claude conversations use the prompt cache**: Anthropic caches a prompt only up to a `cache_control` breakpoint, and Anda never sent one, so every round of a task billed its whole prefix at the full input price and reported `cached_tokens: 0` (conversation #949 on `claude-haiku-5-5` read none of its 814K input tokens from the cache). Engine 0.16.9 turns on Anthropic's automatic caching, which moves the breakpoint forward as the conversation grows, and marks the end of the system prompt, which caches the tools and system for conversations that share them. Anthropic-compatible endpoints that honor only block markers, such as MiniMax, cache just the tools and system.
- **ChatGPT plan and OpenAI conversations reuse the prompt cache**: ChatGPT keys prompt-cache affinity on the `session-id` header, which the Codex CLI sends along with `prompt_cache_key`, and the OpenAI API routes a request to a prompt cache by `prompt_cache_key`; Anda sent neither, so the rounds of one conversation landed on unrelated caches and most of an unchanged prefix was billed again (conversation #941 on `gpt-6.1-sol` read 27% of its input from the cache). Requests now carry a hex digest of the instructions and the first input item, which stay fixed for a conversation, as both the header and `prompt_cache_key`: Anda's own ChatGPT client (`anda auth login chatgpt`) derives it, and Engine 0.16.9's Responses adapter derives it the same way for the other Responses models, including a model on the Codex endpoint that borrows the Codex CLI's sign-in, as #941's did.

## [0.13.5] — 2026-10-09

### Added

- **Anda Desktop's browser opens local files**: in a desktop chat, `open_file`, and `open_tab` or `navigate` with a `file:` URL, open a file on this computer in the chat's built-in browser; it used to accept only HTTP and HTTPS pages. Electron lets a local page read every other local file, so the browser serves such a page only the files the agent opened and the stylesheets, scripts, images, fonts and media in that file's folder or below; other local files return 404, and folders and `file://host/` URLs are refused. The address bar still takes only HTTP and HTTPS. When the agent opens a page in the foreground, the chat's Browser panel opens, and the browser tools now describe Anda Desktop's per-chat browser as well as the extension.
- **The sidebar offers the next update step**: when Anda Desktop finds a new release, the bottom of its sidebar shows **Download update**, which downloads it in place and shows its progress; once a release is downloaded (the desktop app or the `anda` runtime), it shows **Restart to update**. The click is the confirmation: it installs without another dialog and opens the update dialog for the progress, or for the reason it cannot restart yet, such as open terminals or tasks that do not finish. A runtime download kept by a failed check stays a tray action, because installing it needs the release server.

### Changed

- **One release is one update in Anda Desktop**: each release ships both the `anda` runtime and the desktop app, and the desktop package bundles that release's `anda`, which the app installs when it starts. **Check for updates** used to download the runtime and ask to install it, then ask to download the desktop app and again to install it, fetching the same `anda` twice. When the shared `anda` came from the desktop app (not Homebrew or an executable chosen in Settings), the desktop release is now the whole update: it is downloaded once, without the CLI download, and one confirmation installs it. The service pauses new tasks, waits for active ones and stops; the app restarts and starts the service on the new `anda`. If tasks stay active, nothing is installed and the download is kept; if the installation fails, the service starts again; a service that already runs the release keeps running. The background check every six hours no longer downloads a runtime the desktop release carries, and the tray no longer lists it separately. A check now downloads what it finds without asking first; only installing asks. With Homebrew or a chosen executable, the runtime and the app still update one after the other.
- **Anda Desktop's shell follows the Claude Code desktop layout**: the sidebar puts the history buttons beside the window controls and adds an inline title filter, a pinned section, grouping by date or project, archived chats, inline rename and a runtime menu at its foot; each chat row shows whether it is working, waiting for approval, failed or unread, and a task that finishes in the background marks its chat unread. The header has a title menu (rename, pin, archive, copy as Markdown, show folder), a folder chip with the Git branch and a toggle for each workbench panel; tooltips name controls and their shortcuts, and a View menu adds sidebar, panel, history and find commands. In the transcript, message actions appear on hover, consecutive tool calls fold into one row, each finished turn lists the files it edited, workspace paths in inline code open a read-only preview, pending approvals dock above the composer with keyboard shortcuts, and long chats get a prompt index; the working indicator shows the elapsed time and the running tool. The composer shows friendly model names, ChatGPT usage and a token count, and its folder menu keeps a new chat's draft instead of always opening the folder picker. The workbench panel can be resized and maximized, the terminal follows the theme and has a find bar, and Git changes show line counts, coloured diffs and a this-chat filter. Settings lists its categories at the side, no longer reports a connected daemon as disconnected, and asks before stopping the daemon.
- **Version 0.13.5**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.13.5.

### Fixed

- **Windows attachment locations are read as paths**: an attachment location such as `C:\Users\…\report.pdf` is no longer taken for a URL (the drive letter parses as a URL scheme), so a path outside the workspaces is dropped instead of staying on the attachment, and one inside them is used in place.
- **No empty corner in macOS full screen**: full screen hides the window buttons, but Anda Desktop's sidebar title bar, and the header of a collapsed sidebar, kept their space; they now use it while the window is in full screen.

## [0.13.4] — 2026-10-09

### Added

- **Vision models see attached images directly**: when the active model has the `image` label, PNG, JPEG, GIF and WebP attachments of up to 5 MiB (10 MiB per message) go to it with the message, right after their reference, so it reads the image itself instead of calling `image_understanding` first. The image stays in the model's context for every turn of the task that message starts and is removed when the task ends or is stopped; the saved conversation never holds its bytes, and later the agent inspects it again by `resource_id`. Other formats, larger images, audio, video and documents stay references. Remove the `image` label from a model that cannot read images.
- **Choices fall back to the agent's recommendation**: `ask_user_choice` takes a `default_choice_id`, the option the agent recommends. When nobody answers a card that has one within 3 minutes, that option is selected (`auto_selected: true`) and the task goes on; before, an unanswered choice became a tool error after 10 minutes and the agent almost always ended its turn. Scheduled jobs, goal runs and IM chats, where nobody sees the card, resolve a choice at once instead of waiting on it: with its default, or with an error that tells the agent to say which decision it needs. A message typed in chat releases a waiting choice card (`answered_in_chat`), and the agent follows the message. Approvals still need an explicit answer; an expired approval now tells the agent that the request was not carried out, so it no longer retries it like a timed-out command.
- **Terminal tabs show what Anda is doing**: the terminal UI reports its state with the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) (OSC 7501), so a terminal that implements it can show on a tab or session list that Anda is working, is waiting for an approval (`permission`), a choice (`question`), the ChatGPT sign-in (`auth`) or a configuration to fill in, has finished a task you have not looked at yet (until your next key press), or has failed, with the failure reason or the lost daemon connection as its message. Quitting removes the report. Other terminals ignore the sequence, and a legacy Windows console, which would print it, gets none.
- **Lark and Feishu replies carry files**: local files and stored attachments in a reply are uploaded and sent as image or file messages; before, the whole reply was rejected.

### Changed

- **An agent turn reads as one flow**: in Anda Desktop and the Chrome extension, a turn with tool calls no longer shows a separate card, action bar and timestamp for each round, plus a separate "Show tool output" button for each result. Each step shows its narration followed by a single line per tool call: the tool name, the argument that identifies the call (the shell command, the file path, the memory query) and a red mark when it failed (an error result or a non-zero exit code). Click a line to see the call's input and output; shell results show the command, working directory, stdout, stderr and exit code instead of the raw JSON envelope. Steps without narration join the step before them, reasoning appears as a collapsed **Thinking** line, and runtime notices such as a finished background shell show as a line named by their kind. Copy, print and bookmark stay on the turn's final answer. When the extension's chat is opened in a wide tab, messages keep a centered reading width instead of spanning the window.
- **Messages with attachments start right away**: images, audio, video and files sent with a message no longer go through a separate understanding model before the conversation starts, which could leave it in `submitted` for many seconds with nothing to show. The conversation now starts as soon as the attachments are stored, and the agent sees each one as a reference (`_id`, name, MIME type). When the request depends on an attachment, the agent inspects it with `image_understanding`, `audio_understanding`, `video_understanding` or `attachment_understanding` using the new `resource_id` argument and a question about what you asked, instead of reading a generic description written before it knew your question; it can look again later in the conversation, after compaction too. Each message with attachments also loads the matching tool, mid-conversation too, so the agent does not have to look it up first. Attachment contents still never enter the conversation history. `/side` requests pass attachments to the model directly, as before, without the extra understanding step whose result they discarded.
- **WeChat SDK from crates.io**: `weixin-agent` 0.2 → 0.3, used as published instead of the vendored copy with HTTP client injection, which is removed. The protocol follows openclaw-weixin v2.4.6, and an unknown message item no longer fails a whole update batch. WeChat does not need a proxy, so its traffic no longer goes through `https_proxy`.
- **`anda autostart uninstall` only removes the login entry**: on macOS and Linux it also stopped a daemon that the login entry had started; like on Windows, a running daemon now keeps running. The daemon's `GET /auto_update` and `POST /auto_update/install_and_restart` routes and the WebSocket `auto_update_status`, `auto_update_check` and `auto_update_install_and_restart` methods are removed: no Anda client used them, and Anda Desktop installs a runtime update through `anda update` after active tasks finish. `POST /auto_update/check` stays for the terminal UI's update notice.
- **Goal mode audits the work and waits for you**: the goal supervisor judged progress from a history cut down to text, where the tool calls and outputs it is told to check were replaced by placeholders while the model's reasoning stayed. It now reads the visible text with the tool calls and outputs, clipped at both ends, without reasoning or attachments. When only you can unblock the work (an answer, a decision, credentials, access or an approval), the supervisor answers `blocked`: the goal stays active but waits, with a "Goal paused" message saying what it needs, instead of running again on every idle tick, and your next message resumes it. Supervisor usage is counted when an evaluation fails too, and a verdict without `complete` and `reason` no longer reads as "continue".
- **The terminal UI reads only what changed**: an open TUI downloaded the whole conversation every 2 seconds while idle, and its 60-second keepalive refreshed the session so it never completed. It now reads the new part of the conversation against the snapshot it holds, and reads it whole only without a snapshot or while an action card it shows is pending; the keepalive goes out only while the conversation is live.
- **Default model list**: a new `config.yaml` adds `gpt-6.1-sol` on the OpenAI API with an API key (the entry removed in 0.13.2 used the Codex endpoint) as a `memory` model, and `claude-haiku-5-5` (`effort: max`, 400K context, 128K output) replaces `claude-sonnet-5-5` as the Anthropic `flash` model. `claude-opus-5-5` and `gemini-pro-latest` drop the `image`, `audio` and `video` labels, which stay on the `flash` models; `gemini-flash-latest` drops `memory`, `mimo-v2.6-pro` gains it, and `gpt-6-luna` runs at `effort: max`. Anda Desktop's **Connect a model** offers these presets; configs created earlier keep their entries.
- **Anda stack updates**: Brain 0.13.4, Engine 0.16.8 on Core 0.16.3, KIP 0.14.2, AndaDB 0.14.2 and Cognitive Nexus 0.14.4, all from crates.io, plus `rmcp` 3.5.1 (now also a direct dependency, resolving to the Engine's copy) and `tokio` 1.53.2. The fixes they bring are listed below.
- **Version 0.13.4**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.13.4; the extension moves up from 0.13.2.

### Fixed

- **Brain memory and strict tools work on Claude models**: Anthropic rejects `oneOf`, `anyOf` and `allOf` at the top level of a tool's schema and fails the whole request with a 400. `execute_kip` and `execute_kip_readonly` declared "`command` or `operations`" that way, so with a Claude memory model every Brain Formation, Recall and Maintenance pass failed and conversations stayed at **Waiting for processing**. KIP 0.14.2 removes the combinators from those tools, and Engine 0.16.8 drops top-level combinators from any tool sent to Claude, MCP servers' tools included. Brain retries a failed Formation, for example when the daemon starts, so those conversations are processed after the upgrade. Engine 0.16.6 and 0.16.7 also fix strict tools on Claude: a nullable enum (such as a subagent's `effort`) and more nullable fields in one request than Anthropic allows (the browser tools have many) each failed every request that offered them; a strict tool beyond Anthropic's per-request caps is now sent as a regular tool.
- **A stale pid file no longer blocks the daemon or `anda stop`**: a daemon that died without cleanup (killed, crashed or cut off by a power loss) left its pid file behind, and after a reboot that pid often belongs to another process. The next daemon then refused to start ("already running with pid N") although it held the daemon lock, `anda start` and the terminal UI waited and gave up, `anda status` reported `process_unresponsive` so Anda Desktop never started it, and `anda stop` or `anda restart` sent SIGTERM to the unrelated process. The daemon lock alone now decides whether a daemon runs: a pid file no daemon holds is dropped and overwritten, and a pid outside the valid range is ignored, so a signal never targets a process group.
- **Users sharing a source no longer lock each other out**: since 0.13.0, when two users reached the daemon on the same source (clients without an explicit source or workspace share a fallback one), the source pointed at the last one's conversation and the other's next message failed with "conversation not found"; after one sent `/new`, the other was locked out in turn. A conversation the caller does not own now means the caller starts their own, and the session lookup finds the caller's own session instead of another user's, which created duplicate sessions. The earlier conversations a fresh conversation gets as context keep their last 20 text messages each, without reasoning or tool traffic; this history could grow as long as the context window. A failed conversation that continues in a new one no longer carries its failure reason.
- **Retries no longer resend POST requests**: the shared HTTP client replayed a request that got 408, 429, 502, 503 or 504 at once and without backoff, POSTs included, on top of the Engine's backoff and the channels' delivery retries: a 429 could turn into 12 requests with `Retry-After` ignored, and a 502 or 504 could submit a POST twice. Only idempotent methods are replayed now. A quoted error body is cut to 1 KiB, so a proxy's HTML error page no longer floods the logs and the model, and public URL fetches send a User-Agent, which some hosts require.
- **Attachment understanding cleans up after itself and reads its arguments strictly**: `attachment_understanding` no longer leaves a copy of every attachment it hands to its tools in the system temp directory (`anda-bot-attachments`); the copy is deleted when the run ends, fails or is cancelled. Arguments of the wrong type, such as a quoted `resource_id`, now return an error the model can correct instead of being read as the question with the attachment dropped. A location given as both `url` and `path` is loaded once, an attachment with neither content nor a location is reported without a model call, an image, audio or video attachment whose bytes show another format of its kind (a BMP named `.png`) is sent as that format, and names such as `IMG_0001.JPG` are recognized by their extension. Extracted text comes back verbatim up to 64 KiB (was 256 KiB) and is summarized from at most 512 KiB (was 1 MiB), so a large file no longer fills the conversation or overflows the summarizing model's context.
- **A scheduled shell job can no longer hang its cron slot**: a shell job whose command exited at the moment the shell handed it to the background could be reported as running without ever reporting its exit, so the job waited forever and kept one of the scheduler's concurrent slots. anda_engine now always reports the exit of a command it reported as running (Engine 0.16.6), and the scheduler stops waiting once the shell's 24-hour runtime limit plus a minute has passed, failing the run instead.
- **Resending an attachment keeps a working reference**: sending a file whose content was already stored, for example the same screenshot twice, gave the message an `_id` that was never saved, so loading or downloading it failed with "not found". It now points at the stored copy.
- **Browser tools stay with the right user, chat and browser**: a request without a browser of its own (the terminal, an IM channel, a scheduled job) now drives the requesting user's most recently used extension browser instead of whichever browser was seen last, so it no longer navigates inside an Anda Desktop chat's built-in browser or, when the daemon has several users, another user's browser; a browser session another user registered cannot be taken over, and a browser can only answer the actions it was sent. Browser tools are offered to a conversation only when it has such a browser. When the extension is disconnected, `launch_browser` and the reconnect before an action start the browser the session belongs to (Edge or Chromium, not always Chrome). `open_file` resolves a relative path against the chat's workspace rather than the first configured one, screenshots and PDFs saved under `browser-screenshots/` are deleted after 7 days, and a page result that happens to carry a `data_url` is no longer treated as a capture. The workspace folder picker is titled in the language Anda Desktop is set to, in all six translated languages, instead of only Chinese or English from the system language.
- **The browser extension acts more reliably on real pages**: `execute_javascript` runs a script once; a script that failed at run time with a `SyntaxError` (a failed `JSON.parse`, an invalid selector, `response.json()` on an HTML error page) used to run again up to twice more, repeating its clicks or requests. `press_key` Enter now submits forms and activates focused buttons, and Space types a space. Clicks and typing land on their target on sites with smooth scrolling, a click at given coordinates no longer scrolls the page away from that point first, and targets are located after the debugging infobar has resized the page. The debugger now stays attached for 5 idle seconds, so a run of actions no longer makes that infobar flicker. `scroll` uses a native wheel at the viewport center, which also scrolls the inner panes single-page apps use. Navigation no longer waits up to the whole action timeout for a busy page's network to go quiet (now at most 3 seconds), and a page that started loading but never finished (a hung image or iframe) returns with `page_ready.timed_out` instead of failing the navigation. Full-page screenshots measure the page in CSS pixels (on high-DPI screens they captured an area twice as large) and stop at 8,000 pixels, reporting `truncated`. The daemon now waits 10 seconds beyond an action's timeout for the browser's reply, so these reports arrive instead of a bare timeout.
- **Runtime updates no longer pile up on disk or diverge between processes**: every release the update check downloaded stayed in `~/.anda/updates`, one binary per release; now only the newest download is kept, and it is removed once it is installed or the running build is current. Partial downloads no longer remain in the system temp directory. The update state moved from the daemon's database to `~/.anda/auto_update.json`, so the daemon (behind the terminal UI's notice) and `anda update --check` (run by Anda Desktop) see the same check and download instead of repeating them and overwriting each other's state. A release without a checksum fails before its binary is downloaded, a failed check retries after an hour instead of a day, a beta build is offered the final release of its version, and a download that another install has already caught up with is no longer offered as an update. On Windows, login autostart registers the Anda home without the `\\?\` prefix, which `cmd.exe` cannot use as a working directory, and a failed executable replacement no longer leaves its staged copy next to `anda.exe`.
- **Side requests stay read-only and prompts reach the model as typed**: `/side` no longer uses up the memory briefing meant for the next session, and the side agent can no longer discover and call write tools through `tools_select`. `$NAME` and `/skill NAME` go to a skill only when an active skill has that name, so "$HOME is unset" reaches the model as typed, and `/skill` in a running session loads the skill as a new session does. When queued owner and external IM messages are merged into one, it counts as external, so external messages no longer reach memory as the owner's. Agents get a resource's metadata from `resources_api` without its bytes, which clients still receive. A file whose bytes another user already stored is shared with the sender instead of being refused, a failure to store a tool's artifacts no longer fails the call that already ran, and a relative download directory starts at the chat's workspace, like the file tools.
- **Editing a scheduled job keeps its schedule**: Anda Desktop's editor sends the current schedule with every change, which reset `every` timers and made a finished one-time job uneditable; only a changed schedule reschedules a job now. A one-time job that already ran shows as completed instead of paused, resuming refuses a job with no future run, and a new schedule reactivates it. A schedule that no longer parses disables the job instead of running it again at once, and an oversized delay is rejected instead of panicking. `list_cron_runs` returns 512-character previews and creating, updating, pausing or resuming a job returns its summary, so cron results no longer fill the conversation; `get` returns the full job. A shell run records its output as the result and a one-line reason as the error, judged by its state and exit code. Anda Desktop's Automations list shows completed jobs and both the error and the output of a run, and the tool docs say that 6- and 7-field cron expressions count weekdays from 1 = Sunday.
- **IM channels answer, split and thread replies correctly**: a command the runtime rejects (`/goal` without a prompt, `/stop` with nothing running) now gets a reply for trusted users instead of only a log line; external users still see no internal details. A `/side` reply on a route without a conversation is delivered. Telegram keeps `message_thread_id` only in forum topics, so replies in ordinary supergroups stay in the chat. Long replies split at a newline or space only in the second half of a chunk, so CJK text is no longer cut into slivers, and a code block cut by a split is closed and reopened. Lark acknowledges websocket events it cannot parse instead of having them redelivered, typing indicators and acknowledgement reactions no longer hold up incoming messages, and WeChat saves media straight into the workspace.
- **MCP sign-in survives retries and unavailable servers**: calling `connect_mcp_server` again while an authorization is pending returns the same authorization URL; it used to start over, invalidating the URL being approved and any `redirect_url` about to be pasted. A started flow completes even when the browser closes the callback tab or the tool call is cancelled. Once the grant is stored, a server that is down right after consent keeps its registration and `mcp.json` entry and reconnects without another sign-in, and an abandoned attempt no longer blocks reusing its id. Token refresh, code exchange and sign-out can no longer overwrite each other's grants. Approval cards redact credentials in any URL argument (they showed `postgresql://user:password@…` verbatim), servers reloaded from `mcp.json` register as "Anda Bot" too, and `add_mcp_server` refuses a duplicate `mcp.json` entry before asking for approval.
- **Bookmarks stay per user and lose nothing**: a bookmark lookup matched the first row for a conversation, so another user's bookmark hid yours and every **Add bookmark** inserted a duplicate. A folder list that failed to decode was read as empty and the next save wrote that over every user's folders; it is an error now, as is a failed removal, which reported that nothing was removed. Previews fit their 280 bytes instead of ending mid-sentence and their model call times out after 10 seconds, and a page that exactly fills its limit no longer leads to an empty next page. In the Bookmarks workspace of the Chrome extension and Anda Desktop, folders show as a tree, a narrow window puts the detail under the list instead of scrolling sideways, a selected message is fetched once instead of on every search keystroke, a search without loaded matches says so, and the "Linked Brain concepts" section, which showed the message's first five words, is removed.
- **The skill library shows every live skill**: the library found skills with its own scan, which skipped a whole directory over one deep or unreadable folder, so skills the agent still used were missing and could not be disabled. It now uses the registry's scan, keeps partial results and shows scan problems on the source. A `skills-manifest.json` that cannot be parsed is reported instead of being reset, which lost every enable and disable. Same-name skills in one source get their own ids and are marked as conflicting, reads of inline skills count as usage instead of every inline skill showing as unused, and `legacy:` manifest ids move to the Personal source. In the Skills workspace, toggling or reloading a skill no longer resets the list and the Files tab, a slow file no longer leaves the viewer spinning, search matches names and descriptions (matching paths made most queries match every skill), and source names are localized.
- **Chat shows text as written and skips needless work**: chat in the Chrome extension and Anda Desktop no longer turns "(c)" into © or "+-" into ±, and it follows a new message only when you had reached the end of the previous one or just sent it. A file over 20 MiB is refused with a reason instead of dropping the connection, and the other files sent with it still attach. In the extension, opening Settings no longer reloads every model from `config.yaml`; status codes such as "working" or "send failed" and print labels appear in the UI language; confirmations use the extension's dialog instead of the browser's; page-content attachments keep non-Latin titles; channels deleted elsewhere leave the list; and the dashboard's **Save** button, which only switched tabs, is gone. While the daemon is down, the service worker backs off its reconnects from 3 to 30 seconds, and an unchanged conversation no longer rebuilds its transcript on every poll.
- **Voice sessions keep going**: in `anda voice`, a failed turn (transcription, agent, speech or playback) is reported and the next recording starts instead of ending the session, and a missing audio player is reported before the first recording rather than after paid speech synthesis. A Ctrl-C pressed during a request, or while waiting for the ChatGPT login, is no longer lost. `anda install` run from Homebrew's `anda` reports a Homebrew install and no longer appends a PATH line to the shell profile; on Windows, a directory already on PATH skips the PowerShell call that Anda Desktop triggered on every start. `anda update` fetches the checksum before the binary, so a missing checksum fails at once, and CLI errors from the daemon read `code: message`.
- **Transcription and speech work from attachments and report real errors**: `transcribe_audio` takes a `resource_id` and transcribes the caller's own audio attachment; the model never receives attachment bytes, so it could not transcribe one, although the docs said it could. A 25 MB upload now holds about 25 MB during the request instead of about 83 MB. An invalid default transcription or speech provider stops startup with its own error instead of "not configured. Available: []". Edge TTS suggests installing `edge-tts` when it is missing and reports only the last line of a Python traceback, and both tools list their providers, default and limits.
- **Terminal UI**: `/memory` and `/brain` output and action receipts show as neutral notices instead of red errors. `/new`, and a reconnect that restores a conversation, clear the visible screen as well as the scrollback; a reconnect that restores nothing keeps the written transcript. The composer draft survives reconnects and `/memory` commands that cannot start, a choice draft is dropped once its card is answered elsewhere, the "connection lost" notice clears when the daemon recovers, and pasting focuses the composer.
- **Model reload and the active model**: the models the daemon reports, and its answer to a model switch, come from the live registry; a cached copy drifted when a model was chosen by label or a reload raced a switch. Reloading models rebuilds Brain's model registry the way startup does and warns that the loaded Brain keeps its model until the daemon restarts. Skill diagnostics recognize `actions_api`, `anda_bot_api` and the IM tools.
- **Configuration checks**: a `users[].id` of `owner` or `default` is reported as a setup issue; the user registry rejected it at startup. A Lark and a Feishu channel may share an id instead of sending the daemon into setup mode.
- **Memory workspace and folder picker**: on Linux, cancelling the zenity or kdialog folder picker no longer opens the next picker or reports an error, and a repeated request no longer stacks another picker, possibly hidden behind the browser. Every memory route reports an oversized body as 413 (record watches returned 400), and the busy reply no longer calls a search "memory changes". An activity page reads each conversation once instead of once per row, and an accepted inbox setup is resumed once at startup instead of being polled every 5 seconds.
- **Switching terminal tabs no longer types into the shell**: Anda Desktop's terminal panel redraws a tab from its saved output when you switch to it, and the terminal answered the queries in that output again (device attributes, cursor position, colors), sending the answers to the shell or the program in that tab as if you had typed them; on a tab whose shell had exited, the panel reported "Terminal has exited" instead. Input is now held back until the redraw is done.
- **Attachment names in any script and the Windows UI language**: a stored attachment keeps letters and digits of every script; `报告.pdf` was stored as `pdf`, losing its name and extension. On Windows, the UI language comes from the display languages before the regional format, as on macOS.
- **MIB evaluation runs** (optional `mib` feature): every response carried the run's cumulative cost snapshot twice and the 32 MiB per-run cap counted all of it, so a run was invalidated after about 470 observes instead of the documented 10,000 requests. Cached responses now keep empty cost slots, and every response, replays included, carries the run's current snapshot. `close` is exempt from the cap, `respond` and `act` validate their input before any side effect or model call, a recovered panic reports its costs, and `no_memory` runs skip Brain maintenance on their empty Space.

### Upgrade notes

- With TTS enabled, `tts.default_format: pcm` or `ogg` now stops the daemon from starting. Use `wav` instead of `pcm`, whose headerless audio no Anda client can play, and `opus` instead of `ogg`.

## [0.13.3] — 2026-10-01

### Changed

- **Version 0.13.3**: the `anda_bot` crate, its lockfile entry and Anda Desktop advertise 0.13.3. The Chrome extension is unchanged and stays at 0.13.2.

### Fixed

- **Check for updates covers the desktop app again**: in Anda Desktop, **Check for updates** in the tray or **Settings** stopped after the `anda` runtime whenever a new runtime release was ready or the runtime check failed, so the desktop app itself was not checked or updated; while a runtime release was ready, the tray offered only its install action. It now moves on to the desktop app after the runtime update is installed, postponed or fails, and the update dialog keeps both results, including any errors, each labeled in the desktop's UI language. The desktop app's release feed is checked while the runtime check runs, so downloading a new `anda` no longer delays it. The tray always lists **Check for updates**, next to the install actions for a ready `anda` or desktop release. The install docs in every language describe both updates.
- **A failed update check keeps a downloaded `anda` release**: a check that failed, for example while offline, marked a release that was already downloaded and verified as failed, so Anda Desktop's tray dropped its install action and `anda update --check` stopped reporting it until a later check succeeded, up to a day later. The release now stays ready next to the reported error, and a failed install keeps it for another try, unless the file no longer matches its checksum or the release is not newer than the running `anda`. After such a failure, **Check for updates** reports the error instead of offering the install, because installing needs the release server as well.

## [0.13.2] — 2026-10-01

### Added

- **Sign in with ChatGPT**: connect an eligible ChatGPT plan from Anda Desktop, the Chrome extension, `anda auth login chatgpt`, or Ctrl+G in the TUI. A setup gateway makes the first login possible without an API key. Accounts share encrypted daemon-owned credentials, rotating token refresh, model discovery, logout/revocation, and explicit session transfer for self-hosted machines. ChatGPT plan inference uses the public Responses API with local tools and no automatic fallback to API-key billing. Plan providers are owner-only; audio/video and transcription retain separate providers. In Anda Desktop and the extension, the account controls live in Agent configuration → Models, and choosing a model there keeps unsaved edits to the rest of the configuration.
- **Connect a model on first use**: when the daemon reports that no model is set up, Anda Desktop opens **Connect a model**. Sign in with ChatGPT and confirm a model, or pick a preset from the bundled `config.yaml` and enter only its API key. Saving changes just that provider and `model.active`, keeps the rest of the file and its comments, checks the configuration's revision and never overwrites a model already set up with another endpoint; the guide finishes once the daemon has loaded the model, without a paid test request. **Set up later** is remembered per Anda home: chat keeps your draft and a connect button, and **Settings → General → Connect a model** reopens the guide. The guide also carries the launch-at-login choice, replacing the "installed" dialog that the first run showed before any model was set up.

### Changed

- **Default model list**: a new `config.yaml` lists `mimo-v2.6-pro`, `mimo-v2.6-flash`, `kimi-k3`, `glm-5.3` and `glm-5.3-flash`, replacing `mimo-v2.5-pro`, `mimo-v2.5`, `kimi-k2.6`, `glm-5.1` and `step-3.7-flash`. `mimo-v2.6-flash` uses MiMo's Anthropic-compatible endpoint, the Kimi and GLM entries have a 400K context window and 128K output, `glm-5.3` drops the `memory` label, and `gemini-flash-latest`, `gemini-flash-lite-latest`, `mimo-v2.6-flash` and `kimi-k3` run at `effort: max`. The `gpt-6.1-sol` entry, which used the Codex CLI's token, gives way to a pointer to Sign in with ChatGPT. Anda Desktop's **Connect a model** offers these presets; configs created earlier keep their entries.
- **Version 0.13.2**: the `anda_bot` crate, its lockfile entry, Anda Desktop and the Chrome extension advertise 0.13.2.

### Fixed

- **Agent configuration in narrower windows**: in Anda Desktop and on the Chrome extension's configuration page, a window narrower than 1280 px shows the YAML preview under the form instead of squeezing the form between it and the section list; on small screens the section list wraps into a grid, and switching sections starts at the top of the form. The model provider fields are labeled in the selected UI language; Anda Desktop showed them in English.
- **Homebrew formula passes the tap's checks**: 0.13.1's arm64-only `anda` formula declared its macOS download inside `on_macos`, which Homebrew's style audit rejects, so the tap's test-bot failed. The Apple Silicon build is now the formula's top-level download, with per-architecture Linux overrides; Intel Macs still get the arm64 requirement.

### Upgrade notes

- A configuration that still uses the Codex endpoint (`https://chatgpt.com/backend-api/codex`, such as the earlier `gpt-6.1-sol` entry) keeps borrowing the Codex CLI's `~/.codex/auth.json` token and now logs a warning. Run `anda auth login chatgpt`, or **Continue with ChatGPT** in Anda Desktop or the extension, to give Anda its own ChatGPT plan session; the old entry can then be removed.

## [0.13.1] — 2026-09-30

### Added

- **Desktop update dialog**: **Check for updates** in the tray or **Settings** opens a dialog at once that shows the check, download and install progress and keeps the result or error until you dismiss it, even when the window was hidden or had not been opened yet. Closing the dialog leaves the update running, and clicking again shows its current progress. Before, the result arrived as a chat message or a system notification. The dialog's labels and check messages follow the desktop's UI language.
- **Automatic desktop update checks**: signed Anda Desktop releases check their update feed one minute after launch and then six hours after each check, with the window closed or the service stopped too; before, only the `anda` runtime was checked on a schedule. A new version appears in the tray and is announced once per version while the app runs; a check with no update or a network failure stays quiet. Downloading and installing still ask first. Development and unsigned builds skip these checks.

### Changed

- **macOS releases are Apple Silicon only**: releases no longer carry `anda-macos-x86_64`, `anda_launcher-macos-x86_64`, `Anda-mac-x64.dmg` or its update files, and `latest-mac.yml` lists only the arm64 build. On an Intel Mac, `anda update` and the daemon's automatic update report an unsupported target instead of failing on a missing download, and `install.sh` says to build from source; on Apple Silicon, `install.sh` now picks the arm64 build when its shell runs under Rosetta. The Homebrew `anda` formula and `anda-desktop` cask require arm64, and the cask declares macOS. The READMEs, install docs in every language and the website's download notes say Intel Macs build from source.
- **Release packaging reuses the release's `anda`**: each desktop package bundles the `anda` binary built earlier in the same release; a CI build without it fails instead of compiling a different one. Packaging installs only the desktop and Chrome extension dependencies, and the Homebrew formula and cask are generated from the release's own checksums, with the cask's `homepage` corrected so the tap's checks pass.
- **Docs site logo**: the navbar logo and favicon of the documentation site are the website's Anda head mark instead of the older square logo.
- **Version 0.13.1**: the `anda_bot` crate, its lockfile entry and Anda Desktop advertise 0.13.1. The Chrome extension is unchanged and stays at 0.13.0.

### Fixed

- **Closing a fullscreen window on macOS**: hiding a native fullscreen window left an empty Space behind. Closing it now leaves fullscreen first and hides the window once that finishes; a second close during the exit is absorbed, and reopening from the Dock or tray during the exit cancels the hide. The window keeps its chats and unsent drafts.

### Upgrade notes

- 0.13.0 is the last release with Intel Mac builds. On an Intel Mac, `anda update` and the daemon's automatic update in 0.13.0 or earlier fail to download 0.13.1, Anda Desktop 0.13.0 offers 0.13.1 but cannot download it ("ZIP file not provided"), and Homebrew refuses the arm64-only formula and cask. Stay on 0.13.0 or build `anda` from source.

## [0.13.0] — 2026-09-30

### Added

- **Reload models from the composer**: Anda Desktop has a button next to the composer's model picker that has the daemon re-read its configured models, so providers added or changed in the configuration appear without a restart.
- **Memory entity pages**: the Memory workspace in the Chrome extension and Anda Desktop opens a page per entity from **About you**, **Brain itself** and **System** (the Brain's own `$self` and `$system`), a name search or the subject and object of any record. It lists the entity's claims newest first, grouped by relation, each marked with Brain's current belief under `kip:memory-default` (current, contested, uncertain, or replaced by a newer statement, which stays as history), and draws the related entities of that page as a small graph with at most 24 nodes. Only claims the record list may show are listed or searched; an entity no such claim names is reported as not found. The daemon serves this as `memory_entity` and `memory_entity_search` (`GET /daemon/memory/v1/entity` and `/entities`), owner-only like the other memory methods, and records now carry `subject_id` and `object_id`.
- **Anda Desktop releases**: every GitHub release now carries Anda Desktop for macOS arm64 (`Anda-mac-arm64.dmg`), macOS x64 (`Anda-mac-x64.dmg`) and Windows x64 (`Anda-win-x64.exe`), built from that release's `anda`, plus the `anda-desktop` Homebrew cask, which depends on the `anda` formula. Signed builds update through the release's update metadata.
- **`anda install`**: installs the running `anda` at the CLI location the install scripts use (`~/.local/bin`, `%LOCALAPPDATA%\Programs\AndaBot` or `ANDA_INSTALL_DIR`), keeps a newer or Homebrew-managed install, adds the directory to `PATH`, copies curated skills bundled next to it and retires the old tray launcher. Anda Desktop runs its bundled copy this way on every start, so the desktop, terminals and the Chrome extension share one `anda` and one daemon.
- **Skill catalog tools**: `skills_list` pages through the skill catalog and `skills_read` reads a skill's `SKILL.md` or a bundled reference file in pages, as the `skills_manager` description now directs. Delegated skills get `skills_read` by default, so they can read their own references outside the workspaces.
- **Supervised shell sessions**: `shell` waits for a command for 10 seconds by default (the agent may ask for up to 30); a command still running then keeps going in the background for up to 24 hours, reports its output to the conversation, and can be polled, stopped or have its log read with the new `shell_session` tool. Commands in a registered CLI or desktop directory stay reachable the same way. Session stdin and PTYs stay disabled. Approval cards show a working directory the command asks for, and one outside the active workspace always needs approval.
- **`apply_patch`**: a multi-file patch tool over the same workspaces as the file tools. It validates every change before writing, supports dry runs and expected SHA-256 versions, preserves encodings and line endings, and never overwrites a file when adding or moving one.
- **Memory Interface integration**: with the embedded host, each Formation window is staged under the Bot's own source identity and Formation context and sent as a KIP Memory Interface `observe` whose key names the conversation, window and attempt. The window row keeps its receipt, its state follows the receipt's phase, and an interrupted submission replays the same receipt instead of forming the window twice; a longer window after an interruption or a definite rejection moves to the next attempt. HTTP-only clients keep the direct Formation path.
- **Recall barrier and session briefing**: `recall_memory` first waits up to 20 seconds for the conversation's own outstanding receipts, notes which are still processing or failed, and clears them only after a successful recall. A new session starts from the memory attention raised since the last one (host reads only, no model call; external IM senders never receive it).
- **Memory attention and feedback tools**: `brain_attention` also returns due commitments and fired watches since the caller last looked, with a saved per-caller cursor, whether or not the inbox is configured. `brain_runtime_status` adds the Memory Interface descriptor. The new `brain_feedback` tool records the model's own report as attributed agent evidence; restricted memory modes and external IM users cannot use it.
- **Three kinds of correction**: records offer **I said it wrong** (native supersession), **Things changed** (a new claim from now; temporal succession ends the old value) and **You recorded it wrong** (Memory Interface `revise` with `misrecorded`: recording repair from the original source, confirmed once processed). The browser change dialog asks which one applies, in all six languages.
- **Configurable Brain runtime**: `brain.runtime_config` and the `BRAIN_RUNTIME_CONFIG` override load trusted runtime configuration before the first Space opens. Native attention, action, semantic, utility, trust, and learning bindings are validated at startup; ordinary Formation, Recall, and Maintenance remain available without this configuration. Added deployment examples and localized integration documentation.
- **Durable attention inbox**: the browser Brain view now includes an Attention inbox, and the TUI adds `/brain inbox`, `/brain status`, pagination, clarification answers, and attributed statements. Models can select `brain_attention`, `brain_respond`, and `brain_runtime_status`. Access follows the authenticated caller's configured native principal, excludes untrusted external IM users, and preserves channel/thread routing. Browser responses persist locally before sending so retries reuse the same event key and text after a lost acknowledgement or reload.
- **Recall budgets and persistent receipts**: `recall_memory` accepts an optional tokenizer, packet-token limit, and context-token limit. The host journal retains Recall delivery receipts and their conversation/turn associations, plus Formation submission windows and accepted Brain conversation IDs. `/brain formation <id>` reports the specific Formation conversation's progress; uncertain acceptance is retained for reconciliation instead of blindly resubmitting.
- **Optional native learning integration**: the independent `learning` Cargo feature enables Brain's `workflow_http_v1` bindings with separately authenticated executor, observer, and cohort-source services. Independent Outcomes have a native HTTP route and typed client, but are not exposed as model tools. Example configuration leaves automatic learning and calibration approval off; enabling the feature alone does not enable automation.
- **Isolated MIB evaluation host**: the optional `mib` feature adds the loopback-only `anda mib` command, with separate agent and memory-backend protocols, isolated run namespaces, persistent/no-memory modes, Recall budgets, request deduplication, bounded run lifetimes, cumulative cost receipts, and evaluator-only learning audits. It starts before production home, identity, daemon, IM, cron, and browser initialization. Normal/ungated learning conditions remain unsupported and cost accounting is explicitly incomplete.
- **Trusted shell workspaces**: CLI, voice, and browser workspace selection can register an existing absolute directory with the daemon. Only the authenticated local owner can register and use these canonicalized workspace roots; forged request metadata cannot grant shell access to an arbitrary directory.

### Changed

- **One dialog for results, forms and confirmations**: in the Memory workspace of the Chrome extension and Anda Desktop, memory search results and entity name matches open in a dialog whose body scrolls under a fixed title, instead of lengthening the page. Closing it keeps the last results, which **Show results** reopens without searching (and paying) again. The memory change and inbox setup dialogs, the extension's settings and its delete-channel confirmation use the same dialog, with their actions pinned below the scrolling body; a confirmation is not dismissed by a click outside it.
- **One tray: Anda Desktop**: the tray shows the service state and restarts it, installs `anda` updates after active tasks finish, copies a Chrome extension token and opens the logs; the first run asks whether to start Anda at login. A login start stays in the tray without a window. Automatic reconnects no longer start a daemon that was stopped elsewhere, and the desktop writes its UI language to `launcher/ui.json` for approval cards and the extension.
- **`anda_launcher` retired**: the menu bar/tray launcher is replaced by a transitional binary with the same release name. When an old launcher updates to it, or the desktop or an install script runs `anda install`, the launcher's login entry, `Anda Bot.app`, shortcuts and sidecar are removed; if it started at login, the daemon keeps starting at login.
- **Signed macOS command line**: when the release environment has the Developer ID certificate, `anda-macos-*` and `anda_launcher-macos-*` are signed and notarized, so a binary downloaded in a browser runs without a Gatekeeper warning. The desktop's bundled `anda` is signed with the same identifier and microphone entitlement, so terminal voice input works and macOS permissions carry over across `anda update`.
- **Install scripts install the command line only**: `install.sh` and `install.ps1` install `anda` and the curated skills, register daemon autostart with `anda autostart install` and restart the daemon; they no longer install a tray.
- **Windows autostart without elevation**: `anda autostart install` writes a per-user `Run` value that runs `anda start` instead of creating a logon scheduled task, and removes the old task.
- **Desktop updates never stop the service**: the bundled runtime is no longer run as the daemon, so the desktop app updates on its own; the managed-runtime environment variable and capabilities are removed.
- **Subagent turns**: when a background subagent finishes a turn, the main agent is told at once that the session is idle and receives the artifacts the turn produced, instead of waiting for the session to close after its idle timeout. Closing a session whose turn was already reported no longer repeats its result.
- **Engine 0.16.4 from crates.io**: the shell session fixes (the legacy approval gate, `NativeRuntime::for_workspace`, console-free Windows sessions) ship in anda_engine 0.16.3, and this release builds on 0.16.4, so building no longer needs the sibling `../anda` checkout.
- **Daemon controls are the owner's**: shutting the daemon down, installing an update, reloading models, switching the active model and opening the workspace picker now require the local owner, like configuration and maintenance already did. Other trusted users keep using the agent in their own sessions.
- **Resource downloads stay in the workspaces**: `resources_api`'s `DownloadResource` saves only inside a configured workspace or the system temp directory, like the file tools; it is not approval-gated and no longer writes anywhere else.
- **Secret-like shell targets always ask**: a command that touches `.env`, SSH or cloud credentials, keychains or similar paths needs approval even when the shell risk model would allow it, and background execution or shell syntax no longer hides that reason from the check.
- **Bounded bookkeeping**: source-to-conversation bindings keep the 1,024 most recently rebound sources and record their owner, so listing them no longer loads every bound conversation; IM route bindings keep the newest 4,096; each cron job keeps its latest 200 runs (runs of removed jobs stay for audit); desktop submission receipts are removed after seven days.
- **One shared HTTP client and memory journal**: the Engine and the embedded Brain use the daemon's outbound client, and every memory component records into the same journal.
- **Brain 0.13.3 from crates.io**: the embedded Brain moves to 0.13.3 on Cognitive Nexus 0.14.3, AndaDB 0.14.1 and Core 0.16.2 / Engine 0.16.4; the sibling-checkout patch is commented out. Formation and Maintenance read a bounded index of saved notes (ids and short excerpts) instead of every note, and a note store that cannot be read fails the pass, which is retried. The Recall tokenizer identity is `o200k_base@tiktoken-rs-0.12` and `recall_memory`'s schema follows it; budgets that name the earlier `o200k_base@tiktoken-rs-0.12.0` are still accepted.
- **MCP servers use Engine 0.16.2's bounds**: tool catalogs, descriptions and results are size-limited (32 KiB of text per result), connection setup, requests and whole calls have deadlines (90 s, 180 s and 10 minutes), and calls to one server run one at a time. Bot does not expose these settings yet. Stdio servers still inherit the daemon's environment, with `env` entries as overrides.
- **Chrome extension background work**: the service worker skips browser session registrations for unchanged tab metadata while preserving activity updates when a window gains focus, resolves its session id once, and no longer injects its content script into every tab at browser startup. The side panel no longer registers the session a second time or queries the active tab and language for every conversation poll, backs an unchanged idle conversation off from 3 to 30 seconds between polls, and pauses its language sync while hidden. A right-click only remembers the element; its text is read when "Send this content to Anda" is chosen. `find_in_page` walks text nodes and reports the elements that contain a match instead of their ancestors, `wait_for_element` checks at most every 100 ms, `upload_file` no longer serializes the whole DOM, and element attribute values are capped at 500 characters. Code blocks are highlighted on first render, and the extension ships only the woff2 KaTeX fonts (about 0.9 MB smaller).
- **Leaner goal and tool prompts**: a `/goal` continuation points to the completion audit in the system instructions instead of repeating the full checklist every round; the proof/research success rule and the absolute-path advice now live there once. `create_cron_job` and `send_im_message` describe their contract instead of carrying JSON examples (one scheduled a "daily" summary every 30 minutes), and `manage_cron_job` says that `remove` is permanent but keeps run history. `deep-research` states its research bar with reasons instead of shouted "NEVER"/"ALWAYS" rules and triggers on research needs rather than any "what is X" question, and the `codex` and `claude-code` skills no longer refer to older guides.
- **Default model list**: a new `config.yaml` lists `deepseek-flash` (active, `effort: max`), `gpt-6.1-sol`, `gpt-6-luna`, `claude-opus-5-5`, `claude-sonnet-5-5` (the `flash` model) and the Gemini latest models, replacing `deepseek-v4-pro`, `MiniMax-M3`, `gpt-5.5`, `gpt-5.4`, `claude-opus-4-7` and `claude-haiku-4-5`. Configs created earlier keep their entries; if `claude-haiku-4-5` is your `flash` model, delete its `effort` line by hand, which Haiku 4.5 rejects.
- **Deletion reports its erasure**: confirming a deletion runs a Memory Interface semantic `forget`, which also scrubs Brain's Formation and Recall transcripts that quoted the erased memory; the change keeps the ErasurePlan report (`completed`, `partial` or `blocked`). A deletion the native product path already confirmed is only reconciled.
- **Brain adopts KIP 2.0**: HTTP requests use application arguments (`command` or `operations`, optional `execution`, and top-level `dry_run`) without a `kip` field; responses use KIP 2.0 envelopes and validate both overall and per-operation status. Graph batches declare independent execution explicitly. Ordinary Bot tools retain their existing `result`/`error` response format.
- **Anda stack upgraded**: Core, Engine, Engine Server, and Web3 Client move to 0.16; AndaDB, its storage helpers, and KIP move to 0.14; Cognitive Nexus moves to 0.14 and Brain to 0.13 on `cognitive-memory@2.0.0`; and COSE moves to 0.5. Tests use a drafted option type instead of the removed `Preference` type.
- **Release and build dependencies updated**: the `anda_bot` crate, lockfile, browser extension, docsite and website now advertise 0.13.0, the minimum Rust version is 1.95, Brain uses its registry release by default, `keyring` moves to 4.2.0 and `anydoc` to 0.2, and Ratatui moves from the fork to a pinned upstream 0.30.2 revision. The sibling Brain source patch remains available as an opt-in override.
- **Browser extension modules simplified**: skills, bookmarks, quick prompts, voice sessions, recording, and browser actions now have focused modules and shared wire types. Both bookmark views use the same paging/folder state, and chat action/attachment presenters have dedicated coverage.
- **Shared Rust runtime helpers consolidated**: locale detection, attachment path sanitization, launcher helpers, engine setup, and test infrastructure are shared. Optional streaming capabilities move into `StreamingChannel`, leaving the base channel interface focused on the operations used by the runtime.

### Fixed

- **One-shot CLI shell workspace**: `anda agent run --workspace <directory>` now registers its workspace before submitting the prompt and defaults its source to `cli:<directory>`, so native shell commands use that directory instead of falling back to the daemon's default workspace or failing an explicit `cwd`. Explicit metadata still takes precedence, and `/stop` and `/cancel` skip registration.
- **Shell "workspace is not registered" in an open chat**: the daemon keeps registered directories in memory, so after it restarted (or 24 hours later) a folder chat still open in Anda Desktop or the Chrome extension, or a running `anda` terminal or voice session, ran commands for a directory the daemon no longer knew, and `shell` failed with "CLI workspace … is not registered; reconnect the interactive CLI". Anda Desktop registered a chat's folder again only for chats it had started itself, never for chats started in a terminal. Every client now registers the chat's directory again with each message (not with `/stop` or `/cancel`, so they always get through), and the error no longer tells desktop users to reconnect a CLI.
- **Desktop Changes and Terminal for terminal-started chats**: for a chat started from the `anda` terminal, the Changes and Terminal panels reported "Select this folder as a project before using the workbench." because Anda Desktop trusted only saved projects and folders chosen for new chats, while such chats carry their folder only in their source. The panels now open that folder too; any other path is still refused.
- **The Brain's own `$self` in the system prompt**: KIP 2.0's primer names the Space's designated `$self` by id only, so the Self Knowledge section rendered a bare pointer and the model lost its identity and core memory. It now reads the designated Concept's attributes (not the migrated LegacyRecord facet, which repeats them and doubled the prompt) and stays empty when the Space designates none or cannot show it. The prompt names its participants (`$self`, `$system`, `$external_user`) by `key`, since a KIP 2.0 `name` is only a display label.
- **Migrated records no longer expire**: KIP 1.x `expires_at` was a cleanup signal, and a statement-level `WITH METADATA` default could stamp an Event's expiry onto every node the statement touched, Persons included. The 1.x migration carried that stamp into retention, archived what had already lapsed (on one real Brain, 5 Persons, 3 Domains and 2,288 Assertions) and scheduled `$self`, the owner and other durable records for the retention sweep. Cognitive Nexus 0.14.3 drops the stamp from records of the types 1.x never gave a TTL (Person, Preference, Insight, Domain and the schema types) and the claims between them; Events keep their expiry. A database an earlier build already migrated is repaired once on open: a stamp the migration wrote is cleared, and a record archived only because of it returns to ordinary recall.
- **Current Claude models**: Brain 0.13.3's Formation, Recall and Maintenance no longer force their first tool call, which Claude Opus 5.5, Sonnet 5.5 and Fable 5.1 reject with a 400 over the Anthropic protocol. Engine 0.16.4's `tools_select` no longer sends a non-default temperature, which made selecting tools by `query` silently return nothing, and context compaction (`handoff`, subagents) no longer fails on those models under preserved thinking.
- **Memory from before the upgrade was hidden**: the memory records and entity pages showed nothing for a Brain upgraded from KIP 1, whose claims were all made by the Brain itself (`$self`, `$system`) without Evidence. Such unsourced claims of the Brain's own are now listed for the owner, marked as having no verifiable source and read-only; claims whose Evidence cannot be attributed to the viewer stay hidden. Claims about the owner's own Person read as "you" instead of its principal.
- **Desktop "No recorded submission with this ID"**: after a reply was shown, the desktop could try to restore the submission it had just acknowledged and report this error. The window now drops what it acknowledges at once, and a submission that is no longer pending has nothing to restore instead of failing.
- **Terminal UI exits after a layout change**: in development builds before 0.13.0-beta.1, when the input box, status footer or window size changed while no key was being pressed, `anda` could quit with "The cursor position could not be read within a normal duration": the key reader held the terminal's reply to the cursor query. The inline view is now re-anchored at the position it has just moved the cursor to, without asking the terminal.
- **Channel list shows every channel as working**: the daemon recorded a source's status only when binding it to a conversation, so channels listed by the Chrome extension and Anda Desktop stayed `submitted` with a spinner after their work finished. Each saved conversation status now updates the sources bound to it, and statuses recorded by earlier releases are repaired shortly after the daemon starts. The extension's socket now also receives the daemon's change notifications, so the side panel refreshes its channel list while it is open (at most twice a second, and after reconnecting), as Anda Desktop already did.
- **Desktop runtime updates and login menus**: runtime installation now stops the drained service on every platform so a slow download cannot outlast maintenance and admit tasks before a restart. Menu actions that open the first window after a hidden login start wait for the renderer to initialize. Desktop release signing selects each platform's credentials independently, so Windows credentials cannot enable macOS signing by mistake.
- **Homebrew installs are not self-updated**: `anda update` renamed the new binary over Homebrew's `bin/` symlink, breaking `brew upgrade`. Homebrew installs now report that `brew upgrade anda` is needed (curated skills still update with `anda update --skills`).
- **Desktop installer on Windows**: the NSIS install, update and uninstall checks stopped every process whose path merely started with the install directory, so `...\Programs\Anda` also terminated the CLI daemon and launcher in `...\Programs\AndaBot`. They now match the install directory itself.
- **Goal verdicts stay in the conversation**: the supervisor's "Goal completed" message is saved with the conversation instead of disappearing at the next save, and Formation always cites the saved conversation record, so message-level memory sources stay verifiable for special (`$system`) messages too. A turn's history is written once per save instead of being rewritten separately for Formation.
- **Memory activity no longer rescans all history**: the activity index read every Formation and recall record and loaded each bound conversation every five minutes, a cost that grew with use. It now scans once at startup, follows change notifications afterwards, and skips records it already indexed.
- **Legacy recall activity upgrades**: upgrading an older activity index fills in the existing recall rows' chronological keys instead of inserting duplicate rows on each restart.
- **Resuming after a restart**: one conversation that cannot be resumed no longer stops the others from resuming.
- **Cron state flush errors**: a failed checkpoint stops scheduling and shuts down the daemon so a restart can reopen the poisoned store. The original storage error is preserved instead of being replaced by the shutdown flush error.
- **Memory fixes from Brain 0.13.1–0.13.2**: a Formation window that fails every attempt no longer blocks later windows (after three failed rounds spanning 30 minutes it is cancelled and its receipt reports the failure); memories in a task or context scope stay recallable after Maintenance archives, tombstones or merges the scope's handle; concurrent recalls no longer wait for each other; attention reconciles an idle memory every 15 minutes instead of every minute, so it stays evicted; and the Formation vocabulary cap holds when tool calls run concurrently.
- **Memory search after a restart**: Nexus 0.14.0 opened the Concept collection without its index setup whenever the database was reopened, so Concepts written after the first restart were indexed with the default tokenizer and a word inside a Chinese name was not searchable. Concepts written from now on are indexed with the Chinese word segmenter again.
- **Browser tokens from earlier versions**: tokens exported before Brain audience support keep working without a re-export. The embedded Brain accepts a trusted user's token that names no audience as addressed to its one Space, and still verifies its signature, expiry, subject and scope.
- **Daemon stack overflow during agent turns**: browser WebSocket requests, nested agent runs, system-instruction building (memory sync, Brain reads and the session briefing) and side commands are polled behind type-erased future boxes, so the optimizer cannot merge them into one oversized poll frame. A browser turn that opened a session briefing aborted a development build's daemon on the default 2 MiB worker stack (about 2.0 MiB along that path); with the matching Brain fix the same path uses about 137 KiB in the release build and about 1.05 MiB in a development build.
- **Memory change confirmation**: semantic deletion revalidates the preview's revision and complete deletion scope before admission; expired or discarded deletion/repair previews cannot start work.
- **Formation replay timestamps**: observed windows retain their original source time and input digest across retries, so a fresh runner timestamp does not create a second Formation for unchanged messages.
- **Browser target across windows**: an update to the active tab of another browser window (a title, icon or loading change) no longer makes it the tab Anda acts on.
- **Default browser across profiles**: focusing a browser window refreshes its session activity even when the tab is unchanged, so TUI requests do not keep targeting another connected browser profile after you switch back.
- **Voice capture stays out of the page**: page recording and speech recognition run in the extension's isolated world, so the website's scripts cannot read the audio or transcript or patch the recorder.
- **Extension worker messages**: the service worker answers only the extension's own pages; content scripts cannot reach `anda_rpc`. The "Send this content to Anda" menu follows the launcher's UI language.
- **Daemon resource content in the UI**: resource and TTS blobs arrive as `b64:`-prefixed base64url, which the extension and desktop passed to `atob` or a `data:` URL unchanged. Attachment downloads, spoken replies, the desktop Resources preview and its audio self-test decode them again.
- **Desktop Changes panel with large edits**: the repository revision no longer hashes two full binary diffs, which failed once a diff passed 8 MiB (for example, a modified 7 MiB asset). It uses one porcelain v2 status, whose index object IDs cover staged content, plus file metadata for edited and untracked paths. Changed submodules also contribute their current HEAD, so further submodule commits invalidate stale staging requests even when status and directory metadata stay unchanged. Each 5-second refresh of a repository without changed submodules runs about half as many Git processes.
- **Desktop responsiveness**: terminal scrollback is trimmed in bulk instead of copying up to 512 KiB for every output chunk (about 4 s of main-process work per 64 MiB of output). The browser panel reports its position only when it moves, not on every DOM change in the chat. Browser page actions reuse one isolated world per document, a chat's browser session is registered once per daemon connection, and the bundled runtime is hashed as a stream.
- **Desktop reconnects and settings**: reconnect attempts back off from 10 seconds to 5 minutes instead of running the CLI every 10 seconds forever; an explicit reconnect or waking the computer retries promptly. Update checks and choosing an executable report their errors, a project can be added while the daemon is stopped, the Windows/Linux title bar follows the dark theme, drafts of never-sent chats are dropped at restart, and only running terminals count toward the 12-terminal limit. Every desktop string, including the read-only banner and daemon controls, now comes from one dictionary in all six languages.
- **Bundled skills after the note/todo removal**: `auto-research` no longer lists `note` and `todo` in `allowed-tools` (skill validation warned about them) and `skill-creator` no longer recommends `note`. `deep-research` reads the year from the runtime's Current Datetime instead of a `<current_date>` tag Anda never provides, and its example queries no longer pin 2024.
- **Chinese text in the TUI with upstream Ratatui**: inline scrollback now skips cells covered by a wide character before sending them to Crossterm, preventing trailing spaces from erasing Chinese text in messages and status output. Normal frame diffs retain their style-clearing and emoji handling.
- **Legacy memory migration and startup readiness**: adopt the Nexus migration repairs and allow up to ten minutes for a newly spawned daemon to become ready while its KIP 1.x store migrates. An exited child still fails promptly instead of waiting for the timeout; original legacy task statuses and results remain available in `LegacyRecord`.
- **Recall failures and partial results**: failed recalls are marked as tool errors while preserving measured usage, and bounded Recall packets retain coverage and warning information. Small budgets may yield compact partial candidates; optional runtime status no longer implies that memories are missing when runtime bindings are unconfigured.
- **Caller identity across Brain transports**: HTTP and WebSocket access retain the caller's bearer and Brain audience, subject, scope, and bounded expiry. Inbox queues and pending-response storage remain separated by caller instead of inheriting the global Bot identity.
- **Workspace and approval context after switching channels**: TUI and browser requests keep live workspace, source, and language metadata synchronized, so native shell execution and approval prompts use the current request context.
- **Browser action dispatch**: action lookup uses a null-prototype table so names such as `constructor` cannot resolve to inherited object members; cancellation and settlement share one cleanup path.
- **macOS development/test linking**: dependency packages use `opt-level = 1` to reduce compact-unwind table pressure against the linker's 16 MiB offset limit. `anda_bot` remains unoptimized, with debug information and panic unwinding preserved.
- **Redundant copies of session ids**: `Xid` is `Copy` in Core 0.16.1, so session and thread ids are passed by value.

### Removed

- **Windows setup app (`AndaBotSetup-windows-x86_64.exe`)**: Anda Desktop's installer replaces it; `install.ps1` remains for the command line.
- **`note` and `todo` tools**: Brain is the Bot's long-term memory, so the Bot no longer keeps a second free-form note store. Notes are no longer injected into the system context, memory modes constrain Brain only, and confirmed memory changes no longer have a Bot Notes cleanup step; Brain still resets its own processing Notes. The session task list is gone too: the compaction handoff already carries the remaining steps, and `/goal` supervises long work. Notes saved by earlier versions stay on disk but are not read.
- **Browser cookie and site-data actions**: `get_cookies`, `set_cookie`, `delete_cookie` and `clear_browser_cache` were no longer offered to the agent; they are removed from the daemon, the Chrome extension and Anda Desktop, and the extension no longer requests the `cookies` and `browsingData` permissions. `execute_javascript` in the extension always evaluates through the debugger; its unreachable `scripting` route is gone.
- **Brain graph page**: the Memory workspace in the Chrome extension and Anda Desktop no longer offers **Explore relationships**. The graph drew stored Propositions as relationships, but under KIP 2.0 a Proposition is not an accepted memory, and a view of the whole graph stops being readable as memory grows; source-backed records remain the place to review memories. `@antv/g6` and `@antv/layout` go with it (the extension's scripts drop from about 814 KB to 394 KB gzipped), as do the page's read-only KIP console and Brain space setting: memory pages always use the daemon's `anda_bot` space under the caller's identity, and Anda Desktop's window can no longer call `brain_status` or `brain_kip_readonly`.
- **Memory mode pickers**: the Chrome extension's side panel and Anda Desktop no longer offer a memory mode for new chats; every chat uses and saves memory as usual. `anda agent run --memory-mode no-store` or `off` still starts a restricted conversation.

### Upgrade notes

- Installing Anda Desktop, updating an old tray launcher, or rerunning an install script removes the Anda Bot launcher. Its settings in `~/.anda/launcher/ui.json` are kept and now follow the desktop's language. Homebrew users can install the tray with `brew install --cask ldclabs/tap/anda-desktop`.
- The first start after this update upgrades the memory database's Nexus collection schemas and builds two indexes over the stored rows. Let it finish; do not stop the daemon while it starts. Afterwards do not run a development build of `main` from before 0.13.0-beta.1 on that database: its Nexus keeps the newer schema without maintaining those indexes.
- Search index entries are not rebuilt. A Concept written by an earlier version after a restart keeps its earlier terms, so a word inside its Chinese name may not match until the Concept is updated.
- A database that an earlier build migrated from KIP 1.x is repaired once on the first start with Cognitive Nexus 0.14.3: records archived only because of a stamped expiry return to ordinary recall, and anything archived for another reason stays archived.
- Back up the memory database before the first KIP 2.0 startup. Migration runs before the gateway becomes ready and may take several minutes.
- Browser credentials exported by earlier versions keep working without a re-export: the embedded Brain accepts a trusted user's token that names no audience as addressed to its one Space, still verifying signature, expiry, subject and scope. Custom Brain clients must adopt the KIP 2.0 application request and response formats above.
- A 0.12.0 database is KIP 1.x and migrates automatically on first start; a copy of one written by Brain 0.11 (136 MB) opened in about three minutes.
- Development builds of `main` between 0.12.0 and 0.13.0 may have written the database under the `cognitive-memory` 2.1.0 draft (Brain 0.12.1 / Nexus 0.13.4). This release does not open such a database in place: stop the daemon, back it up, rebuild it with Brain's `tools/migrate-draft-space`, and keep the old one read-only for rollback.

## [0.12.0] — 2026-08-08

### Added

- **`anda --full-access` and unattended approvals**: `anda --full-access` runs the terminal UI without approval cards and shows `full-access` in the status line. Approval mode is resolved from the live request metadata instead of the context frozen at session creation, and unattended runs — cron jobs and `/goal` loops — grant full access automatically rather than publishing a card nobody can answer and failing after the timeout. When a persisted conversation is rebuilt on startup, the cron and approval-mode keys are dropped so recovery cannot resurrect elevation for hand-driven turns.
- **Answerable approval cards in the TUI**: the composer footer now reports which answer path is live; typing `y`/`yes`/`n`/`no` (or a choice digit) and pressing Enter answers the pending card, and an ignored keystroke explains how to respond instead of silently leaving the card unanswerable.
- **`anda browser token --json`**: the launcher's bearer-token scrape uses a JSON output mode, with a text fallback for older `anda` binaries.

### Changed

- **Document parsing moved from LiteParse to `anydoc`**: attachment understanding now converts documents to GitHub-Flavored Markdown with `anydoc` instead of extracting plain text from PDFs with `liteparse`. Coverage widens from PDF alone to PDF, Word (`.doc`/`.docx`), PowerPoint (`.ppt`/`.pptx`), Excel (`.xls`/`.xlsx`/`.xlsb`), OpenDocument (`.odt`/`.ods`/`.odp`), RTF, EPUB, and CSV, and those extensions now route to `attachment_understanding`. Attachments are matched by content signature first, then the plain-text path, then the MIME type or extension.
- **Native PDF dependencies dropped**: `liteparse`, `liteparse-pdfium-sys`, and the Tesseract OCR feature are gone. `anydoc` is pure Rust, so Windows no longer needs a `pdfium.dll` (the `PDFIUM_LIB_PATH` lookup is removed) and musl builds no longer need OCR gating — every target now uses the same parser. Scanned, image-only PDFs previously handled by OCR on desktop glibc targets now fall through to the model fallback instead.
- **Skills adopt the anda 0.15 model**: skills run inline by default and only those declaring `execution: subagent` are exposed as `SA_` callables; `SkillManager` is now the single registry, fed the disabled set through the engine's `set_skill_filter` seam. The old `SkillLibrary` rebuilt a `SubAgent` per lookup — stranding running sessions — and could merge configured defaults into skills that declare `allowed-tools`, turning a third-party SKILL.md restriction into an escalation; both are gone.
- **Stack upgraded to anda 0.15**: `anda_core`, `anda_engine`, `anda_engine_server`, and `anda_web3_client` move to 0.15 and `anda_brain` to 0.11, alongside `http` 1.5, `clap` 4.6, `keyring` 4.1.6, and the `ed25519-dalek` pin lifted to 3.
- **Version metadata synchronized for the 0.12.0 release**: updated the `anda_bot` crate, Cargo lock metadata, browser extension package, and extension manifests to advertise `0.12.0`.

### Fixed

- **Redelivery suppression extended to Telegram, Discord, and WeChat**: the `RecentEventDedup` guard that only Lark had now covers every channel, keyed on the server message id — the SDK regenerates `message_id` on every parse, so the previous key never suppressed a duplicate and instead accumulated one map entry per message for the full 30-minute window. An absent server id disables suppression rather than dropping the message.
- **Daemon protocol forward compatibility**: `DaemonStatusState` gained a `#[serde(other)] Unknown` arm, so a newer daemon's status value no longer fails the whole `DaemonStatusReport` parse on an already-running older launcher — which previously rendered the raw JSON's first line as the tray summary.
- **Cron tool outputs report paused**: paused jobs tell the model the job is paused instead of leaking the `DISABLED_JOB_NEXT_RUN` storage sentinel.
- **Voice child-chain polling**: following a conversation child chain now guards against cycles, which previously spun the poll loop without sleeping.
- **Homebrew formula publishing**: the formula no longer emits a redundant version line.
- **Browser extension — conversation compaction continuation**: the poll loop now follows a conversation's `child` chain (bounded at 64 with cycle detection), so a compacted session keeps streaming in its child conversation instead of freezing on the parent's terminal status, and turn subscribers move along to the child.
- **Browser extension — skills reload loop**: a skills-changed event no longer re-triggers the prompt-skills load effect forever, because the effect tracked the very cache state it wrote.
- **Browser extension — prompt panel scrolling**: the command panel scrolls the active option into view only when the selection or option set actually changes, so a rerender no longer fights the user's wheel scrolling.

## [0.11.6] — 2026-07-31

### Changed

- **Core storage and protocol stack upgraded**: updated AndaDB and its storage/index crates to 0.11, Anda Brain to 0.10.2, Anda KIP to 0.11, and related runtime dependencies including `base64`, `keyring`, `serde-saphyr`, `tokio-tungstenite`, and `tower-http`.
- **Cron persistence adapted to AndaDB 0.11**: cron listing and due-job selection now use ordered ID/index queries, preserving pagination and earliest-due scheduling behavior under the updated database APIs.
- **Bounded authentication tokens**: locally issued CWTs now carry explicit issuance and expiration times; unbounded tokens are rejected.

### Fixed

- **MCP connection approvals**: adding or connecting an MCP server now requires explicit user approval outside FullAccess mode.
- **Outbound URL safety**: model-controlled URL fetches reject loopback, private-network, link-local, cloud-metadata, and other internal targets to reduce SSRF exposure.
- **Shell approval classification**: commands whose apparently read-only utilities can execute programs, load external code, or mutate files are now routed through approval.
- **Channel reliability and security**: Lark webhooks require and validate verification tokens; overloaded inbound worker shards no longer stall every channel; WeChat context-token writes are serialized; and split replies consistently reserve room for continuation markers.
- **Credential and user-identity safety**: trusted-user configuration writes are atomic, orphaned keys can be safely regenerated, reserved identity names cannot target daemon or owner keys, and identity secrets are cleared promptly after use.
- **Update and runtime recovery**: auto-update restart scripts receive their own process group, optional skills/launcher artifact failures no longer misreport a completed binary update as failed, browser WebSocket cleanup is more robust, and session/conversation failure paths retain consistent state.

## [0.11.5] — 2026-07-17

### Added

- **OAuth authorization for remote MCP servers**: `connect_mcp_server` now supports OAuth discovery, dynamic client registration, PKCE loopback authorization, token exchange and refresh, and credential-backed reconnects for protected HTTP MCP endpoints.

### Changed

- **MCP OAuth credentials persist securely**: client IDs and tokens are stored per server with owner-only permissions and atomic replacement, while configuration records only OAuth markers such as client IDs and scopes—not tokens.
- **Anda stack upgraded to 0.14**: adopted the updated MCP tool-provider seams and aligned `anda_db`, `ic_auth_types`, and `cose2` integration with the current stack.

## [0.11.4] — 2026-07-05

### Added

- **Idle context-window budget reclamation**: the session runner now prunes completed tool calls and results from raw provider history during idle ticks, keeping follow-up requests lean before the goal supervisor runs.

### Changed

- **Crypto backend switched from `ring` to `aws-lc-rs`**: the `cose2` dependency now uses `crypto-aws-lc-rs` instead of `crypto-ring`, matching the rest of the dependency tree (reqwest's rustls already pulls in aws-lc-rs as the sole crypto provider).
- **Dependency upgrades**: Cargo workspace resolver 2→3, `cpal` 0.17→0.18, `cron` 0.16→0.17, `zip` 2→8, and `rust-version = "1.85"` declared at workspace level.
- **Dependency cleanup**: removed `futures-util` and `dotenv` from the workspace; all `futures_util` imports migrated to the `futures` crate; `serde-saphyr` pinned to exact `0.0.29`; `axum` and `reqwest` features simplified to their essential additive flags; `tempfile` promoted to workspace dependency; git-dependency patches pinned to explicit revs for reproducible builds.
- **Platform dependency targeting refined**: `libc` is now unix-only instead of all targets; `liteparse` with Tesseract OCR is gated to desktop glibc targets (not musl or Windows).
- **anda-db bumped to 0.9** with install-script Homebrew shadow-directory repair and updated channel/cron/engine import paths.
- **Identity key utilities split into focused modules**: `ed25519`, `files`, `local_store`, `refs`, `secrets`, `store`, and test infrastructure, replacing the monolithic `util/key.rs`.
- **README product messaging refined** in both English and Chinese.

### Fixed

- **Inbound message sharding**: IM messages are now distributed across 4 workers (hash-routed by channel/chat) so a slow agent run on one conversation does not stall every channel; messages within the same chat stay ordered.
- **Deferred reply retries**: replies whose immediate send retries were exhausted now receive long-delay re-attempts (60s / 300s / 900s) before being dropped.
- **Daemon singleton lock**: a file-lock exclusive lock prevents concurrent daemon starts, with race-free PID file cleanup.
- **Daemon fail-fast orchestration**: `select_all` cancels remaining subsystems when any one exits with error, avoiding half-alive daemon states; channel listeners now start only after the engine is ready.
- **Secret file permissions hardened**: config files, backups, and temp files are created with `0o600` permissions; existing files are retroactively repaired on startup.
- **Streamed HTTP body size enforcement**: attachment downloads for Discord, Lark, Telegram, and WeChat now enforce size limits via streamed `read_limited_body` instead of post-load checks; WeChat pre-checks file size on disk before loading into memory.
- **Conversation route map bounded**: a `BTreeMap` with a 4096-entry cap prevents unbounded memory growth in long-running daemons.
- **Agent `/new` lock release**: the session creation mutex is dropped before the database chain walk, avoiding stalls on unrelated session creations.
- **Idle tick optimization**: the outer loop now blocks on the input channel with a 1s timeout when the session is idle, picking up queued messages instantly.
- **Log retention**: daily log files older than 30 days are pruned at startup.
- **Config backup rotation**: capped at 10 backups, oldest pruned first.
- **Home directory permissions preserved** during credential writes.

## [0.11.3] — 2026-06-30

### Added

- **Encrypted trusted-user credential store**: trusted-user Ed25519 private keys are now stored under `~/.anda/credentials/v1/identity/*.cose` using COSE Encrypt0/A256GCM, daemon-secret-derived HKDF keys, authenticated metadata, migration from legacy keyring/file locations, write verification, and private file permissions.
- **Persistent subagent conversations**: the bot engine now wires a dedicated subagent conversation store so subagent sessions can keep separate durable conversation history.

### Changed

- **Version metadata synchronized for the 0.11.3 release**: updated the `anda_bot` crate, Cargo lock metadata, browser extension package, and extension manifests to advertise `0.11.3`, and updated `anda_engine` to `0.13.14`.
- **Localized app, docs, and website copy refreshed**: improved app action text plus multilingual browser-extension, documentation, and website copy across supported locales.
- **Browser extension release links now include Edge Add-ons**: quick-start docs and the website now link directly to both Chrome Web Store and Microsoft Edge Add-ons, with privacy, terms, and support copy updated from Chrome-only wording to browser-neutral language.
- **Trusted-user key documentation now points to encrypted local credentials**: README, docsite, channel docs, and default config comments describe encrypted trusted-user credential storage while daemon and owner identities remain on the OS keyring path.

### Fixed

- **macOS launcher keeps its app identity after updates**: launcher installation now preserves a Mach-O app executable, refreshes the LaunchAgent entrypoint, and re-bootstraps launchd after updates to avoid stale bundle or code-signing state.

## [0.11.2] — 2026-06-28

### Added

- **Localized shell approval reasons**: shell risk prompts now carry the conversation language hint through agent runtime paths so approval cards explain risks in the user's language.
- **Local identity secret handoff for daemon startup**: CLI startup can pass local owner and daemon identity material to the spawned daemon over a runtime-only stdin bundle instead of requiring key files.

### Changed

- **Version metadata synchronized for the 0.11.2 release**: updated the `anda_bot` crate, Cargo lock metadata, browser extension package, and extension manifests to advertise `0.11.2`, and updated `anda_brain` to `0.9.2`.
- **Secure key documentation points users to explicit export**: README and channel docs now direct file-key use cases to `anda user export` instead of the old `--key-path` wording.
- **Shell approval risk classification uses medium model effort**: shell approval decisions now use a higher effort setting for more reliable risk assessment.

### Fixed

- **Skill prompt context survives resource attachment**: spawned session runners now preserve skill/runtime prompt text when resources are attached to the request.
- **Anonymous gateway requests omit empty authorization headers**: gateway clients no longer send `Authorization: Bearer ` when no token is configured.
- **Daemon identity handoff cleans up failed child startup**: failed writes to the daemon identity pipe now terminate and reap the child process before returning the error.

## [0.11.1] — 2026-06-27

### Added

- **Channel search sidebar**: browser-extension channel navigation now includes localized search controls for filtering conversation channels.
- **Identity private keys now default to the OS secure credential store**: daemon, owner, and newly created trusted-user Ed25519 private keys are stored in the platform keyring by default, with legacy daemon and owner key files migrated on first use and explicit trusted-user `--key-path` file keys still supported.

### Changed

- **Recall client requests now use bounded runtime behavior**: recall calls use the updated `anda_brain 0.9.1` package, a 3-minute client timeout, and warnings for requests that take longer than 60 seconds.
- **Version metadata synchronized for the 0.11.1 release**: updated the `anda_bot` crate, Cargo lock metadata, browser extension package, and extension manifests to advertise `0.11.1`, and updated `anda_brain` to `0.9.1`.
- **Extension and runtime documentation clarify secure key storage**: user-facing docs now describe OS keyring provisioning for extension tokens and legacy key-file migration behavior.

### Fixed

- **Shell approvals work for temporary paths**: approval flows now allow shell commands targeting system temporary directories when the requested action is otherwise authorized.

## [0.11.0] — 2026-06-25

### Added

- **Interactive action approvals and choices**: agents can now surface structured action cards for approvals, choices, and user input, with browser-extension UI for responding directly from chat.
- **Shell approval cards**: shell commands now expose richer approval prompts and status details instead of relying only on plain text confirmations.
- **TUI action card responses**: the terminal UI can render action cards, show footer shortcuts, approve/deny requests with `y`/`n`, select numbered choices, and submit choices that require text input.

### Changed

- **TUI internals split into focused modules**: terminal input, layout, rendering, status, transcript, text handling, app state, and tests are separated for safer follow-up work.
- **Page element capture gives clearer feedback**: browser page-element capture now reports more useful success and failure details through the extension flow.
- **Version metadata synchronized for the 0.11.0 release**: updated the `anda_bot` crate, Cargo lock metadata, browser extension package, and extension manifests to advertise `0.11.0`, and updated `anda_engine` to `0.13.11`.

### Fixed

- **Selected chat actions are preserved during polling**: browser-extension conversation and channel updates now merge existing action state instead of dropping selected cards or duplicating updates.
- **Interrupted tool-call history is cleaned before continuation**: conversation history now removes unanswered tool calls before runtime stop messages, avoiding provider errors when a task is stopped mid-call.

## [0.10.6] — 2026-06-24

### Changed

- **Version synchronized for the 0.10.6 daemon release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.10.6`.
- **Native shell commands receive a richer default PATH on Unix-like systems**: command execution now augments PATH with common tool directories such as the Anda binary directory, `~/.local/bin`, `~/.cargo/bin`, Homebrew paths, and standard system paths while preserving existing entries and avoiding duplicates.

## [0.10.5] — 2026-06-23

### Changed

- **Version synchronized for the 0.10.5 daemon release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.10.5`.
- **Homebrew formula publishing avoids embedding tap tokens in clone URLs**: tap clones and pushes now use a temporary `GIT_ASKPASS` helper with non-interactive Git prompts disabled.

### Fixed

- **Release downloads now require checksum verification**: CLI updates, auto-updates, Unix installs, Windows installs, launcher downloads, and bundled-skill installs now fail if remote `.sha256` files or local SHA-256 tooling are unavailable instead of silently skipping integrity checks.
- **Lark webhook token validation rejects missing configured tokens**: incoming events are now forbidden unless the configured verification token is present and matches, preventing token-less spoofed events from being processed.
- **Personal skills keep their identity when shadowing bundled skills**: personal skills with the same name as bundled skills stay under `personal:*` identity while still honoring old `legacy:*` disabled manifest entries.

## [0.10.4] — 2026-06-22

### Added

- **Dashboard skill library management**: added a Skills workspace for browsing personal, bundled, and shared skills; inspecting complete skill directories and file contents; cloning, enabling, disabling, validating, deleting, and reloading skills; sending personal-skill optimization requests to the chat composer; and refreshing prompt completions after skill changes.
- **Browser extension can attach page elements from the context menu**: right-clicked page content is captured through a content script, forwarded from the service worker, and inserted into the chat composer as a structured JSON attachment.
- **Brain graph atlas, focus, and path views**: the browser extension Brain view now summarizes large memory graphs into bounded atlas clusters, focused neighborhoods, pinned-memory relationship paths, related-memory lists, and breadcrumb navigation instead of rendering every node directly.

### Changed

- **Release-managed skills install separately from personal skills**: curated release skills now live under `~/.anda/bundled-skills`, while `~/.anda/skills` remains the personal skill library and shared `~/.agents/skills` entries can be imported from the Dashboard.
- **Brain graph rendering is extracted into a tested view model**: graph budgeting, summary nodes, colors, related groups, and pinned/search handling now live in a dedicated view-model module with regression coverage.
- **Version metadata synchronized for the 0.10.4 release**: updated the `anda_bot` crate, Cargo lock metadata, browser extension package, and extension manifests to advertise `0.10.4`.

### Fixed

- **Generic attachment fallback exposes inline blobs to tools**: non-image/audio/video attachment understanding now writes inline attachment bytes to a temporary local file when needed, redacts large data URLs from metadata, and tells fallback agents exactly how to inspect the available path or URL.
- **Pending session work restores working status**: conversations now return to the working state when follow-up or steering batches are queued, even before the runner reports active background work.

## [0.10.3] — 2026-06-21

### Changed

- **Version synchronized for the 0.10.3 launcher release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.10.3`.

### Fixed

- **macOS launcher restarts through its LaunchAgent after upgrades**: installer restarts now prefer `launchctl kickstart` for the registered launcher job and fall back to a visible `open -g` launch, avoiding hidden relaunches that can leave the menu-bar item missing.

## [0.10.2] — 2026-06-20

### Changed

- **Installers restart the daemon after upgrades**: Unix, Windows, and Homebrew install flows now guide users to restart the Anda daemon so upgraded binaries are picked up by already-running sessions.
- **Version synchronized for the 0.10.2 daemon release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.10.2`.

### Fixed

- **Active conversations keep their working status**: sessions that are already marked as working now stay in the working state while requests or background tasks are still active, instead of being persisted as idle on the next activity tick.
- **macOS launcher restores the tray item when reopened**: the launcher now finishes AppKit startup explicitly, avoids duplicate reactivation observers, and rebuilds the status-bar item when macOS reopens the app.

## [0.10.1] — 2026-06-20

### Added

- **Media-understanding tools advertise a shared capability group**: grouped image, audio, video, and generic attachment understanding agents under one discovery bundle with shared usage guidance for file, URL, and attached-resource workflows.
- **Auto-research skill for long-horizon work**: bundled an `auto-research` skill that defines a file-backed ledger, stall/pivot rules, worker prompt shape, and patrol boundaries for autonomous research or unattended follow-up loops.
- **Handoff skill for session transfer**: bundled a `handoff` skill that writes a redacted temporary handoff document with focus-specific context, suggested skills, and references to existing artifacts instead of duplicating them.
- **Learn skill for concept anatomy**: bundled a `learn` skill for one-shot deep concept dissection with anchors, eight analytical cuts, introspection, compression, org-mode output, and optional saved notes.

### Changed

- **Session compaction now uses reusable engine handoffs**: replaced bot-local compaction continuation/retry plumbing with `CompletionRunner::handoff`, keeping long sessions in child conversations while preserving accumulated usage, artifacts, tool usage, discovered-tool settings, and runner state.
- **Version synchronized for the 0.10.1 daemon release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.10.1`, and aligned bundled Anda dependencies with `anda_brain` `0.8.1`, `anda_core` `0.13.7`, and `anda_engine` `0.13.9`.

### Fixed

- **Idle compaction keeps active sessions alive**: compaction now refreshes the session activity clock and continues in a child conversation even without immediately pending user work, including sessions that still have background tasks.
- **Pending follow-up and steering batches are compacted before attachment**: queued follow-up and steer content now participates in the engine compaction threshold check before it is attached to the runner, avoiding oversized next requests.
- **Goal activation is restricted to the main Anda Bot session**: subagents that inherit session state now receive a clear error and must report requested goal changes back to their caller instead of mutating the main session goal directly.

## [0.10.0] — 2026-06-20

### Added

- **Chat messages can be bookmarked from the browser extension**: assistant messages now offer local bookmarks that are saved in the daemon, can be organized into folders, and can jump back to the original conversation from the side panel or dashboard.
- **Bookmarks API and dashboard workspace**: added the daemon-side bookmark store/tooling plus a dedicated browser extension dashboard workspace for browsing and managing bookmarked messages.
- **Quick prompt shortcuts in the browser composer**: user messages can be saved as reusable quick inputs, shown as composer chips, inserted with one click, removed individually, or cleared together with localized confirmation text.
- **Prompt command suggestions follow the active UI language**: slash-command suggestion descriptions and details now use localized extension strings instead of fixed English copy.
- **Teaching and grilling skill definitions**: bundled new `teach` and `grilling` skills, including teaching workspace formats for missions, resources, learning records, and glossaries.
- **Edge browser extension guidance**: added Edge-specific browser extension installation and store-description guidance across the docs and localized store copy.

### Changed

- **Browser extension dashboard entrypoint replaces the old Brain/config split**: the extension now builds a dashboard page that hosts bookmark management while preserving access to existing configuration and Brain views.
- **Version synchronized for the 0.10.0 release**: updated the `anda_bot` crate, Cargo lock metadata, and browser extension package/manifests to advertise `0.10.0`.

### Fixed

- **Launcher tray icons recover more reliably**: macOS launcher single-instance locking now lives under the app-owned home directory instead of a purgeable temp directory, and relaunches can ask the running instance to rebuild a dropped status-bar item.
- **Launcher relaunch recovery avoids unnecessary kickstarts**: macOS only force-restarts the LaunchAgent when `launchctl` reports a running managed job, falling back to in-process status-bar reactivation for manually started launchers.
- **Multimodal text summaries preserve grapheme boundaries**: long text summaries now truncate head and tail excerpts on Unicode grapheme boundaries so emoji and ZWJ sequences are not split.

## [0.9.16] — 2026-06-18

### Added

- **Built-in tools now advertise capability groups**: cron scheduler tools and IM channel messaging tools now report shared `ToolGroupInfo` metadata so tool selection can present related tools as coherent bundles with usage guidance.

### Changed

- **Agent instructions now expose capability group discovery**: the runtime prompt and default skill tool set now surface `tools_groups`, so agents can list bundles before expanding them through `tools_select`.
- **Version synchronized for the 0.9.16 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.16`, and aligned bundled Anda dependencies with `anda_core`/`anda_engine` `0.13.6`.
- **Shared HTTP requests can run longer before timing out**: increased the shared HTTP client timeout from 120 seconds to 300 seconds for slow network or long-running remote API calls.

## [0.9.15] — 2026-06-18

### Added

- **MCP servers can be exposed as dynamic Anda tools**: the daemon now loads optional MCP server definitions from `ANDA_HOME/mcp.json`, registers `anda_engine` MCP tool providers, and makes remote MCP tools discoverable through the normal tool-selection flow.
- **Runtime MCP server registration tool**: added `add_mcp_server` so agents can connect stdio or Streamable HTTP MCP servers at runtime, optionally persist them to `mcp.json`, and use include/exclude filters for remote tools.
- **MCP configuration documentation**: documented the standalone `mcp.json` format, supported transports, environment/path expansion, persistence behavior, and examples across the README and runtime configuration docs.

### Changed

- **Version synchronized for the 0.9.15 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.15`, and aligned bundled Anda dependencies with `anda_core`/`anda_engine` `0.13.5`.

## [0.9.14] — 2026-06-17

### Changed

- **Version synchronized for the 0.9.14 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.14`, and aligned the bundled Anda engine dependency with `0.13.4`.
- **Default Codex context budget is more conservative**: reduced the bundled Codex `context_window` from `400000` to `320000` so session compaction triggers before provider-side limits are hit.

### Fixed

- **Oversized input batches compact before being attached**: session follow-up and steering inputs are now sized as a batch before queueing, so bursts of background results cannot bypass idle compaction and overflow the next model request.
- **Context-length recovery compacts committed history instead of replaying the failing request**: when a model reports a context-length error, the runner rebuilds around the committed history and compacts that smaller context, preserving background tasks when recovery succeeds.
- **Failed sessions no longer keep background work alive or retain stale errors**: unrecoverable model failures now stop background tasks, failed conversations stop their runner loop, and successful turns clear leftover `failed_reason` state.

## [0.9.13] — 2026-06-17

### Changed

- **Version synchronized for the 0.9.13 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.13`.

### Fixed

- **Pending user input is preserved during session compaction**: context compaction now includes the active pending prompt, content, and documents in the handoff, then continues in a child conversation so long-running sessions do not lose the user request when the model context window is reached.

## [0.9.12] — 2026-06-16

### Changed

- **CLI updates now keep launcher sidecars synchronized**: `anda update` now downloads and installs the macOS or Windows `anda_launcher` sidecar when it is already present, including already-current CLI runs where only the launcher may need refreshing.
- **Launcher self-updates restart into the refreshed binary**: macOS and Windows launchers now relaunch themselves after successfully installing an update so the new launcher binary is used immediately.
- **Version synchronized for the 0.9.12 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.12`.

### Fixed

- **HTTP clients no longer panic when multiple rustls crypto providers are linked**: startup and shared reqwest client construction now install the rustls `aws-lc` default provider before TLS handshakes.
- **Telegram bot tokens are redacted from request and API error logs**: Telegram polling, sending, attachment, and health-check paths now scrub bot tokens from logged request URLs and API responses.
- **Active session listing is stable under concurrent activity updates**: session summaries now snapshot activity timestamps before sorting, avoiding comparator panics while sessions update their `active_at` values.

## [0.9.11] — 2026-06-15

### Added

- **Loop command is now a first-class long-running command**: `/loop` now has dedicated parsing, slash completion, TUI help, self-instruction guidance, and docs for recurring or self-paced follow-ups instead of acting as a `/goal` alias.
- **Trusted user key management CLI**: added `anda user list`, `anda user create`, `anda user import`, and `anda user pubkey` to generate, inspect, and register Ed25519 keys for channel-bound trusted users.
- **Multi-user and Discord setup documentation**: documented the `anda user` workflow, channel `user` binding, and Discord bot installation/configuration steps across the README and localized docsite channel guides.

### Changed

- **Stop and cancel commands now have distinct behavior**: `/stop` stops the current task and leaves the conversation idle, while `/cancel` exits the active conversation session; the TUI, browser extension, README, and docsite command help now document the split semantics.
- **COSE key and token handling now uses `cose2` directly**: replaced `ic_cose_types` helpers with `cose2` and `ed25519-dalek` for Ed25519 COSE key import/export and CWT Sign1 token generation.
- **Makefile fix target formats before applying clippy fixes**: `make fix` now runs `cargo fmt --all` before `cargo clippy --fix`.
- **Version synchronized for the 0.9.11 release**: updated the `anda_bot` crate, Cargo lock metadata, and browser extension package/manifests to advertise `0.9.11`.

### Fixed

- **Model tool discovery compatibility is reused per model**: the agent now applies known `merge_discovered_tools` policies for DeepSeek and GPT-family models and caches successful probe results for unknown models across future completion runners.
- **Stopped background tasks no longer keep sessions alive**: session state now counts only running background tasks, clears stopped task progress output, and ignores late background results after `/stop`.

## [0.9.10] — 2026-06-14

### Added

- **Runtime model reload**: added `anda models reload`, a `POST /daemon/models/reload` daemon control endpoint, launcher menu entries, and browser extension wiring so running daemons can refresh model configuration from `config.yaml` without a full restart.
- **Media workspace dependencies**: added the package workspace wiring needed for media-related extension tooling.

### Changed

- **Model configuration saves now reload in place**: saving `config.yaml` attempts to refresh the running model registry instead of asking users to restart the daemon when only model settings changed.
- **Browser extension update controls moved out of the extension UI**: removed in-app update polling and install/restart controls because updates are handled by the launcher.
- **Version synchronized for the 0.9.10 release**: updated the `anda_bot` crate, Cargo lock metadata, and browser extension package/manifests to advertise `0.9.10`.

### Fixed

- **Channel message delivery is more robust**: Discord REST requests now include the required DiscordBot user agent, long message splitting respects continuation-marker budgets, and attachment resource tags are matched case-insensitively across channels.
- **Cron due jobs no longer starve later scheduled work**: due-job polling now preserves scheduling progress so one ready job cannot prevent other eligible jobs from being considered.
- **Homebrew release publishing checks out the repository first**: the release workflow now ensures the repository is available before running the Homebrew publishing step.

## [0.9.9] — 2026-06-13

### Changed

- **Dependencies aligned with Anda 0.13 and Brain 0.8**: updated the bot workspace to the latest Anda runtime, engine, object store, database, Web3, Brain, COSE, and auth crates.
- **CBOR and COSE key handling now use `cbor2`**: replaced direct `ciborium`/`coset` usage with `cbor2` and `ic_cose_types` while preserving Ed25519 COSE key import/export behavior.
- **Release automation publishes the Homebrew formula**: the GitHub release workflow now invokes the Homebrew publishing script after attaching release artifacts.

### Fixed

- **Proxy-aware HTTP clients explicitly disable ambient proxy defaults**: shared reqwest client builders now start from `no_proxy()` before re-adding filtered environment proxies, keeping local and private-network traffic off configured proxies.

## [0.9.8] — 2026-06-12

### Added

- **Resource blobs can be downloaded for local processing**: the resources API now offers a `DownloadResource` operation that writes a persisted resource blob to a safe local filename in a requested directory or the system temp directory.
- **IM channel tools**: agents can now list configured IM channels and send messages through configured IM channel recipients using strict-schema tools.
- **Skills in slash completions**: slash command completions now surface available skills so they are easier to discover and invoke.
- **Browser extension Brain and config page localization**: the Brain Graph and config editor pages now use bundled localized strings across supported locales.
- **Idle Brain sleep maintenance**: when all bot sessions and background tasks have been continuously idle, the daemon now triggers a full Brain maintenance cycle if the previous maintenance start is more than 12 hours old.

### Changed

- **Agent runtime split into focused modules**: separated instruction rendering, request metadata, session state, session running, and startup recovery logic from the monolithic agent implementation.
- **Launcher language follows the extension UI**: launcher-facing text now stays aligned with the browser extension language choice.

### Fixed

- **HTTP clients bypass local and private addresses when proxies are configured**: shared reqwest clients now honor standard proxy environment variables for external hosts while always exempting loopback and private-network traffic, so daemon, Brain, and local mock requests are not accidentally routed through a proxy.
- **Browser extension polling, socket teardown, and browser actions are more robust**: hardened reconnect and browser-action paths to avoid stale state and missed updates.
- **Hand-edited config YAML is preserved**: config saves now keep manually edited YAML structure and comments where possible instead of unnecessarily rewriting the file.
- **Brain Graph sync no longer stalls**: graph synchronization now recovers from stalled sync state instead of leaving the page stuck.
- **Optimistic chat sends are more reliable**: pending chat messages now reconcile more cleanly with accepted server history.
- **Follow-up poll output is delivered**: queued follow-up results are now surfaced instead of being lost during polling.
- **Daemon exits after HTTP shutdown**: HTTP shutdown now propagates through the daemon cancellation tree and no longer waits indefinitely on the OS signal handler.

### Dependencies

- Refreshed lockfile dependencies, including `anda_brain` 0.7.2, `anda_engine` 0.12.37, `liteparse` 2.0.8, `liteparse-pdfium` 1.1.0, `memchr` 2.8.2, and `smallvec` 1.15.2.

## [0.9.7] — 2026-06-11

### Changed

- **Launcher downloaded updates install only from explicit menu action**: automatic update polling now records downloaded updates without immediately opening restart prompts, and manual update checks use the tray/menu item as the single explicit install-and-restart entrypoint.
- **Launcher update menu state clears after successful restart handoff**: successful update installation now clears the pending downloaded-update state so the menu returns to the normal update-check label.
- **Launcher downloaded-update label is action-oriented**: updated English and Chinese menu text from passive download status to “Install and restart” wording.
- **Version synchronized for the 0.9.7 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.7`.

### Fixed

- **Daemon config saves are atomic and serialized**: config updates now write through a same-directory temp file with fsync and rename, and concurrent updates are serialized, so a crash mid-save can no longer leave a truncated config that blocks the next daemon start.
- **Skill loading failures no longer block daemon startup**: errors scanning skill directories (such as permission problems in the shared `~/.agents/skills`) are logged and the daemon continues without skills instead of refusing to start.
- **Daemon status failures surface their cause**: `/daemon/status` errors are now logged and the underlying error detail is returned in the response instead of a generic message.

## [0.9.6] — 2026-06-10

### Added

- **Browser extension config.yaml editor**: added a dedicated configuration page for editing daemon runtime, model, voice, transcription, channel, and user settings, backed by authenticated local daemon config read/write endpoints that validate YAML and back up existing files before saving.
- **Browser extension Brain Graph visualizer**: added a dedicated Brain Graph page with searchable, expandable cognitive graph visualization, saved graph settings, and a side-panel shortcut that opens it from the extension.
- **Browser extension read-only Brain RPC bridge**: added local websocket RPC methods for Brain status and read-only KIP queries so the default `anda_bot` graph can be explored without exposing write operations.
- **Browser extension appearance theme control**: added a localized settings control for System, Light, and Dark themes, persists the preference, applies it to the side panel root, and follows system color-scheme changes when System is selected.

### Changed

- **Browser extension collapsed channels expand on hover**: the collapsed channel sidebar now opens a floating channel list on hover or keyboard focus, then closes after selecting a channel or leaving the sidebar.
- **Browser extension dark-mode styling is explicit**: message and channel UI styles now rely on the applied `.dark` theme class instead of implicit media-query overrides, so manual Light/Dark choices override the operating system preference.
- **Browser extension follow-ups appear inline**: follow-up prompts sent while a conversation is working now render as pending user messages inside the active conversation instead of a separate queued follow-ups panel, then merge with accepted server history when it returns.
- **Version synchronized for the 0.9.6 release**: updated the `anda_bot` crate, Cargo lock metadata, and browser extension package/manifests to advertise `0.9.6`.

## [0.9.5] — 2026-06-10

### Changed

- **Version synchronized for the 0.9.5 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.5`.

### Fixed

- **Channel workspace directory names are readable and portable**: channel ids now map invalid path characters to underscores on every platform, keeping workspace paths compatible with Windows and easier to inspect while preserving legacy workspace migration.
- **macOS launcher menu bar item stays alive reliably**: the macOS launcher now installs its status item from the application launch callback and retains the menu, status item, button, and icon for the delegate lifetime so the menu bar entry is not dropped prematurely.
- **Launcher update checks avoid duplicate work and prompts**: automatic update polling now shares the manual update-check gate, tracks downloaded update state, and suppresses duplicate restart prompts while one is already active.
- **Downloaded updates are easier to apply from the launcher**: manual update checks now immediately offer to restart and apply a previously downloaded update instead of starting another check.

## [0.9.4] — 2026-06-10

### Changed

- **Browser tool names are browser-neutral**: renamed the split browser tools from `chrome_tabs`, `chrome_page`, `chrome_input`, and `chrome_script` to `browser_tabs`, `browser_page`, `browser_input`, and `browser_script` because the same extension bridge can run in Chromium-family browsers beyond Chrome.
- **Version synchronized for the 0.9.4 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.4`.

### Fixed

- **Channel workspace names are portable across platforms**: channel workspaces now use the same percent-encoded safe directory layout on every platform, preventing macOS Finder from displaying channel ids containing `:` as nested paths.
- **Existing channel workspaces migrate to the safe layout**: non-Windows startup now moves or merges legacy channel workspace directories into their safe names so existing state is preserved after the layout change.
- **Notes primer compatibility restored**: system instruction rendering now reads the current notes payload shape and falls back to legacy note storage when needed.

### Dependencies

- Refreshed lockfile dependencies, including `anda_brain` 0.6.11, `anda_engine` 0.12.35, `regex` 1.12.4, and `zerocopy` 0.8.52.

## [0.9.3] — 2026-06-09

### Changed

- **Default model streaming enabled**: bundled model configuration now enables streaming for the default provider entries so supported model replies can start returning output sooner.
- **Voice reply playback feels faster and more natural**: browser extension voice replies now use shorter sentence-aware TTS chunks and synthesize the next segment while the current segment is playing, reducing pauses in long spoken replies.
- **Browser voice recording format handling improved**: voice recording normalization now validates audio formats before daemon upload, derives missing filename extensions from MIME types, accepts MP4/M4A browser recording aliases, and uses browser-neutral speech permission wording.
- **Homebrew macOS launcher packaging improved**: the Homebrew formula generator now publishes and installs the macOS `anda_launcher` resource alongside `anda`, validates launcher presence in formula tests, and adds caveats that explain how to start the menu bar launcher and refresh `~/Applications/Anda Bot.app`.
- **Installation docs synchronized for Homebrew launcher installs**: README and docsite install pages now clarify that Homebrew installs both `anda` and `anda_launcher` on macOS and that running `anda_launcher` refreshes the application entrypoint.
- **Version synchronized for the 0.9.3 release**: updated the `anda_bot` crate, Cargo lock metadata, and browser extension package/manifests to advertise `0.9.3`.

### Fixed

- **Session recovery around background tasks improved**: sessions now keep listening for queued inputs and background task results after a runner stop or model error instead of prematurely ending work while asynchronous tool results are still pending.
- **Voice capture reliability improved**: browser page speech recognition now cleans up timed-out permission prompts and stopped sessions without unexpectedly restarting after delayed `onend` events.
- **CLI voice recording robustness improved**: CLI voice capture no longer drops input events when audio callbacks outpace processing, encodes negative full-scale WAV samples correctly, and checks command availability with `where` on Windows.

### Dependencies

- Refreshed lockfile dependencies, including `anda_engine` 0.12.33 and related Rust/Wasm package updates.

## [0.9.2] — 2026-06-09

### Changed

- **Daemon status observability expanded**: `anda status --json` and the local daemon status endpoint now expose conversation and memory graph counts, and desktop launcher status menus display those counts alongside PID and Gateway URL details.
- **Launcher daemon status and token UX improved**: desktop launcher menus now show cached daemon PID and Gateway URL details, refresh status in the background, and provide a dedicated Browser Extension token copy action while still copying the full pairing output for setup.
- **Launcher update UX refined**: desktop launcher update menus now show the current version, display a localized checking state with spinner feedback, remember the latest update state, prevent duplicate manual update checks, and make downloaded updates clearer with "restart to apply" wording across Windows and macOS.
- **Windows installer download streamlined**: the website install page now links Windows users directly to the latest `AndaBotSetup-windows-x86_64.exe` release asset and marks it as a download instead of sending them to the generic releases page.
- **Version synchronized for the 0.9.2 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.2`.

### Fixed

- **Model completion retry handling**: retryable model provider errors now wait for the advertised retry-after delay (or a safe default) before retrying session turns, compaction, and multimodal understanding requests, improving recovery from transient rate limits and provider failures.
- **Launcher update version comparison**: update-state handling now normalizes version tags before comparing current and latest versions, avoiding mismatches between bare versions and `v`-prefixed release tags.

## [0.9.1] — 2026-06-08

### Changed

- **Website and documentation positioning refreshed**: updated the website landing page and multilingual docsite home pages around Anda Bot's memory-first local assistant experience, added a browser/side-panel product preview, generalized Chrome-specific wording to Browser Extension, and refreshed installation and quick-start copy.
- **Version synchronized for the 0.9.1 release**: updated the `anda_bot` crate and Cargo lock metadata to advertise `0.9.1`, and changed release builds to use `panic = "unwind"`.

### Fixed

- **Windows launcher responsiveness and single-instance behavior**: launching `anda_launcher` now activates a responsive existing tray instance, waits briefly for a starting instance, can continue when an old mutex holder has no responsive launcher window, and runs tray commands off the Windows message thread so the tray UI stays responsive.
- **Windows PDF attachment extraction**: PDF parsing on Windows now explicitly locates and loads `pdfium.dll` from `PDFIUM_LIB_PATH`, the `anda.exe` directory, the current directory, or `PATH`, and returns actionable setup guidance when PDFium is unavailable.

### Dependencies

- Added `liteparse-pdfium-sys` for Windows PDFium dynamic loading and refreshed lockfile dependencies including `http` 1.4.2 and `prost`/`prost-derive` 0.14.4.

## [0.9.0] — 2026-06-08

### Added

- **Desktop launcher for first-run setup, daemon control, browser pairing, and updates**: added an `anda_launcher` companion binary for Windows and macOS. It starts the daemon after setup, provides tray/menu-bar actions for opening Anda, checking status, restarting the daemon, generating a browser extension Gateway URL/Bearer token and copying it to the clipboard, opening logs, editing model settings, toggling launch-at-login, and checking for updates. The launcher also checks for updates automatically, downloads release assets through the shared auto-updater, and prompts to install and restart when an update is ready.
- **Windows graphical installer**: added a GitHub Release packaging job and `scripts/build-windows-installer.ps1` to produce `AndaBotSetup-windows-x86_64.exe`, bundling `anda.exe`, `anda_launcher.exe`, curated skills, Start Menu shortcuts, login autostart, uninstall support, and a GUI setup wizard.
- **macOS launcher install flow**: the shell installer now downloads, verifies, installs, registers, and starts `anda_launcher` on macOS so release installs provide a menu-bar launcher by default.
- **Localized launcher and workspace picker UI**: added English and Simplified Chinese launcher strings through `rust-i18n`, plus localized native workspace picker titles that follow system locale tags across macOS, Windows, and Linux.
- **Optional Windows artifact signing**: GitHub Release builds can now sign Windows binaries and installers through Microsoft Artifact Signing / Authenticode when signing configuration is present, while continuing to publish unsigned artifacts when it is not configured.
- **Edge store listing copy**: added Edge-specific localized store descriptions alongside the Chrome Web Store copy.

### Changed

- **Version synchronized for the 0.9.0 release**: updated the `anda_bot` package, Cargo lock metadata, and Chrome extension package/manifests to advertise `0.9.0`.
- **Release artifacts now include launcher binaries and app icons**: native Windows and macOS release builds produce checksummed `anda_launcher` artifacts alongside the CLI binary, embed proper launcher icons (`.icns` on macOS and real-dimension ICO data on Windows), and generate checksums after signing so hashes match final release assets. Linux releases continue shipping only the CLI binary.
- **Launcher menus refined**: desktop menus now promote logs, group model settings and launch-at-login under a Settings submenu, keep status/restart actions focused, expose browser extension token generation, and retain tray/menu-bar image resources so status icons stay visible.
- **Installer and desktop entrypoint UX improved**: Windows installers wait for child process output, register launcher autostart through the registry, improve browser launching and onboarding paths, and create more reliable desktop/start-menu entrypoints. macOS installs refresh application entrypoints so Finder notices updated icons and labels.
- **Installation docs refreshed for desktop installers**: README and docsite installation pages now recommend the Windows graphical installer for normal users and describe the macOS menu-bar launcher behavior.
- **Browser extension labels generalized**: user-facing extension copy now uses browser-generic wording instead of Chrome-specific labels where the extension can run in multiple Chromium-based browsers.
- **Website landing page repositioned**: refreshed the landing page around Anda Bot's memory-first local assistant thesis, clarifying how it differs from focused coding agents and broad tool-platform agents.

### Fixed

- **macOS launcher status icon and app icons**: fixed the menu-bar status item to use the status button image path, stay visible, and fall back to text when the icon is unavailable. Release installers now prefer the real `.icns` asset and only fall back to PNG conversion when needed.
- **Windows launcher and installer reliability**: fixed launcher installation, registry autostart handling, browser integration, setup onboarding, and ICO generation from PNG headers instead of hardcoded icon dimensions.
- **Native workspace picker behavior**: escaped localized picker prompts for AppleScript and PowerShell, added a top-most owner window for the Windows folder picker, and kept Linux picker titles localized for both `zenity` and `kdialog`.
- **Local file URI handling**: normalized file URI parsing across channel attachments, browser operations, multimodal handling, and document skill helpers so local file paths are handled consistently.
- **WeChat cached context token recovery**: stale cached context tokens expire after two hours, send failures clear the cached token and retry without it, and context token metadata refreshes whenever a token is observed.

### Removed

- **IRC channel support**: removed the IRC channel implementation, configuration paths, CLI wiring, docs, and extension/store references so the runtime focuses on the actively supported channel set.

### Dependencies

- Added launcher/localization support dependencies including `rust-i18n`, `objc2`, `objc2-app-kit`, `objc2-foundation`, and `png`; removed no-longer-used workspace TLS dependencies from the launcher-era code path.

## [0.8.14] — 2026-06-07

### Added

- **Bundled document skills expanded**: added `doc-coauthoring`, `pptx`, and `xlsx` skills so Anda Bot can guide structured document co-authoring and handle PowerPoint and spreadsheet workflows from the built-in skill set.
- **Cross-platform login autostart management**: added `anda autostart install|uninstall|status` for Windows Task Scheduler, macOS Launch Agents, and Linux user systemd/XDG autostart, with release installers registering login autostart by default and opt-out switches for PowerShell and shell installs.
- **Daemon status command**: added `anda status` to report whether the background daemon process and gateway are running, including pid, gateway URL, and log path when available.
- **Multi-user channel ownership**: `config.yaml` now supports top-level trusted `users` with Ed25519 public keys, and Telegram, WeChat, Discord, and Lark/Feishu channel entries can set `user` to choose which trusted Anda caller owns conversations, resources, and memory context.

### Changed

- **Bundled skill tooling refreshed**: updated `skill-creator`, `docx`, and `deep-research` guidance and helper scripts for Anda Bot skill packaging, validation, eval runs, and Office document workflows.
- **Daemon stop/restart improved**: `anda stop` and `anda restart` now first request an authenticated graceful shutdown through the local daemon gateway before falling back to process termination, and Windows daemon background launch/stop support was added.
- **Release installer startup flow**: after installation, PowerShell and shell installers can start the daemon immediately and now print daemon management commands instead of only the interactive UI command.
- **Channel runtime caller selection**: incoming channel messages now run under the configured channel user when present, falling back to the local owner, and the engine/brain managers include all configured trusted user public keys.
- **Dependencies bumped**: `anda_core` 0.12.7 → 0.12.8 and `anda_engine` 0.12.30 → 0.12.32.

### Fixed

- **Legacy text decoding**: local text files and text-like attachments now decode through the shared platform-aware text helper, allowing Windows legacy encodings such as GBK for config-adjacent files, prompt files, WeChat token caches, and text attachments instead of requiring strict UTF-8.
- **Windows channel workspaces**: channel workspace directories now escape Windows-invalid channel id characters such as `:`, while preserving the existing non-Windows layout.

## [0.8.13] — 2026-06-06

### Added

- **Blocking `anda agent run` CLI mode**: `anda agent run` now waits for the complete conversation result, follows child conversation chains, supports prompt files, session ids, workspace metadata, request metadata JSON, output JSON files, polling interval control, and optional wait timeouts.
- **Configured daemon workspaces**: `config.yaml` now accepts a `workspaces` list. Configured paths are resolved before the default workspace, sandbox, channels, and skills directories, and duplicate paths are removed.
- **Chrome extension stop control**: the side-panel composer now shows a stop button while a task is sending, submitted, or working, and sends `/stop` without being blocked by the normal prompt-send guard.
- **Chrome extension prompt steering and follow-up cancellation**: queued follow-up prompts can now be cancelled before dispatch, `/new`, `/steer`, and `/stop` commands can bypass busy-state send guards, and stale detached outputs are ignored after a new session starts.

### Changed

- **Terminal quick-start documentation clarified**: README and docsite command references now state that `anda agent run --prompt "..."` waits for the complete result instead of only submitting a request.
- **Chrome extension message surface refreshed**: chat panels, composer controls, markdown blocks, attachments, and external/system/tool bubbles now use shared light/dark message-surface tokens for a cleaner neutral theme.
- **Chrome extension release metadata and dependencies synchronized**: extension manifests and package metadata now advertise `0.8.13`, with frontend dependency updates recorded in the lockfile.

### Fixed

- **WeChat cached context token recovery**: stale cached context tokens are now expired after two hours, session/context-token send failures clear the cached token and retry without it, and context token metadata is refreshed whenever a token is observed.

## [0.8.12] — 2026-06-05

### Added

- **Scoped external-user identity for IM channels**: external IM participants are now identified with channel, discussion space, and sender scope (for example `$external_user:"wechat:agents/room-7/agent-a"`), keeping memory formation and counterparty attribution separated across channels, rooms, and senders.
- **Discussion-space metadata in external-user prompts**: external IM prompts now include `space="..."` in the `$external_user` header when a thread or room is available, making multi-participant WeChat and other channel conversations clearer to the agent.
- **Queued follow-up prompts in the Chrome extension**: when the active conversation is still working, plain follow-up prompts now appear in a dedicated composer queue instead of being inserted into the transcript prematurely; accepted follow-ups are removed once conversation updates arrive.
- **External-user and runtime message rendering in the Chrome extension**: external IM messages now render as distinct external-user bubbles with sender/channel context, while embedded runtime `$system` output is split into standalone tool-output cards instead of being mixed into the user prompt.
- **Repository-wide coding-agent guidance**: added a top-level `AGENTS.md` with project structure, subsystem rules, channel identity invariants, and focused verification commands for coding agents working in this repository.

### Changed

- **WeChat reply/thread normalization**: WeChat messages now trim reply targets, ignore empty session ids, persist context tokens by the normalized reply target, and store source `from`, `session_id`, and `space` metadata for downstream routing and attribution.
- **Chrome extension release metadata synchronized**: the extension manifests and package version now advertise `0.8.12`.

### Fixed

- **Chrome extension prompt visibility during stale syncs**: locally sent idle prompts now stay visible if an older channel sync finishes after the send starts, preventing a fresh prompt from disappearing until the next poll.
- **Chrome extension service-worker edge cases**: install/update handling now uses Chrome's structured `onInstalled` details, development logs redact settings tokens and omit prompt payload bodies, missing management permissions no longer break startup logging checks, and tab id `0` is handled as a valid tab id for side panel and voice actions.

## [0.8.11] — 2026-06-04

### Added

- **Secondary Agent Skills directory support**: the built-in `skills_manager` now loads skills from both the configured Anda skills directory and `~/.agents/skills`, making reusable Agent Skills installed by other agent tooling available without copying them into `~/.anda/skills`.

### Changed

- **Dependencies bumped**: `anda_brain` 0.6.8 → 0.6.9, `anda_core` 0.12.6 → 0.12.7, `anda_engine` 0.12.28 → 0.12.30, plus `anda_cognitive_nexus` 0.7.19 → 0.7.20, `anda_db` 0.7.28 → 0.7.29, `anda_kip` 0.7.13 → 0.7.14, `anda_object_store` 0.3.3 → 0.3.4, `chrono` 0.4.44 → 0.4.45, and `log` 0.4.31 → 0.4.32.
- **Multimodal HTTP fetch test isolation**: the URL media-understanding regression test now uses a proxy-free `reqwest` client, avoiding interference from developer proxy environment variables when fetching the local test server.

## [0.8.10] — 2026-06-04

### Added

- **Cron job origin propagation**: `update_cron_job` tool now accepts `origin=true` to replace the saved `CronJobOrigin` with the current caller and request metadata (user, source, reply target, conversation id, etc.). The engine resolves caller identity from `SessionRequestMeta` and constructs a fresh origin, enabling cron jobs created in one context to be reassigned to another.
- **`origin` field written into cron job database patches**: `cron_job_update_patch` now includes the `origin` column so origin changes persist correctly through `update_job_with_origin`.

### Changed

- **WeChat context token persistence refactored**: the bulk `save_context_tokens` call at the end of the WeChat channel event loop is replaced by per-message `save_context_token_to_workspace` — each incoming message with a `context_token` is merged into the existing token map immediately, removing the race between message receipt and loop-iteration bulk flush.
- **`fallback` label removed from default model config**: the MiniMax-M3 model entry in `config.yaml` no longer carries `labels: ["fallback"]`, aligning with anda_engine v0.12.28's removal of the `fallback` model concept (`fallback` is now just an ordinary label).
- **Dependencies bumped**: `anda_brain` 0.6.7 → 0.6.8, `anda_core` 0.12.5 → 0.12.6, `anda_engine` 0.12.27 → 0.12.28, plus `bitflags` 2.11.1 → 2.12.1, `liteparse` 2.0.4 → 2.0.5, `log` 0.4.30 → 0.4.31, `rustls-native-certs` 0.8.3 → 0.8.4, `unicode-segmentation` 1.13.2 → 1.13.3, `yoke` 0.8.2 → 0.8.3, and `liteparse-pdfium-sys` 1.1.0 → 1.1.1.

## [0.8.9] — 2026-06-03

### Added

- **Native OS folder picker for CLI workspace channels**: new `pick_workspace` WebSocket method opens a native folder picker dialog — `osascript` on macOS, PowerShell `FolderBrowserDialog` on Windows, `zenity` or `kdialog` on Linux. The Chrome extension persists chosen workspace channels to local storage and adds a new "Open folder" button (FolderOpen icon) in the channel sidebar, available even when no channels exist yet.
- **`open_file` browser-launch fallback**: when the Chrome extension lacks `file://` URL access, the engine now falls back to launching the file directly in the native browser application — no configuration required. The result includes a `warning` message guiding users to enable "Allow access to file URLs" for full extension inspection.
- **File URL access detection in the Chrome extension**: `open_tab` and `navigate` actions on `file://` URLs now check `chrome.extension.isAllowedFileSchemeAccess()` before executing. When disabled, the service worker returns a `local_file_access_disabled` error code, enabling the engine's browser-launch fallback path. Both actions have new unit tests verifying the rejection path.

### Changed

- **Browser launch now respects session scope**: `launch_browser()` prioritises the browser matching the active session (chrome, edge, or chromium) across macOS, Windows, and Linux — so file fallback launches and fresh browser sessions open in the same browser the channel is bound to.
- **Channel sidebar title shows real browser name**: sidebar channel titles now display the actual browser (Brave, Edge, Opera, Vivaldi, Arc, etc.) via `titleCase()` instead of the previous hardcoded "Chrome" / "Incognito" labels.
- **CLI workspace sent in channel metadata**: `cli:` channel sources now parse and forward their workspace path to the engine via `requestExtra`, giving the engine workspace context for CLI-originated channels opened in the extension.
- **`error_code` propagation in browser action results**: `BrowserActionResult` now carries an optional `error_code` field. The service worker propagates `BrowserActionError.code` to WebSocket responses, letting the engine handle specific error classes (e.g. fallback on `local_file_access_disabled`) instead of treating all failures the same way.
- **Docsite updated**: added a note to the browser extension quick-start page explaining how to enable `Allow access to file URLs` for `open_file` functionality with local files and folders.

## [0.8.8] — 2026-06-01

### Added

- **Cross-browser detection in Chrome extension**: new async `getCurrentBrowser()` in `service-worker/chrome.ts` that uses User-Agent Client Hints (`navigator.userAgentData.getHighEntropyValues(['brands'])`), Brave's `navigator.brave.isBrave()`, and UA string matching to return `chrome | edge | brave | opera | vivaldi | arc | chromium`. Powers the new session scoping below.
- **Window id in side-panel tab payload**: `requestExtra` now includes the active tab's `windowId`, letting the engine reason about and correlate tabs across multi-window Chrome sessions.

### Changed

- **Media size limits tightened**: `MAX_MEDIA_FILE_SIZE_BYTES` reduced from 25 MB to 10 MB and `MAX_OTHER_TEXT_SUMMARY_BYTES` from 512 KB to 256 KB — keeps a single attachment well under the per-request model context budget.
- **Browser session scope now names the browser**: `browserSessionScope` returns `chrome | incognito_chrome | brave | incognito_brave | edge | ...` (was a binary `chrome | incognito`). Isolates persistent session state across browsers, so switching from Chrome to Brave no longer collides with the prior session.
- **Active model resolution in `other_understanding` agent**: the agent call now sets `model: Some(ACTIVE_MODEL_LABEL.into())` (empty string) instead of relying on the engine default — the active model label is picked from runtime config the same way the main agent does, keeping routing consistent.
- **`requestExtra` always refreshes active tab**: the conditional `if (!this.tab) await this.refreshActiveTab()` was replaced with an unconditional refresh, so the engine always sees the tab the user is actually looking at, not a stale cache from a previous focus.
- **Other media agent error string uses constant name**: the "requires an attached resource..." error is now formatted with `OTHER_UNDERSTANDING_AGENT_NAME` for consistency with other agent error paths.

### Fixed

- **`rememberActiveTab` null/undefined handling**: switched the guard from `=== null || === undefined` to a single `== null` check, so the remembered tab id is correctly cleared on any "no value" input. The previous branch missed `undefined` in some callers and let stale ids linger.

### Removed

- **Pre-populated `initial_messages` in new conversations**: the engine no longer injects a synthetic user message containing the prompt into a fresh `Conversation`'s `messages` field — the prompt is still sent to the LLM, but the conversation record now starts with an empty `messages` array, matching what the rest of the engine actually observes.
- **"Active sessions" hint from browser tool description**: the live `Vec<BrowserSession>` debug dump was appended to `description()` on every call, polluting the LLM's tool prompt. The hint is gone; the description now contains only the stable tool contract.
- **Redundant `max_output_tokens: Some(2048)` on multimodal LLM calls**: removed from both the `other_understanding` and other media summary calls — letting the active model's default token budget apply.
- **`requestMeta()` call on the extension prompt path**: the channel no longer pre-fetches meta before `agentRun`, and `meta` is no longer threaded through the `agentRun` argument list.

## [0.8.7] — 2026-06-01

### Added

- **URL and data-URL support for media understanding agents**: `url` parameter alongside existing `path` in `MediaUnderstandingArgs` — supports `http`/`https`/`data` URLs, streaming HTTP responses with size limit enforcement, base64 and percent-encoded data URL decoding. Shared `reqwest::Client` injected via `with_http_client` builder.
- **Resource persistence and attachment handling**: new `ResourceStore` for persisting resources (images, files) in the database. Integrated into the AndaBot engine with full attachment lifecycle management — from media understanding through to chat message display.
- **Attachment download in Chrome extension**: one-click download for message attachments directly from the chat UI, with progress tracking and concurrent download management.
- **Multi-format attachment support**: new `Other` media type for non-image/audio/video attachments — supports text, PDF, document, spreadsheet, and other file formats. `liteparse` integration for PDF parsing.
- **Pending local attachment sync**: Chrome extension synchronizes locally queued attachments with the server on reconnect, ensuring no attachment is lost during offline usage.
- **Resource API tool**: `resources_api` tool exposed to agents for loading persisted resources by ID, with caching and lazy loading in the Chrome extension.
- **Rich text copy in Chrome extension**: `copyRichMessage()` copies both plain text and rendered HTML to the clipboard via `ClipboardItem`, preserving formatting when pasted into rich-text editors.
- **Print message in Chrome extension**: `printMessage()` opens a styled print window with rendered Markdown content and image attachments, ready for printing or saving as PDF.
- **Comprehensive unit tests for Rust core modules**: 300+ new tests covering attachments, channel types, session formatting, channel/transcription/TTS config, daemon paths, logger, and Ed25519 key operations — all following Rust testing conventions.

### Changed

- **Engine model resolution via active model label**: `ACTIVE_MODEL_LABEL` (`""`) constant.
- **MIME detection improved**: media MIME detection now prefers inferred media MIME, then `Content-Type` header, then filename extension, with a normalized fallback chain for all media understanding paths.
- **Chrome extension message actions refactored**: shared `messageActionButtonClass` extracted; action button row gains Copy, Clipboard, and Printer icons, with consistent hover/focus animations.
- **MiniMax model upgraded to M3**: default config swaps `MiniMax-M2.7` (200K context, `lite` label) for `MiniMax-M3` (400K context, `flash`/`memory`/`image`/`video` labels) — doubles context window and unlocks image, video, and memory-class routing on the MiniMax provider.

### Fixed

- **Musl build compatibility**: `liteparse` default features disabled at workspace level; `tesseract` OCR feature conditionally enabled only on non-musl targets. PDF OCR automatically disabled on musl targets via `cfg!(target_env = "musl")`, enabling static musl builds (Alpine Linux) that previously failed due to unavailable tesseract system libraries.
- **Workspace derivation from source prefix**: when only the `source` field is provided (e.g. from browser extension), extract workspace from the `"cli:"` prefix. Conversations created via non-CLI channels now correctly resolve a valid workspace directory.
- **Browser action active tab tracking**: `get_current_tab` and `list_tabs` no longer return stale data — a remembered active tab id is updated on every `tabs.onActivated`, `tabs.onUpdated`, `windows.onFocusChanged`, and `chrome.action.onClicked` event, so `activeTab()` and per-window `active_tab_id` resolution stay in sync with the real focused tab across multi-window sessions.
- **`type_text` verification and scripted fallback**: native `Input.insertText` is now followed by a `verifyNativeTextInput` check that compares the actual input value to the expected text; when verification fails the action returns a `null` result that triggers a `chrome.scripting.executeScript` fallback so typed text is never silently lost. The result also exposes a `verified` field for caller introspection. New test covers the scripted fallback path.
- **Browser action request serialization**: `service_worker.ts` now queues `browser_action` requests through `queueBrowserActionRequest`, ensuring only one browser action runs at a time and the active tab context cannot drift between adjacent calls.
- **Viewport dimension validation**: `validate_viewport_options` no longer requires `viewport_width` when only `device_scale_factor` is provided — width/height are only enforced as a pair, and `device_scale_factor` alone is now accepted. Two new unit tests cover the relaxed contract.
- **Clipboard write timeout**: `copy_to_clipboard` now races `navigator.clipboard.writeText` against a 2 s timeout so a hung clipboard write no longer blocks the whole extension message loop.
- **Generic script-result error**: when a script-mode action returns no `result` the error message now reflects the actual action name (not just `execute_javascript`), surfacing the failure for `click`/`type_text`/`scroll_to`/etc. as well.

### Dependencies

- `anda_brain` 0.6.5 → 0.6.7.
- `anda_core` 0.12.4 → 0.12.5.
- `anda_engine` 0.12.24 → 0.12.26 (`Models::resolve()` simplification — delegates to `get_model()`).
- `anda_db_tfs` 0.1.0 (new, for resource tokenization).
- `liteparse` 2 (new, for PDF parsing).

## [0.8.6] — 2026-05-29

### Added

- **StepFun step-3.7-flash model**: new `step-3.7-flash` entry in `config.yaml` (StepFun API, 256K context, 32K max output, labels: flash/image/video).
- **`effort: high` default for all models**: every model entry in `config.yaml` now specifies `effort: high`, aligning with the brain default `ModelEffort::High`.

### Changed

- **Completion hook reads `SessionRequestMeta` first**: `completion_meta()` now checks agent context state for `SessionRequestMeta` before falling back to `ctx.meta()`, restoring correct cron job route recovery when the runtime meta lacks route info.
- **Direct async send replaces `tokio::spawn`**: `on_completion` now awaits `try_send` directly instead of spawning a detached task, simplifying error handling and ensuring channel bindings are visible immediately.
- **`completion_message` takes `&RequestMeta`**: decoupled from `&AgentCtx`, making it easier to test and reuse.

### Fixed

- **TUI test**: `ContentPart::ToolOutput` in `tui/mod.rs` test now includes `is_error: None` to match the updated struct definition.

### Dependencies

- `anda_brain` 0.6.4 → 0.6.5.
- `anda_cognitive_nexus` 0.7.18 → 0.7.19.
- `anda_core` 0.12.3 → 0.12.4.
- `anda_engine` 0.12.23 → 0.12.24.
- `anda_kip` 0.7.12 → 0.7.13.
- `hyper` 1.9.0 → 1.10.0.
- `candid` 0.10.28 → 0.10.29.
- `zerocopy` 0.8.48 → 0.8.49.
- `displaydoc` 0.2.5 → 0.2.6.
- `socket2` 0.6.3 → 0.6.4.
- `mio` 1.2.0 → 1.2.1.
- `cmov` 0.5.3 → 0.5.4.

## [0.8.5] — 2026-05-27

### Added

- **MinerU document extraction skill**: new `mineru-document-extractor` skill for converting PDFs, scanned documents, images, Office formats (Word DOC/DOCX, PowerPoint PPT/PPTX, Excel XLS/XLSX), and web pages into clean Markdown, HTML, LaTeX, or DOCX via the official `mineru-open-api` CLI. Two extraction modes: flash-extract for instant zero-config conversion (no token, table/formula recognition, OCR) and precision extract with VLM-based layout analysis and batch processing. Covers 80+ languages including Chinese, English, Japanese, Korean, and Arabic.

- **`update_cron_job` tool**: new tool for modifying existing cron jobs without losing their origin metadata or run history. Supports partial updates — pass `null` for fields that should stay unchanged. Changing the schedule recalculates `next_run`; updating only non-schedule fields (job, name) preserves the existing schedule.
- **Cron run ID tracking**: `run_id` is now carried through the full cron execution pipeline — agent job prompts, shell job result notifications, and all log messages — making it straightforward to correlate a specific execution with its conversation and error traces.


## [0.8.4] — 2026-05-25

### Changed

- **Browser script action simplified**: `action` is now optional on `chrome_script` -- defaults to `execute_javascript` implicitly, removing the redundant enum from the tool schema. Models can pass `code` directly.
- **Browser result deduplication**: `tab` is no longer nested inside `page_ready` in browser action results. All navigation actions (`open_tab`, `navigate`, `reload`, `go_back`, `go_forward`, `switch_tab`) use a shared `withTopLevelTab` helper, and `compactPageReadyInfo` ensures `page_ready` never carries duplicate tab data. Updated test assertions to match.
- **`wait_for_navigation` and `wait_for_history_change` removed**: navigation and page-changing actions now rely entirely on built-in `page_ready` (included in `navigate`, `open_tab`, `open_file`, `reload`, `go_back`, `go_forward`, and page-changing `click`/`press_key` actions). The explicit wait actions were redundant and prone to timing races with fast navigations. Removed `expected_url` and `wait_until` fields from `BrowserActionArgs`.

## [0.8.3] — 2026-05-25

### Changed

- **Lightweight UI replaces shadcn-svelte**: removed `shadcn-svelte` and `tailwind-variants` dependencies. 175+ component library files replaced with a single `ui.ts` module exporting shadcn-compatible class generator functions (`buttonClass`, `badgeClass`, `itemClass`, `cardClass`, `inputClass`, `dialogContentClass`, etc.) using Tailwind classes directly. All Anda app components (`App`, `ChatComposer`, `ChatMessageItem`, `ChatSettings`, `AttachmentList`, `PromptCommandPanel`, `VoicePanel`) refactored accordingly. Net deletion: ~3,900 lines.

### Fixed

- **Table rendering**: tables now use `width:max-content` with `min-width:100%` instead of fixed `100%` with `overflow:hidden`, enabling proper responsive behavior.
- **Message spacing**: grid gap increased from 2 to 4 for better visual separation.
- **MiniMax model name**: corrected from `M2.7-highspeed` to `M2.7` in default config.

## [0.8.2] — 2026-05-24

### Highlights

- **shadcn-svelte UI**: the Chrome extension UI has been rebuilt on the shadcn-svelte component library — 30+ component families (accordion, alert, avatar, command, context-menu, dialog, dropdown-menu, field, hover-card, input-group, item, kbd, native-select, popover, select, skeleton, spinner, switch, tabs, tooltip) replacing ad-hoc Svelte markup across ChatComposer, ChatMessageItem, ChatSettings, ChatChannelsSidebar, AttachmentList, PromptCommandPanel, and VoicePanel.
- **$skill-name shorthand**: `$skill-name prompt` is now equivalent to `/skill skill-name prompt` — quick skill routing without typing the leading slash. Both the Rust engine and the Chrome extension completion panel handle the dollar prefix.
- **open_file action**: `chrome_tabs` can now open local files via `file://` URLs. Paths are resolved relative to the workspace and percent-encoded for URLs containing spaces and special characters. Returns metadata including the mime type guessed from file extension.
- **Viewport screenshot controls**: `chrome_page.screenshot` now accepts `viewport_width`, `viewport_height`, and `device_scale_factor` — fixed-size screenshots via CDP device metrics emulation, independent of the browser window size.

### Changed

- **Dependencies**: version 0.8.1→0.8.2.

## [0.8.1] — 2026-05-23

### Browser Extension

- **Debugger reconnection**: commands transparently retry up to 2× on transient "not attached" errors; removed the unconditional detach-before-attach that caused excessive detach calls.
- **Native text input**: `type_text` on editable elements now uses CDP `Input.insertText` (selectAll → Backspace → insert) instead of key-by-key dispatching — faster and more reliable.
- **Mobile touch support**: click dispatches touchStart/touchEnd on pages with mobile user agents or `maxTouchPoints > 1`, matching real device behavior.
- **goBack/goForward fallback**: when the native tabs API throws (e.g. localized errors like "无法在历史记录中找到下一页"), falls back to injecting `pageActionDispatcher` via `scripting.executeScript`.
- **Smarter element resolution**: `deepQuerySelector` uses `preferredMatch()` to select the most interactable element from all `querySelectorAll` matches — `interactable()` checks visibility + `elementFromPoint` hit-test at element center, with fallback through `visible()`, then first match.
- **Key aliases**: Esc→Escape, Return→Enter, Space→Space; added Space key definition.
- **`preferredMatch` for `type_text`**: prefers editable text inputs over other visible elements; falls back to `document.activeElement` when no selector is provided.

### Engine

- **GitHub API version checking**: auto-updater now queries `api.github.com/repos/{REPO}/releases/latest` with anti-cache headers, falling back to the releases page when the API is unavailable.
- **`/stop` stores failed_reason**: the prompt is always stored as `failed_reason` (not just when non-empty) and appended to the conversation as a user message before cancellation.

### Changed

- **Dependencies**: `anda_brain` 0.6.1→0.6.2, `anda_engine` 0.12.19→0.12.20, `wasm-bindgen` 0.2.121→0.2.122, `serde_json` 1.0.149→1.0.150, `lucide-svelte`, `tailwindcss`, `svelte`, `vite`, `vitest`, `katex`, `chrome-types`, `postcss`, `prettier-plugin-svelte`.

## [0.8.0] — 2026-05-22

The Chrome Extension release — Anda Bot now lives in your browser.

### Highlights

- **Chrome Extension (Anda Bot)**: a full-featured browser side panel that connects to the Anda Bot daemon via WebSocket. Chat with your agent, manage conversations and channels, browse files, run slash commands, and control browser tabs — all without leaving Chrome. Published to the Chrome Web Store.
- **Browser Tools**: four focused tools (`chrome_tabs`, `chrome_page`, `chrome_input`, `chrome_script`) give the agent complete control over the browser — navigation, page inspection, screenshots, accessibility trees, PDF printing, form interaction, JavaScript execution, downloads, cookies, cache management, viewport annotations, file uploads, and dialog handling.
- **Auto-Update System**: end-to-end self-update spanning daemon, TUI, Chrome extension, and gateway — checks GitHub releases, downloads platform assets, verifies SHA256 checksums, and installs with restart.
- **Multimodal Media Understanding**: image, video, and audio understanding via model-label routing, with automatic model dispatch based on `image_understanding`, `video_understanding`, or `audio_understanding` labels.
- **Voice in the Browser**: voice input/output, thinking detail display, and voice orb UI in the extension side panel.

### Chrome Extension — Features

- **Side panel UI**: SvelteKit-based side panel with chat, channels, tasks, and settings views.
- **Multi-conversation history**: browse, switch, and manage conversations with real-time polling and local message reconciliation.
- **Channel management**: create, switch, and delete channels with alert dialog confirmation.
- **Slash command palette**: `/new`, `/stop`, and skill commands accessible via keyboard shortcut.
- **Voice I/O**: speech-to-text input, text-to-speech playback, and voice orb visualization.
- **Thinking display**: expandable reasoning traces with configurable detail level.
- **Submit key modes**: choose between "Enter sends" or "Ctrl/Cmd+Enter sends" in settings.
- **Onboarding flow**: guided first-run experience for new users.
- **i18n**: 6 languages — English, Chinese (Simplified), Russian, Arabic, French, Spanish.
- **Runtime model switching**: model selector with live daemon model list and refresh.
- **Auto-update UI**: notification banner when an update is downloaded, with install-and-restart button.
- **WebSocket transient recovery**: automatic reconnection on transient network errors.
- **Vitest test suite**: unit tests for polling, side panel, and voice modules.

### Browser Tools — Capabilities

- **Tab management**: list, open, close, switch, navigate, go back/forward, reload.
- **Page inspection**: snapshot (with links/forms), extract text, screenshot (viewport and full-page), get full HTML, accessibility tree, find in page, viewport size.
- **Viewport annotations**: highlight elements visually via CDP Overlay for annotated screenshots.
- **PDF printing**: generate PDFs from any tab via CDP `Page.printToPDF`.
- **Input interaction**: click, type, press key, scroll, scroll-to (selector or coordinates), hover, drag-and-drop, select dropdown, upload files, copy to clipboard.
- **JavaScript execution**: CSP-resistant execution via Chrome Debugger API bridge, supporting both isolated and main worlds.
- **Downloads**: trigger downloads, list active downloads with state filtering, cancel, open completed.
- **Cookies**: get, set, delete with full attribute support (domain, path, secure, httpOnly, sameSite, expiration).
- **Cache management**: clear browsing data (cache, cacheStorage, indexedDB, localStorage, service workers) with optional origin filtering.
- **Dialog handling**: accept or dismiss JavaScript alerts/confirms/prompts with optional prompt text.
- **Screenshot materialization**: screenshots auto-saved to disk and paths injected into results for downstream `image_understanding`.

### Engine

- **Multimodal media understanding**: new `multimodal.rs` module (894 lines) handles media resource extraction, model dispatch by label, and content injection into the system prompt.
- **OpenAI strict mode compliance**: all tool schemas pass OpenAI strict validation — `additionalProperties: false`, optional fields use `["type","null"]`, no unsupported keywords. Added schema-validation tests.
- **Codex OAuth token auto-loading**: reads `~/.codex/auth.json` and injects `access_token` when `api_base` points to Codex backend.
- **Datetime context injection**: RFC 3339 `Current datetime` field in implicit context for temporal awareness.
- **ContentPart migration**: steering and follow-up messages use `Vec<ContentPart>` instead of string concatenation, enabling multimodal content passthrough.
- **Hippocampus renamed to Brain**: all internal modules, file paths, i18n, and documentation updated to align with the `anda-brain` standalone crate.
- **Conversations API**: status tracking, agent-aware formatting, and enhanced metadata.
- **Cron metadata refactored**: `cron_job_id` replaces full job content string, reducing payload size.
- **System extra content injection**: structured `ContentPart` with `[$system: ...]` prefix replaces ad-hoc string formatting.
- **Compaction threshold simplified**: 80% of context window with 100K token minimum.
- **Config context windows**: reduced from 1,000,000 to 400,000 to match actual provider limits.

### Auto-Update System

- **Daemon**: `AutoUpdater` checks GitHub releases API, downloads platform-specific assets, verifies SHA256 checksums, installs binaries, and restarts.
- **REST endpoints**: `/auto_update`, `/auto_update/check`, `/auto_update/install_and_restart` with bearer-token auth.
- **WebSocket RPC**: `auto_update_status`, `auto_update_check`, `auto_update_install_and_restart` for the extension.
- **TUI integration**: async background check on chat init, notice banner in status area.
- **Extension UI**: amber notification banner with version tag and install button.
- **State machine**: persistent update state in `AndaDB` across daemon restarts.

### CLI & TUI

- **`/new` command**: `/new [prompt]` starts a fresh conversation across CLI, TUI, and extension. Stale conversation detection prefixes output with `[Previous conversation #N]`.
- **TUI scrollback purge**: `ClearType::Purge` clears terminal scrollback on `/new`.
- **Website pages**: privacy, terms, and support pages added.

### Changed

- **Browser tool split**: monolithic `chrome_browser` replaced by four focused tools with minimal schemas and independent timeout handling.
- **Chrome extension modularized**: `client.ts` (2,099 lines) split into channel, side-panel, conversations, polling, voice, types, commands, and chrome modules. `service_worker.ts` (1,884 lines) split into browser-actions, speech, voice, audio, TTS, settings, and types.
- **Manifest permissions**: `browsingData`, `cookies`, `downloads`, `webNavigation` added.
- **Dependencies**: `anda_brain` 0.6.0→0.6.1, `anda_core` 0.12.2→0.12.3, `anda_engine` 0.12.16→0.12.19, `weixin-agent` 0.1.0→0.2.0 (git→crates.io).

### Stats

- 198 files changed, +25,377 / -1,913 lines
- 32 commits across 8 patch releases (0.7.1 → 0.7.8)
- Chrome extension: ~5,000+ lines of Svelte/TypeScript
- Browser tools: ~3,000+ lines across Rust backend and TypeScript service worker

## [0.7.8] — 2026-05-22

### Added

- **Browser downloads**: `download`, `list_downloads`, `cancel_download`, and `open_download` actions added to `chrome_tabs`, enabling the agent to download files, list active downloads with state filtering, cancel in-progress downloads, and open completed downloads through Chrome. Types: `ChromeDownloadItem` with fields for id, url, filename, state, bytes, and timestamps.
- **Browser cookies**: `get_cookies`, `set_cookie`, and `delete_cookie` actions for full cookie management through the Chrome extension. Supports domain, path, secure, httpOnly, sameSite, expirationDate, and storeId fields. Types: `ChromeCookieInfo` and `ChromeCookieSameSite`.
- **Browser cache clearing**: `clear_browser_cache` action via `chrome.tabs` — accepts optional `since_ms` Unix timestamp and `origins` array to selectively clear cache, cacheStorage, indexedDB, localStorage, and service workers through `chrome.browsingData.remove`.
- **Page PDF printing**: `print_to_pdf` action (`chrome_page`) generates PDFs from the active tab via CDP `Page.printToPDF`. Data URL handling extended to accept `application/pdf` MIME type with `.pdf` file extension.
- **Accessibility tree**: `get_accessibility_tree` action (`chrome_page`) returns the page's accessibility tree via CDP `Accessibility.getFullAXTree`, configurable node limit (default 500).
- **Viewport annotations**: `annotate_viewport` and `clear_annotations` actions (`chrome_page`) for visual element highlighting in screenshots via CDP `Overlay` domain.
- **File upload**: `upload_file` action (`chrome_input`) uploads local files through file input elements via CDP `DOM.setFileInputFiles`. Validates non-empty file paths.
- **Dialog handling**: `handle_dialog` action (`chrome_page`) accepts or dismisses JavaScript dialogs (alert/confirm/prompt) via CDP `Page.handleJavaScriptDialog`, with optional `prompt_text` for prompt dialogs.
- **Scroll-to coordinates**: `scroll_to` now accepts viewport x/y coordinates in addition to CSS selectors, matching the `scroll_to` behavior when targeting a specific screen position.
- **TypeText without selector**: `type_text` now works without a selector — when omitted, types into the currently focused/active element, enabling keyboard-focused workflows.
- **Full-page screenshot**: `screenshot` action now supports `full_page` parameter to capture the entire scrollable page instead of just the viewport.
- **New extension permissions**: `browsingData`, `cookies`, `downloads`, and `webNavigation` added to manifest for the new capabilities.
- **Navigation-ready loading**: `goBack`, `goForward`, and `reload` now wait for the page to finish loading before returning, matching the behavior of `navigate`.
- **WebNavigation and debugger events**: `chrome.webNavigation.onCommitted`/`onCompleted` and `chrome.debugger.onEvent` typed in `ChromeApi` for reliable page-ready detection after navigation.

### Changed

- **Cargo.toml version**: bumped from 0.7.7 to 0.7.8.
- **Tool descriptions updated**: `chrome_tabs` description now mentions downloads, cookies, and cache; `chrome_page` mentions accessibility tree, PDF, annotations; `chrome_input` mentions upload_file.
- **`select_dropdown` extended**: description now notes it can target same-origin iframes containing selects, matching the improved iframe-handling in the service worker.
- **browser-actions.ts (+2002 lines)**: service worker refactored with page-ready waiting (`waitForPageReady`), CDP-based actions (printToPdf, accessibility tree, annotations, dialog handling, upload file), downloads/cookies/cache management, and ArrowCaster mappings for all new BrowserAction values.

## [0.7.7] — 2026-05-22

### Added

- **Runtime model switching in Chrome extension**: the Chat Settings panel now shows a model selector dropdown with available models fetched from the daemon, plus a refresh button. Switching the active model happens live without restarting the daemon — backed by new `model_names` and `set_model` WebSocket RPC methods in `browser_ws.rs`.
- **Model state TypeScript types**: added `ModelState` and `DaemonModelState` interfaces to the extension client, with `normalizeModelState` deduplication.
- **i18n strings for model UI**: `activeModel`, `refreshModels`, `modelListEmpty`, and `modelUpdated` added to all 6 supported locales.

### Fixed

- **WebSocket poll transient-error handling**: `isTransientWebSocketError` now correctly returns `true` for poll failures (previously `false`), so polling retries rather than bailing on transient disconnects. The detection pattern was also broadened to catch more transient WS error messages (timeout, disconnected, etc.).

### Changed

- **Model state refreshed on connection lifecycle**: the extension fetches model state after init, settings save, and connection test — clearing model state when the token is removed.

- **Auto-update system**: full self-update mechanism spanning daemon, TUI, Chrome extension, and gateway. The `AutoUpdater` checks the GitHub releases API for new versions, downloads the correct platform asset, verifies SHA256 checksums, and can install the new binary and restart the daemon — all through a persistent state machine stored in `AndaDB`. Backend exposes three REST endpoints (`/auto_update`, `/auto_update/check`, `/auto_update/install_and_restart`) with bearer-token auth, plus equivalent WebSocket RPC methods (`auto_update_status`, `auto_update_check`, `auto_update_install_and_restart`) for the browser extension.
- **Auto-update CLI updater refactor**: `ReleaseTarget`, `UpdateFinish`, and constants promoted to `pub(crate)` so the auto-updater reuses the same platform detection, asset naming, and download logic as the manual `anda update` CLI command.
- **Auto-update Chrome extension UI**: an amber notification banner appears in the side panel when an update is downloaded, showing the latest version tag and an "install & restart" button with a confirmation dialog. Update state is refreshed on init and after settings save — cleared when the token is removed.
- **Auto-update TUI integration**: the TUI fires an async auto-update check on chat init and displays a notice banner in the status area when an update is available, using `oneshot` channels for non-blocking background checks.
- **Daemon DB helpers**: `bot_db_config()`, `connect_bot_db()`, and `open_bot_db()` extracted as public methods on `Daemon`, enabling the auto-updater and future subsystems to share the same bot database.
- **Extension client `AutoUpdateState` types**: TypeScript interfaces for `AutoUpdateStatus` and `AutoUpdateState` with all fields (status, current_tag, latest_tag, SHA256, checksum_verified, etc.).
- **i18n strings for update UI**: `updateReadyTitle`, `updateReadyBody`, `installRestartUpdate`, `updateRestartConfirm` added to all 6 supported locales.
- **Cli updater takes `&Daemon`**: `cli::updater::run()` now accepts `&Daemon` instead of `home_dir: &Path`, giving the updater access to daemon-level utilities for the shared update logic.


## [0.7.6] — 2026-05-21

### Changed

- **OpenAI strict mode compliance for all tool schemas**: every tool function now passes OpenAI strict validation — all properties listed in `required` (optional fields use `["type","null"]`), `additionalProperties: false` on all objects, no unsupported schema keywords. Added `json_schema.rs` test utility with `assert_openai_strict_parameters` and schema-validation tests covering brain client, cron tools, browser tools, conversation API, goal tool, multimodal agents, transcription, and TTS.
- **Dependency bumps**: `anda_brain` 0.6.0→0.6.1, `anda_core` 0.12.2→0.12.3, `anda_engine` 0.12.16→0.12.19.
- **Config context windows reduced**: memory-capable model context windows lowered from 1,000,000 to 400,000 to align with actual provider limits.
- **Model rename**: `gpt-5.4-mini` → `gpt-5.4`.
- **Codex token loading moved into `Config::from_file`**: previously handled in `main.rs`, now applied consistently at config load time so all callers benefit.
- **Compaction threshold simplified**: switched from half-window-with-clamps to 80% of context_window with 100K token minimum, providing more predictable compaction behavior.
- **Removed `max_output_tokens` overrides** from agent completion configs — now relying on provider/model defaults.
- **Removed `minLength: 1`** from TTS text parameter schema (not allowed under OpenAI strict mode).

## [0.7.5] — 2026-05-21

### Changed

- **Hippocampus renamed to Brain**: all internal module names, file paths, docsite pages, i18n translations, and documentation references renamed from `hippocampus` to `brain` — aligning with the standalone `anda-brain` rename.


## [0.7.4] — 2026-05-21

### Changed

- **Current datetime injected into engine context**: the `extra_user_context` now includes an RFC 3339-formatted `Current datetime` field at the top of the implicit context, giving agents accurate temporal awareness without relying on training-cutoff heuristics.
- **Cron job metadata refactored**: `cron_job` (full job content as a string) replaced with `cron_job_id` (u64) in request metadata, reducing serialized payload size. The job name now falls back to the numeric ID when `cron_job_name` is empty. Cron job content is no longer echoed in completion messages.
- **Stop/New command handling reordered**: `PromptCommand::Stop` now breaks the prompt loop immediately without processing any remaining commands. `PromptCommand::New` is logged as unexpected (it should be handled at the agent level in `run()`, not in the session runner) and no longer injects its prompt as follow-up content.
- **Session Working status auto-repair**: when a conversation status is not `Working` but the runner has pending tasks (`!is_idle()`), the status is now persisted as `Working` with `failed_reason` cleared — recovering from stale status states without manual intervention.
- **Sidebar channel toggle via Button**: the collapsed/expanded chevron icon in the channel sidebar is now wrapped in a shadcn-svelte `Button` with `aria-label` and `title`, replacing an unlabeled clickable div.


### Added

- **Codex OAuth token auto-loading**: when a model provider is configured with `api_base: "https://chatgpt.com/backend-api/codex"`, the daemon now automatically reads `~/.codex/auth.json` and injects the `access_token` as `api_key`. This enables seamless Codex backend usage without hardcoding tokens in config — just log in once and the daemon picks up the token on restart.
### Fixed

- **Duplicate `scrollIntoView` calls**: the App.svelte `$effect` now tracks `prevLastMessageId` to only trigger `scrollIntoView` when the last message ID actually changes, preventing redundant scroll animations on unrelated reactivity triggers.

## [0.7.3] — 2026-05-20

### Added

- **Multimodal media understanding**: the engine now supports image, video, and audio understanding via model-label routing. A new `multimodal.rs` module (894 lines) handles media resource extraction, model dispatch, and content injection into the system prompt. Models with `image_understanding`, `video_understanding`, or `audio_understanding` labels are automatically selected for the corresponding media types.
- **Screenshot materialization**: browser screenshots taken via the Chrome extension now have their `data_url` automatically decoded and saved to disk under `browser-screenshots/`. The saved file path is injected back into the action result, making screenshots immediately consumable by downstream tools like `image_understanding` without a separate download step.
- **CSP-resistant JavaScript execution**: introduced `chrome_script` with a Chrome Debugger API bridge (`debugger` world) that bypasses Content Security Policy restrictions, replacing the previous `chrome.scripting.executeScript` approach that failed on CSP-strict pages (e.g., GitHub, X).
- **Browser tool split**: the monolithic `chrome_browser` tool was split into four focused, single-responsibility tools — `chrome_tabs` (navigation/tab management), `chrome_page` (inspection/screenshot/extraction), `chrome_input` (click/type/scroll/interaction), and `chrome_script` (JavaScript execution). Each tool has a minimal schema, clearer error messages, and independent timeout handling. The legacy tool and `ChromeBrowserToolKind::Legacy` variant have been fully removed.
- **Alert dialog component**: a full `AlertDialog` shadcn-svelte component family (overlay, content, header, title, description, footer, cancel, action) added to the Chrome extension UI library, enabling confirmation dialogs for destructive actions.
- **Channel deletion with confirmation**: users can now delete channels via the UI with an alert dialog confirmation step, preventing accidental data loss.
- **Side tasks panel**: the Chrome extension sidebar was restructured into a `SidePanel` component with a tab-based layout separating chat channels from side tasks, improving navigation and extensibility.
- **I18n audit tool**: a new `scripts/check-i18n.mjs` (558 lines) validates i18n coverage across all 6 supported locales, detecting missing keys, untranslated messages, and stale entries.
- **Vitest infrastructure**: Chrome extension client logic now has a proper test framework with `vitest.config.ts`, initial test suites for `poll-conversation`, `side-panel`, and `voice` modules, and extracted pure functions for testability.
- **WeChat login status handling**: three new `LoginStatus` variants are now handled — `NeedVerifyCode` (pair-code verification required on phone), `VerifyCodeBlocked` (too many wrong verification codes), and `BindedRedirect` (bot already bound to this instance, no new credentials issued).

### Changed

- **weixin-agent promoted to crates.io**: `weixin-agent` 0.1.0 → 0.2.0, moved from a git dependency (`[patch.crates-io]`) to the public crates.io registry. The `[patch]` entry has been removed from the workspace `Cargo.toml`.
- **Agent system instructions**: `render_system_instructions()` now uses named format parameters (`{ins}`, `{knowledge}`, `{notes}`, etc.) instead of positional `{}` placeholders, improving readability and reducing argument ordering bugs.
- **Chrome extension decomposed**: `client.ts` (2,099 lines) split into focused modules — `channel.svelte.ts` (561 lines), `side-panel.svelte.ts` (653 lines), `conversations.ts`, `poll-conversation.ts`, `voice.ts`, `types.ts`, `commands.ts`, `chrome.ts`. `service_worker.ts` (1,884 lines) similarly decomposed into `browser-actions.ts` (1,046 lines), `page-speech.ts`, `page-voice.ts`, `page-audio.ts`, `tts.ts`, `settings.ts`, and `types.ts`.
- **Legacy `chrome_browser` tool removed**: the original monolithic browser tool has been fully removed from both `browser.rs` and `engine.rs`, leaving only the four split tools (`chrome_tabs`, `chrome_page`, `chrome_input`, `chrome_script`).


### Added

- **Codex OAuth token auto-loading**: when a model provider is configured with `api_base: "https://chatgpt.com/backend-api/codex"`, the daemon now automatically reads `~/.codex/auth.json` and injects the `access_token` as `api_key`. This enables seamless Codex backend usage without hardcoding tokens in config — just log in once and the daemon picks up the token on restart.
### Fixed

- **CSP bypass result extraction**: the Debugger bridge's `Runtime.evaluate` results were not properly unwrapped when the evaluated expression returned an object handle rather than a value, causing `chrome_script` output to be empty on certain pages. Now correctly inspects and extracts object properties via the RemoteObject protocol.
- **Debugger concurrency**: multiple overlapping `chrome_script` calls could collide on the single DevTools debugger session. Fixed by serializing bridge calls through a per-tab mutex.
- **Agent session/ancestor handling**: `spawn_session_runner` now correctly owns the media understanding step (previously duplicated at 3 call sites), and the session runner content filter excludes stale inline data from follow-up messages.
- **Windows PowerShell key**: corrected a `ctrl+shift+p` → `ctrl+shift+P` casing issue that prevented the command palette shortcut from working on Windows.

### Dependencies

- `crypto-common` 0.2.1 → 0.2.2
- `typetag` 0.2.21 → 0.2.22
- `weixin-agent` 0.1.0 → 0.2.0 (git → crates.io)

## [0.7.2] — 2026-05-17

### Added

- **Submit key mode setting**: users can choose between two input modes in Chrome extension settings: "Enter sends" (Shift+Enter for newlines, the new default) or "Ctrl/Cmd+Enter sends" (Enter for newlines). Configurable via a radio button group in the settings panel. Persisted to `chrome.storage.local` alongside `baseUrl` and `token`.
- **Local message reconciliation**: when a locally drafted message is confirmed by the server, `reconcileLocalMessages()` merges the server-side message with the local draft instead of appending a duplicate. This prevents ghost drafts from appearing after round-trips.
- **WebSocket transient error recovery**: `isTransientWebSocketError()` detects `WebSocket connection closed/timed out/not connected` errors and transitions the UI status to `reconnecting` instead of surfacing an error to the user.
- **Locale strings for enter key behavior**: new i18n messages (`enterKeyBehavior`, `enterSendsMessage`, `shiftEnterNewLine`, `modifierEnterSendsMessage`, `enterNewLineModifierSends`, `sendWithEnter`) added for all 6 supported locales (ar, en, es, fr, ru, zh_CN).
- **Token input upgraded**: Bearer token field in settings changed from `Textarea` (4 rows) to single-line `Input type="text"` for cleaner layout.

### Changed

- **Polling interval increased**: `pollingIntervalMs` raised from 2000ms to 3000ms to reduce unnecessary server load.
- **Submit tooltip adapts to mode**: send button tooltip now shows "Enter to send. Shift + Enter for a new line." in `enter` mode, and "Command/Control + Enter to send. Enter for a new line." in `modifier-enter` mode.
- **Manifest permissions simplified**: `"host_permissions": ["*://*/*"]` + `"optional_host_permissions": ["file:///*"]` replaced with `"host_permissions": ["<all_urls>"]`, equivalent behavior.
- **`updateConversationMessages` guard**: now passes through even when `incoming` is empty if `updatedAt` is set, ensuring timestamps update even without new messages.

## [0.7.1] — 2026-05-16

### Added

- **`/new` command**: `/new [prompt]` (alias `/clear`) starts a fresh conversation, completing the current one if unfinished. Works across CLI, TUI, channel runtime, and Chrome extension. Trusted channel users can use `/new` in IM; `$external_user` attempts are ignored.
- **Stale conversation detection in channel output**: when agent output arrives for a route whose current conversation has moved on (e.g., after `/new`), the channel message is prefixed with `[Previous conversation #N]` so recipients know the context has shifted.
- **TUI scrollback purge on `/new`**: `ClearType::Purge` clears the terminal scrollback buffer when starting a new conversation, giving a truly fresh visual experience. Added `clear_message_view()` and `pending_scrollback_purge` state.
- **Chrome extension `/new` integration**: command palette entry for `/new`, `parseNewPromptCommand()` in `client.ts`, and `clearConversationDisplay()` for full display reset on new conversation.
- **System extra content injection**: `system_extra_content()` serializes request context metadata (`ctx.extra`) as structured `ContentPart` prefixed with `[$system: ...]`, replacing ad-hoc string formatting. Applied at both initial prompt and follow-up input boundaries.
- **`session_creation_lock`**: mutex serializes session creation to prevent races between concurrent requests for the same source.
- **`get_session_by_source()`**: finds an active session by source key, enabling session reuse across conversation boundaries (e.g., after `/new` without a prompt).
- **`finish_when_idle` flag**: when `/new` detaches a running session, `finish_when_idle=true` tells the session runner to complete and exit gracefully once idle — no abrupt kill.

### Changed

- **ContentPart migration**: steering and follow-up messages now use `Vec<ContentPart>` internally instead of string concatenation (`format!("{}\n\n{}")`). Resource attachments are converted to `ContentPart` directly via `follow_up_content()`. This aligns with `anda_engine` 0.12.9's upgraded steering API and enables multimodal content passthrough.
- **Background task hooks carry context**: `on_background_progress` and `on_background_end` now pass `ctx.meta().extra` through `ConversationInput`, so background task outputs correctly include the originating request context.
- **Session detach returns value**: `detach_session()` returns `Option<Arc<Session>>` instead of just removing, enabling the caller to set `finish_when_idle` before the session exits.
- **`clear_route_conversation()`**: new channel runtime method removes current route→conversation binding while preserving the old conv→route mapping for stale output detection.
- **`force_standalone_conversation` flag**: new conversations started via `/new` skip history chaining and ancestor linking, keeping the fresh session truly independent.
- **Status bar updated**: TUI help text now includes `/new [message]` as the first slash command.

### Dependencies

- `anda_core` 0.12.0 → 0.12.1
- `anda_engine` 0.12.7 → 0.12.9
- `anda_hippocampus` 0.5.2 → 0.5.3
- `ic-agent` / `ic-transport-types` 0.47.2 → 0.47.3

## [0.7.0] — 2026-05-13

### Added

- **Streaming TTS playback with chunked synthesis**: long assistant responses are split into ~800-character chunks and synthesized/played back in a pipeline (play current chunk while synthesizing the next), replacing the previous wait-for-full-synthesis approach. This dramatically reduces response latency in voice conversations.
- **Markdown-to-speech text normalization**: `prepare_voice_tts_text()` strips markdown formatting prefixes (`>`, `-`, `#`, `*`, `|`), collapses whitespace, filters TTS-unsafe characters (emoji, control chars), and normalizes punctuation for natural-sounding speech synthesis.
- **Stepfun STT provider**: new `transcription/stepfun.rs` module with SSE-based streaming ASR, supporting hotwords, ITN, PCM codec/rate/bits/channel configuration, and optional prompts.
- **Stepfun TTS provider**: new `tts/stepfun.rs` module supporting `stepaudio-2.5-tts` with configurable voice, speed, volume, sample rate, optional pronunciation maps, and markdown filtering.
- **Per-provider audio format**: each TTS provider now declares its native audio format via `audio_format()` (e.g., `stepfun` returns `pcm`, others `mp3`). `audio_artifact_for_provider()` builds artifacts with the correct MIME type for each provider.
- **Voice status spinner**: `VoiceStatusSpinner` renders rotating progress indicators during long operations (sending, waiting, synthesizing, playing) for clear feedback in voice mode.
- **Graceful Ctrl-C in voice mode**: all async await points in the voice loop are wrapped through `wait_with_voice_status()`, enabling clean interruption during any phase (send, poll, synthesize, play).
- **Daemon startup diagnostics**: background daemons now capture stdout/stderr to a log file. On startup failure, the last 64KB of the daemon log is tailed and parsed for structured JSON log entries or plain error lines, surfaced in the error message.
- **`try_wait()` on `BackgroundDaemon`**: exposes the child process for early exit detection during startup wait loops.
- **Cron job metadata in channel output**: cron-triggered agent completions now display the job name, kind (shell/agent), and job content in the IM channel message, so recipients know which scheduled job produced the output.
- **`fmt::Display` for `JobKind`**: human-readable `"shell"` / `"agent"` labels.

### Changed

- **Voice response text includes artifacts**: `VoiceConversationCursor` now tracks `seen_artifacts`, and `assistant_text_from_messages()` includes artifact descriptions in the synthesized text when present (e.g., "I created a file for you").
- **Error handling**: `main()` wrapped in `run()` for proper `log::error` on unhandled failures instead of default Rust panic output.
- **TTS config**: `default_voice` field removed; per-provider voices are configured directly under each provider section.

### Refactored

- **TTS providers modularized**: monolithic `tts.rs` split into per-provider modules: `tts/edge.rs`, `tts/google.rs`, `tts/openai.rs`, `tts/stepfun.rs`. Provider-specific config types moved to `config/tts.rs`.
- **Transcription providers modularized**: monolithic `transcription.rs` split into per-provider modules: `transcription/google.rs`, `transcription/groq.rs`, `transcription/local_whisper.rs`, `transcription/openai.rs`, `transcription/stepfun.rs`. Provider-specific config types moved to `config/transcription.rs`.

## [0.6.5] — 2026-05-12

### Added

- **Startup self-check & conversation recovery**: `AndaBot::init()` now triggers a startup self-check (5s after launch) that scans all source-bound conversations and auto-resumes any in `Submitted`/`Working` state from the last saved history. Interrupted conversations survive process restarts: the agent reconstructs system instructions, chat history, request metadata, and tool selection, then sends a recovery prompt and continues the session. Recovery is scoped to currently active IM channels.
- **`log_level` config**: new `log_level` field in `config.yaml` (default `warn`) controls structured log verbosity. `logger::init_daily_json_logger` now accepts an explicit level parameter instead of reading from env.
- **Cron agent job prompt enrichment**: cron-triggered agent jobs now receive a system runtime prompt including `_id`, `name`, and `instructions` metadata, helping the agent distinguish scheduled work from user-initiated requests.
- **Conversation child chaining**: new conversations are now linked as the `child` of the previous conversation in the chain. `latest_conversation_in_chain()` traverses the child chain (up to 256 hops, with cycle detection) to find the latest conversation for a given source.
- **`conversation_chat_history()`**: extracts and marks messages from stored conversation JSON, stripping dangling `tool_calls` without corresponding `tool_result` blocks.
- **`GetConversation` with `_id: 0`**: resolves to the latest conversation document via `latest_document_id()`.
- **`external_user_name()` helper**: formats `$external_user:<name>` participant names consistently.
- **Tests**: `startup_status_policy_resumes_only_running_states`, `request_meta_from_conversation_recovers_route_from_source_key`, `conversation_chat_history_marks_startup_runtime_messages`, `format_local_date_returns_datetime_with_timezone`.

### Changed

- **System instructions use local datetime format**: `format_local_date()` produces `"YYYY-MM-DD HH(AM/PM) ±TZ"` via chrono `clock` feature, replacing the RFC 3339 `rfc3339_datetime()` format across all system instruction rendering.
- **Conversation continuation semantics**: existing conversations in `Submitted`/`Working`/`Idle` state can now be continued with an empty prompt (the session enters wait mode). Previously all prompts required non-empty content.
- **`user_info()` parameter type**: `Principal` → `String` for broader compatibility (aligned with anda_hippocampus v0.5.2 changes).
- **`mark_special_user_messages` unified**: `mark_system_runtime_messages` and `mark_external_user_messages` merged into a single function. External user messages with existing names now preserve them via `external_user_name()`.
- **Session field renamed**: `source` → `source_key` for clarity.
- **`source_state` updated on compaction**: compaction now updates the source→conversation mapping to the new conversation id.
- **Runtime prompt wording**: `"not from the external user"` → `"not from the user"`.
- **Code extraction**: `persist_conversation_state()`, `spawn_session_runner()`, `available_tool_names()` extracted from inline logic to reusable methods for startup recovery code paths.
- **`chrono`**: `clock` feature enabled for local timezone support.

### Dependencies

- `anda_hippocampus` → 0.5.2 (user init routing, local_date_hour, prompt improvements)

## [0.6.4] — 2026-05-11


### Added

- **Codex OAuth token auto-loading**: when a model provider is configured with `api_base: "https://chatgpt.com/backend-api/codex"`, the daemon now automatically reads `~/.codex/auth.json` and injects the `access_token` as `api_key`. This enables seamless Codex backend usage without hardcoding tokens in config — just log in once and the daemon picks up the token on restart.
### Fixed

- **IME composition jitter in TUI input** ([#1](https://github.com/ldclabs/anda-bot/issues/1)): the main render loop now only redraws the terminal when observable state has actually changed, using `ChatRenderSnapshot` / `StatusRenderSnapshot` comparison plus a `needs_render` flag. Previously the terminal was redrawn on every loop iteration (~6–7 fps), causing IME composition candidate windows to flicker and shift on systems like Fedora 42. Render-on-demand triggers include: chat message changes, new streaming tokens, terminal resize, key input, paste, thinking state transitions, and daemon status changes.

### Added

- **↑/↓ cursor navigation in multi-line input**: `Up` and `Down` arrow keys now move the cursor vertically through multi-line input, tracking a preferred visual column (`input_preferred_col`) so repeated ↑/↓ stays on the same column. Built on `move_cursor_vertically()`, `input_cursor_points()`, and `input_cursor_for_visual_position()`.
- **Input scrollbar**: when input text exceeds the available area, a vertical scrollbar (`┃` thumb on `│` track) appears at the right edge. The viewport auto-scrolls to keep the cursor visible, using `InputViewport` + `input_scroll_top()`.
- **Ctrl+J as alternative newline**: for terminals that do not distinguish `Shift+Enter`, `Ctrl+J` now also inserts a newline (`input_newline_key()`).
- **Input viewport abstraction**: new `InputViewport` struct and `build_input_viewport()` encapsulate line rendering, scroll position, cursor placement, and virtual continuation lines when the cursor wraps to a new row after the last actual character.
- **7 new tests**: `input_newline_key_accepts_shift_enter_and_ctrl_j`, `move_cursor_vertically_preserves_visual_column`, `move_cursor_vertically_handles_wrapped_lines`, `input_viewport_follows_cursor_to_bottom_of_long_paste`, `input_viewport_keeps_cursor_line_visible_when_moved_up`, `input_viewport_adds_virtual_line_when_cursor_wraps_past_full_row`, `input_scroll_top_tracks_cursor_without_exceeding_content`.

### Changed

- **Keyboard shortcut help updated**: status bar now reads `"Enter send  •  Shift+Enter/Ctrl+J newline  •  ↑/↓ move lines  •  Ctrl+U clear  •  Ctrl+C quit"`. README.md, README_cn.md, and anda_bot/README.md all reflect the new shortcuts.
- **`handle_key` now receives `input_content_width`**: needed for vertical cursor movement calculations, which depend on the actual visible content width.
- **`wrapped_cursor_position` split**: new `wrapped_cursor_position_usize` internal variant returns `(u16, usize)` for scroll-aware cursor row tracking.

## [0.6.3] — 2026-05-11

### Added

- **Markdown rendering in TUI chat messages**: assistant `ContentPart::Text` messages are now rendered through a GFM-compliant markdown pipeline (`tui/markdown.rs`, ~450 lines) using the `markdown` crate. Supported elements receive distinct ratatui styles: 4 heading levels (panda white / bamboo light / bamboo green / leaf mint, all bold), **bold** (bold modifier), *emphasis* (italic), ~~strikethrough~~ (dim + crossed-out), `inline code` and code blocks (accent teal on footer background), [links](url) (underlined teal), > blockquotes (dim italic), lists (bamboo light), and tables with left/center/right alignment support plus styled header/separator/body rows. Grayscale fallback: when markdown parse fails, text is rendered as plain text instead of erroring.
- **Grapheme-aware line wrapping for styled spans**: the new `wrap_styled_body_line` function wraps styled `Line<'static>` values grapheme-by-grapheme, preserving individual span styles across line boundaries. Control characters and zero-width graphemes are filtered during wrap. Consecutive same-style spans are merged into single spans where possible.
- **Table rendering in TUI**: GFM tables are parsed from the source text, column-widths computed via Unicode display width, and cells aligned according to the source alignment hints (`:---`, `:---:`, `---:`). Separator rows are rendered between header and body. Alignment defaults to `---` (3 dashes, right-padded).
- **New tests**: `chat_message_lines_render_markdown_source_styles` (verifies heading bold + color, inline bold + inline code styles), `chat_message_lines_render_markdown_tables` (verifies aligned markdown source output for tables).
- **Background shell intermediate output streaming**: the `Session` tool hook now implements `on_background_progress`, forwarding intermediate background task output to the agent as `$system` runtime prompts (not just final completion). This lets the agent see long-running task progress in real time.

### Changed

- **Shell runtime runs in insecure mode**: `NativeRuntime::new(workspace).insecure()` allows shell commands wider system access when needed.
- **anda_engine upgraded to 0.12.4**.
- **`push_wrapped_block` renamed → `push_markdown_block`**: now delegates to `markdown::render()` instead of doing simple `text.lines()` + `wrap_visual()`. The old plain-text wrapping logic is replaced by styled span wrapping.
- **Background shell prompt label unified**: `"background shell task"` → `"background shell"` across both `on_background_end` and the new `on_background_progress` hooks.

## [0.6.2] — 2026-05-10

### Changed

- **Cron jobs run as original caller**: `CronJobOrigin` now captures the `caller` Principal at creation time via `from_meta_with_caller()`. When a cron job executes (shell or agent), it impersonates the original creator rather than the system controller. `notify_shell_result` also uses the caller for agent notification. This ensures scheduled jobs remember who created them and operate with the correct identity.
- **SessionRequestMeta**: new `SessionRequestMeta` struct (stored as session state via `ctx.base.set_state`) persists the original request metadata across the session lifetime. When an agent reconnects to an existing session, `request_meta` is updated with the current conversation ID. `CreateCronTool` reads `SessionRequestMeta` from context state to resolve the caller identity for cron job origin capture.

## [0.6.1] — 2026-05-10

### Added

- **Goal as a first-class agent-callable tool**: the `goal` tool is now directly callable by the agent (not just via `/goal` slash command). When the agent encounters a complex multi-turn request, it can autonomously start or update goal mode by calling `goal` with a concrete objective and verification criteria, then continue working normally. The session stays alive as long as a goal is active. `GoalTool` shares the session's goal state and `active_at` timestamp via `Arc`, and `SelfInstructions.md` includes explicit guidance on when the agent should (and should not) use the tool.

## [0.6.0] — 2026-05-09

### Added

- **External user support with trust boundaries**: new `allow_external_users` config field for supported channel types (Discord, Telegram, Lark, WeChat). When enabled, messages from non-allowlisted senders are tagged as `external_user: true` and wrapped with `[$external_user: channel="...", sender="..."]` prefix, allowing the agent to distinguish untrusted guests from the owner/partner. A comprehensive Trust Boundaries section in `SelfInstructions.md` governs how the agent handles external user data.
- **Cron job origin context**: new `CronJobOrigin` struct captures the full request context (user, source, reply_target, thread, workspace, conversation_id, external_user) when a cron job is created. Origin is persisted in the job record (schema v2) and round-tripped back into `RequestMeta` on each execution, so scheduled jobs "remember" which channel and conversation they came from.
- **Shell cron result notification**: when a scheduled shell job completes, the result (stdout or error) is fed back to the agent via `system_runtime_prompt("cron shell job result")`, enabling the agent to incorporate the outcome and notify the originating user in-channel.
- **Channel route recovery from RequestMeta**: `on_completion` hook now falls back to `route_from_meta()` when `route_for_conversation()` misses, reconstructing the channel route from persisted `RequestMeta` extras. New bindings are persisted for future lookups.

### Changed

- **System prompt format upgrade**: `[$system runtime message: ...]` → `[$system: kind="..."]` (structured key-value format) across compaction, goal continuation, subagent progress/final output, and background shell task notifications. New `mark_special_user_messages()` unifies backfilling for both `$system` and `$external_user` names.
- **Formation attribution for external users**: memory formation now uses `$external_user:<sender>` as counterparty instead of the caller when `external_user` is set, keeping guest memories isolated from the trusted user's profile.
- **Channel message schema v2**: `ChannelMessage` gains `external_user: Option<bool>` field, with all channel implementations updated to populate it and tests added for the new behavior.
- **CronRuntime::connect** simplified: controller Principal now derived from `Principal::management_canister()` instead of requiring an explicit `engine_id` parameter.
- **Documentation**: `allow_external_users` documented in README.md, README_cn.md, and anda_bot/README.md; config.yaml updated with commented examples; config tests assert the new field.

## [0.5.4] — 2026-05-09

### Added

- **Multi-workspace support**: `workspace_dir: PathBuf` → `workspaces: Vec<PathBuf>` in `EngineConfig`, covering workspace, sandbox, channels, and skills directories. File tools (`ReadFile`, `SearchFile`, `EditFile`, `WriteFile`) resolve paths across all configured workspaces via `with_workspaces()`.
- **$system runtime message protocol**: new `engine/system` module introduces structured runtime messages with a `[$system runtime message: <kind>]` prefix and disclaimer, allowing the model to distinguish system/operational prompts from external user intent. Wraps compaction handoffs, goal continuation prompts, subagent progress/final output, and background shell task notifications. A `mark_system_runtime_messages()` function backfills the `$system` name on persisted user-role messages that contain these prompts, ensuring correct attribution across sessions.

### Changed

- **SelfInstructions rewrite**: system prompt restructured to be more concise and persona-driven. New sections: `Participants` (explicitly naming `$self`, `$system`, and the external user), `Personality And Relationship`, and `Communication`. Memory/Growth and Working Philosophy sections simplified. Tone shifted from tutorial-style to a confident partner persona.
- **Quick dependency bumps**: `anda_cognitive_nexus` 0.7.18, `anda_engine` 0.12.2, `anda_hippocampus` 0.5.1, `hashbrown` 0.17.1, `quick-xml` 0.39.4, `tokio` 1.52.3.

## [0.5.3] — 2026-05-08

### Added

- **Session introspection API & CLI**: new `ListSessions` / `GetSession` tool calls on the engine allow agents (and external callers) to inspect active session state. CLI: `anda session list` and `anda session get <id>` with `--json` output.
- **Documentation site (docsite)**: Docusaurus-based documentation at docs.anda.bot covering quick start, memory (Hippocampus), runtime (channels, configuration), and workflows (long-horizon goals). Full i18n across 6 languages (EN, ZH, ES, FR, RU, AR).
- **SubAgentManager & SkillManager** added to base tools, enabling agents to spawn subagents and load skills without custom tool config.

### Changed

- **Workspace prompt hardened**: system prompt now labels the workspace as AUTHORITATIVE with an explicit warning not to trust workspace paths from past `user_history_conversations` — they may belong to different sessions.
- **Context continuity**: the current conversation is now included in `history_conversations`, giving the model access to the full thread (not just ancestors).
- **Dependencies**: `anda_engine` 0.12.0 → 0.12.1.

## [0.5.2] — 2026-05-07

### Changed

- **SubAgent module alignment**: imports migrated from `anda_engine::context` to `anda_engine::subagent` (the new top-level module in anda_engine v0.12).
- **Core function promotions**: `prompt_with_resources` and `text_resource_documents` moved from local helpers to `anda_core`.
- **Goal completion behavior**: instead of silently keeping the session active after goal completion, a supervisor evaluation message is now injected into the chat history.
- **Terminology**: `SessionJob` → `SessionRunner`, `task_id` → `session_id`, "Background task" → "Subagent session" throughout.
- **CLI**: `--skills-only` flag renamed to `--skills`.
- **Website rebrand**: landing page repositioned as "open-source Rust terminal agent with graph memory, subagents, and external tool integration"; all 6 locales updated; hero section redesigned.

### Added

- **Background subagent progress reporting**: new `on_background_progress` hook surfaces intermediate subagent output to the user in real-time via chat messages.
- **Side agent shell access**: `ShellTool` added to side agent's allowed tools for read-only filesystem inspection.


### Added

- **Codex OAuth token auto-loading**: when a model provider is configured with `api_base: "https://chatgpt.com/backend-api/codex"`, the daemon now automatically reads `~/.codex/auth.json` and injects the `access_token` as `api_key`. This enables seamless Codex backend usage without hardcoding tokens in config — just log in once and the daemon picks up the token on restart.
### Fixed

- **recall_memory discipline**: tool description updated to explicitly discourage calls for facts already present in the active conversation.

### Dependencies

- `anda_core`, `anda_engine`, `anda_engine_server`, `anda_web3_client`: 0.11 → 0.12
- `anda_hippocampus`: 0.4 → 0.5

## [0.5.1] — 2026-05-07

### Changed

- **Conversation state consolidation**: `source_conversation` and `tools_usage` state moved from `AndaBot` into `ConversationsTool`, reducing surface area in agent.rs and centralizing serialization logic.
- **Async non-blocking send**: synchronous `send` replaced with oneshot-channel `start_send` / `finish_pending_send` to decouple the UI event loop from network I/O.
- Added `awaiting_response` field to track the gap between request dispatch and response arrival.

## [0.5.0] — 2026-05-07

Initial tracked release.
