//! PostgreSQL adapter for [`FileVersionRepositoryPort`].
//!
//! Reference counting and quota billing are NOT done here. The capture
//! trigger takes a version's blob reference and bills its bytes, and the
//! delete triggers on `storage.file_versions` release both
//! (`migrations/20261129000000_file_versioning.sql`). So a plain
//! `DELETE FROM storage.file_versions` is the whole, correct, atomic delete,
//! and nothing in this file may touch `ref_count` or `used_bytes`. A second
//! release here would double-decrement.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::application::ports::version_ports::{
    FileVersionRepositoryPort, SnapshotRule, SnapshotRuleInput,
};
use crate::common::errors::{DomainError, Result};
use crate::domain::entities::file_version::{FileVersion, VersionTag};

pub struct FileVersionPgRepository {
    pool: Arc<PgPool>,
}

impl FileVersionPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }
}

const ENTITY: &str = "FileVersion";

fn db_err(context: &'static str) -> impl FnOnce(sqlx::Error) -> DomainError {
    move |e| DomainError::internal_error(ENTITY, format!("{context}: {e}"))
}

fn version_not_found(file_id: Uuid, version_num: i32) -> DomainError {
    DomainError::not_found(ENTITY, format!("{file_id}/{version_num}"))
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

#[derive(sqlx::FromRow)]
struct VersionRow {
    id: Uuid,
    file_id: Uuid,
    version_num: i32,
    blob_hash: String,
    size: i64,
    mime_type: String,
    modified_at: DateTime<Utc>,
    modified_by: Option<Uuid>,
    captured_at: DateTime<Utc>,
    label: Option<String>,
}

impl From<VersionRow> for FileVersion {
    fn from(r: VersionRow) -> Self {
        Self {
            id: r.id,
            file_id: r.file_id,
            version_num: r.version_num,
            blob_hash: r.blob_hash,
            // `size` is copied from `storage.files.size`, which is never
            // negative; clamp rather than wrap if that ever stops holding.
            size: u64::try_from(r.size).unwrap_or(0),
            mime_type: r.mime_type,
            modified_at: r.modified_at,
            modified_by: r.modified_by,
            captured_at: r.captured_at,
            label: r.label,
        }
    }
}

#[derive(sqlx::FromRow)]
struct TagRow {
    id: Uuid,
    version_id: Uuid,
    name: String,
    created_at: DateTime<Utc>,
    created_by: Option<Uuid>,
    expires_at: Option<DateTime<Utc>>,
}

impl From<TagRow> for VersionTag {
    fn from(r: TagRow) -> Self {
        Self {
            id: r.id,
            version_id: r.version_id,
            name: r.name,
            created_at: r.created_at,
            created_by: r.created_by,
            expires_at: r.expires_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct RuleRow {
    id: Uuid,
    drive_id: Option<Uuid>,
    folder_id: Option<Uuid>,
    snap_on_every_write: bool,
    snap_min_interval_sec: Option<i32>,
    snap_on_user_change: bool,
    enabled: bool,
}

impl From<RuleRow> for SnapshotRule {
    fn from(r: RuleRow) -> Self {
        Self {
            id: r.id,
            drive_id: r.drive_id,
            folder_id: r.folder_id,
            snap_on_every_write: r.snap_on_every_write,
            snap_min_interval_sec: r.snap_min_interval_sec,
            snap_on_user_change: r.snap_on_user_change,
            enabled: r.enabled,
        }
    }
}

const VERSION_COLUMNS: &str = "v.id, v.file_id, v.version_num, v.blob_hash, v.size, v.mime_type, \
     v.modified_at, v.modified_by, v.captured_at, v.label";

const RULE_COLUMNS: &str = "id, drive_id, folder_id, snap_on_every_write, snap_min_interval_sec, \
     snap_on_user_change, enabled";

impl FileVersionRepositoryPort for FileVersionPgRepository {
    async fn list_versions(
        &self,
        file_id: Uuid,
        limit: usize,
        before: Option<i32>,
    ) -> Result<Vec<FileVersion>> {
        let rows: Vec<VersionRow> = sqlx::query_as(&format!(
            "SELECT {VERSION_COLUMNS}
               FROM storage.file_versions v
              WHERE v.file_id = $1
                AND ($2::int IS NULL OR v.version_num < $2)
              ORDER BY v.version_num DESC
              LIMIT $3"
        ))
        .bind(file_id)
        .bind(before)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(db_err("list_versions"))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn get_version(&self, file_id: Uuid, version_num: i32) -> Result<FileVersion> {
        let row: Option<VersionRow> = sqlx::query_as(&format!(
            "SELECT {VERSION_COLUMNS}
               FROM storage.file_versions v
              WHERE v.file_id = $1 AND v.version_num = $2"
        ))
        .bind(file_id)
        .bind(version_num)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(db_err("get_version"))?;
        row.map(Into::into)
            .ok_or_else(|| version_not_found(file_id, version_num))
    }

    async fn get_version_with_file_name(
        &self,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<(FileVersion, String)> {
        #[derive(sqlx::FromRow)]
        struct Row {
            #[sqlx(flatten)]
            version: VersionRow,
            file_name: String,
        }
        let row: Option<Row> = sqlx::query_as(&format!(
            "SELECT {VERSION_COLUMNS}, f.name AS file_name
               FROM storage.file_versions v
               JOIN storage.files f ON f.id = v.file_id
              WHERE v.file_id = $1 AND v.version_num = $2"
        ))
        .bind(file_id)
        .bind(version_num)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(db_err("get_version_with_file_name"))?;
        row.map(|r| (r.version.into(), r.file_name))
            .ok_or_else(|| version_not_found(file_id, version_num))
    }

    async fn get_version_for_restore(
        &self,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<(FileVersion, Uuid)> {
        #[derive(sqlx::FromRow)]
        struct Row {
            #[sqlx(flatten)]
            version: VersionRow,
            folder_id: Uuid,
        }
        let row: Option<Row> = sqlx::query_as(&format!(
            "SELECT {VERSION_COLUMNS}, f.folder_id
               FROM storage.file_versions v
               JOIN storage.files f ON f.id = v.file_id
              WHERE v.file_id = $1 AND v.version_num = $2
                AND NOT f.is_trashed"
        ))
        .bind(file_id)
        .bind(version_num)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(db_err("get_version_for_restore"))?;
        row.map(|r| (r.version.into(), r.folder_id))
            .ok_or_else(|| version_not_found(file_id, version_num))
    }

    async fn set_label(&self, file_id: Uuid, version_num: i32, label: Option<&str>) -> Result<()> {
        let done = sqlx::query(
            "UPDATE storage.file_versions SET label = $3
              WHERE file_id = $1 AND version_num = $2",
        )
        .bind(file_id)
        .bind(version_num)
        .bind(label)
        .execute(self.pool.as_ref())
        .await
        .map_err(db_err("set_label"))?;
        if done.rows_affected() == 0 {
            return Err(version_not_found(file_id, version_num));
        }
        Ok(())
    }

    async fn delete_version(&self, file_id: Uuid, version_num: i32) -> Result<()> {
        let done = sqlx::query(
            "DELETE FROM storage.file_versions WHERE file_id = $1 AND version_num = $2",
        )
        .bind(file_id)
        .bind(version_num)
        .execute(self.pool.as_ref())
        .await
        .map_err(db_err("delete_version"))?;
        if done.rows_affected() == 0 {
            return Err(version_not_found(file_id, version_num));
        }
        Ok(())
    }

    async fn delete_all_versions(&self, file_id: Uuid) -> Result<u64> {
        // One statement: every row's delete triggers run inside it, so the
        // history, its references and its billed bytes go together or not
        // at all.
        let done = sqlx::query("DELETE FROM storage.file_versions WHERE file_id = $1")
            .bind(file_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(db_err("delete_all_versions"))?;
        Ok(done.rows_affected())
    }

    async fn list_tags(&self, file_id: Uuid, version_num: i32) -> Result<Vec<VersionTag>> {
        // Distinguish "no tags" from "no such version", which must 404.
        let version = self.get_version(file_id, version_num).await?;
        let rows: Vec<TagRow> = sqlx::query_as(
            "SELECT id, version_id, name, created_at, created_by, expires_at
               FROM storage.version_retention_policies
              WHERE version_id = $1
              ORDER BY created_at, id",
        )
        .bind(version.id)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(db_err("list_tags"))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn create_tag(
        &self,
        file_id: Uuid,
        version_num: i32,
        name: &str,
        expires_at: Option<DateTime<Utc>>,
        created_by: Uuid,
    ) -> Result<VersionTag> {
        // INSERT … SELECT so the version lookup and the insert are one
        // statement: a concurrent delete of the version yields no row
        // (NotFound) rather than an FK error.
        let row: Option<TagRow> = sqlx::query_as(
            "INSERT INTO storage.version_retention_policies
                    (version_id, name, expires_at, created_by)
             SELECT v.id, $3, $4, $5
               FROM storage.file_versions v
              WHERE v.file_id = $1 AND v.version_num = $2
             RETURNING id, version_id, name, created_at, created_by, expires_at",
        )
        .bind(file_id)
        .bind(version_num)
        .bind(name)
        .bind(expires_at)
        .bind(created_by)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                DomainError::already_exists("VersionTag", name.to_string())
            } else {
                db_err("create_tag")(e)
            }
        })?;
        row.map(Into::into)
            .ok_or_else(|| version_not_found(file_id, version_num))
    }

    async fn delete_tag(&self, file_id: Uuid, version_num: i32, tag_id: Uuid) -> Result<()> {
        let done = sqlx::query(
            "DELETE FROM storage.version_retention_policies p
              USING storage.file_versions v
              WHERE p.id = $3
                AND p.version_id = v.id
                AND v.file_id = $1 AND v.version_num = $2",
        )
        .bind(file_id)
        .bind(version_num)
        .bind(tag_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(db_err("delete_tag"))?;
        if done.rows_affected() == 0 {
            return Err(DomainError::not_found("VersionTag", tag_id.to_string()));
        }
        Ok(())
    }

    async fn effective_rule_for_file(&self, file_id: Uuid) -> Result<Option<SnapshotRule>> {
        // The LATERAL row is wrapped in a subquery so `RULE_COLUMNS` resolves
        // against the rule alone. Selected straight off the join, `id`,
        // `drive_id` and `folder_id` exist on both `storage.files` and the
        // rule, and Postgres refuses the statement as ambiguous (caught by
        // `GET …/versions/status` in `tests/api/file_versioning.hurl`).
        let row: Option<RuleRow> = sqlx::query_as(&format!(
            "SELECT {RULE_COLUMNS}
               FROM (SELECT r.*
                       FROM storage.files f
                      CROSS JOIN LATERAL
                            storage.resolve_version_snapshot_rule(f.drive_id, f.folder_id) r
                      WHERE f.id = $1) rule"
        ))
        .bind(file_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(db_err("effective_rule_for_file"))?;
        Ok(row.map(Into::into))
    }

    async fn list_snapshot_rules(&self) -> Result<Vec<SnapshotRule>> {
        let rows: Vec<RuleRow> = sqlx::query_as(&format!(
            "SELECT {RULE_COLUMNS}
               FROM storage.version_snapshot_rules
              ORDER BY (folder_id IS NOT NULL), (drive_id IS NOT NULL), created_at, id"
        ))
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(db_err("list_snapshot_rules"))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn upsert_snapshot_rule(&self, rule: &SnapshotRuleInput) -> Result<SnapshotRule> {
        // One unique partial index per scope, so the conflict target has to
        // name the one that matches. The service has already refused a rule
        // with both scopes set (and the table CHECK would too).
        let conflict = match (rule.drive_id, rule.folder_id) {
            (None, None) => "((true)) WHERE drive_id IS NULL AND folder_id IS NULL",
            (Some(_), None) => "(drive_id) WHERE drive_id IS NOT NULL",
            (None, Some(_)) => "(folder_id) WHERE folder_id IS NOT NULL",
            (Some(_), Some(_)) => {
                return Err(DomainError::validation_error(
                    "a snapshot rule is scoped to a drive OR a folder, not both",
                ));
            }
        };
        let row: RuleRow = sqlx::query_as(&format!(
            "INSERT INTO storage.version_snapshot_rules
                    (drive_id, folder_id, snap_on_every_write, snap_min_interval_sec,
                     snap_on_user_change, enabled)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT {conflict} DO UPDATE
                SET snap_on_every_write   = EXCLUDED.snap_on_every_write,
                    snap_min_interval_sec = EXCLUDED.snap_min_interval_sec,
                    snap_on_user_change   = EXCLUDED.snap_on_user_change,
                    enabled               = EXCLUDED.enabled,
                    updated_at            = now()
             RETURNING {RULE_COLUMNS}"
        ))
        .bind(rule.drive_id)
        .bind(rule.folder_id)
        .bind(rule.snap_on_every_write)
        .bind(rule.snap_min_interval_sec)
        .bind(rule.snap_on_user_change)
        .bind(rule.enabled)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| {
            // 23503: the drive or folder named by the scope does not exist.
            let missing_scope = matches!(
                &e,
                sqlx::Error::Database(db) if db.code().as_deref() == Some("23503")
            );
            if missing_scope {
                DomainError::not_found("VersionSnapshotRuleScope", "drive or folder")
            } else {
                db_err("upsert_snapshot_rule")(e)
            }
        })?;
        Ok(row.into())
    }

    async fn delete_snapshot_rule(&self, id: Uuid) -> Result<()> {
        let done = sqlx::query("DELETE FROM storage.version_snapshot_rules WHERE id = $1")
            .bind(id)
            .execute(self.pool.as_ref())
            .await
            .map_err(db_err("delete_snapshot_rule"))?;
        if done.rows_affected() == 0 {
            return Err(DomainError::not_found(
                "VersionSnapshotRule",
                id.to_string(),
            ));
        }
        Ok(())
    }
}
