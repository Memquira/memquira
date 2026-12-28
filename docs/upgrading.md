# Upgrading

## From 0.5.0: no memory lost to an unusable model answer

Replace the binary or the image. There is no migration and no new setting.

- **More is kept.** When the model's answer about a new memory cannot be used, the memory is now stored instead of
  dropped. With the default settings the model can only change a memory it was shown, and cannot shorten one to a part
  of its own text. A "NoOp" drops a memory only when a stored one says the same, and a "Delete" needs the user's own
  request to forget. A user can have a few more memories than before, some of them nearly the same; deleting one of
  them does not delete the other.
- **One metric is gone.** `memcore_ingest_candidates_rejected_total` no longer exists, so an alert on it stays silent.
  Use `memcore_ingest_related_decision_downgraded_total`, with the reasons `invalid_classification`,
  `unsupported_operation`, `target_not_offered`, `would_shorten_target`, `noop_not_redundant` and
  `delete_not_requested`: there the new memory was stored, not lost.
  `discarded.invalid_classification` stays in the response and is always 0.
- The reason `noop_new_value` (opt-in value guard) is gone; `noop_not_redundant` covers it.
- Memories lost before the upgrade do not come back by themselves.

**Going back to 0.5.0** works on the same database and needs no restore.

## From 0.4.1: correcting a memory

Replace the binary or the image. There is no migration and no new setting.

- **New endpoint.** `POST /api/v1/users/{user_id}/memories/{memory_id}/correct` replaces one memory with the text you
  send ([api-reference.md](api-reference.md)). It is explicit: nothing is corrected unless a request names the memory.
  Automatic updates from conversation work as before, with the same limits
  ([configuration.md](configuration.md)).
- **Context marks outdated statements.** `/memories/context` used to repeat an original message unchanged after a memory
  from it was superseded. It now adds `[Outdated: … Corrected to: …]` to that line, or leaves out a short message that
  says nothing else. Code that compares context text exactly may need a change.
- **Upgrade the server first, then the clients.** The Python client 0.3.0 and `memquira-mcp` 0.3.0 work with older
  servers, except for correcting: there `correct()` raises `NotFoundError`, and nothing is changed. Every earlier client works with
  this server.

**Going back to 0.4.1** works on the same database and needs no restore. Corrections stay: the new text is current and
the old one is history. 0.4.1 cannot make new ones, and its context repeats original messages without the note.

## From 0.4.0: the source of a memory

Replace the binary or the image. There is no migration and no new setting.

- **`source` in the user export** is now the role of the messages a memory was extracted from. Until 0.4.0 every
  extracted memory was `user_message`.

  | Value | Meaning for an extracted memory |
  |---|---|
  | `user_message` | at least one of its messages is the user's |
  | `assistant_message` | only the assistant said it |
  | `system` | it comes from a system message, or the request mixes roles and nothing shows whose words it is |

  If your code keeps only `user_message` facts of an export, it now leaves out what only the assistant said. Memories
  stored before the upgrade keep `user_message`, so an old value does not prove that the user said it. When the user
  later says the same words, the source becomes `user_message`. `source` has no effect on search, context or ranking.
- **Cancellations and confirmations are kept.** "Is no longer moving" is stored next to "is moving", and both are
  current, so a user can have more current memories than before.

**Going back to 0.4.0** works on the same database and needs no restore. Memories written by 0.4.1 stay as they are; new
ones are `user_message` again.

## From 0.3.3: current memories by default

No database migration, no configuration change and no re-indexing. What changes is which memories a read returns:

- `GET /api/v1/users/{user_id}/memories` lists current memories only. A client that counts stored memories or
  shows history must pass `include_history=true`. A client that checks that nothing of a user is left after an erasure
  should read the complete export instead (see `docs/api-reference.md`). 0.3.3 ignores the parameter and lists
  everything, so such a client can be changed before the server is upgraded, and should be.
- Search and context leave superseded and invalidated memories out in every configuration, not only while the setting
  that superseded them is on.

If nothing was ever superseded or invalidated in your store (the default settings never do it, an import can), every
read returns the same memories as before.

A memory with any `invalid_at`, a future one included (only an import can set that), counts as not current.

**Clients.** Every released version of the Python client and of `memquira-mcp` keeps working. Listing history needs the
Python client 0.2.0 and `memquira-mcp` 0.2.0; before them, those lists show current memories only.

**Turning settings off again** is safe: superseded memories stay out of current reads whatever the configuration.

**Going back to a 0.3.3 binary** also works on the same database, but 0.3.3 has the old rules. With the default
settings it returns superseded memories as current, in search, in context and in the list. If you had
`MEMQUIRA_RELATED_FACT_MATCHER=semantic_v23` on, keep it on while you run 0.3.3: search and context then leave
superseded memories out, and only the list shows them. A statement that was superseded and made again is stored as
several rows; 0.3.3 reads them without error.

## From 0.2.x: the Memcore → Memquira rename

Releases up to 0.2.x used the engine's earlier name, Memcore, in package names, binaries and configuration. This
release uses **Memquira** throughout.

Your data needs no migration:
- Nothing in the database schema, the stored vectors or the API routes changes.
- Existing configuration keeps working: every old `MEMCORE_*` setting is still accepted as an alias.

### What changed

| Before (0.2.x) | Now | Old name still works? |
|---|---|---|
| `MEMCORE_*` environment variables | `MEMQUIRA_*` | Yes, as a deprecated alias (see below) |
| `memcore-api`, `memcore-maintenance` binaries | `memquira-api`, `memquira-maintenance` | In the Docker image, as symlinks to the new binaries |
| Cargo packages `memcore-*` (`crates/memcore-*`) | `memquira-*` (`crates/memquira-*`) | No. Update `cargo -p` arguments and paths |
| `X-Memcore-Test-Source` request header | `X-Memquira-Test-Source` | Yes |
| Compose service `memcore` | `memquira` | No. See "Docker Compose" below |
| `openapi/memcore.openapi.json`, title `memcore API` | `openapi/memquira.openapi.json`, title `Memquira API` | No. The served `GET /openapi.json` is unchanged |
| `"service": "memcore"` in `/health` and in the startup log | `"service": "memquira"` | No |
| `MEMCORE_BUILD_*` build-time variables | `MEMQUIRA_BUILD_*` | Yes |
| Image user `memcore`; notices in `/usr/share/doc/memcore` | User `memquira` (same uid/gid 10001); `/usr/share/doc/memquira` | Ownership of existing volumes is unchanged |
| `examples/python/memcore_client.py`, `examples/node/memcore-client.js` | `memquira_client.py`, `memquira-client.js` | No |

### What stays the same on purpose

These names identify stored data, existing dashboards or credentials. Changing them would break existing
installations, so they keep their current values:

- **Prometheus metric names** (`memcore_*`). Dashboards and alerts keep working.
- **Storage defaults:**
  - the Qdrant collections `memcore_vectors` and `memcore_vectors_episodes`;
  - the SQLite file `./data/memcore.db`;
  - the PostgreSQL role and database `memcore` in the Compose files;
  - the backup file prefix `memcore-sqlite-`.

  Set them explicitly if you want different names for a new installation.
- **Compose project names** (`memcore-reference`, `memcore-local-starter`). Docker derives volume names from them.
- **The default development keys** (`memcore_dev_key`, `memcore_local_starter_key`). Set your own with
  `MEMQUIRA_DEV_API_KEY` in any shared environment.
- **The API key format** (`mc_live_…`). Existing keys keep working, as long as the pepper keeps its value. When
  you rename `MEMCORE_API_KEY_PEPPER` to `MEMQUIRA_API_KEY_PEPPER`, copy the value exactly. With a different
  value, every stored key stops verifying. If the old name is still set too, startup refuses to start instead.
- **Export document versions** (`memcore.user_export.v1`–`v3`). Old exports import as before.
- **Database migrations.** The migration files are byte-identical to 0.2.x, so their recorded checksums still
  match and an existing database starts without a migration step.

### Configuration aliases

Each `MEMQUIRA_X` setting also accepts its old name `MEMCORE_X`:

- **Only the old name set:** it is used, and startup logs `MEMCORE_X is deprecated; rename it to MEMQUIRA_X`.
  `memquira-maintenance` prints the same warning to stderr.
- **Both set to the same value:** accepted, with the same warning.
- **Both set to different values:** startup fails with a configuration error that names both variables. The error
  never prints the values.

Rename at your own pace. On Linux or macOS, this rewrites an environment file:

```bash
sed -i.bak 's/^MEMCORE_/MEMQUIRA_/' .env
```

The aliases will be removed only in a later release. The changelog will announce the removal at least one minor
release ahead.

### Docker Compose

1. Update your checkout. Keep your `.env` file: Compose also reads the old variable names
   (`MEMCORE_HOST_PORT`, `MEMCORE_IMAGE`, `MEMCORE_DEV_API_KEY` and the others) when the new ones are unset.
2. Recreate the stack, removing the container that still uses the old service name:

   ```bash
   docker compose -f docker/docker-compose.prod.yml up -d --remove-orphans
   ```

   Without `--remove-orphans`, the old `memcore` container keeps running and holds the API port.
3. Volumes are untouched. Check with `docker volume ls` before and after: the same volumes are mounted.
4. Commands that ran the old binaries inside the container keep working, for example
   `docker compose exec memquira memcore-maintenance …`. Prefer the new names in new scripts.

### Building from source

```bash
cargo build --release -p memquira-api        # was -p memcore-api
cargo run -p memquira-api --bin memquira-maintenance   # prints the subcommands
```

Test helpers read `MEMQUIRA_TEST_POSTGRES_URL` and `MEMQUIRA_TEST_QDRANT_URL`. The old `MEMCORE_TEST_*` names still
work.

### Rolling back

The rename changes no stored data and adds no migration, so a 0.2.x binary can run against the same data again,
including memories, history and deletions written by this release. To roll back:

1. If you renamed your environment variables, rename them back: 0.2.x reads only `MEMCORE_*`.
2. Restore the `memcore` Compose service from your previous checkout, and recreate the stack with
   `--remove-orphans`.
3. Run `memcore-maintenance verify-vectors` once the old version is up.

No backup restore is needed for this upgrade alone. If you upgrade across a release that adds a schema migration,
back up first: an older binary refuses to start on a newer schema, and rolling back then means restoring that
backup.
