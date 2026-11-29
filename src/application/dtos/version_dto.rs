//! Wire shapes for `/api/files/{id}/versions` and
//! `/api/admin/versioning/snapshot-rules`.
//!
//! `blob_hash` is deliberately NOT on the wire. A content hash is a
//! capability in the dedup layer (instant upload proves possession by hash),
//! so handing it to everyone with Read on a file would let them claim that
//! content elsewhere. The current-content `FileDto` already exposes
//! `content_hash` to the same audience, but a version's hash adds content
//! the caller may never have seen on the current file.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::application::dtos::cursor::{CursorQuery, PageCursor};
use crate::application::ports::version_ports::{SnapshotRule, SnapshotRuleInput};
use crate::domain::entities::file_version::{FileVersion, VersionTag};

#[derive(Debug, Serialize, ToSchema)]
pub struct FileVersionDto {
    pub id: Uuid,
    pub file_id: Uuid,
    pub version_num: i32,
    pub size: u64,
    pub mime_type: String,
    /// When these bytes were written (their content clock).
    pub modified_at: DateTime<Utc>,
    /// Who wrote these bytes, when known.
    pub modified_by: Option<Uuid>,
    /// When these bytes were superseded and kept as this version.
    pub captured_at: DateTime<Utc>,
    pub label: Option<String>,
}

impl From<FileVersion> for FileVersionDto {
    fn from(v: FileVersion) -> Self {
        Self {
            id: v.id,
            file_id: v.file_id,
            version_num: v.version_num,
            size: v.size,
            mime_type: v.mime_type,
            modified_at: v.modified_at,
            modified_by: v.modified_by,
            captured_at: v.captured_at,
            label: v.label,
        }
    }
}

/// Keyset cursor: versions are listed newest first by `version_num`, which
/// is unique per file, so it alone is a total order.
#[derive(Debug, Serialize, Deserialize)]
pub struct FileVersionCursor {
    pub before: i32,
}
impl PageCursor for FileVersionCursor {}

#[derive(Debug, Deserialize, IntoParams)]
pub struct FileVersionListQuery {
    /// Maximum items per page (1–200, default 50).
    #[serde(default = "CursorQuery::default_limit")]
    pub limit: u32,
    /// Opaque cursor from a previous response.
    pub cursor: Option<String>,
}

impl FileVersionListQuery {
    pub fn limit_clamped(&self) -> usize {
        self.limit.clamp(1, 200) as usize
    }

    /// Undecodable cursor → first page, per the `PageCursor` contract.
    pub fn before(&self) -> Option<i32> {
        self.cursor
            .as_deref()
            .and_then(FileVersionCursor::decode)
            .map(|c| c.before)
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetVersionLabelDto {
    /// New label; `null` or blank clears it. At most 255 characters.
    pub label: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VersionTagDto {
    pub id: Uuid,
    pub version_id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<Uuid>,
    pub expires_at: Option<DateTime<Utc>>,
    /// False once `expires_at` has passed; the retention job removes it.
    pub is_active: bool,
}

impl From<VersionTag> for VersionTagDto {
    fn from(t: VersionTag) -> Self {
        let is_active = t.is_active_at(Utc::now());
        Self {
            id: t.id,
            version_id: t.version_id,
            name: t.name,
            created_at: t.created_at,
            created_by: t.created_by,
            expires_at: t.expires_at,
            is_active,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateVersionTagDto {
    /// Unique per version. At most 255 characters.
    pub name: String,
    /// Absent or `null` = keep until the tag is removed.
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DeletedVersionsDto {
    pub deleted: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SnapshotRuleDto {
    pub id: Uuid,
    /// Set for a drive-scoped rule.
    pub drive_id: Option<Uuid>,
    /// Set for a folder-scoped rule (applies to the whole subtree).
    pub folder_id: Option<Uuid>,
    pub snap_on_every_write: bool,
    pub snap_min_interval_sec: Option<i32>,
    pub snap_on_user_change: bool,
    pub enabled: bool,
}

impl From<SnapshotRule> for SnapshotRuleDto {
    fn from(r: SnapshotRule) -> Self {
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

/// Effective capture rule for one file. `rule` absent = versioning is off.
#[derive(Debug, Serialize, ToSchema)]
pub struct VersioningStatusDto {
    pub enabled: bool,
    pub rule: Option<SnapshotRuleDto>,
}

/// PUT body. Both scope ids absent = the global rule. At most one may be
/// set. The rule at that scope is created or overwritten.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpsertSnapshotRuleDto {
    pub drive_id: Option<Uuid>,
    pub folder_id: Option<Uuid>,
    pub snap_on_every_write: bool,
    pub snap_min_interval_sec: Option<i32>,
    #[serde(default)]
    pub snap_on_user_change: bool,
    pub enabled: bool,
}

impl From<UpsertSnapshotRuleDto> for SnapshotRuleInput {
    fn from(d: UpsertSnapshotRuleDto) -> Self {
        Self {
            drive_id: d.drive_id,
            folder_id: d.folder_id,
            snap_on_every_write: d.snap_on_every_write,
            snap_min_interval_sec: d.snap_min_interval_sec,
            snap_on_user_change: d.snap_on_user_change,
            enabled: d.enabled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hash is a dedup capability; see the module doc. A field added to
    /// the DTO "for the UI" would hand it to every reader of the file.
    #[test]
    fn version_dto_never_carries_the_content_hash() {
        let dto = FileVersionDto::from(FileVersion {
            id: Uuid::nil(),
            file_id: Uuid::nil(),
            version_num: 1,
            blob_hash: "a".repeat(64),
            size: 3,
            mime_type: "text/plain".into(),
            modified_at: Utc::now(),
            modified_by: None,
            captured_at: Utc::now(),
            label: None,
        });
        let json = serde_json::to_string(&dto).unwrap();
        assert!(!json.contains(&"a".repeat(64)), "{json}");
        assert!(!json.contains("hash"), "{json}");
    }

    #[test]
    fn cursor_round_trips_and_garbage_means_first_page() {
        let q = FileVersionListQuery {
            limit: 10,
            cursor: Some(FileVersionCursor { before: 7 }.encode()),
        };
        assert_eq!(q.before(), Some(7));
        let q = FileVersionListQuery {
            limit: 10,
            cursor: Some("not-a-cursor".into()),
        };
        assert_eq!(q.before(), None);
    }
}
