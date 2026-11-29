-- File versioning: version bytes can no longer push a user over quota.
--
-- See `docs/plan/file-versioning.md` § "overwrite quota under capture"
-- and the pin in `tests/api/file_versioning_quota.hurl`. Two gaps in
-- `20261129000000_file_versioning.sql`:
--
--   A. "Will this write capture a version?" lived only inside the capture
--      trigger, so the Rust overwrite pre-checks could not ask it and
--      counted `new_size - old_size`. Under capture the superseded bytes
--      stay billed, so the real delta is `+new_size`.
--      → `storage.version_capture_due` is now THE definition, called by
--        the trigger and by `StorageUsageService::check_overwrite_quotas`.
--
--   B. The version triggers billed `drives.used_bytes` only. The user
--      envelope (`auth.users.storage_used_bytes`, which `check_storage_quota`
--      reads for personal drives) learned about version bytes only on the
--      next reconciliation sweep, so even a correct pre-check read a stale
--      number. The Rust content-write paths bump the envelope themselves
--      (`add_user_storage_usage_delta_if_personal`); the triggers have no
--      Rust side to do it for them.
--      → `storage.add_billed_usage_delta` moves both counters.
--
-- A new migration rather than an edit of the Phase 1 file, so a database
-- that already applied it keeps a valid checksum.

-- ── A. The capture decision ────────────────────────────────────────────────
--
-- Would a content write by `p_new_writer` over the file `p_file_id` (in
-- `p_folder_id` on `p_drive_id`, last written by `p_old_writer`) capture
-- the superseded content? Same rule resolution and conditions the Phase 1
-- trigger evaluated inline, moved here verbatim:
--   every write, OR writer changed, OR min interval since the last capture.
--
-- STABLE: reads rules and `file_versions`, writes nothing. A pre-check and
-- the write it guards run in different transactions, so a concurrent
-- capture between them can change the answer. That is the same soft-cap
-- window every quota pre-check already has (`check_drive_quota`).
CREATE OR REPLACE FUNCTION storage.version_capture_due(
    p_file_id    UUID,
    p_drive_id   UUID,
    p_folder_id  UUID,
    p_old_writer UUID,
    p_new_writer UUID
)
RETURNS boolean
LANGUAGE plpgsql STABLE AS $$
DECLARE
    v_rule         storage.version_snapshot_rules%ROWTYPE;
    v_last_capture TIMESTAMPTZ;
BEGIN
    SELECT * INTO v_rule
      FROM storage.resolve_version_snapshot_rule(p_drive_id, p_folder_id);
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    IF v_rule.snap_on_every_write THEN
        RETURN true;
    END IF;

    IF v_rule.snap_on_user_change
       AND p_new_writer IS DISTINCT FROM p_old_writer THEN
        RETURN true;
    END IF;

    IF v_rule.snap_min_interval_sec IS NOT NULL THEN
        SELECT max(captured_at) INTO v_last_capture
          FROM storage.file_versions
         WHERE file_id = p_file_id;
        RETURN v_last_capture IS NULL
            OR v_last_capture <= now() - make_interval(secs => v_rule.snap_min_interval_sec);
    END IF;

    RETURN false;
END;
$$;

COMMENT ON FUNCTION storage.version_capture_due(UUID, UUID, UUID, UUID, UUID) IS
    'Whether a content write would capture the superseded content as a '
    'version. Single definition shared by trg_files_capture_version and the '
    'overwrite quota pre-check (StorageUsageService::check_overwrite_quotas).';

-- ── B. Bill both counters ──────────────────────────────────────────────────
--
-- The drive counter, plus, for a PERSONAL drive, the envelope of the user(s)
-- owning it. Ownership is read from `role_grants` exactly as the
-- reconciliation sweep (`update_all_users_storage_usage`) reads it, so the
-- live counter and the sweep converge on the same number. Same clamp as
-- every other delta.
--
-- On a drive-delete cascade the drive row is already gone: neither UPDATE
-- matches, which is correct, since there is no counter left to move and the
-- sweep recomputes the envelope from the drives that remain.
CREATE OR REPLACE FUNCTION storage.add_billed_usage_delta(p_drive_id UUID, p_delta BIGINT)
RETURNS void
LANGUAGE sql AS $$
    SELECT storage.add_drive_usage_delta(p_drive_id, p_delta);

    UPDATE auth.users u
       SET storage_used_bytes = GREATEST(0, u.storage_used_bytes + p_delta)
      FROM storage.drives d
      JOIN storage.role_grants g
        ON g.resource_type = 'drive'
       AND g.resource_id   = d.id
       AND g.role          = 'owner'
       AND g.subject_type  = 'user'
     WHERE d.id = p_drive_id
       AND d.kind = 'personal'
       AND u.id = g.subject_id
       AND p_delta <> 0;
$$;

COMMENT ON FUNCTION storage.add_billed_usage_delta(UUID, BIGINT) IS
    'Drive counter plus the personal-drive owner''s envelope, for SQL callers '
    'with no Rust side to bump the envelope (the file-version triggers).';

-- ── Triggers: same bodies, the two shared definitions above ───────────────

CREATE OR REPLACE FUNCTION storage.capture_file_version()
RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_unmatched TEXT[];
BEGIN
    IF NOT storage.version_capture_due(
               OLD.id, NEW.drive_id, NEW.folder_id,
               OLD.content_modified_by, NEW.content_modified_by) THEN
        RETURN NULL;
    END IF;

    -- Take the version's reference BEFORE the row exists, manifest first.
    -- An unmatched hash means the superseded content is already absent from
    -- the store: fail the write rather than keep a version that 404s (see
    -- the Phase 1 migration for the reasoning).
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

    PERFORM storage.add_billed_usage_delta(OLD.drive_id, OLD.size);

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION storage.release_file_version_usage()
RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM storage.add_billed_usage_delta(OLD.drive_id, -OLD.size);
    RETURN NULL;
END;
$$;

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
        PERFORM storage.add_billed_usage_delta(OLD.drive_id, -v_bytes);
        PERFORM storage.add_billed_usage_delta(NEW.drive_id,  v_bytes);
    END IF;
    RETURN NULL;
END;
$$;
