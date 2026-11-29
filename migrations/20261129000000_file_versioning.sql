-- File versioning, Phase 1: schema and capture.
--
-- See `docs/plan/file-versioning.md`. Capture runs in the database, in the
-- same transaction as the content write, never in a post-commit task.
--
-- ── Why a trigger ──────────────────────────────────────────────────────────
--
-- Every content write, whether REST, WebDAV, NextCloud, WOPI, chunked or delta,
-- ends in `FileBlobWriteRepository::swap_blob_hash`, a single UPDATE of
-- `storage.files.blob_hash`. The reference on the superseded hash is released
-- AFTERWARDS, in Rust (`dedup.remove_reference(old_hash)`), in a separate
-- statement. A trigger on that UPDATE therefore sees `OLD.blob_hash` while the
-- row still holds its reference, and takes the version's own reference
-- inside the same transaction:
--
--     before UPDATE   old: 1 (file)
--     UPDATE+trigger  old: 2 (file, version)     ← same txn, atomic
--     remove_reference old: 1 (version)
--
-- The count never passes through 0, so no `dedup_gc` sweep and no grace
-- window can race it. And a capture can never be silently skipped by a failed
-- spawned task, because there is no spawned task: either the write and its
-- version commit together, or neither does.
--
-- ── What is NOT here ───────────────────────────────────────────────────────
--
--   * Version-pinned shares (`storage.shares.pinned_version_num`,
--     `allow_history`): Phase 5, with the external-user scope gates.
--   * Retention: Phase 3, on the job registry. Its policy table is created
--     here so the schema is complete, but nothing reads it yet.
--   * Copies: `storage.copy_file_satellites` deliberately does not copy
--     history. A copy is a new file and starts with no versions, which matches
--     Nextcloud.

-- ── Core version history ───────────────────────────────────────────────────
--
-- One row per superseded content of a file. The columns describe the
-- CONTENT, not the capture:
--
--   modified_at / modified_by — the content clock of the bytes being kept
--       (`OLD.content_modified_at` / `OLD.content_modified_by`), i.e. when
--       and by whom THIS content was written. That is what a "Versions"
--       panel shows, and what Nextcloud's `getlastmodified` on a version is.
--   captured_at — server time the content was superseded. Retention and the
--       min-interval rule key off it, because unlike `modified_at` it is
--       never client-asserted (`X-OC-Mtime`).
--
-- `drive_id` is denormalised from the file so quota accounting works without
-- the file row. Under an ON DELETE CASCADE from `storage.files` the parent row
-- is already gone when the version's delete trigger runs, so the trigger
-- cannot join back to it. `trg_files_move_version_drive` keeps it in step on
-- cross-drive moves.

CREATE TABLE IF NOT EXISTS storage.file_versions (
    id           UUID         PRIMARY KEY DEFAULT gen_random_uuid(),
    file_id      UUID         NOT NULL REFERENCES storage.files(id)  ON DELETE CASCADE,
    drive_id     UUID         NOT NULL REFERENCES storage.drives(id) ON DELETE CASCADE,
    version_num  INTEGER      NOT NULL,
    blob_hash    VARCHAR(64)  NOT NULL,
    size         BIGINT       NOT NULL,
    mime_type    TEXT         NOT NULL,
    modified_at  TIMESTAMPTZ  NOT NULL,
    modified_by  UUID         REFERENCES auth.users(id) ON DELETE SET NULL,
    captured_at  TIMESTAMPTZ  NOT NULL DEFAULT now(),
    label        TEXT,
    UNIQUE (file_id, version_num)
);

-- `(file_id, version_num)` is covered by the UNIQUE constraint's index.
CREATE INDEX IF NOT EXISTS idx_fv_file_captured
    ON storage.file_versions (file_id, captured_at DESC);
-- GC reference check (`FileVersionsReferenceSource`) and blob diagnostics.
CREATE INDEX IF NOT EXISTS idx_fv_blob_hash
    ON storage.file_versions (blob_hash);
-- Quota reconciliation (`storage.drive_billed_bytes`).
CREATE INDEX IF NOT EXISTS idx_fv_drive_size
    ON storage.file_versions (drive_id) INCLUDE (size);

COMMENT ON TABLE storage.file_versions IS
    'Superseded contents of a file. Each row holds one blob reference, taken '
    'by trg_files_capture_version in the content-write transaction and '
    'released by trg_file_versions_decrement_blob_ref. Bytes count against '
    'the drive quota.';

-- ── When to capture a version ──────────────────────────────────────────────
--
-- Scope, most specific wins: folder (applies to its whole subtree, via
-- `lpath` ancestry) > drive > global (both NULL). Only ENABLED rules take
-- part in resolution, and the winner is final. A less specific rule is not
-- consulted when the winner says "don't capture". That is what makes an
-- enabled rule with every `snap_*` off the per-drive / per-folder OFF switch.
--
-- Within the winning rule the conditions combine with OR:
--   snap_on_every_write   — every content change
--   snap_min_interval_sec — only if the file's last version was captured
--                           more than N seconds ago (or it has none)
--   snap_on_user_change   — the new content's writer differs from the old's

CREATE TABLE IF NOT EXISTS storage.version_snapshot_rules (
    id                    UUID         PRIMARY KEY DEFAULT gen_random_uuid(),
    drive_id              UUID         REFERENCES storage.drives(id)  ON DELETE CASCADE,
    folder_id             UUID         REFERENCES storage.folders(id) ON DELETE CASCADE,
    snap_on_every_write   BOOLEAN      NOT NULL DEFAULT TRUE,
    snap_min_interval_sec INTEGER      CHECK (snap_min_interval_sec > 0),
    snap_on_user_change   BOOLEAN      NOT NULL DEFAULT FALSE,
    enabled               BOOLEAN      NOT NULL DEFAULT TRUE,
    created_at            TIMESTAMPTZ  NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT chk_snap_one_scope CHECK (
        (drive_id IS NOT NULL)::int + (folder_id IS NOT NULL)::int <= 1
    )
);

-- At most one rule per scope, so resolution is deterministic.
CREATE UNIQUE INDEX IF NOT EXISTS idx_vsr_global
    ON storage.version_snapshot_rules ((true))
    WHERE drive_id IS NULL AND folder_id IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_vsr_drive
    ON storage.version_snapshot_rules (drive_id)
    WHERE drive_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_vsr_folder
    ON storage.version_snapshot_rules (folder_id)
    WHERE folder_id IS NOT NULL;

-- ── Retention policies (read by Phase 3) ───────────────────────────────────
--
-- Four scope levels: version > folder > drive > global.
--
-- version_id IS NOT NULL → TAG: a named pin on one version. `keep_*` NULL;
--   the row itself is the rule (preserve this version). `expires_at` NULL =
--   until removed. A tagged version is immune to every other retention rule,
--   quota pressure included.
-- version_id IS NULL → ordinary policy for a folder / drive / global.

CREATE TABLE IF NOT EXISTS storage.version_retention_policies (
    id                    UUID         PRIMARY KEY DEFAULT gen_random_uuid(),
    version_id            UUID         REFERENCES storage.file_versions(id) ON DELETE CASCADE,
    folder_id             UUID         REFERENCES storage.folders(id)       ON DELETE CASCADE,
    drive_id              UUID         REFERENCES storage.drives(id)        ON DELETE CASCADE,
    name                  TEXT,
    keep_max_versions     INTEGER      CHECK (keep_max_versions >= 0),
    keep_days             INTEGER      CHECK (keep_days >= 0),
    keep_daily_for_days   INTEGER      CHECK (keep_daily_for_days >= 0),
    keep_weekly_for_weeks INTEGER      CHECK (keep_weekly_for_weeks >= 0),
    quota_pressure_pct    SMALLINT     CHECK (quota_pressure_pct BETWEEN 0 AND 100),
    expires_at            TIMESTAMPTZ,
    enabled               BOOLEAN      NOT NULL DEFAULT TRUE,
    created_at            TIMESTAMPTZ  NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ  NOT NULL DEFAULT now(),
    created_by            UUID         REFERENCES auth.users(id) ON DELETE SET NULL,
    CONSTRAINT chk_vrp_one_scope CHECK (
        (version_id IS NOT NULL)::int +
        (folder_id  IS NOT NULL)::int +
        (drive_id   IS NOT NULL)::int <= 1
    ),
    CONSTRAINT chk_vrp_tag_name CHECK (version_id IS NULL OR name IS NOT NULL)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_vrp_tag_name
    ON storage.version_retention_policies (version_id, name)
    WHERE version_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_vrp_global
    ON storage.version_retention_policies ((true))
    WHERE version_id IS NULL AND folder_id IS NULL AND drive_id IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_vrp_folder
    ON storage.version_retention_policies (folder_id)
    WHERE folder_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_vrp_drive
    ON storage.version_retention_policies (drive_id)
    WHERE drive_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_vrp_expires
    ON storage.version_retention_policies (expires_at)
    WHERE version_id IS NOT NULL AND expires_at IS NOT NULL;

-- ── Rule resolution ────────────────────────────────────────────────────────
--
-- The enabled rule that governs a file in `p_folder_id` on `p_drive_id`, or
-- no row. Factored out of the trigger so the service layer (Phase 2: "is
-- versioning on here?") asks the same question the trigger does, instead of
-- a Rust transcription that can drift.
--
-- Cost per content write: one PK lookup for the file's folder, then a scan of
-- the ENABLED folder-scoped rules on this drive plus at most two index hits.
-- Folder rules are an admin/owner setting, a handful per drive, so the
-- `@>` test per candidate is not a hot-path concern at the 10k-user target.
CREATE OR REPLACE FUNCTION storage.resolve_version_snapshot_rule(
    p_drive_id  UUID,
    p_folder_id UUID
)
RETURNS SETOF storage.version_snapshot_rules
LANGUAGE sql STABLE AS $$
    WITH target AS (
        SELECT lpath FROM storage.folders WHERE id = p_folder_id
    )
    SELECT r.*
      FROM storage.version_snapshot_rules r
      LEFT JOIN storage.folders rf ON rf.id = r.folder_id
     WHERE r.enabled
       AND (
             (r.folder_id IS NOT NULL
              AND rf.drive_id = p_drive_id
              AND rf.lpath @> (SELECT lpath FROM target))
          OR r.drive_id = p_drive_id
          OR (r.drive_id IS NULL AND r.folder_id IS NULL)
           )
     ORDER BY
           -- folder > drive > global; among folder rules, the deepest wins.
           CASE WHEN r.folder_id IS NOT NULL THEN 0
                WHEN r.drive_id  IS NOT NULL THEN 1
                ELSE 2 END,
           nlevel(rf.lpath) DESC NULLS LAST
     LIMIT 1
$$;

COMMENT ON FUNCTION storage.resolve_version_snapshot_rule(UUID, UUID) IS
    'The enabled snapshot rule governing a file location (folder subtree > '
    'drive > global), or none. Single definition shared by the capture '
    'trigger and the version service.';

-- ── Quota delta for version bytes ──────────────────────────────────────────
--
-- SQL twin of `StorageUsageService::add_drive_storage_usage_delta`, which is
-- what the content-write paths use for the file's own bytes. Same clamp.
-- Only the drive counter moves here. The per-user envelope
-- (`auth.users.storage_used_bytes`) is derived from personal drives by the
-- reconciliation sweep, exactly as for the hot-path drive deltas.
-- `check_drive_quota` reads `drives.used_bytes`, so enforcement sees version
-- bytes immediately.
CREATE OR REPLACE FUNCTION storage.add_drive_usage_delta(p_drive_id UUID, p_delta BIGINT)
RETURNS void
LANGUAGE sql AS $$
    UPDATE storage.drives
       SET used_bytes = GREATEST(0, used_bytes + p_delta)
     WHERE id = p_drive_id
       AND p_delta <> 0
$$;

COMMENT ON FUNCTION storage.add_drive_usage_delta(UUID, BIGINT) IS
    'Clamped drives.used_bytes delta for SQL callers. Rust twin: '
    'StorageUsageService::add_drive_storage_usage_delta. Change both together.';

-- ── Capture ────────────────────────────────────────────────────────────────

CREATE OR REPLACE FUNCTION storage.capture_file_version()
RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_rule         storage.version_snapshot_rules%ROWTYPE;
    v_last_capture TIMESTAMPTZ;
    v_unmatched    TEXT[];
BEGIN
    SELECT * INTO v_rule
      FROM storage.resolve_version_snapshot_rule(NEW.drive_id, NEW.folder_id);
    IF NOT FOUND THEN
        RETURN NULL;
    END IF;

    IF NOT v_rule.snap_on_every_write THEN
        IF v_rule.snap_on_user_change
           AND NEW.content_modified_by IS DISTINCT FROM OLD.content_modified_by THEN
            NULL; -- capture
        ELSIF v_rule.snap_min_interval_sec IS NOT NULL THEN
            SELECT max(captured_at) INTO v_last_capture
              FROM storage.file_versions
             WHERE file_id = OLD.id;
            IF v_last_capture IS NOT NULL
               AND v_last_capture > now() - make_interval(secs => v_rule.snap_min_interval_sec) THEN
                RETURN NULL;
            END IF;
        ELSE
            RETURN NULL;
        END IF;
    END IF;

    -- Take the version's reference BEFORE the row exists, manifest first
    -- (`add_blob_references` is the shared, manifest-aware increment).
    -- An unmatched hash means the superseded content is already absent from
    -- the store: there is nothing to keep, and inserting a row would leave a
    -- version that 404s on download. Fail the write instead. A content
    -- write over a file whose current bytes are missing is itself drift
    -- that `blobs_consistency` / `manifests_consistency` must see, and a
    -- loud failure beats a history row that lies.
    v_unmatched := storage.add_blob_references(ARRAY[OLD.blob_hash]);
    IF cardinality(v_unmatched) > 0 THEN
        RAISE EXCEPTION
            'file version capture: superseded content % of file % is not in the blob store',
            OLD.blob_hash, OLD.id
            USING ERRCODE = 'data_corrupted';
    END IF;

    -- The UPDATE holds the `storage.files` row lock, so concurrent writers to
    -- the same file are serialised here and MAX()+1 cannot collide.
    INSERT INTO storage.file_versions
        (file_id, drive_id, version_num, blob_hash, size, mime_type,
         modified_at, modified_by)
    SELECT OLD.id, OLD.drive_id,
           COALESCE(max(version_num), 0) + 1,
           OLD.blob_hash, OLD.size, OLD.mime_type,
           OLD.content_modified_at, OLD.content_modified_by
      FROM storage.file_versions
     WHERE file_id = OLD.id;

    PERFORM storage.add_drive_usage_delta(OLD.drive_id, OLD.size);

    RETURN NULL;
END;
$$;

COMMENT ON FUNCTION storage.capture_file_version() IS
    'Captures the superseded content of a file as a version, inside the '
    'content-write transaction: takes the blob reference, inserts the '
    'file_versions row, bills the bytes to the drive. Gated by '
    'resolve_version_snapshot_rule.';

DROP TRIGGER IF EXISTS trg_files_capture_version ON storage.files;
CREATE TRIGGER trg_files_capture_version
    AFTER UPDATE OF blob_hash ON storage.files
    FOR EACH ROW
    WHEN (OLD.blob_hash IS DISTINCT FROM NEW.blob_hash)
    EXECUTE FUNCTION storage.capture_file_version();

-- ── Release on delete ──────────────────────────────────────────────────────
--
-- Fires for an explicit version delete, retention, and the cascade from a
-- permanent file delete or a drive delete. `storage.decrement_blob_ref()` is
-- table-agnostic (it keys off `OLD.blob_hash`) and is the single definition
-- of the manifest-first decrement. Reused verbatim, like
-- `trg_file_attached_blobs_decrement_blob_ref`.
--
-- Only DELETE. A version's `blob_hash` is immutable, so there is no UPDATE
-- path to balance.

DROP TRIGGER IF EXISTS trg_file_versions_decrement_blob_ref ON storage.file_versions;
CREATE TRIGGER trg_file_versions_decrement_blob_ref
    AFTER DELETE ON storage.file_versions
    FOR EACH ROW
    EXECUTE FUNCTION storage.decrement_blob_ref();

CREATE OR REPLACE FUNCTION storage.release_file_version_usage()
RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    -- On a drive-delete cascade the drive row is already gone and this
    -- matches nothing. That is correct, since there is no counter left to
    -- move.
    PERFORM storage.add_drive_usage_delta(OLD.drive_id, -OLD.size);
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS trg_file_versions_release_usage ON storage.file_versions;
CREATE TRIGGER trg_file_versions_release_usage
    AFTER DELETE ON storage.file_versions
    FOR EACH ROW
    EXECUTE FUNCTION storage.release_file_version_usage();

-- ── Cross-drive move ───────────────────────────────────────────────────────
--
-- History follows the file id. When a move changes `drive_id`, the versions'
-- bytes move to the destination drive's bill in the same transaction.
-- Pre-move quota checks (`StorageUsageService::file_bytes`,
-- `folder_subtree_bytes`) do not yet include version bytes. That is tracked
-- in the plan for Phase 2. The counter itself is correct either way.

CREATE OR REPLACE FUNCTION storage.move_file_versions_drive()
RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_bytes BIGINT;
BEGIN
    WITH moved AS (
        UPDATE storage.file_versions
           SET drive_id = NEW.drive_id
         WHERE file_id = NEW.id
        RETURNING size
    )
    SELECT COALESCE(sum(size), 0)::bigint INTO v_bytes FROM moved;

    IF v_bytes > 0 THEN
        PERFORM storage.add_drive_usage_delta(OLD.drive_id, -v_bytes);
        PERFORM storage.add_drive_usage_delta(NEW.drive_id,  v_bytes);
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS trg_files_move_version_drive ON storage.files;
CREATE TRIGGER trg_files_move_version_drive
    AFTER UPDATE OF drive_id ON storage.files
    FOR EACH ROW
    WHEN (OLD.drive_id IS DISTINCT FROM NEW.drive_id)
    EXECUTE FUNCTION storage.move_file_versions_drive();

-- ── Billed bytes per drive ─────────────────────────────────────────────────
--
-- THE definition of what a drive is billed for: current file bytes (trash
-- included, matching the hot-path deltas) plus version bytes. Both the
-- reconciliation sweep (`update_all_drives_storage_usage`) and the
-- `drives_consistency` check read it, so they cannot disagree with each
-- other or forget the versions term. A filter on `drive_id` is pushed
-- through the GROUP BY into both branches.

CREATE OR REPLACE VIEW storage.drive_billed_bytes AS
    SELECT drive_id, SUM(size)::bigint AS total
      FROM (
            SELECT drive_id, size FROM storage.files
            UNION ALL
            SELECT drive_id, size FROM storage.file_versions
           ) billed
     GROUP BY drive_id;

COMMENT ON VIEW storage.drive_billed_bytes IS
    'Bytes billed to each drive: files (incl. trashed) + file versions. '
    'Read by the usage reconciliation sweep and drives_consistency.';

-- ── Default: off ───────────────────────────────────────────────────────────
--
-- Seeded DISABLED, so an upgrade changes nothing and starts billing no new
-- bytes until an operator opts in. The row exists so the admin API (Phase 3)
-- edits a rule instead of creating the first one.

INSERT INTO storage.version_snapshot_rules (snap_on_every_write, enabled)
SELECT false, false
 WHERE NOT EXISTS (
       SELECT 1 FROM storage.version_snapshot_rules
        WHERE drive_id IS NULL AND folder_id IS NULL);

INSERT INTO storage.version_retention_policies (keep_max_versions, keep_days, enabled)
SELECT 10, 90, false
 WHERE NOT EXISTS (
       SELECT 1 FROM storage.version_retention_policies
        WHERE version_id IS NULL AND folder_id IS NULL AND drive_id IS NULL);
