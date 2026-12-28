# Changelog

All notable changes to this project are documented in this file. The project follows
[Semantic Versioning](https://semver.org/); before 1.0, minor versions may contain breaking changes.

## [Unreleased]

## [0.5.1] - release date pending

### Fixed

- A new memory is no longer lost when the model's answer about it cannot be used. When the model answered how a new
  memory relates to the stored ones with a word Memquira does not know (Gemini sometimes says "Replace"), or with broken
  JSON, a bad id or a confidence out of range, the new memory was dropped although the request succeeded. It is now
  stored as a new memory and no stored memory changes. The same applies to Archive and Summarize,
  which nothing implements. A provider failure still fails the request.
- With the default settings, an Update or Delete can only change a memory that was offered to the model. Before, a wrong
  id could overwrite or delete another memory of the same user, or fail the whole request.
- With the default settings, an Update no longer overwrites a memory with a part of its own text. Both are kept.
- A new memory is no longer dropped because the model calls it redundant ("NoOp"). That now counts only when a memory the
  model was shown makes the same statement; a doubt, a plan, a qualification or another wording is stored. Repeats are
  still recognised as before, without asking the model.
- With the default settings, a Delete chosen by the model is carried out only when the user's own message asks to forget
  something ("Please forget ...") and the new text says nothing more. Otherwise both memories are kept. The delete
  endpoint is unchanged. The request is recognised in English only.

### Changed

- The classification request names and explains the allowed answers (Add, Update, Delete, NoOp).
  "Replace" is read as Update; no other word is interpreted.
- `summary.discarded.invalid_classification` stays in the response and is always 0. The metric
  `memcore_ingest_candidates_rejected_total` is gone; these cases are counted in
  `memcore_ingest_related_decision_downgraded_total` by reason.

### Known limits

- This closes the losses described above, not every possible one. A repeat is still dropped as a duplicate by its wording
  or its embedding, and that check can be wrong. With the opt-in value guard off, it does not compare dates and numbers.
- More near-duplicates can be stored than before. Deleting one of them does not delete the other.
- An Update the model chooses can still be wrong, for example when it takes a doubt for a change. The default lookup
  rarely shows the model a stored memory; the opt-in matchers do so more often and keep the old memory as history.
- Memquira still does not reliably notice by itself that a new message contradicts a stored memory. Both usually stay
  current. Use explicit correction to replace one.

## [0.5.0] - 2026-12-26

Correcting is explicit: a person, an application or an assistant names the memory and gives the new text. Memquira
does **not** reliably notice by itself that a new message contradicts a stored memory. With the default settings both
statements usually stay current. That is unchanged in this release and remains an open problem.

### Added

- Correct one memory: `POST /api/v1/users/{user_id}/memories/{memory_id}/correct` replaces a chosen memory with the text
  sent, without a language model. The old memory stays as history. A repeated request changes nothing, and
  `409 MEMORY_ALREADY_REPLACED` names the current version when another change came first. No migration.
- Python client 0.3.0 (`memquira`): `correct()`.
- `memquira-mcp` 0.3.0: `correct_memory`. It needs the Python client 0.3. The guidance no longer recommends deleting and
  remembering again.
- Episode search and candidates return `corrections` on a message whose extracted memory is no longer current.

### Changed

- `/memories/context` marks an outdated statement in an original message and names its replacement, and leaves out a
  short message that says nothing else. Until now the old value came back unmarked.

### Fixed

- The entity detail endpoint marks each relation as `active` or not, as it does each memory. A relation stated by a
  replaced memory looked current.
- An update decided from an earlier read of a memory no longer makes it current again when another request superseded it
  meanwhile; the request fails with `409 CONFLICT` and can be retried.

## [0.4.1] - 2026-12-24

### Fixed

- A cancellation, a confirmation or a change of certainty is no longer dropped as a duplicate of the nearly identical
  statement it answers ("is moving" / "is no longer moving" / "might move"). Exact repeats, common rewordings and a
  message delivered again are still stored once. Both statements are kept and both stay current: this release does not
  decide which one holds. The rules are English. Opposites said with different words ("passed" / "failed") can still be
  merged, and some near-identical wishes ("wants to stay" / "hopes to stay") are now kept as two memories.
- A memory's `source` in the user export is the role of the messages it was extracted from. Until now every extracted
  memory was `user_message`, also when only the assistant had said it. New memories can be `assistant_message`, or
  `system` when a request mixes roles and nothing shows whose words a memory is. When the user later says the same words,
  the source becomes `user_message`. Memories stored earlier keep their value. Check code that reads only `user_message`
  facts from an export; see `docs/upgrading.md`.

## [0.4.0] - 2026-12-22

### Changed

- `GET /api/v1/users/{user_id}/memories` lists **current** memories only. Superseded and invalidated memories used to
  be listed without any mark; `include_history=true` lists them, each with a `lifecycle` object (`status`,
  `superseded_at`, `superseded_by`, `invalid_at`). `include_deleted=true` marks deleted memories the same way
  (`status: "deleted"`, `deleted_at`), and lists superseded ones only together with `include_history`. Every listed memory also has `recorded_at` and `updated_at`. Pages and cursors
  count the listed memories only.
- Search and both context endpoints return current memories only in every configuration. Until now they left
  superseded memories out only while `MEMQUIRA_RELATED_FACT_MATCHER=semantic` / `semantic_v23` or
  `MEMQUIRA_CONSOLIDATION_MODE=llm_v2` was on, so turning the setting off showed them as current again.
  `include_history` works in every configuration too.
- Python client 0.2.0 (`memquira`): `include_history` for `list_memories` and `iter_memories`, and `lifecycle`,
  `recorded_at` and `updated_at` on listed memories.
- `memquira-mcp` 0.2.0: `list_memories` lists current memories and takes `include_history` to list superseded ones too,
  marked with their `status`. The guidance for forgetting now covers earlier versions. `delete_memory` is unchanged: one
  call deletes exactly one memory. Needs the Python client 0.2.0.

### Fixed

- A statement that had been superseded could never become current again: after "lives in Lisbon", "lives in Berlin",
  a new "lives in Lisbon" was discarded as a duplicate of the superseded one, and the memory kept saying Berlin. It is
  now stored as a new memory and the earlier ones stay as history. An old message delivered again (same `message_id`
  and `session_id`, episodes on) is recognised and does not undo the correction; see "Opt-in memory update settings" in
  `docs/configuration.md` for the limits. This applies to the default consolidation mode; `llm_v2` is unchanged.
- Deleting a memory whose statement had been superseded and made again also withholds the messages of the earlier,
  identical statements from context and episode search.
- Superseded memories no longer use up search limits, duplicate checks or the related-memory lookup: with many
  superseded versions near a query, current memories could be missing from the results, and a correction could miss
  its target.

### Security

- `serde_json` 1.0.157 (RUSTSEC-2026-0650, -0649, -0659). RUSTSEC-2026-0650 affects every earlier release: one crafted
  JSON request could overflow the stack and stop the server. With authentication on, it takes a valid API key;
  with authentication off, anyone who can reach the server can send it. Such a request is now refused with `422`.
  Upgrade if you run 0.3.3 or earlier.
- `aws-smithy-json` 0.62.7 (RUSTSEC-2026-0661: deeply nested JSON could overflow the stack). Only builds with the
  optional `bedrock-rerank` feature contain it; default builds and the Docker image do not. That feature now needs
  Rust 1.91.1 or newer; every other build still needs 1.89.

## [0.3.3] - 2026-12-04

### Fixed

- `POST /api/v1/memories/context` (and the MCP `get_context` tool) prefixed every line without a timestamp with
  `None: `, and every message without a speaker name with an empty `: ` label (`None: : I'm planning a trip…`). Lines
  now read `"<timestamp>: <text>"`, or just the text when there is no timestamp; a message without a speaker is its
  content. Items' `timestamp` is an empty string when there is none (was `"None"`). Packing and the token budget rules
  are unchanged; token counts are slightly lower.

## [0.3.2] - 2026-11-27

### Added

- `memquira-mcp` (preview, `integrations/mcp-python`): an MCP server over stdio that gives Claude Code, Cursor and
  other MCP clients five memory tools (remember, search, get context, list, delete one memory) on the Python client.
  One identity per process from `MEMQUIRA_*` settings; strict tool schemas that refuse identity arguments; https
  required except to localhost; works with self-hosted servers and with the hosted developer preview's developer
  tokens. Not on PyPI yet.
- `memquira-mcp` with OpenAI Codex (CLI and IDE extension): a `config.toml` example that forwards credentials with
  `env_vars`, an `AGENTS.md` snippet, and an opt-in acceptance test that drives Codex's own MCP client across
  sessions without a model call. The server instructions now open with a self-contained summary of the usage rules.
  Interactive use in Codex is not yet verified.

### Fixed

- Deleting one memory no longer lets its information come back through the message it was extracted from. With
  episodes on, `DELETE /api/v1/users/{user_id}/memories/{memory_id}` removed the fact and its vector, but the source
  message stayed searchable as an episode, so `POST /api/v1/memories/context` (and episode search and candidates)
  still returned the deleted text. Episode retrieval now withholds every message a deleted memory of the same user
  cites in `source_message_ids`. A message that restates a stored memory without storing anything new (a duplicate or
  no-op) is now recorded as a further source of it, and a structured fact the model did not attribute, from a request
  of one message with a client id, cites that message. Episodes are not erased: export, retention and user erasure
  are unchanged, and other memories from the same message stay searchable. No schema change.
- Exporting with `include_deleted=true` and importing the export no longer brings deleted memories back. The export
  did not mark deleted facts, and the import stored and indexed every fact as active, so a deleted memory and the
  source messages its deletion withholds came back. Exports now mark each deleted fact with `deleted_at` and list the
  exported messages a deleted memory cites in `withheld_message_ids`. An import stores a marked fact deleted, with its
  source message ids, and never indexes it; it also treats as deleted a fact the export carries a delete event for
  (older exports) and, with `mode=replace`, a fact the user already holds deleted. A withheld message is restored only
  alongside a deleted memory that cites it and is skipped otherwise, so an export without deleted memories does not
  restore their messages. The import summary gains `imported_deleted_facts`; a dry run reports the same counts.
  Existing exports import as before. No schema change.
- A message that asks to forget a memory, when classification deletes that memory, is now recorded as a source of it,
  so the message (which usually repeats what was deleted) is withheld with it.

## [0.3.1] - 2026-11-23

### Added

- `MEMQUIRA_PROVIDER_OPERATION_HEADER_ENABLED` (off by default) with `MEMQUIRA_PROVIDER_OPERATION_HEADER_HOSTS`:
  forwards a request's `X-Memquira-Operation` token on every OpenAI-compatible provider call made while serving it,
  retries included, so a trusted provider-side proxy can charge each call to the caller's operation. Only providers
  on the listed hosts receive it, and such clients follow no redirects; invalid tokens are refused with 400; calls
  outside a request carry none.
- `memcore_ingest_candidates_rejected_total{reason="invalid_classification"}`: candidates rejected because the
  model's classification was invalid (also reported in the write summary).

### Fixed

- Fact classification accepted the operation names `Add`, `add` and `NoOp` but discarded the candidate when a model
  wrote them in capitals (`ADD`, `UPDATE`, `NOOP`): the label was read as `a_d_d`. Operation labels are now matched
  case-insensitively, ignoring surrounding whitespace and the separators space, `_` and `-`. An unrecognized label
  is still rejected, counted as `invalid_classification` in the write summary and now logged by name (only when it
  looks like a label; other model text is withheld).
- With `MEMQUIRA_DEDUP_VALUE_GUARD=on`, a rescheduled date that exists only in the event-time expression (no message
  or session time to settle it) was treated as a duplicate or a classifier NoOp and lost. The expression now counts
  as part of the sentence, and under `MEMQUIRA_RELATED_FACT_MATCHER=semantic_v23` a classifier NoOp is not honoured
  when the candidate differs from every offered fact only in its event time or expression (which the classifier does
  not see).

### Security

- `url` 2.5.9 (RUSTSEC-2026-0592: stack overflow in `Url::origin()` on nested `blob:` URLs). Lockfile only.

## [0.3.0] - 2026-11-20

### Changed

- **Renamed from Memcore to Memquira.** Configuration variables use the `MEMQUIRA_` prefix, the Cargo packages
  are `memquira-*`, and the binaries are `memquira-api` and `memquira-maintenance`. The OpenAPI document is now
  `openapi/memquira.openapi.json` (title `Memquira API`), and `/health` reports `"service": "memquira"`.
  - Every old `MEMCORE_*` variable still works as a deprecated alias and logs a warning. If an old and a new name
    are set to different values, startup fails.
  - The Docker image keeps `memcore-api` and `memcore-maintenance` as symlinks.
  - The Compose service is now `memquira`: recreate the stack with `--remove-orphans`.
  - Metric names, storage defaults, Compose project and volume names, API keys and export formats are unchanged.
  - See [docs/upgrading.md](docs/upgrading.md).

### Added

- Python client in `clients/python` (package `memquira`, sync and async, typed results and errors,
  safe automatic retries, a per-user view for agent integrations). Install it with
  `pip install ./clients/python`; it is not published to PyPI yet.

## [0.2.0] - 2026-11-18

### Added

- Opt-in memory update settings, all off by default: `MEMCORE_UNKNOWN_MEMORY_TYPE`, `MEMCORE_EVENT_UPDATE_POLICY`,
  `MEMCORE_RELATED_FACT_SIMILARITY_FLOOR` and `MEMCORE_DEDUP_VALUE_GUARD` (value-aware near-duplicate detection,
  metric `memcore_dedup_value_guard_total`). Together with the existing opt-in matcher, prompt, rewrite, importance
  and classification-skip settings they form one evaluated configuration; see
  [Opt-in memory update settings](docs/configuration.md#opt-in-memory-update-settings) for its limitations.
- `MEMCORE_CLASSIFICATION_SKIP_WHEN_NO_RELATED` is now documented in the configuration reference.

### Fixed

- With the semantic related-fact matchers, an Update or Delete whose target stopped being active while the model was
  deciding no longer supersedes it a second time; the candidate is handled as an Add.
- With `MEMCORE_TEMPORAL_REWRITE=preserving`, a calendar expression that the date prefix restates is removed, and a
  date after an article ("is on the 16th of June") is kept as the sentence's value.
- Structured extraction accepts a reply whose only defect is a trailing comma before a closing bracket, instead of
  rejecting the whole window. Commas inside strings are never changed.

### Security

- Updated quinn-udp to 0.5.16 (RUSTSEC-2026-0538). It is reachable only through an optional HTTP/3 dependency
  that no feature enables.
- RUSTSEC-2026-0459 (bundled SQLite in libsqlite3-sys 0.30.1) and RUSTSEC-2026-0543 (chrono unmaintained) are
  accepted risks under the supported deployment trust model, not patched vulnerabilities. Each is excepted by its
  advisory id only; rationale, residual exposure and removal conditions are in
  [docs/security.md](docs/security.md#advisory-exceptions) (tracking issues #2 and #3).

## [0.1.0] - 2026-11-06

Initial open-source release.

- Memory ingestion from chat messages with LLM-based fact extraction and add / update / delete / no-op decisions.
- Hybrid retrieval (vector and keyword), optional full-text with Reciprocal Rank Fusion.
- Prompt context assembly within a token budget.
- Per-user listing, deletion, erasure, export and import.
- Organization-scoped, hashed API keys with scopes; per-user isolation.
- SQLite and PostgreSQL storage, Qdrant vectors, checksummed migrations.
- OpenAI-compatible providers with retries, circuit breaker, concurrency limits and guardrails.
- Rate limiting, admission control, quotas, health probes, Prometheus metrics, OpenAPI and Swagger UI.
- Docker image and Compose stacks for local development and self-hosting.

Licensed under the Apache License, Version 2.0. The repository commits published before this release
(`a117259` to `ab149c7`) were made available under AGPL-3.0-or-later; copies obtained under those terms keep them.
