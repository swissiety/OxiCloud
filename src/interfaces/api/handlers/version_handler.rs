//! `/api/files/{id}/versions…` and `/api/admin/versioning/…`.
//!
//! HTTP only: parse, call the `_with_perms` service method, shape the
//! response. Every permission decision is in `VersionService`.

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::Response,
};
use uuid::Uuid;

use crate::application::dtos::cursor::CursorListResponse;
use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::version_dto::{
    CreateVersionTagDto, DeletedVersionsDto, FileVersionCursor, FileVersionDto,
    FileVersionListQuery, SetVersionLabelDto, SnapshotRuleDto, UpsertSnapshotRuleDto,
    VersionTagDto, VersioningStatusDto,
};
use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, delete, get, post, put};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

/// Mounted under `/api/files` (merged into the files router), so every
/// route inherits that prefix's declaration. None is visitor-reachable: a
/// share visitor sees the shared content, not its history. One `.route()`
/// per verb, since `policy_router` verbs do not chain.
pub fn file_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/{id}/versions", get(list_versions))
        .route("/{id}/versions", delete(delete_all_versions))
        .route("/{id}/versions/status", get(versioning_status))
        .route("/{id}/versions/{version_num}", get(get_version))
        .route("/{id}/versions/{version_num}", delete(delete_version))
        .route(
            "/{id}/versions/{version_num}/content",
            get(download_version),
        )
        .route(
            "/{id}/versions/{version_num}/restore",
            post(restore_version),
        )
        .route("/{id}/versions/{version_num}/label", put(set_label))
        .route("/{id}/versions/{version_num}/tags", get(list_tags))
        .route("/{id}/versions/{version_num}/tags", post(create_tag))
        .route(
            "/{id}/versions/{version_num}/tags/{tag_id}",
            delete(delete_tag),
        )
}

/// Merged into the admin router (`/api/admin`), whose subtree declaration
/// requires the admin role.
pub fn admin_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/versioning/snapshot-rules", get(list_snapshot_rules))
        .route("/versioning/snapshot-rules", put(upsert_snapshot_rule))
        .route(
            "/versioning/snapshot-rules/{rule_id}",
            delete(delete_snapshot_rule),
        )
}

/// A malformed id cannot name a file the caller may see, so it is the same
/// 404 as one they may not: no separate 400 that would tell a prober the
/// shape was wrong rather than the target absent.
fn parse_id(raw: &str, entity: &'static str) -> Result<Uuid, AppError> {
    Uuid::parse_str(raw)
        .map_err(|_| AppError::from(crate::common::errors::DomainError::not_found(entity, raw)))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/versions",
    params(("id" = String, Path, description = "File id"), FileVersionListQuery),
    responses(
        (status = 200, description = "Versions, newest first",
         body = crate::application::dtos::cursor::CursorListResponse<crate::application::dtos::version_dto::FileVersionDto>),
        (status = 404, description = "File not found or not readable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn list_versions(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path(file_id): Path<String>,
    Query(q): Query<FileVersionListQuery>,
) -> Result<Json<CursorListResponse<FileVersionDto>>, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let limit = q.limit_clamped();
    let rows = state
        .version_service
        .list_versions_with_perms(caller.id, file_id, limit, q.before())
        .await?;
    let items = rows.into_iter().map(FileVersionDto::from).collect();
    Ok(Json(CursorListResponse::from_oversized(
        items,
        limit,
        |v| FileVersionCursor {
            before: v.version_num,
        },
    )))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/versions/status",
    params(("id" = String, Path, description = "File id")),
    responses(
        (status = 200, description = "Whether the next write to this file is versioned", body = VersioningStatusDto),
        (status = 404, description = "File not found or not readable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn versioning_status(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path(file_id): Path<String>,
) -> Result<Json<VersioningStatusDto>, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let rule = state
        .version_service
        .effective_rule_with_perms(caller.id, file_id)
        .await?;
    // An enabled rule with every condition off is the OFF switch, so
    // "a rule governs" is not the same as "writes are captured".
    let enabled = rule.as_ref().is_some_and(|r| {
        r.snap_on_every_write || r.snap_on_user_change || r.snap_min_interval_sec.is_some()
    });
    Ok(Json(VersioningStatusDto {
        enabled,
        rule: rule.map(SnapshotRuleDto::from),
    }))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/versions/{version_num}",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
    ),
    responses(
        (status = 200, body = FileVersionDto),
        (status = 404, description = "Not found or not readable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn get_version(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num)): Path<(String, i32)>,
) -> Result<Json<FileVersionDto>, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let v = state
        .version_service
        .get_version_with_perms(caller.id, file_id, version_num)
        .await?;
    Ok(Json(v.into()))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/versions/{version_num}/content",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
    ),
    responses(
        (status = 200, description = "The version's bytes"),
        (status = 404, description = "Not found or not readable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn download_version(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num)): Path<(String, i32)>,
) -> Result<Response, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let (version, file_name, stream) = state
        .version_service
        .open_version_with_perms(caller.id, file_id, version_num)
        .await?;
    // Same disposition builder as the current-content download, so the
    // scriptable-document rule (never `inline`) holds for old content too.
    // The security-header middleware keys its user-content CSP on this
    // header being present.
    let disposition =
        super::file_handler::build_content_disposition(&file_name, &version.mime_type, false);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, &version.mime_type)
        .header(header::CONTENT_LENGTH, version.size)
        .header(header::CONTENT_DISPOSITION, disposition)
        // A version's bytes never change, but its visibility can (a grant
        // revoked), so no shared cache may keep it.
        .header(header::CACHE_CONTROL, "private, no-store")
        .body(Body::from_stream(stream))
        .map_err(|e| AppError::internal_error(format!("version download response: {e}")))
}

#[utoipa::path(
    post,
    path = "/api/files/{id}/versions/{version_num}/restore",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
    ),
    responses(
        (status = 200, description = "Restored; the file's new state", body = FileDto),
        (status = 404, description = "Not found, not writable, or file is in the trash", body = crate::interfaces::errors::ApiErrorBody),
        (status = 507, description = "Quota exceeded", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn restore_version(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num)): Path<(String, i32)>,
) -> Result<Json<FileDto>, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let dto = state
        .version_service
        .restore_version_with_perms(caller.id, file_id, version_num)
        .await?;
    Ok(Json(dto))
}

#[utoipa::path(
    put,
    path = "/api/files/{id}/versions/{version_num}/label",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
    ),
    request_body = SetVersionLabelDto,
    responses(
        (status = 204, description = "Label set or cleared"),
        (status = 400, description = "Label too long", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Not found or not writable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn set_label(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num)): Path<(String, i32)>,
    Json(body): Json<SetVersionLabelDto>,
) -> Result<StatusCode, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    state
        .version_service
        .set_label_with_perms(caller.id, file_id, version_num, body.label)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    delete,
    path = "/api/files/{id}/versions/{version_num}",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
    ),
    responses(
        (status = 204, description = "Version permanently deleted"),
        (status = 404, description = "Not found or not deletable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn delete_version(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num)): Path<(String, i32)>,
) -> Result<StatusCode, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    state
        .version_service
        .delete_version_with_perms(caller.id, file_id, version_num)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    delete,
    path = "/api/files/{id}/versions",
    params(("id" = String, Path, description = "File id")),
    responses(
        (status = 200, description = "Whole history permanently deleted", body = DeletedVersionsDto),
        (status = 404, description = "Not found or not deletable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn delete_all_versions(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path(file_id): Path<String>,
) -> Result<Json<DeletedVersionsDto>, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let deleted = state
        .version_service
        .delete_all_versions_with_perms(caller.id, file_id)
        .await?;
    Ok(Json(DeletedVersionsDto { deleted }))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/versions/{version_num}/tags",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
    ),
    responses(
        (status = 200, body = Vec<VersionTagDto>),
        (status = 404, description = "Not found or not readable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn list_tags(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num)): Path<(String, i32)>,
) -> Result<Json<Vec<VersionTagDto>>, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let tags = state
        .version_service
        .list_tags_with_perms(caller.id, file_id, version_num)
        .await?;
    Ok(Json(tags.into_iter().map(VersionTagDto::from).collect()))
}

#[utoipa::path(
    post,
    path = "/api/files/{id}/versions/{version_num}/tags",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
    ),
    request_body = CreateVersionTagDto,
    responses(
        (status = 201, body = VersionTagDto),
        (status = 400, description = "Empty or too-long name, or expiry in the past", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Not found or not writable", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Tag name already used on this version", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn create_tag(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num)): Path<(String, i32)>,
    Json(body): Json<CreateVersionTagDto>,
) -> Result<(StatusCode, Json<VersionTagDto>), AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let tag = state
        .version_service
        .create_tag_with_perms(caller.id, file_id, version_num, body.name, body.expires_at)
        .await?;
    Ok((StatusCode::CREATED, Json(tag.into())))
}

#[utoipa::path(
    delete,
    path = "/api/files/{id}/versions/{version_num}/tags/{tag_id}",
    params(
        ("id" = String, Path, description = "File id"),
        ("version_num" = i32, Path, description = "Version number"),
        ("tag_id" = String, Path, description = "Tag id"),
    ),
    responses(
        (status = 204, description = "Tag removed"),
        (status = 404, description = "Not found or not writable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "versions"
)]
pub async fn delete_tag(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((file_id, version_num, tag_id)): Path<(String, i32, String)>,
) -> Result<StatusCode, AppError> {
    let file_id = parse_id(&file_id, "File")?;
    let tag_id = parse_id(&tag_id, "VersionTag")?;
    state
        .version_service
        .delete_tag_with_perms(caller.id, file_id, version_num, tag_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── Admin: snapshot rules ─────────────────────────────────────────────────

fn admin_users(
    state: &AppState,
) -> Result<&crate::application::services::auth_application_service::AuthApplicationService, AppError>
{
    state
        .auth_service
        .as_ref()
        .map(|a| a.auth_application_service.as_ref())
        .ok_or_else(|| AppError::internal_error("Authentication unavailable"))
}

#[utoipa::path(
    get,
    path = "/api/admin/versioning/snapshot-rules",
    responses(
        (status = 200, body = Vec<SnapshotRuleDto>),
        (status = 403, description = "Administrator required", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "admin"
)]
pub async fn list_snapshot_rules(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
) -> Result<Json<Vec<SnapshotRuleDto>>, AppError> {
    let rules = state
        .version_service
        .list_snapshot_rules_with_perms(caller.id, admin_users(&state)?)
        .await?;
    Ok(Json(rules.into_iter().map(SnapshotRuleDto::from).collect()))
}

#[utoipa::path(
    put,
    path = "/api/admin/versioning/snapshot-rules",
    request_body = UpsertSnapshotRuleDto,
    responses(
        (status = 200, description = "Rule created or overwritten at its scope", body = SnapshotRuleDto),
        (status = 400, description = "Both scopes set, or non-positive interval", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Administrator required", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Scope drive or folder does not exist", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "admin"
)]
pub async fn upsert_snapshot_rule(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Json(body): Json<UpsertSnapshotRuleDto>,
) -> Result<Json<SnapshotRuleDto>, AppError> {
    let rule = state
        .version_service
        .upsert_snapshot_rule_with_perms(caller.id, admin_users(&state)?, body.into())
        .await?;
    Ok(Json(rule.into()))
}

#[utoipa::path(
    delete,
    path = "/api/admin/versioning/snapshot-rules/{rule_id}",
    params(("rule_id" = String, Path, description = "Rule id")),
    responses(
        (status = 204, description = "Rule deleted"),
        (status = 403, description = "Administrator required", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such rule", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "admin"
)]
pub async fn delete_snapshot_rule(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path(rule_id): Path<String>,
) -> Result<StatusCode, AppError> {
    let rule_id = parse_id(&rule_id, "VersionSnapshotRule")?;
    state
        .version_service
        .delete_snapshot_rule_with_perms(caller.id, admin_users(&state)?, rule_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
