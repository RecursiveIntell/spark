# November 23, 2026 hostile audit remediation

Status: **source changes staged; release gates not satisfied**. PR #3 targets main; main and the live notes database were not modified.

Audited base: `9d1e732bbeb3499a35b0dd3c2f2ebdc79ec863ed`.

## Change evidence

| Commit | Scope |
| --- | --- |
| adb772c | Byte-safe stream buffering, bounded response sizes, strict parsing, classifier validation, disabled-provider enforcement |
| 45c1f63 | Private storage, FULL SQLite synchronization, endpoint-bound credential retention, configuration validation, wake-word fail-closed, export hardening |
| d617fe9 | Bounded capture connections and commit acknowledgement, CLI input handling, retained audio ownership, transcriber timeout |
| 687ff71 | Optimistic revision checks, editor and async generation guards, capture draft preservation, stream idea identity |
| 6bd2816 | CI, locked build, test entrypoint, removal of production devtools permission |
| 0aa256f | Revision history and atomic summary/decision receipts, disagreement abstention, database backup and export evidence |
| c630266 | Single dictation session owner, shortcut lifecycle, bounded recording, save-confirmed quit, settings runtime repair |
| fb58c28 | Idempotent CLI request receipts, persisted dictation recovery, shortcut contract correction |
| 2d610b9 | Soft deletion/restore/purge, migration v3, verified pre-migration backup, archive state cleanup |
| This commit | Explicit remote inference permission; documentation and auditor handoff |

## Verification

- GitHub commit/ref updates and PR changes were confirmed.
- An isolated Python SQLite 3.46.1 probe of the SQL migration statements and persistence invariants passed four assertions (backup integrity, legacy migration/revision preservation, stale-write rejection, Trash/restore/purge and receipt behavior). This is NOT a Rust integration test.
- GitHub Actions repeatedly failed before any steps executed; job logs were unavailable. See https://github.com/RecursiveIntell/spark/actions/runs/45315064254. Cause not established.
- Rust compilation, npm build/tests, dependency scans, real microphone, shortcuts, installed AppImage verification: NOT executed against this revision. No production-ready assertion.

## Required acceptance gates

Run from an isolated checkout:
```sh
npm ci
npm run build
npm test
(cd src-tauri && cargo test --locked --all-targets && cargo clippy --locked --all-targets && cargo build --locked --release)
```

Run the desktop with disposable XDG data and config directories, not the existing notes database. Verify overlapping saves, capture retries and uncertain delivery, real dictation start/stop/cancel/timeout, pending transcript crash recovery, close during unsaved edits, provider opt-in and credential changes, streamed Unicode and incomplete terminal events, migration and backup restore. Verify the release binary and packaged AppImage hashes and running version.

Remaining work includes actual keyword spotting (intentionally gated), OS-backed credential storage (keys still in private SQLite), comprehensive concurrency/fault-injection testing, full SSE protocol coverage, dependency advisories, packaging and host acceptance. Global remote permission does not imply per-note egress policy. Do not treat the prior 127 findings as fully closed without a new audit against executed evidence.

## Rollback

Keep main unchanged until checks pass. Before using a migrated database, retain the pre-migration backup and verify its integrity. Older binaries must not open the upgraded live database; restore to a separate path first and reconcile all newly committed notes before any rollback. Never delete the only copy of the notes database.
