# Oko search MCP: improvement options

Branch `feat/serve` at `2cd82f8`, 2026-11-20. Each finding was checked against the
code by Fable agents. One agent also built the branch and probed a live
`oko mcp --port` server with curl. Nothing in the repo was changed.

## Fix first: real bugs with small fixes

### 1. A several-question search picks what to show using only the first question's words

- **Verdict:** confirmed. It explains two symptoms seen first-hand.
- **Where:** `src/mcp.rs:564-571` sets `question` to `questions[0]`. `src/mcp.rs:637-641` passes it to `build_packet_for_questions`. `Asked::new(question)` at `src/context.rs:1682` then drives `focus_line` (`context.rs:1056`) and `section_focus` (`context.rs:1091`) for every result.
- **Effect:** for results answering Q2 and later, no line matches Q1's words. `focus_line` ties at 0 and picks the first declaration in the chunk (`context.rs:1073-1079`).
  - Seen: a 2-line constant `CUT_NOTE` (`mcp.rs:2097-2098`) shown as a complete definition, where the ranked chunk was `cut_notes` (`mcp.rs:2097-2129`).
  - Seen: a window starting at the signature of `rank_code_with_stats` (`src/main.rs:369-428`), which misses the fallback code.
- **Also first-question-only:** runners-up and the name-match list (`mcp.rs:1601-1609`). The related-name ordering and `attach_navigation` get the same question (`context.rs:1881, 1907`).
- **Fix:** build `Asked` for each result from the question it answers (its `Q` tag). At minimum, pass the joined questions in a batch.

### 2. `--port`: one failed connection accept stops the shared server for every session

- **Verdict:** confirmed (found by the verifier).
- **Where:** `listener.accept().await?` at `src/mcp.rs:2567` returns any error (EMFILE, ECONNABORTED) out of `serve_http`.
- **Why it's plausible:** each session holds a long-lived SSE connection, and each warm workspace holds a file watcher. Running out of file handles is realistic.
- **Fix:** log the error and `continue`.

### 3. `--port`: any local process can read any file the user can read

- **Verdict:** confirmed. Low severity from a browser, medium from local processes.
- **Where:**
  - rmcp's `StreamableHttpServerConfig::default()` has `allowed_origins: vec![]` (rmcp 3.4.0 `tower.rs:195`), which disables Origin checks (`tower.rs:936`).
  - With no fixed root, `OkoServer::workspace` accepts any absolute directory (`mcp.rs:436-448`).
  - `repository()` falls back to the directory itself when there is no `.git` (`mcp.rs:316-322`).
- **Live test:** `initialize` with `Origin: https://evil.example` returned 200. That session searched a non-git scratch folder and got `creds.txt` back verbatim ("whole file").
- **From a browser:** blocked in practice.
  - POST requires `Content-Type: application/json` (`tower.rs:1741`), which forces a CORS preflight.
  - Only POST/GET/DELETE are routed (`tower.rs:1553-1557`), and no CORS headers are sent.
  - The loopback Host allowlist stops DNS rebinding.
- **From local processes:** any local user, or a sandboxed agent with loopback access, can read every text file the server's user can read, and spend the TypeSafe key.
- **Fix:**
  - `enforce_origin_validation()` on the server config.
  - A bearer token that `oko setup --port` writes into the `headers` it already sets.
  - Optionally, refuse directories outside a git repository.

## Next: quality and robustness

### 4. Long functions are cut short unless they are the top result

- **Verdict:** partial. The symptom is real, the mechanism differs from the first guess, and the docs disagree with the code.
- **Where:** `long_definition` requires `primary || exact_name` (`src/context.rs:1759`). Every other result over 256 lines gets the plain 60-line `excerpt()` (`context.rs:1830`, `EXCERPT_LINES`).
- **Docs mismatch:** `docs/mcp.md:343-346` says every longer complete definition is abridged with its ranked evidence.
- **Example:** asked alone, the question "where Jev timeout falls back to keyword order" still shows `src/main.rs:395-454` and `531-590`. It misses `stats.lexical_fallback = Some(reason)` at `main.rs:475`, which shares no word with the question.
- **Fix:** drop the `primary ||` condition. `abridged_excerpt` already keeps the ranked chunk's window (`context.rs:990-997`), and the `compact` fallback exists (`context.rs:1789`).

### 5. Unrelated supporting code gets attached

- **Verdict:** confirmed. It cost about 30 lines of noise in most answers during this session.
- **Where:** `src/context.rs:1878-2023`, the lexical "Possible definition referenced from" path.
  - The question only sorts names by word overlap (`context.rs:1907-1909`).
  - The loop then takes the first `RELATED_LIMIT` = 2 that resolve (`context.rs:1985, 2020`), even with zero overlap.
  - Each is cut to `RELATED_LINES` = 32 (`context.rs:1993`).
- **Examples:** `parse_config` attached to "which files change when adding a new language parser"; `stemmer` and `build_packet_limited` attached to an unrelated prompt.
- **Fix:** stop at the first name with zero overlap with the question's stems. A softer option is to show those as a signature only.

### 6. `--port`: sessions expire after 5 idle minutes, but memory lasts 10

- **Verdict:** confirmed. The impact is smaller than first claimed.
- **Where:** `serve_http` uses `LocalSessionManager::default()` (`mcp.rs:2558`). rmcp's `SessionConfig::default()` has `keep_alive: Some(300s)` (`session/local.rs:1263`), re-armed only by worker events (`local.rs:1107-1126`).
- **What doesn't keep a session alive:** an open GET SSE stream, or the 15 s `sse_keep_alive` pings. Live test: a session holding an open GET for 325 s got `404 Session not found`; a session that received a request at 200 s survived.
- **Recovery:** Claude Code treats any 404 as expiry and re-initializes. Whether it retries the failed call is unverified.
- **What is lost:** `Memory` forgets everything after `SEEN_IDLE` = 600 s anyway (`mcp.rs:189, 222`). The real loss is the "already shown" memory for pauses of 5–10 minutes, plus a reconnect, possibly inside the prompt hook's 15 s timeout.
- **Fix:** `SessionConfig { keep_alive: Some(SEEN_IDLE + margin), ..Default::default() }`.

### 7. `--port`: the project's own `.env` key is never used

- **Verdict:** confirmed.
- **Where:** `credentials: root.unwrap_or(cwd)` (`mcp.rs:2468`). Both search paths call `api_key(&self.credentials)` (`mcp.rs:574, 759`).
- **Misleading message:** `oko mcp --help` states this (`mcp.rs:22`). But `oko setup --port` still runs `auth::setup(&options.root)` (`setup.rs:1608`), which can print "Using the project's .env key" (`auth.rs:106`) for a key the shared server won't read. README and `docs/` don't mention `--port`.
- **Fix:** under `--port`, skip the project `.env` branch, or print which sources the shared server reads.

### 8. `--port`: `oko upgrade` leaves the old server running and says nothing

- **Verdict:** confirmed (found by the verifier).
- **Where:** `refresh_projects` reruns setup with `--quiet` (`src/update.rs:417-420`), which returns before the restart message (`setup.rs:1627-1637`). `finish` only says "start new agent sessions" (`update.rs:442`).
- **Related problem:** the shared, user-scope connection is recorded once per project root (`setup.rs:256-291`).
  - Two projects set up with different ports leave two entries; the last one replayed by upgrade wins.
  - If a recorded folder is deleted, its entry is forgotten (`update.rs:391-392`), and the user-level hooks are never refreshed again.
- **Fix:** print the restart line in `update.rs` when any project uses a port. Record the shared setup under one fixed key, such as the Claude config directory.
- **Lesser:** the 4-slot `gate` is shared across all sessions (`mcp.rs:2555`). Busy sessions can delay another session's prompt hook past its 15 s timeout.

## Smaller or less certain

### 9. "Add a new X / support Y" questions only half-covered

- **Verdict:** partly exists. The gap is the trigger.
- **What exists:**
  - Listings attach on wording only for "who calls X", "definition and callers" and "tests for X" (`src/mcp.rs:1297-1304`).
  - The automatic "used by N files" line needs a minimum file count (`src/usages.rs:955`), so a file-local enum gets nothing.
- **What `mode: usages` on `Language` gives:**
  - Finds the `Language::of` call sites (`navigation.rs:220, 241`), `grammar` (`navigation.rs:203`) and the `Definitions.visit` match arms (`navigation.rs:347-352`).
  - Matches by bare name, so it merges the unrelated `Language` enum in `src/context.rs:171` (about 20 noise rows).
  - Cannot find the parallel extension lists: `src/search.rs:203`, `src/floor.rs:454`, `src/preview.rs:769-786`, `src/investigate.rs:56-69`, `src/context.rs:179-182`, `Cargo.toml:36-43`.
- **Fix:**
  - Scope usages to the definition's own file.
  - For add/support wording with an enum as the top name match, attach `oko::usages::listing` (`src/usages.rs:694`) in the block at `src/mcp.rs:1312`. That is about 20 lines plus a test.
  - Whether `DefinitionKind` has an enum variant is unchecked.

### 10. The prompt hook runs on subagent hand-backs

- **Verdict:** observed twice in this session, not traced in code.
- **Effect:** when a subagent's report arrived as a turn, the hook searched it. It added noise, such as the JavaScript constant `question` (`scripts/benchmark-investigation.mjs:11`) shown as an "exact name match" for the word "excerpt".
- **Fix:** skip prompts that start with the hand-back framing ("Another Claude session sent a message", "[Subagent hand-back]").

## Probably not worth it

- **Choosing which of two near-identical functions the task means.** `ContextPacket::copies_note` (`src/context.rs:1418-1482`, threshold 0.9 at `:42`) already names the duplicates.
  - The astro-forwarded-empty failures are mostly edits that changed both copies on purpose, and they happen without Oko too (`docs/benchmark-results.md:431-440, 555-558, 607-610`).
  - The task prompt names no file. Reordering won't stop an agent that edits both copies.
  - If wanted anyway: add resolved caller counts to the note (about 40 lines, `NavigationIndex` plumbing).
- **A smarter order when Jev is unavailable.** The fallback path already gets name pins (`floor.rs:834`), source-slot reservation and test demotion (`search.rs:1281-1321`).
  - Only connected files are missing: `further.connected` is computed at `main.rs:415` and dropped at `main.rs:477`.
  - Nothing measures how often the fallback runs. Check the metrics before building anything.
- **Refuted: tiny constants rank too high.** `MIN_SECTION_LINES` = 20 (`src/search.rs:343`) already merges small sections. The order in the example was Jev's own scoring (0.89 vs 0.84). The 2-line display came from bug 1.

## Not checked

- Claude Code's behaviour when `${PWD}` is unset, and whether its GET-stream reconnects reset the idle timer.
- How Jev orders the two Astro copies; the published `sessions.json` transcripts.
- How the resolved related path (`attach_navigation`, `context.rs:2030`) uses the question beyond sorting.
- Why Jev rated `packet_result` (`mcp.rs:2005-2096`, the 16,000-byte loop) at 0.47 for "where the response is trimmed to fit the 16000 byte cap". It is probably the preview sent; that was not inspected.

## Suggested order

Fix 1–3 first. They are small, and 1 lowers answer quality on every several-question call. Then 4–8, then 9–10.
