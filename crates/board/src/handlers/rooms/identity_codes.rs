use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use chrono::{Duration, NaiveDateTime, Utc};

use super::shared::HandlerResult;
use crate::authz::{Authz, Resource, load_role_table};
use crate::dto::rooms::{
    CreateRoomIdentityCodeRequest, CreateRoomIdentityCodeResponse, IssueTokenResponse,
    RedeemRoomIdentityCodeRequest, RoomIdentityCodeView, UpdateRoomIdentityCodeRequest,
    UpdateRoomIdentityCodeResponse,
};
use crate::errors::{AppError, AppResult};
use crate::handlers::{AuthToken, verify_room_token};
use crate::models::room::role::{Capability, ROLE_ADMIN};
use crate::models::{Room, RoomIdentityCode, RoomToken};
use crate::repository::{
    IRoomIdentityCodeRepository, IRoomRepository, RoomAccessRepository, RoomIdentityCodeRepository,
    RoomRepository,
};
use crate::services::token::{MAX_IDENTITY_TTL_SECONDS, MIN_IDENTITY_TTL_SECONDS};
use crate::state::AppState;
use crate::validation::RoomNameValidator;
use uuid::Uuid;

#[utoipa::path(
    post,
    path = "/api/v1/rooms/{name}/identity-codes",
    params(("name" = String, Path, description = "房间名称")),
    request_body = CreateRoomIdentityCodeRequest,
    responses((status = 200, description = "Identity code created", body = CreateRoomIdentityCodeResponse)),
    tag = "rooms"
)]
pub async fn create_identity_code(
    Path(name): Path<String>,
    AuthToken(token): AuthToken,
    State(app_state): State<Arc<AppState>>,
    Json(payload): Json<CreateRoomIdentityCodeRequest>,
) -> HandlerResult<CreateRoomIdentityCodeResponse> {
    let manager = require_manager(&app_state, &name, &token).await?;
    let code = validate_identity_code(&payload.code)?;
    let (identity_code, code) = mint_identity_code(
        &app_state,
        &manager.room,
        &payload.role,
        Some(code),
        payload.expires_in_secs,
        Some(manager.jti),
    )
    .await?;
    Ok(Json(CreateRoomIdentityCodeResponse {
        identity_code,
        code,
    }))
}

/// 铸造一条房间身份码：校验角色存在、按角色规则计算过期、Argon2 落库。
/// `requested_code = None` 时由服务端生成随机码；明文仅在返回值中出现一次。
/// 房间级创建与平台管理端点共用本核心。
pub(crate) async fn mint_identity_code(
    app_state: &AppState,
    room: &Room,
    role_key: &str,
    requested_code: Option<String>,
    expires_in_secs: Option<i64>,
    created_by_jti: Option<String>,
) -> AppResult<(RoomIdentityCodeView, String)> {
    let room_id = room
        .id
        .ok_or_else(|| AppError::internal("Room id missing"))?;
    let role_key = role_key.trim();
    ensure_role_exists(app_state, room, room_id, role_key).await?;
    let expires_at = identity_code_expiry(app_state, room, role_key, expires_in_secs)?;
    let code = match requested_code {
        Some(code) => code,
        None => Uuid::new_v4().simple().to_string()[..12].to_owned(),
    };
    let hash = app_state
        .password_hash_service()
        .hash(code.clone())
        .await
        .map_err(|e| AppError::internal(format!("Failed to protect identity code: {e}")))?;
    let now = Utc::now().naive_utc();
    let created = RoomIdentityCodeRepository::new(app_state.db_pool.clone())
        .create(&RoomIdentityCode {
            id: None,
            room_id,
            code_hash: hash,
            role_key: role_key.to_owned(),
            expires_at,
            revoked_at: None,
            created_by_jti,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|e| AppError::internal(format!("Failed to create identity code: {e}")))?;
    Ok((code_view(created, None), code))
}

#[utoipa::path(
    get,
    path = "/api/v1/rooms/{name}/identity-codes",
    params(("name" = String, Path, description = "房间名称")),
    responses((status = 200, description = "Room identity codes", body = [RoomIdentityCodeView])),
    tag = "rooms"
)]
pub async fn list_identity_codes(
    Path(name): Path<String>,
    AuthToken(token): AuthToken,
    State(app_state): State<Arc<AppState>>,
) -> HandlerResult<Vec<RoomIdentityCodeView>> {
    let manager = require_manager(&app_state, &name, &token).await?;
    let codes = RoomIdentityCodeRepository::new(app_state.db_pool.clone())
        .list_by_room(manager.room_id)
        .await
        .map_err(|e| AppError::internal(format!("Failed to list identity codes: {e}")))?;
    Ok(Json(
        codes
            .into_iter()
            .map(|code| code_view(code, manager.identity_code_id))
            .collect(),
    ))
}

#[utoipa::path(
    patch,
    path = "/api/v1/rooms/{name}/identity-codes/{id}",
    params(("name" = String, Path, description = "房间名称"), ("id" = i64, Path, description = "身份码 ID")),
    request_body = UpdateRoomIdentityCodeRequest,
    responses((status = 200, description = "Identity code updated", body = UpdateRoomIdentityCodeResponse)),
    tag = "rooms"
)]
pub async fn update_identity_code(
    Path((name, id)): Path<(String, i64)>,
    AuthToken(token): AuthToken,
    State(app_state): State<Arc<AppState>>,
    Json(payload): Json<UpdateRoomIdentityCodeRequest>,
) -> HandlerResult<UpdateRoomIdentityCodeResponse> {
    let manager = require_manager(&app_state, &name, &token).await?;
    let room = manager.room;
    let room_id = manager.room_id;
    if payload.disable && (payload.code.is_some() || payload.expires_in_secs.is_some()) {
        return Err(AppError::validation(
            "disable cannot be combined with reset or expiry update",
        ));
    }
    if !payload.disable && payload.code.is_none() && payload.expires_in_secs.is_none() {
        return Err(AppError::validation(
            "provide code, expires_in_secs, or disable",
        ));
    }
    let code_repo = RoomIdentityCodeRepository::new(app_state.db_pool.clone());
    let current = code_repo
        .find_by_id(room_id, id)
        .await
        .map_err(|e| AppError::internal(format!("Failed to load identity code: {e}")))?
        .ok_or_else(|| AppError::not_found("Room identity code"))?;
    if payload.disable {
        let revoked = code_repo
            .revoke_and_revoke_sessions(room_id, id)
            .await
            .map_err(|e| AppError::internal(format!("Failed to disable identity code: {e}")))?;
        if !revoked {
            return Err(AppError::conflict("Identity code is already disabled"));
        }
        let updated = code_repo
            .find_by_id(room_id, id)
            .await
            .map_err(|e| AppError::internal(e.to_string()))?
            .ok_or_else(|| AppError::not_found("Room identity code"))?;
        return Ok(Json(UpdateRoomIdentityCodeResponse {
            identity_code: code_view(updated, manager.identity_code_id),
            code: None,
        }));
    }
    let expires_at = identity_code_expiry(
        &app_state,
        &room,
        &current.role_key,
        payload.expires_in_secs,
    )?;
    if let Some(raw_code) = payload.code {
        let code = validate_identity_code(&raw_code)?;
        let hash = app_state
            .password_hash_service()
            .hash(code.clone())
            .await
            .map_err(|e| AppError::internal(format!("Failed to protect identity code: {e}")))?;
        let updated = code_repo
            .reset_and_revoke_sessions(room_id, id, hash, expires_at)
            .await
            .map_err(|e| AppError::internal(format!("Failed to reset identity code: {e}")))?;
        return Ok(Json(UpdateRoomIdentityCodeResponse {
            identity_code: code_view(updated, manager.identity_code_id),
            code: Some(code),
        }));
    }
    let updated = code_repo
        .update_expiry(room_id, id, expires_at)
        .await
        .map_err(|e| AppError::internal(format!("Failed to update identity code: {e}")))?;
    Ok(Json(UpdateRoomIdentityCodeResponse {
        identity_code: code_view(updated, manager.identity_code_id),
        code: None,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/rooms/{name}/identity-codes/redeem",
    params(("name" = String, Path, description = "房间名称")),
    request_body = RedeemRoomIdentityCodeRequest,
    responses((status = 200, description = "Room access token issued", body = IssueTokenResponse)),
    tag = "rooms"
)]
pub async fn redeem_identity_code(
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
    State(app_state): State<Arc<AppState>>,
    Json(payload): Json<RedeemRoomIdentityCodeRequest>,
) -> HandlerResult<IssueTokenResponse> {
    use crate::services::GuardScope;

    RoomNameValidator::validate_identifier(&name)?;
    let code = validate_identity_code(&payload.code)?;
    let room = RoomRepository::new(app_state.db_pool.clone())
        .find_by_name(&name)
        .await
        .map_err(|e| AppError::internal(format!("Failed to load room: {e}")))?
        .ok_or_else(|| AppError::room_not_found(&name))?;
    if room.is_expired() {
        return Err(AppError::room_expired(name));
    }
    if !room.can_enter() {
        return Err(AppError::authentication("Room cannot be entered"));
    }
    let room_id = room
        .id
        .ok_or_else(|| AppError::internal("Room id missing"))?;
    let client_key = crate::client_ip(&headers).to_owned();
    app_state
        .attempt_guard()
        .check(GuardScope::IdentityCode(room_id), &client_key)?;
    let now = Utc::now().naive_utc();
    let code_repo = RoomIdentityCodeRepository::new(app_state.db_pool.clone());
    let codes = code_repo
        .list_by_room(room_id)
        .await
        .map_err(|e| AppError::internal(format!("Failed to load identity codes: {e}")))?;
    let identity_code = match find_matching_identity_code(&app_state, code, codes, now).await {
        Ok(matched) => {
            app_state
                .attempt_guard()
                .record_success(GuardScope::IdentityCode(room_id), &client_key);
            matched
        }
        Err(error) => {
            let (failed_count, lockout_secs) = app_state
                .attempt_guard()
                .record_failure(GuardScope::IdentityCode(room_id), &client_key);
            if lockout_secs.is_some() {
                return Err(AppError::too_many_requests(format!(
                    "Too many failed attempts ({failed_count} attempts). Identity code redemption temporarily locked."
                )));
            }
            return Err(error);
        }
    };
    ensure_role_exists(&app_state, &room, room_id, &identity_code.role_key).await?;
    let ttl = identity_code.expires_at - now;
    let (token, claims) = app_state
        .token_service()
        .issue_with_ttl(&room, &identity_code.role_key, ttl)
        .map_err(|e| AppError::authentication(format!("Cannot redeem identity code: {e}")))?;
    let identity_code_id = identity_code
        .id
        .ok_or_else(|| AppError::internal("Identity code id missing"))?;
    let record = RoomToken::new(
        claims.room_id,
        claims.jti.clone(),
        &identity_code.role_key,
        claims.expires_at(),
    )
    .with_identity_code_id(identity_code_id);
    let granted = RoomAccessRepository::new(app_state.db_pool.clone())
        .grant_new_session(room_id, &record, None, now)
        .await
        .map_err(|e| AppError::internal(format!("Failed to persist identity-code session: {e}")))?;
    if !granted {
        return Err(AppError::authentication("Room cannot be entered"));
    }
    let role_table = load_role_table(
        &app_state.roles_cache,
        &app_state.db_pool,
        room_id,
        room.roles_version,
    )
    .await?;
    Ok(Json(IssueTokenResponse {
        token,
        expires_at: claims.expires_at(),
        claims,
        capabilities: role_table
            .grants(&identity_code.role_key)
            .unwrap_or_default()
            .to_vec(),
        refresh_token: None,
        refresh_token_expires_at: None,
    }))
}

struct IdentityCodeManager {
    room: Room,
    room_id: i64,
    jti: String,
    identity_code_id: Option<i64>,
}

async fn require_manager(
    app_state: &Arc<AppState>,
    name: &str,
    token: &str,
) -> Result<IdentityCodeManager, AppError> {
    RoomNameValidator::validate_identifier(name)?;
    let verified = verify_room_token(app_state.clone(), name, token).await?;
    let room_id = verified
        .room
        .id
        .ok_or_else(|| AppError::internal("Room id missing"))?;
    Authz::for_claims(app_state, &verified.room, &verified.claims)
        .await?
        .require(Capability::RoomRolesManage, &Resource::Room { room_id })?;
    Ok(IdentityCodeManager {
        room: verified.room,
        room_id,
        jti: verified.record.jti,
        identity_code_id: verified.record.identity_code_id,
    })
}

async fn ensure_role_exists(
    app_state: &AppState,
    room: &Room,
    room_id: i64,
    role_key: &str,
) -> Result<(), AppError> {
    if role_key.is_empty() {
        return Err(AppError::validation("role must not be empty"));
    }
    let roles = load_role_table(
        &app_state.roles_cache,
        &app_state.db_pool,
        room_id,
        room.roles_version,
    )
    .await?;
    if !roles.contains_key(role_key) {
        return Err(AppError::validation(
            "Requested role does not exist in this room",
        ));
    }
    Ok(())
}

pub(crate) fn identity_code_expiry(
    app_state: &AppState,
    room: &Room,
    role_key: &str,
    requested_secs: Option<i64>,
) -> Result<NaiveDateTime, AppError> {
    if role_key == ROLE_ADMIN {
        if requested_secs.is_some() {
            return Err(AppError::validation(
                "admin identity code expiry follows the room lifetime",
            ));
        }
        // Rooms without expiry get a far-future admin code (100 years).
        return Ok(room
            .expire_at
            .unwrap_or_else(|| Utc::now().naive_utc() + Duration::days(365 * 100)));
    }
    let seconds = requested_secs.unwrap_or_else(|| app_state.session_ttl().num_seconds());
    if !(MIN_IDENTITY_TTL_SECONDS..=MAX_IDENTITY_TTL_SECONDS).contains(&seconds) {
        return Err(AppError::validation(format!(
            "expires_in_secs must be between {MIN_IDENTITY_TTL_SECONDS} and {MAX_IDENTITY_TTL_SECONDS} seconds"
        )));
    }
    let expiry = Utc::now().naive_utc() + Duration::seconds(seconds);
    Ok(room
        .expire_at
        .map_or(expiry, |room_expiry| expiry.min(room_expiry)))
}

async fn find_matching_identity_code(
    app_state: &AppState,
    code: String,
    codes: Vec<RoomIdentityCode>,
    now: NaiveDateTime,
) -> Result<RoomIdentityCode, AppError> {
    for candidate in codes
        .into_iter()
        .filter(|candidate| candidate.is_active_at(now))
    {
        let valid = app_state
            .password_hash_service()
            .verify(code.clone(), candidate.code_hash.clone())
            .await
            .map_err(|e| AppError::internal(format!("Failed to verify identity code: {e}")))?;
        if valid {
            return Ok(candidate);
        }
    }
    Err(AppError::authentication("Invalid identity code"))
}

pub(crate) fn validate_identity_code(raw: &str) -> Result<String, AppError> {
    let code = raw.trim();
    let valid_chars = code
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    let jwt_shape = code.split('.').count() == 3 && code.split('.').all(|part| !part.is_empty());
    if !(6..=128).contains(&code.len()) || !code.is_ascii() || !valid_chars || jwt_shape {
        return Err(AppError::validation(
            "identity code must be 6-128 ASCII characters using letters, digits, _, -, or . and must not be a JWT",
        ));
    }
    Ok(code.to_owned())
}

fn code_view(
    code: RoomIdentityCode,
    current_identity_code_id: Option<i64>,
) -> RoomIdentityCodeView {
    let id = code.id.unwrap_or_default();
    RoomIdentityCodeView {
        id,
        role: code.role_key,
        expires_at: code.expires_at,
        revoked_at: code.revoked_at,
        created_at: code.created_at,
        updated_at: code.updated_at,
        is_current: current_identity_code_id == Some(id),
    }
}
