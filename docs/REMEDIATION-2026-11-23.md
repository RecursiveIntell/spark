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
| a3cee45 | Explicit remote inference permission; documentation and auditor handoff |
| 397cb2d | Secret Service credential slots, endpoint binding, migration v4, durable orphan cleanup |
| e7dccd5 | Local ONNX keyword worker, exclusive microphone lease, supervised capture and transcription |
| bf89810 | Migration v5, durable draft staging, generation watermarks, atomic save acknowledgement, startup recovery |
| 98ddec6 | Synthetic keyword worker tests and mandatory AppImage CI artifact |
| e495cb5 | Response privacy, decision response limits and consistency checks, inference registration lifetime |
| 0d6eccc | Shutdown admission gate, triage concurrency limit, remote permission revocation cancellation |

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

Remaining work includes comprehensive concurrency/fault-injection testing, full SSE protocol coverage, dependency advisories, packaging and host acceptance. Global remote permission does not imply per-note egress policy. Do not treat the prior 127 findings as fully closed without a new audit against executed evidence.

## November 24 follow-up: evidence and release gate

- Source head before this documentation update: `0d6eccc271cc94f1adb8fde04407e0d02ed176f8`.
- Five synthetic Python wake-worker tests passed locally against exact Git blobs `2c0f8801ea903e481b11218233c54e7aa47507cd` (worker) and `3a4226834c4263da43fbdd89f7f0696ba8632785` (tests). Python syntax compilation passed. Fake classifier and audio frames are not real microphone or model accuracy evidence.
- SQLite 3.46.1 standalone probe passed five scenario groups: legacy backup integrity; v0–v5 migration with revision/FTS; out-of-order draft acknowledgement; credential migration/endpoint rotation/cleanup; stale revisions, Trash/restore/purge and foreign-key integrity. Extracted SQL fingerprint FNV-1a `7c7bc24d`. This exercises SQL, not Rust IPC, integration or a user's database.
- Actions run 45315505755 attempt 2 failed with no runner and no steps. Runs 45429501822 and 45430095607 also failed with no assigned runner or executed steps. Cause unknown. Run 45430196593 was queued at inspection. Do not interpret these as compiler errors or passing checks.
- Native Rust/Tauri compilation, TypeScript build, end-to-end tests, actual Secret Service, microphone, global shortcuts and AppImage remain unverified. The verification environment has no cargo/rustc or authenticated native checkout.
- Keyword detection requires a validated Hey Spark ONNX model and installed local worker dependencies; no trained model was bundled. The listener is explicitly armed, one-shot, bounded to ten minutes, and does not start at boot.
- New hosted credentials are stored through Secret Service. Existing legacy plaintext credentials are blocked from inference until migrated. Historical backups may contain legacy keys; preserve backup integrity and rotate credentials as necessary. Test keyring unavailable, migration, rotation, clear/delete and cleanup retry on host.
- Release disposition: draft PR, no merge. Require passing exact-head CI, reviewed artifact hashes, isolated migration and restore rehearsal, real host workflow testing and independent re-audit before promotion. No changes to main or the live notes database.

## Rollback

Keep main unchanged until checks pass. Before using a migrated database, retain the pre-migration backup and verify its integrity. Older binaries must not open the upgraded live database; restore to a separate path first and reconcile all newly committed notes before any rollback. Never delete the only copy of the notes database.
