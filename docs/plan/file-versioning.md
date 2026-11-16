# File versioning

Status: Phases 1 and 2 implemented (schema, in-transaction capture, GC and
quota accounting, `VersionService`, REST API). Phases 3–6 below.

## Goal

Keep the history of a file's content: when a write replaces the content,
the superseded content becomes a version the owner (and anyone with access
to the file) can list, download, restore, label, tag and delete. This is
the "Versions" feature users know from Nextcloud, Google Drive and
OneDrive, and the Nextcloud desktop and mobile apps expect it
(Phase 4).

Requirements, from the design axes in AGENTS.md:

- **No data loss.** A version, once reported, must exist and its content
  must survive GC. A capture that cannot be recorded fails the write; it is
  never silently skipped.
- **Every write path.** REST, WebDAV, NextCloud, WOPI, chunked and delta
  uploads all capture the same way. No path can opt out by accident.
- **Quota-honest.** Version bytes are user data and count against quota.
  A write that would capture a version is checked for what it will really
  bill.
- **Off by default.** An upgrade captures and bills nothing until an admin
  enables a rule.
- **Collaboration first.** Versions follow the file, not the user: a
  shared file's history is visible to everyone who can read the file, and
  editing rights decide who may restore.

## Why not store versions in the sync change log

Considered and rejected. The change log (`storage.*_sync_changes`) records
*that* a member changed, not its content. Making it hold versions would
mean:

- **Blob references in a disposable log.** A version must keep its old blob
  alive (a ref-count). Sync-log retention purges rows after N days or N rows
  per collection; tying blob refs to that purge couples content deletion to
  a log designed to be thrown away. An expired sync token costs a resync; a
  purged version is lost data.
- **Wrong identity.** The log is keyed per collection by name: a move is a
  delete in one folder and a create in another. Versions follow the file id
  across renames and moves.
- **Wrong lifetime.** Versions are user data with their own policy (keep N,
  keep daily/weekly, tags) and count against quota.

What **is** shared with the sync work: trigger-based capture, the
retention-job shape, and the lessons from its review.

### Interaction with the sync change log

`files_log_sync_changes_upd` (`20261126000000_folder_sync_changes.sql`)
and `trg_files_capture_version` are independent `AFTER UPDATE` triggers on
`storage.files`. Capture writes only `storage.file_versions`, never
`storage.files`, so it logs no extra change and is not ordered against the
log trigger. A restore is an ordinary content update, so the log records it
and every DAV client picks it up on its next `sync-collection`. Versions
themselves are not sync members.

## Design

Each item carries a regression pin (AGENTS.md § Every regression gets its
own coverage).

### 1. Capture in the write's transaction

A post-commit task (a lifecycle hook, a `tokio::spawn`) would run after
the write path has released the old blob's reference, possibly to 0. On
main that release is `dedup.remove_reference(old_hash)` right after the
UPDATE in `FileBlobWriteRepository::swap_blob_hash`. A version created
later, in a separate transaction, either fails silently (a skipped write
reported as nothing) or races `garbage_collect()`; the grace period
(`orphaned_at`) narrows that window but does not close it.

So capture runs in the database, exactly like the sync change log's
triggers: an `AFTER UPDATE OF blob_hash` trigger on `storage.files` that
inserts the `file_versions` row for `OLD.blob_hash` and takes its blob
reference (`storage.add_blob_references`, manifest first, clears
`orphaned_at`). The trigger runs inside the UPDATE and the Rust release
comes after it, so the count goes 1 → 2 → 1 and never touches 0. Every
write path goes through `storage.files`, so none can bypass it, which is
the same guarantee the change log relies on.

If the superseded hash is not in the store, the trigger raises
`data_corrupted` and the write fails, rather than keeping a version that
404s.

Pin: an integration test that updates a file and asserts, in the same
transaction, that a version row exists and the old blob's ref-count did not
drop to 0.

### 2. GC knows about versions

`garbage_collect()` refuses to collect a blob still referenced by a chunk
manifest or a file (`20260802000000_blob_gc_grace.sql`, mechanism (a)).
`file_versions.blob_hash` is part of that cross-check
(`FileVersionsReferenceSource` in `built_in_registry`, indexed by
`idx_fv_blob_hash`), so a single stale ref-count cannot delete a versioned
blob. Chunked content is covered: a version of a CDC file pins its
manifest, not only a whole-file blob.

Pin: GC integration test — content referenced only by a version survives a
sweep past the grace period.

### 3. Versions record their real size

The trigger records `OLD.size`, which is what quota bills and what the
API reports. Pinned in the item 1 test and in `file_versioning.hurl`.

### 4. Retention never reports success on skipped work

The retention sweep runs on the job registry with `SyncLogRetentionService`
as the template: per-step counters, any error turns the outcome into a
failure with the counts attached
(`docs/plan/jobs-handling-recoverable-error.md`), and a sweep that stops
early pauses at a cursor instead of claiming completion. Deleting a version
row releases its blob reference through the `decrement_version_blob_ref`
trigger, which must agree with the GC cross-check from item 2.

### 5. AuthZ, audit and error shape

Every version endpoint follows the current conventions: `_with_perms`
service methods with `authz.require`, no checks in handlers, `target:
"audit"` lines on every denial, and 404 (never 403) for a version of a file
the caller cannot see. Version-pinned shares need the same external-user
scope gates as ordinary shares (`tests/api/external_users.hurl`).

## Decisions

- **Capture rules: in the trigger.** Snapshot rules (every write / min
  interval / writer changed) are evaluated in plpgsql by
  `storage.version_capture_due`, through
  `storage.resolve_version_snapshot_rule(drive, folder)`. Most specific
  enabled rule wins (folder subtree via `lpath` > drive > global), and it is
  final, so an enabled rule with every condition off is the OFF switch.
  The global rule is seeded disabled, so an upgrade changes nothing.
  Considered: always capture and let retention coalesce (keep-daily /
  keep-weekly). Simpler, but it costs storage between sweeps and gives an
  admin no way to scope versioning to the folders that need it.
- **Quota: versions count, and retention prunes under pressure.** See
  § Quota below. Pruning on `quota_pressure_pct` is Phase 3.
- **Trash keeps history; purge drops it.** Trash is an `is_trashed` flag,
  so trashing keeps the history; a permanent delete cascades
  `file_versions` and releases refs and bytes through the triggers. Plus an
  action to drop a version, or a file's whole history, instantly and
  permanently: Phase 2 endpoint, Phase 6 UI.
- **Moves carry history; copies do not.** A cross-drive move moves the
  versions' drive and bytes with the file; a copy starts with no history.
- **Vault drives.** End-to-end-encrypted content is opaque to the server;
  versions of it are just older opaque blobs. Nothing server-side may try to
  read or diff them.

## Quota

Version bytes are billed by the capture, delete and cross-drive move
triggers through `storage.add_billed_usage_delta`, which moves both
counters: `drives.used_bytes`, and for a personal drive the owner's
envelope (`auth.users.storage_used_bytes`). `storage.drive_billed_bytes` is
the single "billed bytes" definition, read by the reconciliation sweep and
`drives_consistency`, so the live counters and the sweep agree.

Pre-move checks count history: cross-drive MOVE uses `file_move_bytes` /
`folder_subtree_move_bytes`; COPY keeps `file_bytes` /
`folder_subtree_bytes`.

### Overwrite quota under capture

An overwrite that captures keeps the superseded bytes billed as a version,
so it bills `+new_size`, not `new_size - old_size`. The overwrite
pre-check (`StorageUsageService::check_overwrite_quotas`) asks the same
`storage.version_capture_due` the trigger asks, and checks what the write
will really bill. Every overwrite door — REST replace, delta update and
restore (which goes through the shared update path) — uses it. What
remains is the soft-cap window every pre-check has: a concurrent write
between check and commit. Pinned by `tests/api/file_versioning_quota.hurl`.

## Phases

1. **Schema and capture.** `migrations/20261129000000_file_versioning.sql`:
   `file_versions`, snapshot rules, retention policies, the capture trigger
   (item 1), quota triggers. GC cross-check (item 2). Pins in
   `gc_reference_authority_integration_tests` (`blob_handler.rs`); the
   golden reap/recompute SQL includes versions. No API yet.
2. **Service and REST.** `VersionService` with `_with_perms` methods:
   - `GET/DELETE /api/files/{id}/versions` (list newest-first, keyset on
     `version_num`; delete the whole history), `GET …/versions/status`,
     `GET/DELETE …/versions/{n}`, `GET …/{n}/content`, `POST …/{n}/restore`,
     `PUT …/{n}/label`, `GET/POST …/{n}/tags`, `DELETE …/{n}/tags/{tag}`.
   - `GET/PUT /api/admin/versioning/snapshot-rules`,
     `DELETE …/snapshot-rules/{id}` (system admin). In this phase because
     nothing can switch capture on without it, the Hurl suite included.
     Retention-policy admin is Phase 3.
   - Permissions on the file: Read to list/download, Update to restore,
     label and tag, **Delete** to delete versions (irreversible, so not
     Update). Denial is the engine's audited 404.
   - Restore goes through `FileUploadService::update_file_content_by_id_with_perms`
     (the delta-upload update path) for cache invalidation, lifecycle hooks,
     billing, quota and Recent. It is itself a content write, so it is
     versioned and flows through the sync change log — every DAV client sees
     the restore on its next sync. Content clock is NOW(), not the
     version's.
   - `blob_hash` is not on the wire: a content hash is a dedup capability.
   - A tag pins against retention only; an explicit delete removes tagged
     versions (that is the "drop instantly" action).
   - Tag operations are scoped by `(file, version, tag)`, so Update on one
     file cannot reach another file's tags.

   Pins: `tests/api/file_versioning.hurl`, `tests/api/file_versioning_quota.hurl`.
3. **Retention job.** On the job registry (item 4), with quota-pressure
   pruning, retention-policy admin, an admin trigger endpoint and a
   `tests/api/admin_jobs.hurl` entry.
4. **NextCloud versions API.** `/remote.php/dav/versions/{user}/versions/{fileId}`
   (PROPFIND list, GET content, COPY/MOVE to restore) so the Nextcloud
   desktop and mobile apps' "Versions" panel works — the adopter-facing win.
5. **Version-pinned shares.** A share link that serves one version rather
   than the live content, with the item 5 gates.
6. **Frontend.** Version history panel in the SvelteKit file views: list,
   download, restore, label, tag, delete.

Each phase is its own PR, sized like the sync-collection split (one layer
per PR, stacked when a later one needs an earlier one's code).
