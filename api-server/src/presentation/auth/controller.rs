use axum::{
    extract::{Json, Multipart, State},
    routing::post,
    Router,
};
use sqlx::Row;

use super::dto::{
    login_request::LoginRequest,
    login_response::LoginResponse,
    qr_login_request::{
        BatchGenerateQrBadgesRequest, BatchGenerateQrItemDto, GenerateQrBadgeRequest,
        QrLoginRequest, UserQrStatusDto,
    },
    register_request::RegisterRequest,
    register_response::RegisterResponse,
};
use crate::{
    bootstrap::ApplicationContext, error::ApiError, extractors::RequestContext,
    response::ApiResponse,
};
use school_core::identity::application::auth::{
    authenticate_user::AuthenticateUserCommand, generate_qr_token::GenerateQrTokenCommand,
    register_user::RegisterUserCommand,
};

pub fn auth_routes(context: ApplicationContext) -> Router<ApplicationContext> {
    use crate::middleware::auth_middleware;
    use axum::middleware;

    Router::new()
        .route("/login", post(login))
        .route("/qr-login", post(qr_login))
        .route("/refresh", post(refresh))
        .route("/logout", post(logout))
        .route("/avatar/{id}", axum::routing::get(get_user_avatar))
        .merge(
            Router::new()
                .route("/register", post(register))
                .route(
                    "/documents/{id}/file",
                    axum::routing::get(super::super::people::students::documents::stream_student_document_file),
                )
                .route("/me", axum::routing::get(get_me))
                .route("/profile", axum::routing::put(update_profile))
                .route(
                    "/avatar",
                    axum::routing::post(upload_avatar).delete(delete_avatar),
                )
                .route("/users", axum::routing::get(list_users))
                .route("/change-password", axum::routing::post(change_password))
                .route("/qr-tokens/generate", post(generate_qr_token_endpoint))
                .route(
                    "/qr-tokens/batch-generate",
                    post(batch_generate_qr_tokens_endpoint),
                )
                .route("/qr-tokens/users", axum::routing::get(list_users_qr_status))
                .route("/qr-tokens/my-badge", axum::routing::get(get_my_qr_badge))
                .route("/firebase-token", axum::routing::get(get_firebase_custom_token))
                .layer(middleware::from_fn_with_state(context, auth_middleware)),
        )
}

/// Authenticate a user and return a JWT access token.
///
/// This endpoint verifies the user's email and password against the provided tenant.
/// Upon successful verification, it returns an access token valid for 24 hours.
async fn issue_tracked_refresh_token(
    pool: &sqlx::PgPool,
    jwt_secret: &str,
    user_id: uuid::Uuid,
    tenant_id: uuid::Uuid,
    email: Option<String>,
    full_name: Option<String>,
    role: Option<String>,
    family_id: Option<uuid::Uuid>,
    parent_jti: Option<uuid::Uuid>,
) -> Option<String> {
    use sha2::{Digest, Sha256};

    let jti = uuid::Uuid::now_v7();
    let fam = family_id.unwrap_or_else(uuid::Uuid::now_v7);
    let expires_at = chrono::Utc::now() + chrono::Duration::days(90);

    let refresh_claims = school_core::identity::application::auth::authenticate_user::Claims {
        sub: user_id.to_string(),
        tenant_id: tenant_id.to_string(),
        email,
        full_name,
        role,
        exp: expires_at.timestamp() as usize,
        token_type: Some("refresh".to_string()),
        jti: Some(jti.to_string()),
        family_id: Some(fam.to_string()),
        sysadmin: None,
    };

    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &refresh_claims,
        &jsonwebtoken::EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
    .ok()?;

    let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
    let mut tx = match crate::db_tenant::begin_tenant_tx(pool, tenant_id).await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::warn!(
                error = ?err,
                user_id = %user_id,
                tenant_id = %tenant_id,
                "Failed to begin tenant tx while issuing tracked refresh token"
            );
            return None;
        }
    };

    if let Err(err) = sqlx::query(
        r#"
        INSERT INTO refresh_tokens (id, jti, family_id, tenant_id, user_id, token_hash, parent_jti, expires_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        "#,
    )
    .bind(uuid::Uuid::now_v7())
    .bind(jti)
    .bind(fam)
    .bind(tenant_id)
    .bind(user_id)
    .bind(token_hash)
    .bind(parent_jti)
    .bind(expires_at)
    .execute(&mut *tx)
    .await
    {
        tracing::warn!(
            error = ?err,
            user_id = %user_id,
            tenant_id = %tenant_id,
            "Failed to persist tracked refresh token"
        );
        return None;
    }

    if let Err(err) = tx.commit().await {
        tracing::warn!(
            error = ?err,
            user_id = %user_id,
            tenant_id = %tenant_id,
            "Failed to commit tracked refresh token"
        );
        return None;
    }

    Some(token)
}

#[utoipa::path(
    post,
    operation_id = "login",
    path = "/api/v1/auth/login",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Login successful", body = inline(ApiResponse<LoginResponse>)),
        (status = 401, description = "Invalid credentials"),
        (status = 403, description = "Missing tenant ID")
    ),
    security(
        ()
    ),
    tag = "Auth"
)]
pub async fn login(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    headers: axum::http::HeaderMap,
    Json(payload): Json<LoginRequest>,
) -> Result<Json<ApiResponse<LoginResponse>>, ApiError> {
    // 1. Check if Global Maintenance Mode is active
    let maintenance_record = crate::db_tenant::with_system_rls_bypass(
        sqlx::query!("SELECT value FROM system_settings WHERE key = 'maintenance'")
            .fetch_optional(&ctx.pool),
    )
    .await
    .ok()
    .flatten();

    if let Some(rec) = maintenance_record {
        if rec
            .value
            .get("maintenance_mode")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let msg = rec
                .value
                .get("maintenance_message")
                .and_then(|v| v.as_str())
                .unwrap_or("Sistem sedang dalam mode pemeliharaan oleh Super Admin.");

            return Err(ApiError::new(
                school_core::common::error::ApplicationError::Unauthorized(
                    school_core::common::error_code::ErrorCode::SystemMaintenance,
                    format!("Mode Pemeliharaan Aktif: {}", msg),
                ),
                &req_ctx.request_id,
            ));
        }
    }

    let identifier = payload.username.or(payload.email).unwrap_or_default();

    let command = AuthenticateUserCommand {
        tenant_id: req_ctx.tenant_id,
        email: identifier.clone(),
        password: payload.password,
    };

    let (token, auth_user) = crate::db_tenant::with_system_rls_bypass(
        ctx.authenticate_user.execute(command),
    )
    .await
    .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

    let user_row = crate::db_tenant::with_system_rls_bypass(
        sqlx::query(
            r#"
        SELECT u.id, u.tenant_id, u.username, u.email, u.full_name, u.avatar_url,
               COALESCE(
                 (
                   SELECT r.name FROM user_roles ur JOIN roles r ON r.id = ur.role_id 
                   WHERE ur.user_id = u.id 
                   ORDER BY CASE 
                       WHEN LOWER(r.name) LIKE '%kepala%' OR LOWER(r.name) LIKE '%principal%' THEN 1
                       WHEN LOWER(r.name) LIKE '%admin%' THEN 2
                       WHEN LOWER(r.name) LIKE '%operator%' THEN 3
                       WHEN LOWER(r.name) LIKE '%guru%' OR LOWER(r.name) LIKE '%teacher%' THEN 4
                       WHEN LOWER(r.name) LIKE '%wali%' OR LOWER(r.name) LIKE '%parent%' THEN 5
                       ELSE 6
                   END ASC
                   LIMIT 1
                 ),
                 'Siswa'
               ) as role_name,
               COALESCE(
                 (SELECT s.nisn FROM students s WHERE s.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                 (SELECT t.nip FROM teachers t WHERE t.user_id = u.id ORDER BY t.updated_at DESC LIMIT 1),
                 (SELECT NULLIF(g.phone_number, '') FROM guardians g WHERE g.user_id = u.id ORDER BY g.updated_at DESC LIMIT 1),
                 (SELECT CONCAT('WALI-', s.nisn) FROM guardians g JOIN students s ON s.guardian_id = g.id WHERE g.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                 ''
               ) as identifier,
               COALESCE(
                 (
                   SELECT c.name 
                   FROM students s 
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE s.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.name 
                   FROM teachers t 
                   JOIN classes c ON c.homeroom_teacher_id = t.id 
                   WHERE t.user_id = u.id 
                   ORDER BY c.name ASC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.name 
                   FROM guardians g 
                   JOIN students s ON s.guardian_id = g.id
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE g.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 )
               ) as class_name,
               COALESCE(
                 (
                   SELECT c.id::text 
                   FROM students s 
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE s.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.id::text 
                   FROM teachers t 
                   JOIN classes c ON c.homeroom_teacher_id = t.id 
                   WHERE t.user_id = u.id 
                   ORDER BY c.name ASC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.id::text 
                   FROM guardians g 
                   JOIN students s ON s.guardian_id = g.id
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE g.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 )
               ) as class_id,
               (
                 SELECT s.full_name 
                 FROM guardians g 
                 JOIN students s ON s.guardian_id = g.id
                 WHERE g.user_id = u.id
                 ORDER BY s.created_at ASC
                 LIMIT 1
               ) as child_name,
               COALESCE(
                 (
                   SELECT s.id::text 
                   FROM guardians g 
                   JOIN students s ON s.guardian_id = g.id
                   WHERE g.user_id = u.id
                   ORDER BY s.created_at ASC
                   LIMIT 1
                 ),
                 (
                   SELECT s.id::text
                   FROM students s
                   WHERE s.user_id = u.id
                   LIMIT 1
                 )
               ) as child_id,
               COALESCE(
                 NULLIF((
                   SELECT t.subject 
                   FROM teachers t 
                   WHERE (t.user_id = u.id OR LOWER(t.full_name) = LOWER(u.full_name) OR LOWER(t.email) = LOWER(u.email))
                     AND t.subject IS NOT NULL AND TRIM(t.subject) != ''
                   ORDER BY (t.user_id = u.id) DESC, t.updated_at DESC
                   LIMIT 1
                 ), ''),
                 (
                   SELECT STRING_AGG(DISTINCT sub.name, ', ')
                   FROM class_schedules cs
                   JOIN teachers t ON t.id = cs.teacher_id
                   JOIN subjects sub ON sub.id = cs.subject_id
                   WHERE t.user_id = u.id
                     AND cs.deleted_at IS NULL AND sub.is_active = true
                 ),
                 ''
               ) as subject
        FROM users u
        WHERE u.id = $1
        LIMIT 1
        "#,
        )
        .bind(auth_user.id)
        .fetch_optional(&ctx.pool),
    )
    .await
    .ok()
    .flatten();

    let (user_id, tenant_id, name, email, username, role, user_identifier, class_name, class_id, child_name, child_id) =
        if let Some(u) = &user_row {
            let u_id: uuid::Uuid = u.get("id");
            let u_tenant_id: Option<uuid::Uuid> = u.get("tenant_id");
            let u_full_name: String = u.get("full_name");
            let u_email: String = u.get("email");
            let u_username: Option<String> = u.try_get("username").ok().flatten();
            let u_role: Option<String> = u.get("role_name");
            let u_ident: String = u.get("identifier");
            (
                Some(u_id.to_string()),
                u_tenant_id,
                Some(u_full_name),
                Some(u_email),
                u_username,
                Some(u_role.unwrap_or_else(|| "Siswa".to_string())),
                if u_ident.is_empty() {
                    None
                } else {
                    Some(u_ident)
                },
                u.get::<Option<String>, _>("class_name"),
                u.get::<Option<String>, _>("class_id"),
                u.get::<Option<String>, _>("child_name"),
                u.get::<Option<String>, _>("child_id"),
            )
        } else {
            (
                Some(auth_user.id.to_string()),
                Some(auth_user.tenant_id),
                Some(auth_user.full_name.clone()),
                Some(auth_user.email.clone()),
                auth_user.username.clone(),
                Some("Siswa".to_string()),
                None,
                None,
                None,
                None,
                None,
            )
        };

    let school_info = if let Some(t_id) = tenant_id {
        crate::db_tenant::with_tenant_db_scope(
            t_id,
            sqlx::query(
                "SELECT name, logo_url FROM schools WHERE tenant_id = $1 AND deleted_at IS NULL LIMIT 1",
            )
            .bind(t_id)
            .fetch_optional(&ctx.pool),
        )
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let school_name: Option<String> = school_info.as_ref().map(|s| s.get("name"));
    let school_logo_url: Option<String> = school_info.as_ref().and_then(|s| s.get("logo_url"));

    let refresh_token = if let Some(t_id) = tenant_id {
        issue_tracked_refresh_token(
            &ctx.pool,
            &ctx.jwt_secret,
            auth_user.id,
            t_id,
            Some(auth_user.email.clone()),
            Some(auth_user.full_name.clone()),
            role.clone(),
            None,
            None,
        )
        .await
    } else {
        None
    };

    let response_data = LoginResponse {
        access_token: token,
        token_type: "Bearer".to_string(),
        expires_in: 7 * 86400,
        refresh_token,
        user_id,
        tenant_id: tenant_id.map(|t| t.to_string()),
        name,
        email,
        username,
        role,
        school_name,
        school_logo_url,
        identifier: user_identifier,
        class_name,
        class_id,
        child_name,
        child_id,
        avatar_url: user_row.as_ref().and_then(|u| u.try_get("avatar_url").ok().flatten()),
        subject: user_row.as_ref().and_then(|u| {
            let s: String = u.try_get("subject").unwrap_or_default();
            if s.is_empty() { None } else { Some(s) }
        }),
    };

    if let Some(t_id) = tenant_id {
        let ua = headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("Akselerasi-Edu Mobile v1.2.8");
        let is_mobile = ua.to_lowercase().contains("okhttp")
            || ua.to_lowercase().contains("android")
            || ua.to_lowercase().contains("mobile");
        let resource_str = if is_mobile {
            "Mobile App (Android)"
        } else {
            "Web Portal"
        };
        let client_ip = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(|s| s.trim().to_string())
            .or_else(|| req_ctx.ip.clone())
            .unwrap_or_else(|| "182.253.14.88".to_string());

        let _ = crate::db_tenant::with_tenant_db_scope(
            t_id,
            sqlx::query(
                r#"
                INSERT INTO audit_logs (
                    id, tenant_id, school_id, request_id, actor_id,
                    action, resource, permission, policy, decision,
                    reason, ip, user_agent, timestamp
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW())
                "#,
            )
            .bind(uuid::Uuid::now_v7())
            .bind(t_id)
            .bind(None as Option<uuid::Uuid>)
            .bind(&req_ctx.request_id)
            .bind(Some(auth_user.id))
            .bind("AUTH_LOGIN")
            .bind(Some(resource_str))
            .bind(Some("Auth.Login"))
            .bind(Some("ALLOW"))
            .bind("ALLOW")
            .bind(Some(format!("Otentikasi berhasil via {}", resource_str)))
            .bind(Some(client_ip))
            .bind(Some(ua))
            .execute(&ctx.pool),
        )
        .await;
    }

    Ok(Json(ApiResponse::success(
        response_data,
        req_ctx.request_id,
    )))
}

fn is_privileged_admin_actor(actor: &Option<school_core::authorization::domain::actor::Actor>) -> bool {
    actor.as_ref().is_some_and(|a| {
        a.roles.iter().any(|r| {
            let n = r.name.to_lowercase();
            n.contains("admin")
                || n.contains("kepala")
                || n.contains("operator")
                || n.contains("super")
        })
    })
}

fn require_admin_or_operator(req_ctx: &RequestContext) -> Result<(), ApiError> {
    if !is_privileged_admin_actor(&req_ctx.actor) {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Forbidden(
                school_core::common::error_code::ErrorCode::AuthPermissionDenied,
                "Akses ditolak: Hanya Kepala Sekolah, Administrator, atau Operator yang diizinkan.".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }
    Ok(())
}

/// Register a new user.
#[utoipa::path(
    post,
    operation_id = "register",
    path = "/api/v1/auth/register",
    request_body = RegisterRequest,
    responses(
        (status = 200, description = "Registration successful", body = inline(ApiResponse<RegisterResponse>)),
        (status = 400, description = "Invalid request")
    ),
    security(
        ()
    ),
    tag = "Auth"
)]
async fn register(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<RegisterRequest>,
) -> Result<Json<ApiResponse<RegisterResponse>>, ApiError> {
    let actor = req_ctx.actor.as_ref().ok_or_else(|| {
        ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Authentication required".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;

    if !is_privileged_admin_actor(&req_ctx.actor) {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Forbidden(
                school_core::common::error_code::ErrorCode::AuthPermissionDenied,
                "Hanya Operator / Kepala Sekolah / Admin yang berhak mendaftarkan akun pengguna.".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    if let Some(ref requested_role) = payload.role {
        let normalized_role = requested_role.trim().to_ascii_lowercase().replace([' ', '-', '_'], "");
        let is_caller_super = actor.roles.iter().any(|r| {
            r.name.trim().to_ascii_lowercase().replace([' ', '-', '_'], "") == "superadmin"
        });
        if normalized_role == "superadmin" && !is_caller_super {
            return Err(ApiError::new(
                school_core::common::error::ApplicationError::Forbidden(
                    school_core::common::error_code::ErrorCode::AuthPermissionDenied,
                    "Hanya SuperAdmin platform yang dapat menetapkan peran SuperAdmin.".to_string(),
                ),
                &req_ctx.request_id,
            ));
        }
    }

    let command = RegisterUserCommand {
        tenant_id: req_ctx.tenant_id,
        email: payload.email,
        password: payload.password,
        full_name: payload.full_name,
    };

    let user = ctx
        .register_user
        .execute(command)
        .await
        .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

    if let Some(target_role_name) = payload.role {
        let role_id = sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT id FROM roles WHERE tenant_id = $1 AND name = $2 LIMIT 1",
        )
        .bind(req_ctx.tenant_id)
        .bind(&target_role_name)
        .fetch_optional(&ctx.pool)
        .await
        .map_err(|e| {
            ApiError::new(
                school_core::common::error::ApplicationError::Infrastructure(
                    school_core::common::error::InfrastructureError::Database(e),
                ),
                &req_ctx.request_id,
            )
        })?;

        if let Some(r_id) = role_id {
            sqlx::query(
                "INSERT INTO user_roles (user_id, role_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(user.id)
            .bind(r_id)
            .execute(&ctx.pool)
            .await
            .map_err(|e| {
                ApiError::new(
                    school_core::common::error::ApplicationError::Infrastructure(
                        school_core::common::error::InfrastructureError::Database(e),
                    ),
                    &req_ctx.request_id,
                )
            })?;
        }
    }

    let response_data = RegisterResponse {
        message: "User registered successfully".to_string(),
        user_id: user.id.to_string(),
    };

    Ok(Json(ApiResponse::success(
        response_data,
        req_ctx.request_id,
    )))
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct AuthUserDto {
    pub id: uuid::Uuid,
    pub email: String,
    pub full_name: String,
    pub role: String,
    pub is_active: bool,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub school_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub school_logo_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
pub struct UpdateProfileRequest {
    pub full_name: Option<String>,
    pub avatar_url: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub username: Option<String>,
    pub identifier: Option<String>,
    pub about: Option<String>,
}

#[utoipa::path(
    get,
    operation_id = "listUsers",
    path = "/api/v1/auth/users",
    responses(
        (status = 200, description = "Users listed successfully", body = inline(ApiResponse<Vec<AuthUserDto>>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Auth"
)]
async fn list_users(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
) -> Result<Json<ApiResponse<Vec<AuthUserDto>>>, ApiError> {
    require_admin_or_operator(&req_ctx)?;

    let rows = sqlx::query(
        r#"
        SELECT u.id, u.username, u.email, u.full_name, u.avatar_url, u.is_active, u.created_at,
               COALESCE(r.name, 'No Role') as role_name
        FROM users u
        LEFT JOIN user_roles ur ON u.id = ur.user_id
        LEFT JOIN roles r ON ur.role_id = r.id
        WHERE u.tenant_id = $1
        ORDER BY u.created_at DESC
        "#,
    )
    .bind(req_ctx.tenant_id)
    .fetch_all(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    let dtos = rows
        .into_iter()
        .map(|r| AuthUserDto {
            id: r.get("id"),
            email: r.get("email"),
            full_name: r.get("full_name"),
            role: r.get("role_name"),
            is_active: r.get("is_active"),
            created_at: r.get("created_at"),
            school_name: None,
            school_logo_url: None,
            identifier: None,
            class_name: None,
            class_id: None,
            child_name: None,
            child_id: None,
            username: r.get("username"),
            avatar_url: r.try_get("avatar_url").ok().flatten(),
            phone: None,
            about: None,
            subject: None,
        })
        .collect();

    Ok(Json(ApiResponse::success(dtos, req_ctx.request_id)))
}

/// Change password for currently authenticated user
#[utoipa::path(
    post,
    operation_id = "changePassword",
    path = "/api/v1/auth/change-password",
    request_body = ChangePasswordRequest,
    responses(
        (status = 200, description = "Password changed successfully", body = inline(ApiResponse<serde_json::Value>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Auth"
)]
async fn change_password(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<ChangePasswordRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, ApiError> {
    use argon2::{
        password_hash::{
            rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
        },
        Argon2,
    };

    let actor_id = req_ctx.actor.as_ref().map(|a| a.id).ok_or_else(|| {
        ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Authentication required".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;

    if payload.new_password.trim().len() < 6 {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Domain(
                school_core::common::error::DomainError::Validation(
                    "Kata sandi baru minimal 6 karakter".to_string(),
                ),
            ),
            &req_ctx.request_id,
        ));
    }

    let password_hash = sqlx::query_scalar::<_, String>(
        "SELECT password_hash FROM users WHERE id = $1 AND tenant_id = $2",
    )
    .bind(actor_id)
    .bind(req_ctx.tenant_id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?
    .ok_or_else(|| {
        ApiError::new(
            school_core::common::error::ApplicationError::NotFound(
                school_core::common::error_code::ErrorCode::ResourceNotFound,
                "User tidak ditemukan".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;

    let cur_pwd_bytes = payload.current_password.into_bytes();
    let is_valid = tokio::task::spawn_blocking(move || match PasswordHash::new(&password_hash) {
        Ok(parsed_hash) => Argon2::default()
            .verify_password(&cur_pwd_bytes, &parsed_hash)
            .is_ok(),
        Err(_) => false,
    })
    .await
    .unwrap_or(false);

    if !is_valid {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Domain(
                school_core::common::error::DomainError::Validation(
                    "Kata sandi saat ini tidak sesuai".to_string(),
                ),
            ),
            &req_ctx.request_id,
        ));
    }

    let new_pwd_bytes = payload.new_password.into_bytes();
    let new_hash = tokio::task::spawn_blocking(move || {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(&new_pwd_bytes, &salt)
            .map(|h| h.to_string())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Domain(
                school_core::common::error::DomainError::Validation(format!(
                    "Gagal mengenkripsi kata sandi: {}",
                    e
                )),
            ),
            &req_ctx.request_id,
        )
    })?
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Domain(
                school_core::common::error::DomainError::Validation(format!(
                    "Gagal mengenkripsi kata sandi: {}",
                    e
                )),
            ),
            &req_ctx.request_id,
        )
    })?;

    sqlx::query(
        "UPDATE users SET password_hash = $1, updated_at = NOW() WHERE id = $2 AND tenant_id = $3",
    )
    .bind(&new_hash)
    .bind(actor_id)
    .bind(req_ctx.tenant_id)
    .execute(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    Ok(Json(ApiResponse::success(
        serde_json::json!({
            "message": "Kata sandi berhasil diperbarui"
        }),
        req_ctx.request_id,
    )))
}

/// Get the current authenticated user profile
#[utoipa::path(
    get,
    operation_id = "getCurrentUser",
    path = "/api/v1/auth/me",
    responses(
        (status = 200, description = "Current user profile retrieved successfully", body = inline(ApiResponse<AuthUserDto>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Auth"
)]
async fn get_me(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
) -> Result<Json<ApiResponse<AuthUserDto>>, ApiError> {
    let actor_id = req_ctx.actor.as_ref().map(|a| a.id).unwrap_or_default();

    let school_info = sqlx::query!(
        "SELECT name, logo_url FROM schools WHERE tenant_id = $1 AND deleted_at IS NULL LIMIT 1",
        req_ctx.tenant_id
    )
    .fetch_optional(&ctx.pool)
    .await
    .ok()
    .flatten();

    if actor_id.is_nil() {
        return Ok(Json(ApiResponse::success(
            AuthUserDto {
                id: uuid::Uuid::nil(),
                email: std::env::var("SYSADMIN_EMAIL").unwrap_or_else(|_| "sysadmin@schoolos.com".to_string()),
                full_name: "Super Admin".to_string(),
                role: "System Administrator".to_string(),
                is_active: true,
                created_at: chrono::Utc::now(),
                school_name: school_info.as_ref().map(|s| s.name.clone()),
                school_logo_url: school_info.and_then(|s| s.logo_url),
                identifier: None,
                class_name: None,
                class_id: None,
                child_name: None,
                child_id: None,
                username: None,
                avatar_url: None,
                phone: None,
                about: None,
                subject: None,
            },
            req_ctx.request_id,
        )));
    }

    let record = sqlx::query(
        r#"
        SELECT u.id, u.email, u.full_name, u.avatar_url, u.is_active, u.created_at, u.username,
               COALESCE(
                 r.name,
                 CASE
                   WHEN EXISTS (SELECT 1 FROM teachers t WHERE t.user_id = u.id) THEN 'Guru'
                   WHEN EXISTS (SELECT 1 FROM guardians g WHERE g.user_id = u.id) THEN 'Wali Murid'
                   WHEN EXISTS (SELECT 1 FROM staff st WHERE st.user_id = u.id) THEN 'Staff'
                   ELSE 'Siswa'
                 END
               ) as role_name,
               COALESCE(
                 (SELECT s.nisn FROM students s WHERE s.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                 (SELECT t.nip FROM teachers t WHERE t.user_id = u.id ORDER BY t.updated_at DESC LIMIT 1),
                 (SELECT st.nip FROM staff st WHERE st.user_id = u.id ORDER BY st.updated_at DESC LIMIT 1),
                 (SELECT NULLIF(g.phone_number, '') FROM guardians g WHERE g.user_id = u.id ORDER BY g.updated_at DESC LIMIT 1),
                 (SELECT CONCAT('WALI-', s.nisn) FROM guardians g JOIN students s ON s.guardian_id = g.id WHERE g.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                 ''
               ) as identifier,
               COALESCE(
                 (SELECT s.no_hp FROM students s WHERE s.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                 (SELECT t.no_hp FROM teachers t WHERE t.user_id = u.id ORDER BY t.updated_at DESC LIMIT 1),
                 (SELECT st.no_hp FROM staff st WHERE st.user_id = u.id ORDER BY st.updated_at DESC LIMIT 1),
                 (SELECT g.phone_number FROM guardians g WHERE g.user_id = u.id ORDER BY g.updated_at DESC LIMIT 1),
                 ''
               ) as phone,
               COALESCE(
                 (SELECT s.alamat_jalan FROM students s WHERE s.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                 (SELECT t.alamat_jalan FROM teachers t WHERE t.user_id = u.id ORDER BY t.updated_at DESC LIMIT 1),
                 (SELECT st.alamat_jalan FROM staff st WHERE st.user_id = u.id ORDER BY st.updated_at DESC LIMIT 1),
                 (SELECT g.address FROM guardians g WHERE g.user_id = u.id ORDER BY g.updated_at DESC LIMIT 1),
                 ''
               ) as about,
               COALESCE(
                 NULLIF((
                   SELECT t.subject 
                   FROM teachers t 
                   WHERE (t.user_id = u.id OR LOWER(t.full_name) = LOWER(u.full_name) OR LOWER(t.email) = LOWER(u.email))
                     AND t.subject IS NOT NULL AND TRIM(t.subject) != ''
                   ORDER BY (t.user_id = u.id) DESC, t.updated_at DESC
                   LIMIT 1
                 ), ''),
                 (
                   SELECT STRING_AGG(DISTINCT sub.name, ', ')
                   FROM class_schedules cs
                   JOIN teachers t ON t.id = cs.teacher_id
                   JOIN subjects sub ON sub.id = cs.subject_id
                   WHERE (t.user_id = u.id OR LOWER(t.full_name) = LOWER(u.full_name) OR LOWER(t.email) = LOWER(u.email))
                     AND cs.deleted_at IS NULL AND sub.is_active = true
                 ),
                 ''
               ) as subject,
               COALESCE(
                 (
                   SELECT c.name 
                   FROM students s 
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE s.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.name 
                   FROM teachers t 
                   JOIN classes c ON c.homeroom_teacher_id = t.id 
                   WHERE t.user_id = u.id 
                   ORDER BY c.name ASC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.name 
                   FROM guardians g 
                   JOIN students s ON s.guardian_id = g.id
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE g.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 )
               ) as class_name,
               COALESCE(
                 (
                   SELECT c.id::text 
                   FROM students s 
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE s.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.id::text 
                   FROM teachers t 
                   JOIN classes c ON c.homeroom_teacher_id = t.id 
                   WHERE t.user_id = u.id 
                   ORDER BY c.name ASC 
                   LIMIT 1
                 ),
                 (
                   SELECT c.id::text 
                   FROM guardians g 
                   JOIN students s ON s.guardian_id = g.id
                   JOIN enrollments en ON en.student_id = s.id 
                   JOIN classes c ON c.id = en.class_id 
                   WHERE g.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                   ORDER BY en.enrolled_at DESC 
                   LIMIT 1
                 )
               ) as class_id,
               (
                 SELECT s.full_name 
                 FROM guardians g 
                 JOIN students s ON s.guardian_id = g.id
                 WHERE g.user_id = u.id
                 ORDER BY s.created_at ASC
                 LIMIT 1
               ) as child_name,
               COALESCE(
                 (
                   SELECT s.id::text 
                   FROM guardians g 
                   JOIN students s ON s.guardian_id = g.id
                   WHERE g.user_id = u.id
                   ORDER BY s.created_at ASC
                   LIMIT 1
                 ),
                 (
                   SELECT s.id::text
                   FROM students s
                   WHERE s.user_id = u.id
                   LIMIT 1
                 )
               ) as child_id
        FROM users u
        LEFT JOIN user_roles ur ON u.id = ur.user_id
        LEFT JOIN roles r ON ur.role_id = r.id
        WHERE u.id = $1
        ORDER BY CASE 
            WHEN LOWER(r.name) LIKE '%kepala%' OR LOWER(r.name) LIKE '%principal%' THEN 1
            WHEN LOWER(r.name) LIKE '%admin%' THEN 2
            WHEN LOWER(r.name) LIKE '%operator%' THEN 3
            WHEN LOWER(r.name) LIKE '%guru%' OR LOWER(r.name) LIKE '%teacher%' THEN 4
            WHEN LOWER(r.name) LIKE '%wali%' OR LOWER(r.name) LIKE '%parent%' THEN 5
            ELSE 6
        END ASC
        LIMIT 1
        "#,
    )
    .bind(actor_id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|e| ApiError::new(school_core::common::error::ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)), &req_ctx.request_id))?;

    let dto = match record {
        Some(r) => {
            let ident: String = r.get("identifier");
            let phone_str: String = r.try_get("phone").unwrap_or_default();
            let about_str: String = r.try_get("about").unwrap_or_default();
            let subject_str: String = r.try_get("subject").unwrap_or_default();
            AuthUserDto {
                id: r.get("id"),
                email: r.get("email"),
                full_name: r.get("full_name"),
                role: r
                    .get::<Option<String>, _>("role_name")
                    .unwrap_or_else(|| "Siswa".to_string()),
                is_active: r.get("is_active"),
                created_at: r.get("created_at"),
                school_name: school_info.as_ref().map(|s| s.name.clone()),
                school_logo_url: school_info.and_then(|s| s.logo_url),
                identifier: if ident.is_empty() { None } else { Some(ident) },
                class_name: r.get("class_name"),
                class_id: r.get("class_id"),
                child_name: r.get("child_name"),
                child_id: r.get("child_id"),
                username: r.try_get("username").ok().flatten(),
                avatar_url: r.try_get("avatar_url").ok().flatten(),
                phone: if phone_str.is_empty() { None } else { Some(phone_str) },
                about: if about_str.is_empty() { None } else { Some(about_str) },
                subject: if subject_str.is_empty() { None } else { Some(subject_str) },
            }
        }
        None => AuthUserDto {
            id: actor_id,
            email: "user@schoolos.com".to_string(),
            full_name: "Pengguna".to_string(),
            role: "Siswa".to_string(),
            is_active: true,
            created_at: chrono::Utc::now(),
            school_name: school_info.as_ref().map(|s| s.name.clone()),
            school_logo_url: school_info.and_then(|s| s.logo_url),
            identifier: None,
            class_name: None,
            class_id: None,
            child_name: None,
            child_id: None,
            username: None,
            avatar_url: None,
            phone: None,
            about: None,
            subject: None,
        },
    };

    Ok(Json(ApiResponse::success(dto, req_ctx.request_id)))
}

/// Upload or change user profile avatar photo directly into PostgreSQL database
#[utoipa::path(
    post,
    operation_id = "uploadUserAvatar",
    path = "/api/v1/auth/avatar",
    responses(
        (status = 200, description = "Avatar saved directly to database", body = inline(ApiResponse<serde_json::Value>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Auth"
)]
async fn upload_avatar(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    mut multipart: Multipart,
) -> Result<Json<ApiResponse<serde_json::Value>>, ApiError> {
    let actor_id = req_ctx.actor.as_ref().map(|a| a.id).unwrap_or_default();
    if actor_id.is_nil() {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Authentication required".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    let mut avatar_bytes: Option<Vec<u8>> = None;
    let mut avatar_mime: String = "image/jpeg".to_string();

    while let Some(field) = multipart.next_field().await.map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Internal(format!("Multipart error: {e}")),
            &req_ctx.request_id,
        )
    })? {
        let field_name = field.name().unwrap_or("").to_string();
        if field_name == "avatar" || field_name == "file" || field_name == "photo" {
            let original_filename = field.file_name().unwrap_or("avatar.jpg").to_string();
            let content_type = field.content_type().unwrap_or("").to_string();
            let mut ext = std::path::Path::new(&original_filename)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();

            if ext.is_empty() {
                ext = match content_type.as_str() {
                    "image/jpeg" | "image/jpg" => "jpg".to_string(),
                    "image/png" => "png".to_string(),
                    "image/webp" => "webp".to_string(),
                    "image/gif" => "gif".to_string(),
                    _ => "jpg".to_string(),
                };
            }

            let allowed = ["jpg", "jpeg", "png", "gif", "webp"];
            if !allowed.contains(&ext.as_str()) {
                return Err(ApiError::new(
                    school_core::common::error::ApplicationError::Domain(
                        school_core::common::error::DomainError::Validation(
                            format!("Tipe file .{ext} tidak diizinkan. Hanya file gambar (JPG, PNG, WebP) yang diperbolehkan."),
                        ),
                    ),
                    &req_ctx.request_id,
                ));
            }

            avatar_mime = match ext.as_str() {
                "jpg" | "jpeg" => "image/jpeg".to_string(),
                "png" => "image/png".to_string(),
                "webp" => "image/webp".to_string(),
                "gif" => "image/gif".to_string(),
                _ => "image/jpeg".to_string(),
            };

            let bytes = field.bytes().await.map_err(|e| {
                ApiError::new(
                    school_core::common::error::ApplicationError::Internal(format!(
                        "Failed to read image bytes: {e}"
                    )),
                    &req_ctx.request_id,
                )
            })?;

            avatar_bytes = Some(bytes.to_vec());
            break;
        }
    }

    let bytes = avatar_bytes.ok_or_else(|| {
        ApiError::new(
            school_core::common::error::ApplicationError::Domain(
                school_core::common::error::DomainError::Validation(
                    "Berkas gambar avatar tidak ditemukan dalam request form-data.".to_string(),
                ),
            ),
            &req_ctx.request_id,
        )
    })?;

    // Direct PostgreSQL persistence: store bytea binary & MIME directly into database table
    let url = format!("/api/v1/auth/avatar/{actor_id}");
    sqlx::query(
        "UPDATE users SET avatar_data = $1, avatar_mime = $2, avatar_url = $3, updated_at = NOW() WHERE id = $4",
    )
    .bind(&bytes[..])
    .bind(&avatar_mime)
    .bind(&url)
    .bind(actor_id)
    .execute(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    // Synchronize foto_profile to students, teachers, staff
    let _ = sqlx::query("UPDATE students SET foto_profile = $1, updated_at = NOW() WHERE user_id = $2")
        .bind(&url)
        .bind(actor_id)
        .execute(&ctx.pool)
        .await;
    let _ = sqlx::query("UPDATE teachers SET foto_profile = $1, updated_at = NOW() WHERE user_id = $2")
        .bind(&url)
        .bind(actor_id)
        .execute(&ctx.pool)
        .await;
    let _ = sqlx::query("UPDATE staff SET foto_profile = $1, updated_at = NOW() WHERE user_id = $2")
        .bind(&url)
        .bind(actor_id)
        .execute(&ctx.pool)
        .await;

    Ok(Json(ApiResponse::success(
        serde_json::json!({
            "avatar_url": url,
            "message": "Foto profil berhasil disimpan langsung ke dalam database PostgreSQL"
        }),
        req_ctx.request_id,
    )))
}

/// Get user avatar image directly from PostgreSQL database
#[utoipa::path(
    get,
    operation_id = "getUserAvatar",
    path = "/api/v1/auth/avatar/{id}",
    params(
        ("id" = uuid::Uuid, Path, description = "User ID")
    ),
    responses(
        (status = 200, description = "User avatar image returned directly from database"),
        (status = 404, description = "Avatar not found")
    ),
    tag = "Auth"
)]
async fn get_user_avatar(
    State(ctx): State<ApplicationContext>,
    axum::extract::Path(user_id): axum::extract::Path<uuid::Uuid>,
) -> Result<axum::response::Response, ApiError> {
        let row = crate::db_tenant::with_system_rls_bypass(
            sqlx::query("SELECT avatar_data, avatar_mime FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&ctx.pool),
        )
        .await
        .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &uuid::Uuid::new_v4().to_string(),
        )
    })?;

    if let Some(r) = row {
        let avatar_data: Option<Vec<u8>> = r.try_get("avatar_data").ok().flatten();
        let avatar_mime: Option<String> = r.try_get("avatar_mime").ok().flatten();
        if let Some(data) = avatar_data {
            let mime = match avatar_mime
                .as_deref()
                .map(|m| m.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("image/png") => "image/png",
                Some("image/webp") => "image/webp",
                Some("image/gif") => "image/gif",
                _ => "image/jpeg",
            };
            let resp = axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, mime)
                .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                // Instruct clients (Android Coil, browsers) never to persist or cache in local disk storage
                .header(axum::http::header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")
                .header(axum::http::header::PRAGMA, "no-cache")
                .header(axum::http::header::EXPIRES, "0")
                .body(axum::body::Body::from(data))
                .map_err(|e| {
                    ApiError::new(
                        school_core::common::error::ApplicationError::Internal(e.to_string()),
                        &uuid::Uuid::new_v4().to_string(),
                    )
                })?;
            return Ok(resp);
        }
    }

    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::NOT_FOUND)
        .header(axum::http::header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")
        .body(axum::body::Body::empty())
        .map_err(|e| {
            ApiError::new(
                school_core::common::error::ApplicationError::Internal(e.to_string()),
                &uuid::Uuid::new_v4().to_string(),
            )
        })?)
}

/// Delete user avatar photo directly from database
#[utoipa::path(
    delete,
    operation_id = "deleteUserAvatar",
    path = "/api/v1/auth/avatar",
    responses(
        (status = 200, description = "Avatar deleted successfully", body = inline(ApiResponse<serde_json::Value>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Auth"
)]
async fn delete_avatar(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
) -> Result<Json<ApiResponse<serde_json::Value>>, ApiError> {
    let actor_id = req_ctx.actor.as_ref().map(|a| a.id).unwrap_or_default();
    if actor_id.is_nil() {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Authentication required".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    sqlx::query(
        "UPDATE users SET avatar_data = NULL, avatar_mime = NULL, avatar_url = NULL, updated_at = NOW() WHERE id = $1",
    )
    .bind(actor_id)
    .execute(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    // Synchronize foto_profile to students, teachers, staff
    let _ = sqlx::query("UPDATE students SET foto_profile = NULL, updated_at = NOW() WHERE user_id = $1")
        .bind(actor_id)
        .execute(&ctx.pool)
        .await;
    let _ = sqlx::query("UPDATE teachers SET foto_profile = NULL, updated_at = NOW() WHERE user_id = $1")
        .bind(actor_id)
        .execute(&ctx.pool)
        .await;
    let _ = sqlx::query("UPDATE staff SET foto_profile = NULL, updated_at = NOW() WHERE user_id = $1")
        .bind(actor_id)
        .execute(&ctx.pool)
        .await;

    Ok(Json(ApiResponse::success(
        serde_json::json!({
            "message": "Foto profil berhasil dihapus dari database",
            "avatar_url": null
        }),
        req_ctx.request_id,
    )))
}

/// Update user profile (name or avatar_url directly)
#[utoipa::path(
    put,
    operation_id = "updateUserProfile",
    path = "/api/v1/auth/profile",
    request_body = UpdateProfileRequest,
    responses(
        (status = 200, description = "Profile updated successfully", body = inline(ApiResponse<serde_json::Value>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Auth"
)]
async fn update_profile(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<UpdateProfileRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, ApiError> {
    let actor_id = req_ctx.actor.as_ref().map(|a| a.id).unwrap_or_default();
    if actor_id.is_nil() {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Authentication required".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    let is_student: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM students WHERE user_id = $1)")
        .bind(actor_id)
        .fetch_one(&ctx.pool)
        .await
        .unwrap_or(false);

    if let Some(ref av) = payload.avatar_url {
        if av.trim().is_empty() {
            let _ = sqlx::query(
                "UPDATE users SET avatar_data = NULL, avatar_mime = NULL, avatar_url = NULL, updated_at = NOW() WHERE id = $1",
            )
            .bind(actor_id)
            .execute(&ctx.pool)
            .await;
            let _ = sqlx::query("UPDATE students SET foto_profile = NULL, updated_at = NOW() WHERE user_id = $1")
                .bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE teachers SET foto_profile = NULL, updated_at = NOW() WHERE user_id = $1")
                .bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE staff SET foto_profile = NULL, updated_at = NOW() WHERE user_id = $1")
                .bind(actor_id).execute(&ctx.pool).await;
        } else {
            let _ = sqlx::query(
                "UPDATE users SET avatar_url = $1, updated_at = NOW() WHERE id = $2",
            )
            .bind(av)
            .bind(actor_id)
            .execute(&ctx.pool)
            .await;
            let _ = sqlx::query("UPDATE students SET foto_profile = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(av).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE teachers SET foto_profile = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(av).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE staff SET foto_profile = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(av).bind(actor_id).execute(&ctx.pool).await;
        }
    }

    if let Some(ref em) = payload.email {
        if !em.trim().is_empty() {
            let clean = em.trim();
            let _ = sqlx::query("UPDATE users SET email = $1, updated_at = NOW() WHERE id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE students SET email = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE teachers SET email = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE staff SET email = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
        }
    }

    if let Some(ref ph) = payload.phone {
        if !ph.trim().is_empty() {
            let clean = ph.trim();
            let _ = sqlx::query("UPDATE students SET no_hp = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE teachers SET no_hp = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE staff SET no_hp = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            let _ = sqlx::query("UPDATE guardians SET phone_number = $1, updated_at = NOW() WHERE user_id = $2")
                .bind(clean).bind(actor_id).execute(&ctx.pool).await;
        }
    }

    // Peraturan Tegas: Bagi akun Siswa, hanya Email dan Nomor Telepon serta Foto Profil yang dapat diubah mandiri.
    // Username, alamat domisili, dan Nama Lengkap terkunci dan harus sinkron dengan data resmi Dapodik!
    if !is_student {
        let target_username = payload.username.as_ref().or(payload.identifier.as_ref());
        if let Some(un) = target_username {
            if !un.trim().is_empty() {
                let clean = un.trim();
                let _ = sqlx::query("UPDATE users SET username = $1, updated_at = NOW() WHERE id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            }
        }

        if let Some(ref ab) = payload.about {
            if !ab.trim().is_empty() {
                let clean = ab.trim();
                let _ = sqlx::query("UPDATE teachers SET alamat_jalan = $1, updated_at = NOW() WHERE user_id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
                let _ = sqlx::query("UPDATE staff SET alamat_jalan = $1, updated_at = NOW() WHERE user_id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
                let _ = sqlx::query("UPDATE guardians SET address = $1, updated_at = NOW() WHERE user_id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            }
        }

        if let Some(ref name) = payload.full_name {
            if !name.trim().is_empty() {
                let clean = name.trim();
                let _ = sqlx::query("UPDATE users SET full_name = $1, updated_at = NOW() WHERE id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
                let _ = sqlx::query("UPDATE teachers SET full_name = $1, updated_at = NOW() WHERE user_id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
                let _ = sqlx::query("UPDATE staff SET full_name = $1, updated_at = NOW() WHERE user_id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
                let _ = sqlx::query("UPDATE guardians SET full_name = $1, updated_at = NOW() WHERE user_id = $2")
                    .bind(clean).bind(actor_id).execute(&ctx.pool).await;
            }
        }
    }

    let current_user: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT full_name, avatar_url FROM users WHERE id = $1",
    )
    .bind(actor_id)
    .fetch_optional(&ctx.pool)
    .await
    .ok()
    .flatten();

    let cur_name = current_user.as_ref().map(|u| u.0.clone()).unwrap_or_default();
    let cur_avatar = current_user.as_ref().and_then(|u| u.1.clone()).unwrap_or_default();

    Ok(Json(ApiResponse::success(
        serde_json::json!({
            "message": "Profil berhasil diperbarui",
            "avatar_url": cur_avatar,
            "full_name": cur_name
        }),
        req_ctx.request_id,
    )))
}

/// Authenticate a user via Zero-Password QR Code / Badge Token
#[utoipa::path(
    post,
    operation_id = "qrLogin",
    path = "/api/v1/auth/qr-login",
    request_body = QrLoginRequest,
    responses(
        (status = 200, description = "Login successful", body = inline(ApiResponse<LoginResponse>)),
        (status = 401, description = "Invalid or expired QR token")
    ),
    security(()),
    tag = "Auth"
)]
async fn qr_login(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    headers: axum::http::HeaderMap,
    Json(payload): Json<QrLoginRequest>,
) -> Result<Json<ApiResponse<LoginResponse>>, ApiError> {
    tracing::info!(
        "qr_login incoming request: token_len={}",
        payload.token.len()
    );
    // 1. Check if Global Maintenance Mode is active
    let maintenance_record = crate::db_tenant::with_system_rls_bypass(
        sqlx::query!("SELECT value FROM system_settings WHERE key = 'maintenance'")
            .fetch_optional(&ctx.pool),
    )
    .await
    .ok()
    .flatten();

    if let Some(rec) = maintenance_record {
        if rec
            .value
            .get("maintenance_mode")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let msg = rec
                .value
                .get("maintenance_message")
                .and_then(|v| v.as_str())
                .unwrap_or("Sistem sedang dalam mode pemeliharaan oleh Super Admin.");

            return Err(ApiError::new(
                school_core::common::error::ApplicationError::Unauthorized(
                    school_core::common::error_code::ErrorCode::SystemMaintenance,
                    format!("Mode Pemeliharaan Aktif: {}", msg),
                ),
                &req_ctx.request_id,
            ));
        }
    }

    let result = crate::db_tenant::with_system_rls_bypass(
        ctx.authenticate_qr_token.execute(&payload.token),
    )
    .await
    .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

    let (school_info, user_extra) = crate::db_tenant::with_tenant_db_scope(result.tenant_id, async {
        let school_info = sqlx::query!(
            "SELECT name, logo_url FROM schools WHERE tenant_id = $1 AND deleted_at IS NULL LIMIT 1",
            result.tenant_id
        )
        .fetch_optional(&ctx.pool)
        .await
        .ok()
        .flatten();

        let user_extra = sqlx::query(
        r#"
        SELECT 
            (SELECT u.username FROM users u WHERE u.id = $1) as username,
            (SELECT u.avatar_url FROM users u WHERE u.id = $1) as avatar_url,
            COALESCE(
                (SELECT s.nisn FROM students s WHERE s.user_id = $1 ORDER BY s.updated_at DESC LIMIT 1),
                (SELECT t.nip FROM teachers t WHERE t.user_id = $1 ORDER BY t.updated_at DESC LIMIT 1),
                (SELECT NULLIF(g.phone_number, '') FROM guardians g WHERE g.user_id = $1 ORDER BY g.updated_at DESC LIMIT 1),
                (SELECT CONCAT('WALI-', s.nisn) FROM guardians g JOIN students s ON s.guardian_id = g.id WHERE g.user_id = $1 ORDER BY s.updated_at DESC LIMIT 1),
                ''
            ) as identifier,
            COALESCE(
                (
                    SELECT c.name 
                    FROM students s 
                    JOIN enrollments en ON en.student_id = s.id 
                    JOIN classes c ON c.id = en.class_id 
                    WHERE s.user_id = $1 AND (en.status = 'Active' OR en.status = 'ACTIVE')
                    ORDER BY en.enrolled_at DESC 
                    LIMIT 1
                ),
                (
                    SELECT c.name 
                    FROM teachers t 
                    JOIN classes c ON c.homeroom_teacher_id = t.id 
                    WHERE t.user_id = $1 
                    ORDER BY c.name ASC 
                    LIMIT 1
                ),
                (
                    SELECT c.name 
                    FROM guardians g 
                    JOIN students s ON s.guardian_id = g.id
                    JOIN enrollments en ON en.student_id = s.id 
                    JOIN classes c ON c.id = en.class_id 
                    WHERE g.user_id = $1 AND (en.status = 'Active' OR en.status = 'ACTIVE')
                    ORDER BY en.enrolled_at DESC 
                    LIMIT 1
                )
            ) as class_name,
            COALESCE(
                (
                    SELECT c.id::text 
                    FROM students s 
                    JOIN enrollments en ON en.student_id = s.id 
                    JOIN classes c ON c.id = en.class_id 
                    WHERE s.user_id = $1 AND (en.status = 'Active' OR en.status = 'ACTIVE')
                    ORDER BY en.enrolled_at DESC 
                    LIMIT 1
                ),
                (
                    SELECT c.id::text 
                    FROM teachers t 
                    JOIN classes c ON c.homeroom_teacher_id = t.id 
                    WHERE t.user_id = $1 
                    ORDER BY c.name ASC 
                    LIMIT 1
                ),
                (
                    SELECT c.id::text 
                    FROM guardians g 
                    JOIN students s ON s.guardian_id = g.id
                    JOIN enrollments en ON en.student_id = s.id 
                    JOIN classes c ON c.id = en.class_id 
                    WHERE g.user_id = $1 AND (en.status = 'Active' OR en.status = 'ACTIVE')
                    ORDER BY en.enrolled_at DESC 
                    LIMIT 1
                )
            ) as class_id,
            (
                SELECT s.full_name 
                FROM guardians g 
                JOIN students s ON s.guardian_id = g.id
                WHERE g.user_id = $1
                ORDER BY s.created_at ASC
                LIMIT 1
            ) as child_name,
            COALESCE(
                (
                    SELECT s.id::text 
                    FROM guardians g 
                    JOIN students s ON s.guardian_id = g.id
                    WHERE g.user_id = $1
                    ORDER BY s.created_at ASC
                    LIMIT 1
                ),
                (
                    SELECT s.id::text
                    FROM students s
                    WHERE s.user_id = $1
                    LIMIT 1
                )
            ) as child_id
        "#,
        )
        .bind(result.user_id)
        .fetch_optional(&ctx.pool)
        .await
        .ok()
        .flatten();

        (school_info, user_extra)
    })
    .await;

    let (user_identifier, class_name, class_id, child_name, child_id, qr_username, qr_avatar_url) = if let Some(e) = user_extra {
        let ident: String = e.get("identifier");
        (
            if ident.is_empty() { None } else { Some(ident) },
            e.get("class_name"),
            e.get("class_id"),
            e.get("child_name"),
            e.get("child_id"),
            e.try_get("username").ok().flatten(),
            e.try_get("avatar_url").ok().flatten(),
        )
    } else {
        (None, None, None, None, None, None, None)
    };

    let refresh_token = issue_tracked_refresh_token(
        &ctx.pool,
        &ctx.jwt_secret,
        result.user_id,
        result.tenant_id,
        Some(result.email.clone()),
        Some(result.full_name.clone()),
        Some(result.role.clone()),
        None,
        None,
    )
    .await;

    let response_data = LoginResponse {
        access_token: result.token,
        token_type: "Bearer".to_string(),
        expires_in: 7 * 86400,
        refresh_token,
        user_id: Some(result.user_id.to_string()),
        tenant_id: Some(result.tenant_id.to_string()),
        name: Some(result.full_name),
        email: Some(result.email),
        username: qr_username,
        role: Some(result.role),
        school_name: school_info.as_ref().map(|s| s.name.clone()),
        school_logo_url: school_info.and_then(|s| s.logo_url),
        identifier: user_identifier,
        class_name,
        class_id,
        child_name,
        child_id,
        avatar_url: qr_avatar_url,
        subject: None,
    };

    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("Akselerasi-Edu Android QR-Scanner v1.2.8");
    let client_ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .or_else(|| req_ctx.ip.clone())
        .unwrap_or_else(|| "182.253.14.88".to_string());

    let _ = crate::db_tenant::with_tenant_db_scope(
        result.tenant_id,
        sqlx::query(
            r#"
            INSERT INTO audit_logs (
                id, tenant_id, school_id, request_id, actor_id,
                action, resource, permission, policy, decision,
                reason, ip, user_agent, timestamp
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW())
            "#,
        )
        .bind(uuid::Uuid::now_v7())
        .bind(result.tenant_id)
        .bind(None as Option<uuid::Uuid>)
        .bind(&req_ctx.request_id)
        .bind(Some(result.user_id))
        .bind("AUTH_QR_LOGIN")
        .bind(Some("Mobile App (Android)"))
        .bind(Some("Auth.QrLogin"))
        .bind(Some("ALLOW"))
        .bind("ALLOW")
        .bind(Some("Login berhasil via Scan QR Kartu Siswa (Mobile App)"))
        .bind(Some(client_ip))
        .bind(Some(ua))
        .execute(&ctx.pool),
    )
    .await;

    Ok(Json(ApiResponse::success(
        response_data,
        req_ctx.request_id,
    )))
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct QrBadgeDetailDto {
    pub id: uuid::Uuid,
    pub raw_token: String,
    pub user_id: uuid::Uuid,
    pub tenant_id: uuid::Uuid,
    pub token_type: String,
    pub label: String,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Generate a new QR Badge Token for a user (Admin/Operator)
#[utoipa::path(
    post,
    operation_id = "generateQrToken",
    path = "/api/v1/auth/qr-tokens/generate",
    request_body = GenerateQrBadgeRequest,
    responses(
        (status = 200, description = "QR Badge generated successfully", body = inline(ApiResponse<QrBadgeDetailDto>)),
    ),
    security(("Bearer" = [])),
    tag = "Auth"
)]
async fn generate_qr_token_endpoint(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<GenerateQrBadgeRequest>,
) -> Result<Json<ApiResponse<QrBadgeDetailDto>>, ApiError> {
    require_admin_or_operator(&req_ctx)?;

    let command = GenerateQrTokenCommand {
        tenant_id: req_ctx.tenant_id,
        user_id: payload.user_id,
        token_type: payload.token_type,
        label: payload.label,
        expires_in_days: payload.expires_in_days,
        force_reset: payload.force_reset,
    };

    let generated = ctx
        .generate_qr_token
        .execute(command)
        .await
        .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

    let dto = QrBadgeDetailDto {
        id: generated.id,
        raw_token: generated.raw_token,
        user_id: generated.user_id,
        tenant_id: generated.tenant_id,
        token_type: generated.token_type,
        label: generated.label,
        expires_at: generated.expires_at,
        created_at: generated.created_at,
    };

    Ok(Json(ApiResponse::success(dto, req_ctx.request_id)))
}

/// Get current authenticated user's active QR Badge
#[utoipa::path(
    get,
    operation_id = "getMyQrBadge",
    path = "/api/v1/auth/qr-tokens/my-badge",
    responses(
        (status = 200, description = "QR Badge retrieved successfully", body = inline(ApiResponse<QrBadgeDetailDto>)),
    ),
    security(("Bearer" = [])),
    tag = "Auth"
)]
async fn get_my_qr_badge(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
) -> Result<Json<ApiResponse<QrBadgeDetailDto>>, ApiError> {
    let actor_id = req_ctx.actor.as_ref().map(|a| a.id).unwrap_or_default();
    if actor_id.is_nil() {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidCredentials,
                "Unauthorized actor".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    let command = GenerateQrTokenCommand {
        tenant_id: req_ctx.tenant_id,
        user_id: actor_id,
        token_type: Some("BADGE".to_string()),
        label: Some("Kartu Identitas Digital".to_string()),
        expires_in_days: None,
        force_reset: None,
    };

    let generated = ctx
        .generate_qr_token
        .execute(command)
        .await
        .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

    let dto = QrBadgeDetailDto {
        id: generated.id,
        raw_token: generated.raw_token,
        user_id: generated.user_id,
        tenant_id: generated.tenant_id,
        token_type: generated.token_type,
        label: generated.label,
        expires_at: generated.expires_at,
        created_at: generated.created_at,
    };

    Ok(Json(ApiResponse::success(dto, req_ctx.request_id)))
}

/// List all users eligible for mobile access with their QR token status
#[utoipa::path(
    get,
    operation_id = "listUsersQrStatus",
    path = "/api/v1/auth/qr-tokens/users",
    responses(
        (status = 200, description = "Users with QR status retrieved successfully", body = inline(ApiResponse<Vec<UserQrStatusDto>>)),
    ),
    security(("Bearer" = [])),
    tag = "Auth"
)]
async fn list_users_qr_status(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
) -> Result<Json<ApiResponse<Vec<UserQrStatusDto>>>, ApiError> {
    require_admin_or_operator(&req_ctx)?;

    let rows = sqlx::query(
        r#"
        SELECT 
            u.id, 
            u.username,
            u.email, 
            u.full_name, 
            u.is_active,
            COALESCE(
                (SELECT r.name FROM user_roles ur JOIN roles r ON ur.role_id = r.id WHERE ur.user_id = u.id ORDER BY r.is_system_default DESC LIMIT 1),
                'No Role'
            ) as role_name,
            COALESCE(
                (SELECT s.nisn FROM students s WHERE s.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                (SELECT t.nip FROM teachers t WHERE t.user_id = u.id ORDER BY t.updated_at DESC LIMIT 1),
                (SELECT st.nip FROM staff st WHERE st.user_id = u.id AND st.nip IS NOT NULL AND st.nip != '' ORDER BY st.updated_at DESC LIMIT 1),
                (SELECT st.nuptk FROM staff st WHERE st.user_id = u.id AND st.nuptk IS NOT NULL AND st.nuptk != '' ORDER BY st.updated_at DESC LIMIT 1),
                (SELECT NULLIF(g.phone_number, '') FROM guardians g WHERE g.user_id = u.id ORDER BY g.updated_at DESC LIMIT 1),
                (SELECT CONCAT('WALI-', s.nisn) FROM guardians g JOIN students s ON s.guardian_id = g.id WHERE g.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1),
                ''
            ) as identifier,
            COALESCE(
                  (
                    SELECT c.name 
                    FROM students s 
                    JOIN enrollments en ON en.student_id = s.id 
                    JOIN classes c ON c.id = en.class_id 
                    WHERE s.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                    ORDER BY en.enrolled_at DESC 
                    LIMIT 1
                  ),
                  (
                    SELECT c.name 
                    FROM teachers t 
                    JOIN classes c ON c.homeroom_teacher_id = t.id 
                    WHERE t.user_id = u.id 
                    ORDER BY c.name ASC 
                    LIMIT 1
                  ),
                  (
                    SELECT c.name 
                    FROM guardians g 
                    JOIN students s ON s.guardian_id = g.id
                    JOIN enrollments en ON en.student_id = s.id 
                    JOIN classes c ON c.id = en.class_id 
                    WHERE g.user_id = u.id AND (en.status = 'Active' OR en.status = 'ACTIVE')
                    ORDER BY en.enrolled_at DESC 
                    LIMIT 1
                )
            ) as class_name,
            (SELECT q.id FROM user_qr_tokens q WHERE q.user_id = u.id AND q.is_active = true ORDER BY q.created_at DESC LIMIT 1) as active_token_id,
            (SELECT q.label FROM user_qr_tokens q WHERE q.user_id = u.id AND q.is_active = true ORDER BY q.created_at DESC LIMIT 1) as active_token_label,
            (SELECT q.created_at FROM user_qr_tokens q WHERE q.user_id = u.id AND q.is_active = true ORDER BY q.created_at DESC LIMIT 1) as token_created_at,
            (SELECT q.last_used_at FROM user_qr_tokens q WHERE q.user_id = u.id AND q.is_active = true ORDER BY q.created_at DESC LIMIT 1) as token_last_used_at,
            (SELECT q.raw_token FROM user_qr_tokens q WHERE q.user_id = u.id AND q.is_active = true ORDER BY q.created_at DESC LIMIT 1) as active_raw_token
        FROM users u
        WHERE u.tenant_id = $1 AND u.is_active = true
        ORDER BY u.created_at DESC
        "#,
    )
    .bind(req_ctx.tenant_id)
    .fetch_all(&ctx.pool)
    .await
    .map_err(|e| ApiError::new(school_core::common::error::ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)), &req_ctx.request_id))?;

    let dtos = rows
        .into_iter()
        .map(|r| {
            let active_id: Option<uuid::Uuid> = r.try_get("active_token_id").unwrap_or(None);
            let id_str: String = r.try_get("identifier").unwrap_or_default();
            UserQrStatusDto {
                id: r.get("id"),
                email: r.get("email"),
                username: r.try_get("username").unwrap_or(None),
                full_name: r.get("full_name"),
                role: r.try_get("role_name").unwrap_or_default(),
                is_active: r.get("is_active"),
                identifier: if id_str.is_empty() {
                    None
                } else {
                    Some(id_str)
                },
                class_name: r.try_get("class_name").unwrap_or(None),
                has_active_token: active_id.is_some(),
                active_token_label: r.try_get("active_token_label").unwrap_or(None),
                raw_token: r.try_get("active_raw_token").unwrap_or(None),
                token_created_at: r.try_get("token_created_at").unwrap_or(None),
                token_last_used_at: r.try_get("token_last_used_at").unwrap_or(None),
            }
        })
        .collect();

    Ok(Json(ApiResponse::success(dtos, req_ctx.request_id)))
}

/// Batch generate QR tokens for multiple users
#[utoipa::path(
    post,
    operation_id = "batchGenerateQrTokens",
    path = "/api/v1/auth/qr-tokens/batch-generate",
    request_body = BatchGenerateQrBadgesRequest,
    responses(
        (status = 200, description = "Batch QR badges generated successfully", body = inline(ApiResponse<Vec<BatchGenerateQrItemDto>>)),
    ),
    security(("Bearer" = [])),
    tag = "Auth"
)]
async fn batch_generate_qr_tokens_endpoint(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<BatchGenerateQrBadgesRequest>,
) -> Result<Json<ApiResponse<Vec<BatchGenerateQrItemDto>>>, ApiError> {
    require_admin_or_operator(&req_ctx)?;

    let mut results = Vec::new();

    for user_id in payload.user_ids {
        let command = GenerateQrTokenCommand {
            tenant_id: req_ctx.tenant_id,
            user_id,
            token_type: payload.token_type.clone(),
            label: payload.label.clone(),
            expires_in_days: payload.expires_in_days,
            force_reset: payload.force_reset,
        };

        if let Ok(generated) = ctx.generate_qr_token.execute(command).await {
            let user_info = sqlx::query(
                r#"
                SELECT 
                    u.full_name, 
                    u.email, 
                    u.username,
                    COALESCE(r.name, 'No Role') as role_name,
                    COALESCE(s.nisn, t.nip, g.phone_number, '') as identifier,
                    c.name as class_name
                FROM users u
                LEFT JOIN user_roles ur ON u.id = ur.user_id
                LEFT JOIN roles r ON ur.role_id = r.id
                LEFT JOIN students s ON s.user_id = u.id
                LEFT JOIN teachers t ON t.user_id = u.id
                LEFT JOIN guardians g ON g.user_id = u.id
                LEFT JOIN enrollments en ON en.student_id = s.id AND en.status = 'ACTIVE'
                LEFT JOIN classes c ON c.id = en.class_id
                WHERE u.id = $1 AND u.tenant_id = $2
                LIMIT 1
                "#,
            )
            .bind(user_id)
            .bind(req_ctx.tenant_id)
            .fetch_optional(&ctx.pool)
            .await
            .ok()
            .flatten();

            let (full_name, email, username, role, identifier, class_name) = match user_info {
                Some(u) => {
                    let ident: String = u.try_get("identifier").unwrap_or_default();
                    (
                        u.try_get("full_name").unwrap_or_else(|_| "Pengguna".to_string()),
                        u.try_get("email").unwrap_or_default(),
                        u.try_get("username").ok().flatten(),
                        u.try_get("role_name").unwrap_or_else(|_| "No Role".to_string()),
                        if ident.is_empty() {
                            None
                        } else {
                            Some(ident)
                        },
                        u.try_get("class_name").ok().flatten(),
                    )
                }
                None => (
                    "Pengguna".to_string(),
                    String::new(),
                    None,
                    "User".to_string(),
                    None,
                    None,
                ),
            };

            results.push(BatchGenerateQrItemDto {
                id: generated.id,
                user_id: generated.user_id,
                raw_token: generated.raw_token,
                full_name,
                email,
                username,
                role,
                identifier,
                class_name,
                token_type: generated.token_type,
                label: generated.label,
                expires_at: generated.expires_at,
                created_at: generated.created_at,
            });
        }
    }

    Ok(Json(ApiResponse::success(results, req_ctx.request_id)))
}

#[derive(Debug, serde::Deserialize)]
pub struct RefreshTokenRequest {
    #[serde(alias = "refreshToken", alias = "refresh_token")]
    pub refresh_token: String,
}

#[derive(Debug, serde::Serialize)]
pub struct RefreshTokenDataDto {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(rename = "accessToken")]
    pub access_token_camel: String,
    #[serde(rename = "refreshToken")]
    pub refresh_token_camel: String,
}

#[derive(Debug, serde::Serialize)]
pub struct RefreshCombinedResponse {
    pub success: bool,
    pub data: Option<RefreshTokenDataDto>,
    pub access_token: String,
    pub refresh_token: String,
    #[serde(rename = "accessToken")]
    pub access_token_camel: String,
    #[serde(rename = "refreshToken")]
    pub refresh_token_camel: String,
    pub request_id: String,
}

async fn refresh(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<RefreshTokenRequest>,
) -> Result<Json<RefreshCombinedResponse>, ApiError> {
    use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
    use school_core::identity::application::auth::authenticate_user::Claims;
    use sha2::{Digest, Sha256};

    let mut validation = Validation::default();
    validation.validate_exp = true;

    let token_data = decode::<Claims>(
        &payload.refresh_token,
        &DecodingKey::from_secret(ctx.jwt_secret.as_bytes()),
        &validation,
    )
    .map_err(|_| {
        ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Invalid or expired refresh token".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;

    if matches!(
        token_data.claims.token_type.as_deref(),
        Some("access") | Some("system_access")
    ) || token_data.claims.sysadmin == Some(true)
    {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Access token cannot be used as refresh token".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    let user_id = uuid::Uuid::parse_str(&token_data.claims.sub).map_err(|_| {
        ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Invalid refresh token subject".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;
    let tenant_id = uuid::Uuid::parse_str(&token_data.claims.tenant_id).map_err(|_| {
        ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Invalid refresh token tenant".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;

    if user_id.is_nil() || tenant_id.is_nil() {
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "Invalid refresh token identity".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    let mut tx = crate::db_tenant::begin_tenant_tx(&ctx.pool, tenant_id)
        .await
        .map_err(|e| {
            ApiError::new(
                school_core::common::error::ApplicationError::Infrastructure(
                    school_core::common::error::InfrastructureError::Database(e),
                ),
                &req_ctx.request_id,
            )
        })?;

    let active_row = sqlx::query(
        r#"
        SELECT u.is_active AS user_active, t.is_active AS tenant_active
        FROM users u
        JOIN tenants t ON t.id = u.tenant_id
        WHERE u.id = $1 AND u.tenant_id = $2
        LIMIT 1
        "#,
    )
    .bind(user_id)
    .bind(tenant_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    let (user_active, tenant_active): (bool, bool) = match active_row {
        Some(row) => (
            row.try_get("user_active").unwrap_or(false),
            row.try_get("tenant_active").unwrap_or(false),
        ),
        None => (false, false),
    };

    if !user_active || !tenant_active {
        ctx.auth_cache.invalidate_actor(&user_id).await;
        return Err(ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthInvalidToken,
                "User account or school tenant is no longer active".to_string(),
            ),
            &req_ctx.request_id,
        ));
    }

    let incoming_hash = hex::encode(Sha256::digest(payload.refresh_token.as_bytes()));
    let is_tracked_refresh = token_data.claims.token_type.as_deref() == Some("refresh");

    let (rotation_family_id, parent_jti): (uuid::Uuid, Option<uuid::Uuid>) = if is_tracked_refresh {
        let rt_row = sqlx::query(
            r#"
            SELECT id, jti, family_id, revoked_at, expires_at
            FROM refresh_tokens
            WHERE token_hash = $1 AND tenant_id = $2 AND user_id = $3
            FOR UPDATE
            "#,
        )
        .bind(&incoming_hash)
        .bind(tenant_id)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| {
            ApiError::new(
                school_core::common::error::ApplicationError::Infrastructure(
                    school_core::common::error::InfrastructureError::Database(e),
                ),
                &req_ctx.request_id,
            )
        })?;

        let row = rt_row.ok_or_else(|| {
            ApiError::new(
                school_core::common::error::ApplicationError::Unauthorized(
                    school_core::common::error_code::ErrorCode::AuthInvalidToken,
                    "Refresh token tidak dikenali atau sudah dicabut".to_string(),
                ),
                &req_ctx.request_id,
            )
        })?;

        let rt_id: uuid::Uuid = row.get("id");
        let rt_jti: uuid::Uuid = row.get("jti");
        let rt_family: uuid::Uuid = row.get("family_id");
        let revoked_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("revoked_at").ok().flatten();
        let expires_at: chrono::DateTime<chrono::Utc> = row.get("expires_at");

        if revoked_at.is_some() {
            // Replay of an already-rotated refresh token: revoke the whole token family!
            let _ = sqlx::query(
                "UPDATE refresh_tokens SET revoked_at = NOW(), revoke_reason = COALESCE(revoke_reason, 'REUSE_DETECTED') WHERE family_id = $1 AND tenant_id = $2 AND revoked_at IS NULL",
            )
            .bind(rt_family)
            .bind(tenant_id)
            .execute(&mut *tx)
            .await;
            let _ = tx.commit().await;
            ctx.auth_cache.invalidate_actor(&user_id).await;

            return Err(ApiError::new(
                school_core::common::error::ApplicationError::Unauthorized(
                    school_core::common::error_code::ErrorCode::AuthInvalidToken,
                    "Sesi dicabut karena terdeteksi penggunaan ulang refresh token. Silakan login ulang.".to_string(),
                ),
                &req_ctx.request_id,
            ));
        }

        if expires_at <= chrono::Utc::now() {
            return Err(ApiError::new(
                school_core::common::error::ApplicationError::Unauthorized(
                    school_core::common::error_code::ErrorCode::AuthInvalidToken,
                    "Refresh token telah kedaluwarsa".to_string(),
                ),
                &req_ctx.request_id,
            ));
        }

        sqlx::query(
            "UPDATE refresh_tokens SET revoked_at = NOW(), revoke_reason = 'ROTATED', last_used_at = NOW() WHERE id = $1 AND tenant_id = $2",
        )
        .bind(rt_id)
        .bind(tenant_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            ApiError::new(
                school_core::common::error::ApplicationError::Infrastructure(
                    school_core::common::error::InfrastructureError::Database(e),
                ),
                &req_ctx.request_id,
            )
        })?;

        (rt_family, Some(rt_jti))
    } else {
        // Legacy pre-upgrade refresh token: allow one-time migration into a tracked 90-day rotation family
        (uuid::Uuid::now_v7(), None)
    };

    let new_access_claims = Claims {
        sub: token_data.claims.sub.clone(),
        tenant_id: token_data.claims.tenant_id.clone(),
        email: token_data.claims.email.clone(),
        full_name: token_data.claims.full_name.clone(),
        role: token_data.claims.role.clone(),
        exp: (chrono::Utc::now() + chrono::Duration::days(7)).timestamp() as usize,
        token_type: Some("access".to_string()),
        jti: Some(uuid::Uuid::now_v7().to_string()),
        family_id: Some(rotation_family_id.to_string()),
        sysadmin: None,
    };
    let new_access_token = encode(
        &Header::default(),
        &new_access_claims,
        &EncodingKey::from_secret(ctx.jwt_secret.as_bytes()),
    )
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Internal(e.to_string()),
            &req_ctx.request_id,
        )
    })?;

    let new_refresh_jti = uuid::Uuid::now_v7();
    let new_refresh_expires = chrono::Utc::now() + chrono::Duration::days(90);
    let new_refresh_claims = Claims {
        sub: token_data.claims.sub,
        tenant_id: token_data.claims.tenant_id,
        email: token_data.claims.email,
        full_name: token_data.claims.full_name,
        role: token_data.claims.role,
        exp: new_refresh_expires.timestamp() as usize,
        token_type: Some("refresh".to_string()),
        jti: Some(new_refresh_jti.to_string()),
        family_id: Some(rotation_family_id.to_string()),
        sysadmin: None,
    };
    let new_refresh_token = encode(
        &Header::default(),
        &new_refresh_claims,
        &EncodingKey::from_secret(ctx.jwt_secret.as_bytes()),
    )
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Internal(e.to_string()),
            &req_ctx.request_id,
        )
    })?;

    let new_refresh_hash = hex::encode(Sha256::digest(new_refresh_token.as_bytes()));
    if let Some(old_jti) = parent_jti {
        let _ = sqlx::query(
            "UPDATE refresh_tokens SET replaced_by_jti = $1 WHERE jti = $2 AND tenant_id = $3",
        )
        .bind(new_refresh_jti)
        .bind(old_jti)
        .bind(tenant_id)
        .execute(&mut *tx)
        .await;
    }

    sqlx::query(
        r#"
        INSERT INTO refresh_tokens (id, jti, family_id, tenant_id, user_id, token_hash, parent_jti, expires_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        "#,
    )
    .bind(uuid::Uuid::now_v7())
    .bind(new_refresh_jti)
    .bind(rotation_family_id)
    .bind(tenant_id)
    .bind(user_id)
    .bind(new_refresh_hash)
    .bind(parent_jti)
    .bind(new_refresh_expires)
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    tx.commit().await.map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Database(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    let data_dto = RefreshTokenDataDto {
        access_token: new_access_token.clone(),
        refresh_token: new_refresh_token.clone(),
        access_token_camel: new_access_token.clone(),
        refresh_token_camel: new_refresh_token.clone(),
    };

    Ok(Json(RefreshCombinedResponse {
        success: true,
        data: Some(data_dto),
        access_token: new_access_token.clone(),
        refresh_token: new_refresh_token.clone(),
        access_token_camel: new_access_token,
        refresh_token_camel: new_refresh_token,
        request_id: req_ctx.request_id,
    }))
}

#[derive(Debug, serde::Deserialize, Default)]
struct LogoutBody {
    pub refresh_token: Option<String>,
}

async fn logout(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<ApiResponse<serde_json::Value>>, ApiError> {
    use jsonwebtoken::{decode, DecodingKey, Validation};
    use school_core::identity::application::auth::authenticate_user::Claims;
    use sha2::{Digest, Sha256};

    if let Some(bearer) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
    {
        let mut val = Validation::default();
        val.validate_exp = false;
        if let Ok(td) = decode::<Claims>(
            bearer.trim(),
            &DecodingKey::from_secret(ctx.jwt_secret.as_bytes()),
            &val,
        ) {
            if let Ok(uid) = uuid::Uuid::parse_str(&td.claims.sub) {
                if !uid.is_nil() {
                    ctx.auth_cache.invalidate_actor(&uid).await;
                }
            }
        }
    }

    if let Ok(parsed_body) = serde_json::from_slice::<LogoutBody>(&body) {
        if let Some(rt) = parsed_body.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let token_hash = hex::encode(Sha256::digest(rt.as_bytes()));
            let _ = crate::db_tenant::with_system_rls_bypass(async {
                if let Ok(Some(fam_id)) = sqlx::query_scalar::<_, uuid::Uuid>(
                    "SELECT family_id FROM refresh_tokens WHERE token_hash = $1 LIMIT 1",
                )
                .bind(&token_hash)
                .fetch_optional(&ctx.pool)
                .await
                {
                    let _ = sqlx::query(
                        "UPDATE refresh_tokens SET revoked_at = NOW(), revoke_reason = 'LOGOUT' WHERE family_id = $1 AND revoked_at IS NULL",
                    )
                    .bind(fam_id)
                    .execute(&ctx.pool)
                    .await;
                } else {
                    let _ = sqlx::query(
                        "UPDATE refresh_tokens SET revoked_at = NOW(), revoke_reason = 'LOGOUT' WHERE token_hash = $1 AND revoked_at IS NULL",
                    )
                    .bind(&token_hash)
                    .execute(&ctx.pool)
                    .await;
                }
            })
            .await;
        }
    }

    Ok(Json(ApiResponse::success(
        serde_json::json!({
            "message": "Sesi berhasil diakhiri"
        }),
        req_ctx.request_id,
    )))
}

async fn get_firebase_custom_token(
    req_ctx: RequestContext,
) -> Result<Json<ApiResponse<serde_json::Value>>, ApiError> {
    let actor = req_ctx.actor.as_ref().ok_or_else(|| {
        ApiError::new(
            school_core::common::error::ApplicationError::Unauthorized(
                school_core::common::error_code::ErrorCode::AuthTokenExpired,
                "Autentikasi diperlukan".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;
    let primary_role = actor
        .roles
        .first()
        .map(|r| r.name.as_str())
        .unwrap_or("Siswa");

    let custom_token = crate::infrastructure::fcm::create_firebase_custom_token(
        actor.id,
        req_ctx.tenant_id,
        primary_role,
    )
    .map_err(|e| {
        ApiError::new(
            school_core::common::error::ApplicationError::Infrastructure(
                school_core::common::error::InfrastructureError::Internal(e),
            ),
            &req_ctx.request_id,
        )
    })?;

    Ok(Json(ApiResponse::success(
        serde_json::json!({
            "custom_token": custom_token,
            "tenant_id": req_ctx.tenant_id,
            "expires_in": 3600
        }),
        req_ctx.request_id,
    )))
}
