//! File version history (`storage.file_versions`).
//!
//! A version is a superseded content of a file, captured by the
//! `trg_files_capture_version` trigger inside the content-write transaction.
//! It is a read model: the server never constructs one from user input, so the
//! fields are plain data and carry no invariants of their own beyond what the
//! table enforces. See `docs/plan/file-versioning.md`.

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// One superseded content of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    pub id: Uuid,
    pub file_id: Uuid,
    /// Per-file sequence, 1-based, never reused while the file exists.
    pub version_num: i32,
    /// Content hash (manifest `file_hash` for CDC content, `storage.blobs`
    /// hash for legacy whole-file blobs). Holds one reference.
    pub blob_hash: String,
    pub size: u64,
    pub mime_type: String,
    /// Content clock of these bytes: when and by whom they were written.
    pub modified_at: DateTime<Utc>,
    pub modified_by: Option<Uuid>,
    /// Server time at which this content was superseded.
    pub captured_at: DateTime<Utc>,
    pub label: Option<String>,
}

/// A named retention pin on one version (a `storage.version_retention_policies`
/// row with `version_id` set). A tagged version is immune to retention,
/// quota pressure included, until the tag expires or is removed. It does NOT
/// stop an explicit delete by someone allowed to delete the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionTag {
    pub id: Uuid,
    pub version_id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<Uuid>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl VersionTag {
    /// Active = not expired as of `now`.
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|e| e > now)
    }
}

/// Upper bound on a version label or tag name, in characters. Labels are
/// free text shown in the UI; the bound keeps a client from parking
/// megabytes in a metadata column.
pub const VERSION_TEXT_MAX_CHARS: usize = 255;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn tag(expires_at: Option<DateTime<Utc>>) -> VersionTag {
        VersionTag {
            id: Uuid::nil(),
            version_id: Uuid::nil(),
            name: "keep".into(),
            created_at: Utc::now(),
            created_by: None,
            expires_at,
        }
    }

    #[test]
    fn tag_without_expiry_is_always_active() {
        assert!(tag(None).is_active_at(Utc::now()));
    }

    #[test]
    fn tag_is_inactive_from_its_expiry_on() {
        let now = Utc::now();
        assert!(tag(Some(now + Duration::seconds(1))).is_active_at(now));
        assert!(!tag(Some(now)).is_active_at(now));
    }
}
