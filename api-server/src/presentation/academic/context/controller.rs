use axum::{
    extract::State,
    routing::get,
    Json, Router,
};
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::dto::{AcademicContextResponse, UpdateAcademicContextRequest};
use crate::{
    bootstrap::ApplicationContext, error::ApiError, extractors::RequestContext,
    response::ApiResponse,
};
use school_core::common::error::ApplicationError;
use school_core::common::error_code::ErrorCode;

const WIB_OFFSET_SECONDS: i32 = 7 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct KbmClosureState {
    pub academic_year_id: Uuid,
    pub academic_year_name: String,
    pub semester: i16,
    pub semester_label: String,
    pub kbm_is_closed: bool,
    pub kbm_closed_semester: Option<i16>,
    pub kbm_closed_reason: Option<String>,
    pub kbm_closed_at: Option<DateTime<Utc>>,
    pub kbm_closed_date_wib: Option<NaiveDate>,
}

impl KbmClosureState {
    /// Returns whether regular KBM is closed for `target_date` (WIB).
    /// When `target_date` is provided and `kbm_closed_date_wib` is known,
    /// dates strictly before the closure date remain visible as historical KBM records.
    pub fn is_closed_for_date(&self, target_date: Option<NaiveDate>) -> bool {
        if !self.kbm_is_closed {
            return false;
        }
        match (target_date, self.kbm_closed_date_wib) {
            (Some(d), Some(closed_date)) => d >= closed_date,
            _ => true,
        }
    }
}

pub fn today_wib_date() -> NaiveDate {
    let wib = FixedOffset::east_opt(WIB_OFFSET_SECONDS).expect("valid WIB offset");
    Utc::now().with_timezone(&wib).date_naive()
}

fn to_wib_date(dt: DateTime<Utc>) -> NaiveDate {
    let wib = FixedOffset::east_opt(WIB_OFFSET_SECONDS).expect("valid WIB offset");
    dt.with_timezone(&wib).date_naive()
}

pub async fn get_active_kbm_closure_state(
    pool: &PgPool,
    tenant_id: Uuid,
) -> Result<Option<KbmClosureState>, sqlx::Error> {
    let row = sqlx::query(
        r#"
        SELECT id, name, current_semester, kbm_is_closed, kbm_closed_semester, kbm_closed_reason, kbm_closed_at
        FROM academic_years
        WHERE tenant_id = $1 AND deleted_at IS NULL
        ORDER BY is_active DESC, updated_at DESC, start_date DESC
        LIMIT 1
        "#,
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| {
        let semester: i16 = r.try_get("current_semester").unwrap_or(1);
        let semester_label = if semester == 2 {
            "Semester 2 (Genap)".to_string()
        } else {
            "Semester 1 (Gasal)".to_string()
        };
        let kbm_is_closed: bool = r.try_get("kbm_is_closed").unwrap_or(false);
        let kbm_closed_at: Option<DateTime<Utc>> = r.try_get("kbm_closed_at").unwrap_or(None);
        KbmClosureState {
            academic_year_id: r.get("id"),
            academic_year_name: r.try_get::<String, _>("name").unwrap_or_default(),
            semester,
            semester_label,
            kbm_is_closed,
            kbm_closed_semester: r.try_get("kbm_closed_semester").unwrap_or(None),
            kbm_closed_reason: r.try_get("kbm_closed_reason").unwrap_or(None),
            kbm_closed_at,
            kbm_closed_date_wib: kbm_closed_at.map(to_wib_date),
        }
    }))
}

pub async fn apply_kbm_closure_state(
    pool: &PgPool,
    tenant_id: Uuid,
    actor_id: Option<Uuid>,
    is_closed: bool,
    reason: Option<String>,
) -> Result<Option<KbmClosureState>, sqlx::Error> {
    let cleaned_reason = reason
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty());

    if is_closed {
        let default_reason = cleaned_reason.unwrap_or_else(|| {
            "Ujian ASAS — Jadwal KBM reguler ditutup sementara".to_string()
        });
        let res = sqlx::query(
            r#"
            UPDATE academic_years
            SET kbm_is_closed = TRUE,
                kbm_closed_semester = current_semester,
                kbm_closed_reason = $2,
                kbm_closed_at = COALESCE(kbm_closed_at, NOW()),
                kbm_closed_by = COALESCE($3, kbm_closed_by),
                updated_at = NOW()
            WHERE tenant_id = $1 AND is_active = true AND deleted_at IS NULL
            "#,
        )
        .bind(tenant_id)
        .bind(&default_reason)
        .bind(actor_id)
        .execute(pool)
        .await?;

        if res.rows_affected() == 0 {
            sqlx::query(
                r#"
                UPDATE academic_years
                SET is_active = TRUE,
                    kbm_is_closed = TRUE,
                    kbm_closed_semester = current_semester,
                    kbm_closed_reason = $2,
                    kbm_closed_at = COALESCE(kbm_closed_at, NOW()),
                    kbm_closed_by = COALESCE($3, kbm_closed_by),
                    updated_at = NOW()
                WHERE id = (
                    SELECT id FROM academic_years
                    WHERE tenant_id = $1 AND deleted_at IS NULL
                    ORDER BY is_active DESC, updated_at DESC, start_date DESC
                    LIMIT 1
                )
                "#,
            )
            .bind(tenant_id)
            .bind(&default_reason)
            .bind(actor_id)
            .execute(pool)
            .await?;
        }

        let today_wib = today_wib_date();
        sqlx::query(
            r#"
            UPDATE learning_sessions ls
            SET status = 'cancelled',
                notes = COALESCE(NULLIF(TRIM(ls.notes), ''), $3),
                updated_at = NOW()
            WHERE ls.tenant_id = $1
              AND ls.deleted_at IS NULL
              AND COALESCE(ls.session_type, 'scheduled') = 'scheduled'
              AND ls.session_date >= $2
              AND ls.started_at IS NULL
              AND COALESCE(NULLIF(TRIM(ls.notes), ''), '') = ''
              AND ls.status IN ('scheduled', 'active', 'completed')
              AND NOT EXISTS (
                  SELECT 1 FROM session_attendances sa WHERE sa.session_id = ls.id
              )
            "#,
        )
        .bind(tenant_id)
        .bind(today_wib)
        .bind(format!("Ditutup otomatis: {}", default_reason))
        .execute(pool)
        .await?;
    } else {
        let res = sqlx::query(
            r#"
            UPDATE academic_years
            SET kbm_is_closed = FALSE,
                kbm_closed_reason = $2,
                kbm_closed_at = NULL,
                kbm_closed_by = NULL,
                updated_at = NOW()
            WHERE tenant_id = $1 AND is_active = true AND deleted_at IS NULL
            "#,
        )
        .bind(tenant_id)
        .bind(&cleaned_reason)
        .execute(pool)
        .await?;

        if res.rows_affected() == 0 {
            sqlx::query(
                r#"
                UPDATE academic_years
                SET is_active = TRUE,
                    kbm_is_closed = FALSE,
                    kbm_closed_reason = $2,
                    kbm_closed_at = NULL,
                    kbm_closed_by = NULL,
                    updated_at = NOW()
                WHERE id = (
                    SELECT id FROM academic_years
                    WHERE tenant_id = $1 AND deleted_at IS NULL
                    ORDER BY is_active DESC, updated_at DESC, start_date DESC
                    LIMIT 1
                )
                "#,
            )
            .bind(tenant_id)
            .bind(&cleaned_reason)
            .execute(pool)
            .await?;
        }
    }

    get_active_kbm_closure_state(pool, tenant_id).await
}

pub fn academic_context_routes() -> Router<ApplicationContext> {
    Router::new().route(
        "/current",
        get(get_current_academic_context).put(update_current_academic_context),
    )
}

struct YearData {
    id: Uuid,
    name: String,
    start_date: chrono::NaiveDate,
    end_date: chrono::NaiveDate,
    current_semester: i16,
    report_date: Option<chrono::NaiveDate>,
    kbm_is_closed: bool,
    kbm_closed_semester: Option<i16>,
    kbm_closed_reason: Option<String>,
    kbm_closed_at: Option<DateTime<Utc>>,
}

fn parse_year_row(row: &sqlx::postgres::PgRow) -> YearData {
    let start_date: chrono::NaiveDate = row
        .try_get::<chrono::NaiveDate, _>("start_date")
        .unwrap_or_else(|_| chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap());
    let end_date: chrono::NaiveDate = row
        .try_get::<chrono::NaiveDate, _>("end_date")
        .unwrap_or_else(|_| chrono::NaiveDate::from_ymd_opt(2027, 6, 30).unwrap());
    let current_semester: i16 = row
        .try_get::<i16, _>("current_semester")
        .unwrap_or(1);
    let report_date: Option<chrono::NaiveDate> = row
        .try_get::<Option<chrono::NaiveDate>, _>("report_date")
        .unwrap_or(None);
    let kbm_is_closed: bool = row.try_get("kbm_is_closed").unwrap_or(false);
    let kbm_closed_semester: Option<i16> = row.try_get("kbm_closed_semester").unwrap_or(None);
    let kbm_closed_reason: Option<String> = row.try_get("kbm_closed_reason").unwrap_or(None);
    let kbm_closed_at: Option<DateTime<Utc>> = row.try_get("kbm_closed_at").unwrap_or(None);

    YearData {
        id: row.get("id"),
        name: row.get("name"),
        start_date,
        end_date,
        current_semester,
        report_date,
        kbm_is_closed,
        kbm_closed_semester,
        kbm_closed_reason,
        kbm_closed_at,
    }
}

struct SchoolData {
    id: Uuid,
    name: String,
    npsn: Option<String>,
    logo_url: Option<String>,
    headmaster_name: Option<String>,
    headmaster_nip: Option<String>,
    address: Option<String>,
    village: Option<String>,
    district: Option<String>,
    regency: Option<String>,
    province: Option<String>,
    postal_code: Option<String>,
    phone_number: Option<String>,
    email: Option<String>,
    website: Option<String>,
}

fn parse_school_row(row: &sqlx::postgres::PgRow) -> SchoolData {
    SchoolData {
        id: row.get("id"),
        name: row.try_get::<String, _>("name").unwrap_or_default(),
        npsn: row.try_get::<Option<String>, _>("npsn").unwrap_or(None),
        logo_url: row.try_get::<Option<String>, _>("logo_url").unwrap_or(None),
        headmaster_name: row.try_get::<Option<String>, _>("headmaster_name").unwrap_or(None),
        headmaster_nip: row.try_get::<Option<String>, _>("headmaster_nip").unwrap_or(None),
        address: row.try_get::<Option<String>, _>("address").unwrap_or(None),
        village: row.try_get::<Option<String>, _>("village").unwrap_or(None),
        district: row.try_get::<Option<String>, _>("district").unwrap_or(None),
        regency: row.try_get::<Option<String>, _>("regency").unwrap_or(None),
        province: row.try_get::<Option<String>, _>("province").unwrap_or(None),
        postal_code: row.try_get::<Option<String>, _>("postal_code").unwrap_or(None),
        phone_number: row.try_get::<Option<String>, _>("phone_number").unwrap_or(None),
        email: row.try_get::<Option<String>, _>("email").unwrap_or(None),
        website: row.try_get::<Option<String>, _>("website").unwrap_or(None),
    }
}

/// Retrieve the active academic context (Year, Semester, Status, and School SSOT).
#[utoipa::path(
    get,
    operation_id = "getCurrentAcademicContext",
    path = "/api/v1/academic/context/current",
    responses(
        (status = 200, description = "Current academic context retrieved successfully", body = inline(ApiResponse<AcademicContextResponse>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Academic"
)]
pub async fn get_current_academic_context(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
) -> Result<Json<ApiResponse<AcademicContextResponse>>, ApiError> {
    // 1. Fetch active academic year for tenant
    let year_row = sqlx::query(
        r#"
        SELECT id, name, start_date, end_date, current_semester, report_date,
               kbm_is_closed, kbm_closed_semester, kbm_closed_reason, kbm_closed_at
        FROM academic_years
        WHERE tenant_id = $1 AND is_active = true AND deleted_at IS NULL
        ORDER BY updated_at DESC
        LIMIT 1
        "#,
    )
    .bind(req_ctx.tenant_id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
            &req_ctx.request_id,
        )
    })?;

    let year = match year_row {
        Some(ref y) => parse_year_row(y),
        None => {
            // Fallback to latest non-deleted year
            let fallback = sqlx::query(
                r#"
                SELECT id, name, start_date, end_date, current_semester, report_date,
                       kbm_is_closed, kbm_closed_semester, kbm_closed_reason, kbm_closed_at
                FROM academic_years
                WHERE tenant_id = $1 AND deleted_at IS NULL
                ORDER BY start_date DESC
                LIMIT 1
                "#,
            )
            .bind(req_ctx.tenant_id)
            .fetch_optional(&ctx.pool)
            .await
            .map_err(|e| {
                ApiError::new(
                    ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
                    &req_ctx.request_id,
                )
            })?;

            if let Some(ref f) = fallback {
                let parsed_f = parse_year_row(f);
                // Activate fallback
                let _ = sqlx::query(
                    "UPDATE academic_years SET is_active = true, updated_at = NOW() WHERE id = $1 AND tenant_id = $2",
                )
                .bind(parsed_f.id)
                .bind(req_ctx.tenant_id)
                .execute(&ctx.pool)
                .await;
                parsed_f
            } else {
                // Auto-provision 2026/2027 default
                let new_id = Uuid::now_v7();
                let inserted_year = sqlx::query(
                    r#"
                    INSERT INTO academic_years (id, tenant_id, name, start_date, end_date, is_active, current_semester, report_date, created_at, updated_at)
                    VALUES ($1, $2, '2026/2027', '2026-07-01', '2027-06-30', true, 1, '2026-12-19', NOW(), NOW())
                    RETURNING id, name, start_date, end_date, current_semester, report_date,
                              kbm_is_closed, kbm_closed_semester, kbm_closed_reason, kbm_closed_at
                    "#,
                )
                .bind(new_id)
                .bind(req_ctx.tenant_id)
                .fetch_one(&ctx.pool)
                .await
                .map_err(|e| {
                    ApiError::new(
                        ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
                        &req_ctx.request_id,
                    )
                })?;

                parse_year_row(&inserted_year)
            }
        }
    };

    // 2. Fetch School Profile for tenant SSOT
    let school_row = sqlx::query(
        r#"
        SELECT id, name, npsn, logo_url, headmaster_name, headmaster_nip, address, village, district, regency, province, postal_code, phone_number, email, website
        FROM schools
        WHERE tenant_id = $1 AND deleted_at IS NULL
        LIMIT 1
        "#,
    )
    .bind(req_ctx.tenant_id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
            &req_ctx.request_id,
        )
    })?;

    let parsed_school = school_row.as_ref().map(parse_school_row);

    let default_school_name = if let Some(ref s) = parsed_school {
        if s.name.trim().is_empty() {
            "Nama Sekolah".to_string()
        } else {
            s.name.clone()
        }
    } else {
        "Nama Sekolah".to_string()
    };

    let semester = year.current_semester;
    let is_even = semester == 2;
    let semester_type = if is_even { "EVEN" } else { "ODD" }.to_string();
    let semester_label = if is_even {
        "Semester 2 (Genap)".to_string()
    } else {
        "Semester 1 (Gasal)".to_string()
    };
    let can_graduate = is_even;
    let report_date_str = year.report_date.map(|d| d.format("%Y-%m-%d").to_string());

    let response = AcademicContextResponse {
        tenant_id: req_ctx.tenant_id,
        academic_year_id: year.id,
        academic_year_name: year.name,
        semester,
        semester_type,
        semester_label,
        is_even_semester: is_even,
        can_graduate_or_promote: can_graduate,
        report_date: report_date_str,
        start_date: year.start_date.format("%Y-%m-%d").to_string(),
        end_date: year.end_date.format("%Y-%m-%d").to_string(),
        kbm_is_closed: year.kbm_is_closed,
        kbm_closed_semester: year.kbm_closed_semester,
        kbm_closed_reason: year.kbm_closed_reason,
        kbm_closed_at: year.kbm_closed_at.map(|dt| dt.to_rfc3339()),

        school_id: parsed_school.as_ref().map(|s| s.id),
        school_name: default_school_name,
        npsn: parsed_school.as_ref().and_then(|s| s.npsn.clone()),
        logo_url: parsed_school.as_ref().and_then(|s| s.logo_url.clone()),
        headmaster_name: parsed_school.as_ref().and_then(|s| s.headmaster_name.clone()),
        headmaster_nip: parsed_school.as_ref().and_then(|s| s.headmaster_nip.clone()),
        address: parsed_school.as_ref().and_then(|s| s.address.clone()),
        village: parsed_school.as_ref().and_then(|s| s.village.clone()),
        district: parsed_school.as_ref().and_then(|s| s.district.clone()),
        regency: parsed_school.as_ref().and_then(|s| s.regency.clone()),
        province: parsed_school.as_ref().and_then(|s| s.province.clone()),
        postal_code: parsed_school.as_ref().and_then(|s| s.postal_code.clone()),
        phone_number: parsed_school.as_ref().and_then(|s| s.phone_number.clone()),
        email: parsed_school.as_ref().and_then(|s| s.email.clone()),
        website: parsed_school.as_ref().and_then(|s| s.website.clone()),
    };

    Ok(Json(ApiResponse::success(response, req_ctx.request_id)))
}

/// Update active academic context (e.g. switch active academic year or semester).
#[utoipa::path(
    put,
    operation_id = "updateCurrentAcademicContext",
    path = "/api/v1/academic/context/current",
    request_body = UpdateAcademicContextRequest,
    responses(
        (status = 200, description = "Current academic context updated successfully", body = inline(ApiResponse<AcademicContextResponse>)),
    ),
    security(
        ("Bearer" = [])
    ),
    tag = "Academic"
)]
pub async fn update_current_academic_context(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<UpdateAcademicContextRequest>,
) -> Result<Json<ApiResponse<AcademicContextResponse>>, ApiError> {
    use crate::middleware::require_permission;
    use school_core::permission::domain::permission_registry::Permission;
    require_permission(&req_ctx.actor, Permission::AcademicManage).map_err(|_| {
        ApiError::new(
            ApplicationError::Unauthorized(
                ErrorCode::AuthPermissionDenied,
                "Insufficient permissions to manage academic context".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;

    // 1. If switching active academic year
    if let Some(target_year_id) = payload.academic_year_id {
        sqlx::query("UPDATE academic_years SET is_active = false, updated_at = NOW() WHERE tenant_id = $1")
            .bind(req_ctx.tenant_id)
            .execute(&ctx.pool)
            .await
            .map_err(|e| {
                ApiError::new(
                    ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
                    &req_ctx.request_id,
                )
            })?;

        sqlx::query("UPDATE academic_years SET is_active = true, updated_at = NOW() WHERE id = $1 AND tenant_id = $2")
            .bind(target_year_id)
            .bind(req_ctx.tenant_id)
            .execute(&ctx.pool)
            .await
            .map_err(|e| {
                ApiError::new(
                    ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
                    &req_ctx.request_id,
                )
            })?;
    }

    // 2. If updating current semester (1 or 2)
    if let Some(sem) = payload.semester {
        let valid_sem = if sem == 2 { 2 } else { 1 };
        sqlx::query(
            r#"
            UPDATE academic_years
            SET current_semester = $1,
                kbm_is_closed = CASE
                    WHEN kbm_closed_semester IS DISTINCT FROM $1 THEN FALSE
                    ELSE kbm_is_closed
                END,
                updated_at = NOW()
            WHERE tenant_id = $2 AND is_active = true
            "#,
        )
        .bind(valid_sem)
        .bind(req_ctx.tenant_id)
        .execute(&ctx.pool)
        .await
        .map_err(|e| {
            ApiError::new(
                ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
                &req_ctx.request_id,
            )
        })?;
    }

    // 3. If updating report date
    if let Some(rd) = payload.report_date {
        sqlx::query("UPDATE academic_years SET report_date = $1, updated_at = NOW() WHERE tenant_id = $2 AND is_active = true")
            .bind(rd)
            .bind(req_ctx.tenant_id)
            .execute(&ctx.pool)
            .await
            .map_err(|e| {
                ApiError::new(
                    ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
                    &req_ctx.request_id,
                )
            })?;
    }

    // 4. If toggling KBM closure state
    if let Some(is_closed) = payload.kbm_is_closed {
        let actor_id = req_ctx.actor.as_ref().map(|a| a.id);
        apply_kbm_closure_state(
            &ctx.pool,
            req_ctx.tenant_id,
            actor_id,
            is_closed,
            payload.kbm_closed_reason.clone(),
        )
        .await
        .map_err(|e| {
            ApiError::new(
                ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::Database(e)),
                &req_ctx.request_id,
            )
        })?;
    }

    // Return the updated context
    get_current_academic_context(State(ctx), req_ctx).await
}
