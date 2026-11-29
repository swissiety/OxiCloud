//! Persistence port for file version history.
//!
//! Every method is scoped by `file_id`, including the tag operations: a
//! `(file_id, version_num, tag_id)` triple that does not line up is
//! `NotFound`, never a write to some other file's version. Looking a tag up by
//! `tag_id` alone after checking the caller against the file in the URL
//! would let a caller with Update on one file edit tags on any file whose
//! tag id they knew.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::common::errors::Result;
use crate::domain::entities::file_version::{FileVersion, VersionTag};

/// The governing snapshot rule at a scope, as stored. `drive_id` and
/// `folder_id` both `None` = the global rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRule {
    pub id: Uuid,
    pub drive_id: Option<Uuid>,
    pub folder_id: Option<Uuid>,
    pub snap_on_every_write: bool,
    pub snap_min_interval_sec: Option<i32>,
    pub snap_on_user_change: bool,
    pub enabled: bool,
}

/// What an upsert writes. The scope picks the row (one per scope, enforced
/// by unique partial indexes); the rest overwrites it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRuleInput {
    pub drive_id: Option<Uuid>,
    pub folder_id: Option<Uuid>,
    pub snap_on_every_write: bool,
    pub snap_min_interval_sec: Option<i32>,
    pub snap_on_user_change: bool,
    pub enabled: bool,
}

pub trait FileVersionRepositoryPort: Send + Sync {
    /// Versions of `file_id`, newest first, strictly older than `before`
    /// (a `version_num`) when given. Returns up to `limit` rows; callers
    /// over-fetch by one to detect a next page.
    async fn list_versions(
        &self,
        file_id: Uuid,
        limit: usize,
        before: Option<i32>,
    ) -> Result<Vec<FileVersion>>;

    /// One version, or `NotFound`.
    async fn get_version(&self, file_id: Uuid, version_num: i32) -> Result<FileVersion>;

    /// The version plus its file's current name, for a download's
    /// `Content-Disposition`.
    async fn get_version_with_file_name(
        &self,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<(FileVersion, String)>;

    /// The version plus the folder of its file, for a restore. `NotFound`
    /// when the version is absent OR the file is trashed: restoring content
    /// into a trashed file would be an invisible write.
    async fn get_version_for_restore(
        &self,
        file_id: Uuid,
        version_num: i32,
    ) -> Result<(FileVersion, Uuid)>;

    /// Set or clear the label. `NotFound` when the version is absent.
    async fn set_label(&self, file_id: Uuid, version_num: i32, label: Option<&str>) -> Result<()>;

    /// Permanently delete one version. The delete triggers release its blob
    /// reference and its bytes on the drive in the same statement; tags on it
    /// cascade. `NotFound` when absent.
    async fn delete_version(&self, file_id: Uuid, version_num: i32) -> Result<()>;

    /// Permanently delete a file's whole history. Returns the number of
    /// versions removed (0 is not an error: the history is empty either way).
    async fn delete_all_versions(&self, file_id: Uuid) -> Result<u64>;

    async fn list_tags(&self, file_id: Uuid, version_num: i32) -> Result<Vec<VersionTag>>;

    /// `NotFound` when the version is absent, `AlreadyExists` when the
    /// version already carries a tag of that name.
    async fn create_tag(
        &self,
        file_id: Uuid,
        version_num: i32,
        name: &str,
        expires_at: Option<DateTime<Utc>>,
        created_by: Uuid,
    ) -> Result<VersionTag>;

    /// `NotFound` unless the tag exists on that version of that file.
    async fn delete_tag(&self, file_id: Uuid, version_num: i32, tag_id: Uuid) -> Result<()>;

    /// The rule that governs capture for this file right now, through the
    /// same `storage.resolve_version_snapshot_rule` the trigger calls.
    /// `None` = no enabled rule, versioning is off here.
    async fn effective_rule_for_file(&self, file_id: Uuid) -> Result<Option<SnapshotRule>>;

    async fn list_snapshot_rules(&self) -> Result<Vec<SnapshotRule>>;

    /// Insert or overwrite the rule at the input's scope.
    async fn upsert_snapshot_rule(&self, rule: &SnapshotRuleInput) -> Result<SnapshotRule>;

    /// `NotFound` when absent.
    async fn delete_snapshot_rule(&self, id: Uuid) -> Result<()>;
}
