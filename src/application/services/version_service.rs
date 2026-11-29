//! File version history: list, download, restore, label, tag, delete.
//!
//! Capture is not here. It happens in the database, inside the content-write
//! transaction (`trg_files_capture_version`), so no write path can skip it and
//! no Rust code can race it. This service only reads and prunes what the
//! trigger recorded, and every method is `_with_perms`.
//!
//! Permission per operation, on the FILE the version belongs to:
//!
//! | operation                         | permission |
//! |-----------------------------------|------------|
//! | list, get, download, list tags    | `Read`     |
//! | restore, label, tag create/delete | `Update`   |
//! | delete one version / whole history| `Delete`   |
//!
//! Delete needs `Delete`, not `Update`, because it is irreversible: an editor
//! who may overwrite a file may not thereby erase what it used to say.
//! Denials go through `AuthorizationEngine::require`, which audits them and
//! returns `NotFound`, so a version of a file the caller cannot see is
//! indistinguishable from one that does not exist.

use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::Stream;
use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::ports::authorization_ports::{AdminCallerPort, AuthorizationEngine};
use crate::application::ports::file_ports::StoredBlob;
use crate::application::ports::version_ports::{
    FileVersionRepositoryPort, SnapshotRule, SnapshotRuleInput,
};
use crate::application::services::file_upload_service::FileUploadService;
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::common::errors::{DomainError, Result};
use crate::domain::entities::file_version::{FileVersion, VERSION_TEXT_MAX_CHARS, VersionTag};
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::infrastructure::repositories::pg::FileVersionPgRepository;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

pub type VersionByteStream =
    Pin<Box<dyn Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send>>;

pub struct VersionService {
    repo: Arc<FileVersionPgRepository>,
    authorization: Arc<PgAclEngine>,
    blobs: Arc<BlobHandler>,
    /// Restore is a content write. It goes through the same method as a
    /// delta-upload update so it gets the same cache invalidation, lifecycle
    /// hooks (thumbnails, search, live updates), billing and Recent entry,
    /// instead of a second copy of that sequence that would drift.
    uploads: Arc<FileUploadService>,
    quota: Arc<StorageUsageService>,
}

impl VersionService {
    pub fn new(
        repo: Arc<FileVersionPgRepository>,
        authorization: Arc<PgAclEngine>,
        blobs: Arc<BlobHandler>,
        uploads: Arc<FileUploadService>,
        quota: Arc<StorageUsageService>,
    ) -> Self {
        Self {
            repo,
            authorization,
            blobs,
            uploads,
            quota,
        }
    }

    async fn require(&self, caller_id: Uuid, permission: Permission, file_id: Uuid) -> Result<()> {
        self.authorization
            .require(
                Subject::User(caller_id),
                permission,
                Resource::File(file_id),
            )
            .await
    }

    // ── Read ──────────────────────────────────────────────────────────────

    /// Newest first. Fetches `limit + 1` so the caller can tell whether a
    /// next page exists (`CursorListResponse::from_oversized`).
    pub async fn list_versions_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        limit: usize,
        before: Option<i32>,
    ) -> Result<Vec<FileVersion>> {
        self.require(caller_id, Permission::Read, file_id).await?;
        self.repo
            .list_versions(file_id, limit.saturating_add(1), before)
            .await
    }

    pub async fn get_version_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<FileVersion> {
        self.require(caller_id, Permission::Read, file_id).await?;
        self.repo.get_version(file_id, version_num).await
    }

    /// The version's metadata, its file's current name, and its bytes. The
    /// stream reads through the manifest-aware `BlobHandler::read_blob_stream`,
    /// the same reader a normal download uses, so CDC and legacy content
    /// both work.
    pub async fn open_version_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<(FileVersion, String, VersionByteStream)> {
        self.require(caller_id, Permission::Read, file_id).await?;
        let (version, file_name) = self
            .repo
            .get_version_with_file_name(file_id, version_num)
            .await?;
        let stream = self.blobs.read_blob_stream(&version.blob_hash).await?;
        Ok((version, file_name, stream))
    }

    /// The rule that decides whether the next write to this file is
    /// captured. `None` = versioning is off for it.
    pub async fn effective_rule_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
    ) -> Result<Option<SnapshotRule>> {
        self.require(caller_id, Permission::Read, file_id).await?;
        self.repo.effective_rule_for_file(file_id).await
    }

    // ── Restore ───────────────────────────────────────────────────────────

    /// Make version `version_num` the file's current content again.
    ///
    /// This is a NEW content write, not a rewind: the current content is
    /// captured as a version by the trigger (when a rule says so), the
    /// restored bytes get a fresh content clock, and every client sees an
    /// ordinary update. Nothing is lost, so a restore can always be undone
    /// by restoring the version it just created.
    pub async fn restore_version_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<FileDto> {
        self.require(caller_id, Permission::Update, file_id).await?;
        let (version, folder_id) = self
            .repo
            .get_version_for_restore(file_id, version_num)
            .await?;

        // Quota: charge the full size of the restored content. That is the
        // worst case, reached when the current content is captured as a
        // version and so stays billed. It over-reserves by the current size
        // when no rule captures, which can refuse a restore that would just
        // fit; never the other way round. Same fused user-envelope + drive
        // check as an upload.
        self.quota
            .check_upload_quotas_by_folder(caller_id, folder_id, version.size)
            .await?;

        // The write consumes one reference on the content it installs. Take
        // it now; `update_file_content_by_id_with_perms` releases it on every
        // failure path. The version's own reference keeps the content alive
        // in the meantime, so this cannot hit content GC has reclaimed.
        self.blobs.add_reference(&version.blob_hash).await?;

        let dto = self
            .uploads
            .update_file_content_by_id_with_perms(
                caller_id,
                &file_id.to_string(),
                StoredBlob {
                    hash: version.blob_hash.clone(),
                    size: version.size,
                    is_new_blob: false,
                },
                // Fresh content clock (NOW()). The restored bytes are being
                // written now; reusing `version.modified_at` would date the
                // newest content older than the version it supersedes, and
                // mtime-based sync clients could then skip it.
                None,
                // No compare-and-swap: a restore is an explicit "make this
                // the current content", whatever the current content is.
                // The superseded bytes are captured, so nothing is lost.
                None,
            )
            .await?;

        tracing::info!(
            target: "audit",
            event = "file_version.restored",
            caller_id = %caller_id,
            file_id = %file_id,
            version_num,
            "file version restored"
        );
        Ok(dto)
    }

    // ── Label and tags ────────────────────────────────────────────────────

    pub async fn set_label_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
        label: Option<String>,
    ) -> Result<()> {
        self.require(caller_id, Permission::Update, file_id).await?;
        let label = normalize_text(label, "label")?;
        self.repo
            .set_label(file_id, version_num, label.as_deref())
            .await
    }

    pub async fn list_tags_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<Vec<VersionTag>> {
        self.require(caller_id, Permission::Read, file_id).await?;
        self.repo.list_tags(file_id, version_num).await
    }

    pub async fn create_tag_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
        name: String,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<VersionTag> {
        self.require(caller_id, Permission::Update, file_id).await?;
        let Some(name) = normalize_text(Some(name), "tag name")? else {
            return Err(DomainError::validation_error("tag name must not be empty"));
        };
        if expires_at.is_some_and(|e| e <= Utc::now()) {
            return Err(DomainError::validation_error(
                "tag expires_at must be in the future",
            ));
        }
        self.repo
            .create_tag(file_id, version_num, &name, expires_at, caller_id)
            .await
    }

    pub async fn delete_tag_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
        tag_id: Uuid,
    ) -> Result<()> {
        self.require(caller_id, Permission::Update, file_id).await?;
        self.repo.delete_tag(file_id, version_num, tag_id).await
    }

    // ── Permanent delete ──────────────────────────────────────────────────

    /// Drop one version now, bypassing retention and any tag on it. The
    /// delete triggers release its blob reference and its billed bytes in
    /// the same statement; the content itself is reclaimed by GC once
    /// nothing else references it.
    pub async fn delete_version_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<()> {
        self.require(caller_id, Permission::Delete, file_id).await?;
        self.repo.delete_version(file_id, version_num).await?;
        tracing::info!(
            target: "audit",
            event = "file_version.deleted",
            caller_id = %caller_id,
            file_id = %file_id,
            version_num,
            "file version permanently deleted"
        );
        Ok(())
    }

    /// Drop a file's whole history now. The file itself is untouched.
    pub async fn delete_all_versions_with_perms(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
    ) -> Result<u64> {
        self.require(caller_id, Permission::Delete, file_id).await?;
        let removed = self.repo.delete_all_versions(file_id).await?;
        tracing::info!(
            target: "audit",
            event = "file_version.history_deleted",
            caller_id = %caller_id,
            file_id = %file_id,
            removed,
            "file version history permanently deleted"
        );
        Ok(removed)
    }

    // ── Snapshot rules (system administration) ────────────────────────────

    pub async fn list_snapshot_rules_with_perms<C: AdminCallerPort>(
        &self,
        caller_id: Uuid,
        users: &C,
    ) -> Result<Vec<SnapshotRule>> {
        users
            .require_admin_caller(self.authorization.as_ref(), caller_id)
            .await?;
        self.repo.list_snapshot_rules().await
    }

    pub async fn upsert_snapshot_rule_with_perms<C: AdminCallerPort>(
        &self,
        caller_id: Uuid,
        users: &C,
        rule: SnapshotRuleInput,
    ) -> Result<SnapshotRule> {
        users
            .require_admin_caller(self.authorization.as_ref(), caller_id)
            .await?;
        validate_rule(&rule)?;
        let saved = self.repo.upsert_snapshot_rule(&rule).await?;
        tracing::info!(
            target: "audit",
            event = "file_version.rule_saved",
            caller_id = %caller_id,
            rule_id = %saved.id,
            drive_id = ?saved.drive_id,
            folder_id = ?saved.folder_id,
            enabled = saved.enabled,
            "version snapshot rule saved"
        );
        Ok(saved)
    }

    pub async fn delete_snapshot_rule_with_perms<C: AdminCallerPort>(
        &self,
        caller_id: Uuid,
        users: &C,
        rule_id: Uuid,
    ) -> Result<()> {
        users
            .require_admin_caller(self.authorization.as_ref(), caller_id)
            .await?;
        self.repo.delete_snapshot_rule(rule_id).await?;
        tracing::info!(
            target: "audit",
            event = "file_version.rule_deleted",
            caller_id = %caller_id,
            rule_id = %rule_id,
            "version snapshot rule deleted"
        );
        Ok(())
    }
}

/// Trim; empty becomes `None`; refuse over-long text.
fn normalize_text(value: Option<String>, what: &str) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > VERSION_TEXT_MAX_CHARS {
        return Err(DomainError::validation_error(format!(
            "{what} must be at most {VERSION_TEXT_MAX_CHARS} characters"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

/// Same constraints as the table, checked first so the caller gets a 400
/// that names the problem instead of a constraint-violation 500.
fn validate_rule(rule: &SnapshotRuleInput) -> Result<()> {
    if rule.drive_id.is_some() && rule.folder_id.is_some() {
        return Err(DomainError::validation_error(
            "a snapshot rule is scoped to a drive OR a folder, not both",
        ));
    }
    if rule.snap_min_interval_sec.is_some_and(|s| s <= 0) {
        return Err(DomainError::validation_error(
            "snap_min_interval_sec must be positive",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> SnapshotRuleInput {
        SnapshotRuleInput {
            drive_id: None,
            folder_id: None,
            snap_on_every_write: true,
            snap_min_interval_sec: None,
            snap_on_user_change: false,
            enabled: true,
        }
    }

    #[test]
    fn rule_with_both_scopes_is_refused() {
        let r = SnapshotRuleInput {
            drive_id: Some(Uuid::new_v4()),
            folder_id: Some(Uuid::new_v4()),
            ..rule()
        };
        assert!(validate_rule(&r).is_err());
    }

    #[test]
    fn non_positive_interval_is_refused() {
        for s in [0, -1] {
            let r = SnapshotRuleInput {
                snap_min_interval_sec: Some(s),
                ..rule()
            };
            assert!(validate_rule(&r).is_err(), "{s}");
        }
        assert!(validate_rule(&rule()).is_ok());
    }

    #[test]
    fn text_is_trimmed_and_blank_clears() {
        assert_eq!(
            normalize_text(Some("  v1 ".into()), "x").unwrap(),
            Some("v1".into())
        );
        assert_eq!(normalize_text(Some("   ".into()), "x").unwrap(), None);
        assert_eq!(normalize_text(None, "x").unwrap(), None);
    }

    #[test]
    fn over_long_text_is_refused_by_characters_not_bytes() {
        let at_limit = "é".repeat(VERSION_TEXT_MAX_CHARS);
        assert!(normalize_text(Some(at_limit), "x").is_ok());
        let over = "a".repeat(VERSION_TEXT_MAX_CHARS + 1);
        assert!(normalize_text(Some(over), "x").is_err());
    }
}
