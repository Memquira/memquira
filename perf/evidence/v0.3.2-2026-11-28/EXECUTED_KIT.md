# Kit as executed on 2026-11-28

The run used the kit as it stood before the changes listed under "Changes after the run". These are the SHA-256
digests of each file as executed, with LF line endings:

```
a200bffc4bd11f0e26a3eb9606ec53836d28c0cbea2bab299a93b375c7032998  README.md
ca76efe299779d7c5cfeaf5b10602d59e809252197292b3394fb68ee44de6b6b  analyze.py
cd09dc5f9dffaaa36c0e9e1e1a6d1d45aab572e819597e93e249fe9be14026a3  compose.slice.yml
71232833b33679a6fc80aca692b1e300bef366649252ab586eed505ebf36c12d  compose.yml
7f70b8a5286bf98bdffa3535ae4d007929a40a70f748962259492f1201bafca5  engine.env
27b511da2baaa82e78e4b91d1d2cc6eaea14c902d14b277ea046f553599dc972  gen_dataset.py
d79e19ce05b5be3c34bb2f2f7f3162b3147a04b0e7d4985347f9d236ec646ae1  load.js
d40809f2919c6baedb128efefebf0af1a2fe3650c1dc50dab6d95d1514a615f1  mock_provider.py
bdcc059182014c1494c6d7d6cc9eb665b3b2939bfece2e67c65649ff9957fd57  run.sh
```

**Line endings.** The copy sent to the host was exported on Windows, so every file except `run.sh` had CRLF line
endings; the content was otherwise identical (checked file by file after removing CR). The engine read its settings
correctly:
- the static API key authenticated every request;
- the admission limits applied: writes levelled off at 4 in flight, and reads above 16 in flight were shed with 503;
- the vector collections were created with 1,536 dimensions;
- the engine rejects malformed settings at startup, and it started.

The `engine.env:` block in `environment.txt` keeps those CR characters. The kit now has a `.gitattributes` that keeps
it LF in every export.

## Changes after the run

None changes how a request is sent or timed.

| Change | What changed | Effect on these results |
|---|---|---|
| Slice path | `run.sh` reads the stack cgroup's real path (systemd nests `memquira-perf.slice` under `memquira.slice`) | The limits applied during the run, but `run.sh` recorded them as empty (end of `environment.txt`). They were read from the cgroup by hand before teardown: `slice_stats.txt` (see [Redaction](#redaction)). |
| Request-path labels | Search and context are labelled as including one query-embedding call. The query-embedding cache is off by default and in the production template | Labels only. The `path` field in the step files still has the old wording ("no provider call" for the `warm` pool), which is wrong: every search and context request was embedded. The report uses the corrected labels; `warm`/`cold` in file names mean repeated/unique query text. |
| Storage snapshots | Storage snapshots after the read and sustained phases | Not available for this run, so PostgreSQL growth during reads is not attributed. |
| Publication | `.gitattributes` (LF everywhere; evidence files kept exactly as published); a secret-scanner allow marker on the fixed benchmark key in `run.sh`; this report, the evidence and `reports/trace_v0.3.2.py` | None. |

## Redaction

`slice_stats.txt` is the only published file that differs from the bytes the run produced, and only in its first
line. That line is a note written when the values were captured by hand, and it named the kit fix by its commit id in
the development repository, which is not public. In the published file, that commit id reads `[commit id redacted]`.

- Lines 2 onward, which hold every recorded value, are byte-for-byte as captured.
- `MANIFEST.sha256` lists the checksum of the published, redacted file.
- The original file and its checksum are kept privately with the run's records.
- No figure is read from the first line. `reports/trace_v0.3.2.py` gives the same results on the redacted file.

## Other notes

- The engine was restarted five times near the end, and its `/metrics` counters reset on each restart, so
  `engine_metrics.txt` covers only the last minute.
- The per-container `memory.peak` values in `slice_stats.txt` include page cache; the engine's value covers only the
  time since its last restart.
- The host name in `environment.txt` is masked (`<host>`).
- `build-host-image.txt` is not from the run. It records the image's size on the build host, captured separately.
