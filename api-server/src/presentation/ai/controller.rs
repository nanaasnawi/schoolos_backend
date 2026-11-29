use axum::{
    extract::State,
    response::sse::{Event, KeepAlive, Sse},
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use std::convert::Infallible;
use tokio::sync::OnceCell;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use uuid::Uuid;

use crate::{
    bootstrap::ApplicationContext,
    error::ApiError,
    extractors::RequestContext,
    infrastructure::nvidia_ai::{
        self, GeneratedArticleDto, GeneratedAssignmentDto, GeneratedCbtQuizDto,
        GeneratedInfographicDto, OwnedChatMessage, StudentAnalyticsInsightDto,
    },
    response::ApiResponse,
};
use school_core::common::{
    error::{ApplicationError, DomainError},
    error_code::ErrorCode,
};

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GenerateAiContentRequest {
    pub mode: String, // "INFOGRAPHIC" | "ARTICLE" | "ASSIGNMENT" | "QUIZ"
    pub topic: String,
    pub grade_level: Option<String>,
    #[serde(default)]
    pub subject_id: Option<Uuid>,
    pub subject_name: Option<String>,
    pub num_questions: Option<usize>,
    pub num_mcq: Option<usize>,
    pub num_essay: Option<usize>,
    pub difficulty: Option<String>,
    pub assignment_format: Option<String>,
    pub quiz_format: Option<String>,
    pub include_images: Option<bool>,
    #[serde(default)]
    pub question_types: Option<Vec<String>>,
    #[serde(default)]
    pub type_counts: Option<std::collections::HashMap<String, usize>>,
    #[serde(default)]
    pub exam_scope: Option<String>,
    #[serde(default)]
    pub period_label: Option<String>,
    #[serde(default)]
    pub source_materials: Option<Vec<String>>,
    #[serde(default)]
    pub material_ids: Option<Vec<Uuid>>,
}


#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GenerateAiContentResponse {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infographic: Option<GeneratedInfographicDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub article: Option<GeneratedArticleDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignment: Option<GeneratedAssignmentDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiz: Option<GeneratedCbtQuizDto>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GenerateAiImageRequest {
    pub prompt: String,
    pub subject_name: Option<String>,
    pub grade_level: Option<String>,
    pub style: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GenerateAiImageResponse {
    pub url: String,
    pub prompt: String,
    pub model: String,
    pub source: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ParseQuizDocumentRequest {
    pub raw_text: String,
    pub file_name: Option<String>,
    pub subject_name: Option<String>,
    pub grade_level: Option<String>,
}

async fn parse_quiz_document(
    req_ctx: RequestContext,
    Json(payload): Json<ParseQuizDocumentRequest>,
) -> Result<Json<ApiResponse<GeneratedCbtQuizDto>>, ApiError> {
    if payload.raw_text.trim().is_empty() {
        return Err(ApiError::new(
            ApplicationError::Domain(DomainError::Validation(
                "Teks hasil ekstraksi dokumen tidak boleh kosong".to_string(),
            )),
            &req_ctx.request_id,
        ));
    }

    let quiz = nvidia_ai::parse_quiz_document_from_text(
        &payload.raw_text,
        payload.file_name.as_deref(),
        payload.subject_name.as_deref(),
        payload.grade_level.as_deref(),
    )
    .await
    .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

    Ok(Json(ApiResponse::success(quiz, req_ctx.request_id)))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AnalyzeStudentRequest {
    pub student_id: Uuid,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TanyaAiMessageDto {
    pub role: String, // "user" | "assistant" | "system"
    pub content: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TanyaAiRequest {
    pub question: String,
    pub subject_name: Option<String>,
    pub grade_level: Option<String>,
    pub history: Option<Vec<TanyaAiMessageDto>>,
    pub context: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct TanyaAiResponse {
    pub reply: String,
    pub model: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AiFeedbackRequest {
    pub thread_id: String,
    pub message_id: String,
    pub rating: String, // "UP" | "DOWN"
    pub question_text: Option<String>,
    pub ai_reply_text: String,
    pub subject_name: Option<String>,
    pub grade_level: Option<String>,
    pub model_name: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AiFeedbackResponse {
    pub id: Uuid,
    pub rating: String,
    pub recorded: bool,
}

pub fn ai_routes() -> Router<ApplicationContext> {
    Router::new()
        .route("/generate-content", post(generate_content))
        .route("/generate-image", post(generate_image))
        .route("/parse-quiz-document", post(parse_quiz_document))
        .route("/analytics/student", post(analyze_student))
        .route("/tanya-ai", post(tanya_ai))
        .route("/tanya-ai/stream", post(tanya_ai_stream))
        .route("/feedback", post(submit_ai_feedback))
}

#[utoipa::path(
    post,
    path = "/api/v1/ai/generate-image",
    request_body = GenerateAiImageRequest,
    responses(
        (status = 200, description = "Generated educational image with FLUX AI successfully", body = inline(ApiResponse<GenerateAiImageResponse>)),
        (status = 400, description = "Validation error")
    ),
    security(("Bearer" = []))
)]
async fn generate_image(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<GenerateAiImageRequest>,
) -> Result<Json<ApiResponse<GenerateAiImageResponse>>, ApiError> {
    use crate::middleware::require_permission;
    use school_core::permission::domain::permission_registry::Permission;
    require_permission(&req_ctx.actor, Permission::LearningQuizCreate)
        .or_else(|_| require_permission(&req_ctx.actor, Permission::LearningQuizUpdate))
        .or_else(|_| require_permission(&req_ctx.actor, Permission::LearningMaterialCreate))
        .map_err(|_| {
            ApiError::new(
                ApplicationError::Unauthorized(
                    ErrorCode::AuthPermissionDenied,
                    "Hanya guru atau staf akademik yang dapat membuat gambar soal AI".to_string(),
                ),
                &req_ctx.request_id,
            )
        })?;

    let prompt = payload.prompt.trim();
    if prompt.chars().count() < 3 {
        return Err(ApiError::new(
            ApplicationError::Domain(DomainError::Validation(
                "Deskripsi gambar minimal 3 karakter".to_string(),
            )),
            &req_ctx.request_id,
        ));
    }

    let subject = payload.subject_name.as_deref().unwrap_or("Umum");
    let grade = payload.grade_level.as_deref().unwrap_or("Kurikulum Merdeka");

    let (url, model) = crate::infrastructure::cloudflare_ai::generate_quiz_question_image(
        &ctx.pool,
        prompt,
        subject,
        grade,
        payload.style.as_deref(),
    )
    .await
    .map_err(|err| {
        ApiError::new(
            ApplicationError::Internal(format!("Gagal generate gambar FLUX AI: {err}")),
            &req_ctx.request_id,
        )
    })?;

    Ok(Json(ApiResponse::success(
        GenerateAiImageResponse {
            url,
            prompt: prompt.to_string(),
            model,
            source: "flux-ai".to_string(),
        },
        req_ctx.request_id,
    )))
}

fn extract_assessment_topic_keywords(clean_topic: &str, subject: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "kurikulum", "merdeka", "kompetensi", "pembelajaran", "materi", "semester",
        "ulangan", "ujian", "evaluasi", "asesmen", "sumatif", "formatif", "tengah",
        "akhir", "harian", "bulanan", "tahun", "ajaran", "kelas", "paket", "setara",
        "kesetaraan", "umum", "dasar", "lanjut", "tingkat", "bagian", "cakupan",
        "terakhir", "bulan", "minggu", "rangkuman", "ringkasan", "soal", "butir",
        "kuis", "tugas", "siswa", "peserta", "didik", "belajar", "bab", "topik",
        "tentang", "untuk", "dalam", "dengan", "pada", "yang", "dari", "atau",
        "pelajaran", "mata", "modul", "ajar", "latihan", "praktik", "praktek",
    ];

    let subj_lower = subject.trim().to_ascii_lowercase();
    let subject_allows_indonesia = subj_lower.contains("indonesia")
        || subj_lower.contains("sejarah")
        || subj_lower.contains("ppkn")
        || subj_lower.contains("pancasila")
        || subj_lower.contains("ips")
        || subj_lower.contains("geografi");

    let mut seen = std::collections::HashSet::new();
    let mut words: Vec<String> = clean_topic
        .split(|c: char| !c.is_alphanumeric())
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| w.len() >= 4)
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .filter(|w| subject_allows_indonesia || w != "indonesia")
        .filter(|w| !w.chars().all(|c| c.is_ascii_digit()))
        .filter(|w| seen.insert(w.clone()))
        .collect();

    words.sort_by(|a, b| b.len().cmp(&a.len()));
    words
}

fn material_row_matches_subject_and_grade(
    row_subject_id: Option<Uuid>,
    requested_subject_id: Option<Uuid>,
    row_subject_name: &str,
    title: &str,
    class_name: &str,
    effective_subject: &str,
    grade: &str,
    clean_topic: &str,
) -> bool {
    if let (Some(req_id), Some(row_id)) = (requested_subject_id, row_subject_id) {
        if req_id != row_id {
            return false;
        }
    } else if !source_subject_matches_effective(row_subject_name, title, effective_subject) {
        return false;
    }

    let grade_meta = if class_name.trim().is_empty() {
        title.to_string()
    } else {
        format!("{title} {class_name}")
    };
    if !book_grade_band_compatible(&grade_meta, grade, clean_topic) {
        return false;
    }
    if math_or_topic_conflicts(title, clean_topic) {
        return false;
    }
    true
}

async fn fetch_grounded_material_context_for_generation(
    pool: &sqlx::PgPool,
    tenant_id: Uuid,
    subject_id: Option<Uuid>,
    subject: &str,
    grade: &str,
    clean_topic: &str,
    material_ids: Option<&[Uuid]>,
    source_materials: Option<&[String]>,
    exam_scope: Option<&str>,
    period_label: Option<&str>,
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(scope) = exam_scope.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("Cakupan Evaluasi: {scope}"));
    }
    if let Some(period) = period_label.map(str::trim).filter(|p| !p.is_empty()) {
        lines.push(format!("Periode Materi: {period}"));
    }

    let filter_rows = |rows: Vec<sqlx::postgres::PgRow>| -> Vec<sqlx::postgres::PgRow> {
        rows.into_iter()
            .filter(|r| {
                let title: String = r.try_get("title").unwrap_or_default();
                let row_subj: String = r.try_get("subject_name").unwrap_or_default();
                let class_name: String = r.try_get("class_name").unwrap_or_default();
                let row_subj_id: Option<Uuid> = r.try_get("subject_id").ok().flatten();
                material_row_matches_subject_and_grade(
                    row_subj_id,
                    subject_id,
                    &row_subj,
                    &title,
                    &class_name,
                    subject,
                    grade,
                    clean_topic,
                )
            })
            .take(6)
            .collect()
    };

    let mut mat_rows = if let Some(ids) = material_ids.filter(|v| !v.is_empty()) {
        let raw_rows = sqlx::query(
            r#"
            SELECT
                m.title,
                COALESCE(m.description, '') AS description,
                COALESCE(s.name, '') AS subject_name,
                COALESCE(c.name, '') AS class_name,
                m.subject_id
            FROM learning_materials m
            LEFT JOIN subjects s ON s.id = m.subject_id
            LEFT JOIN classes c ON c.id = m.class_id AND c.deleted_at IS NULL
            WHERE m.tenant_id = $1
              AND m.deleted_at IS NULL
              AND m.id = ANY($2)
            ORDER BY m.updated_at DESC
            LIMIT 12
            "#,
        )
        .bind(tenant_id)
        .bind(ids)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        filter_rows(raw_rows)
    } else {
        Vec::new()
    };

    if mat_rows.is_empty() {
        if let Some(titles) = source_materials.filter(|t| !t.is_empty()) {
            let clean_titles: Vec<String> = titles
                .iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .take(12)
                .collect();
            if !clean_titles.is_empty() {
                let raw_rows = sqlx::query(
                    r#"
                    SELECT
                        m.title,
                        COALESCE(m.description, '') AS description,
                        COALESCE(s.name, '') AS subject_name,
                        COALESCE(c.name, '') AS class_name,
                        m.subject_id
                    FROM learning_materials m
                    LEFT JOIN subjects s ON s.id = m.subject_id
                    LEFT JOIN classes c ON c.id = m.class_id AND c.deleted_at IS NULL
                    WHERE m.tenant_id = $1
                      AND m.deleted_at IS NULL
                      AND m.title = ANY($2)
                    ORDER BY m.updated_at DESC
                    LIMIT 12
                    "#,
                )
                .bind(tenant_id)
                .bind(&clean_titles)
                .fetch_all(pool)
                .await
                .unwrap_or_default();
                mat_rows = filter_rows(raw_rows);
            }
        }
    }

    if mat_rows.is_empty() {
        let subj_root = subject.split('(').next().unwrap_or(subject).trim();
        let has_specific_subject = !subj_root.is_empty() && !subj_root.eq_ignore_ascii_case("umum");
        let keywords = extract_assessment_topic_keywords(clean_topic, subject);
        let kw_like = keywords
            .first()
            .map(|k| format!("%{k}%"))
            .unwrap_or_default();
        let subj_like = if has_specific_subject {
            format!("%{subj_root}%")
        } else {
            String::new()
        };

        // Strict subject-isolated fallback: NEVER pull materials from unrelated subjects via loose description ILIKE
        let raw_rows = if let Some(req_sid) = subject_id {
            sqlx::query(
                r#"
                SELECT
                    m.title,
                    COALESCE(m.description, '') AS description,
                    COALESCE(s.name, '') AS subject_name,
                    COALESCE(c.name, '') AS class_name,
                    m.subject_id
                FROM learning_materials m
                LEFT JOIN subjects s ON s.id = m.subject_id
                LEFT JOIN classes c ON c.id = m.class_id AND c.deleted_at IS NULL
                WHERE m.tenant_id = $1
                  AND m.deleted_at IS NULL
                  AND m.is_active = true
                  AND (m.subject_id = $2 OR ($3 <> '' AND s.name ILIKE $3))
                ORDER BY
                  CASE WHEN m.subject_id = $2 THEN 0 ELSE 1 END,
                  CASE
                    WHEN $4 <> '' AND m.title ILIKE $4 THEN 0
                    WHEN $4 <> '' AND m.description ILIKE $4 THEN 1
                    ELSE 2
                  END,
                  m.updated_at DESC
                LIMIT 16
                "#,
            )
            .bind(tenant_id)
            .bind(req_sid)
            .bind(&subj_like)
            .bind(&kw_like)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        } else if has_specific_subject {
            sqlx::query(
                r#"
                SELECT
                    m.title,
                    COALESCE(m.description, '') AS description,
                    COALESCE(s.name, '') AS subject_name,
                    COALESCE(c.name, '') AS class_name,
                    m.subject_id
                FROM learning_materials m
                LEFT JOIN subjects s ON s.id = m.subject_id
                LEFT JOIN classes c ON c.id = m.class_id AND c.deleted_at IS NULL
                WHERE m.tenant_id = $1
                  AND m.deleted_at IS NULL
                  AND m.is_active = true
                  AND s.name ILIKE $2
                ORDER BY
                  CASE
                    WHEN $3 <> '' AND m.title ILIKE $3 THEN 0
                    WHEN $3 <> '' AND m.description ILIKE $3 THEN 1
                    ELSE 2
                  END,
                  m.updated_at DESC
                LIMIT 16
                "#,
            )
            .bind(tenant_id)
            .bind(&subj_like)
            .bind(&kw_like)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        } else if !kw_like.is_empty() {
            sqlx::query(
                r#"
                SELECT
                    m.title,
                    COALESCE(m.description, '') AS description,
                    COALESCE(s.name, '') AS subject_name,
                    COALESCE(c.name, '') AS class_name,
                    m.subject_id
                FROM learning_materials m
                LEFT JOIN subjects s ON s.id = m.subject_id
                LEFT JOIN classes c ON c.id = m.class_id AND c.deleted_at IS NULL
                WHERE m.tenant_id = $1
                  AND m.deleted_at IS NULL
                  AND m.is_active = true
                  AND m.title ILIKE $2
                ORDER BY m.updated_at DESC
                LIMIT 8
                "#,
            )
            .bind(tenant_id)
            .bind(&kw_like)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
        } else {
            Vec::new()
        };

        mat_rows = filter_rows(raw_rows);
    }

    let mut total_excerpt_chars = 0usize;
    for r in mat_rows {
        if total_excerpt_chars >= 2000 {
            break;
        }
        let title: String = r.try_get("title").unwrap_or_default();
        let desc: String = r.try_get("description").unwrap_or_default();
        let compact_desc: String = desc
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(450)
            .collect();
        if !title.trim().is_empty() {
            let entry = if compact_desc.is_empty() {
                format!("- Judul Materi: {}", title.trim())
            } else {
                total_excerpt_chars += compact_desc.chars().count();
                format!("- Judul Materi: {} | Ringkasan Konten: {}", title.trim(), compact_desc)
            };
            lines.push(entry);
        }
    }

    if let Some(titles) = source_materials.filter(|t| !t.is_empty()) {
        if total_excerpt_chars == 0 {
            let joined = titles
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .filter(|s| {
                    source_subject_matches_effective("", s, subject)
                        && book_grade_band_compatible(s, grade, clean_topic)
                        && !math_or_topic_conflicts(s, clean_topic)
                })
                .take(10)
                .collect::<Vec<_>>()
                .join("; ");
            if !joined.is_empty() {
                lines.push(format!("- Topik Materi Terpilih: {joined}"));
            }
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/ai/generate-content",
    request_body = GenerateAiContentRequest,
    responses(
        (status = 200, description = "Generated AI content successfully", body = inline(ApiResponse<GenerateAiContentResponse>)),
        (status = 400, description = "Validation error")
    ),
    security(("Bearer" = []))
)]
async fn generate_content(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<GenerateAiContentRequest>,
) -> Result<Json<ApiResponse<GenerateAiContentResponse>>, ApiError> {
    let topic = payload.topic.trim();
    if topic.is_empty() {
        return Err(ApiError::new(
            ApplicationError::Domain(DomainError::Validation("Topik materi pembelajaran wajib diisi".to_string())),
            &req_ctx.request_id,
        ));
    }

    let grade = payload.grade_level.as_deref().unwrap_or("Kelas 5 SD");
    let subject = payload.subject_name.as_deref().unwrap_or("Umum");
    let num_q = payload.num_questions.unwrap_or(5).clamp(1, 50);
    let diff = payload.difficulty.as_deref().unwrap_or("Sedang");
    let include_images = payload.include_images.unwrap_or(true);

    match payload.mode.to_uppercase().as_str() {
        "INFOGRAPHIC" => {
            let info = nvidia_ai::generate_infographic(&ctx.pool, topic, grade, subject, include_images)
                .await
                .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

            Ok(Json(ApiResponse::success(
                GenerateAiContentResponse {
                    mode: "INFOGRAPHIC".to_string(),
                    infographic: Some(info),
                    article: None,
                    assignment: None,
                    quiz: None,
                },
                req_ctx.request_id,
            )))
        }
        "ARTICLE" => {
            let art = nvidia_ai::generate_article(topic, grade, subject)
                .await
                .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

            Ok(Json(ApiResponse::success(
                GenerateAiContentResponse {
                    mode: "ARTICLE".to_string(),
                    infographic: None,
                    article: Some(art),
                    assignment: None,
                    quiz: None,
                },
                req_ctx.request_id,
            )))
        }
        "ASSIGNMENT" => {
            let format = payload.assignment_format.as_deref().unwrap_or("STRUCTURED_QUESTIONS");
            let fmt_upper = format.to_uppercase();
            let is_pure_game = fmt_upper == "INTERACTIVE_GAMES";
            let is_any_game = is_pure_game || fmt_upper.contains("GAME");
            let is_homework = fmt_upper == "HOMEWORK_PR"
                || (!is_any_game && (fmt_upper.contains("HOMEWORK") || fmt_upper.contains("PR")));

            let mut num_mcq = if is_homework || is_pure_game {
                0
            } else {
                payload.num_mcq
                    .or_else(|| payload.num_questions.map(|q| (q * 7 / 10).max(1)))
                    .unwrap_or(4)
                    .clamp(0, 25)
            };

            let num_essay = if is_any_game {
                0
            } else if is_homework {
                payload.num_essay
                    .or(payload.num_questions)
                    .unwrap_or(2)
                    .clamp(1, 15)
            } else {
                payload.num_essay
                    .or_else(|| payload.num_questions.map(|q| q.saturating_sub(num_mcq).max(1)))
                    .unwrap_or(2)
                    .clamp(0, 15)
            };

            if !is_homework && !is_any_game && num_mcq == 0 && num_essay == 0 {
                num_mcq = 4;
            }

            let include_images = payload.include_images.unwrap_or(false);
            let (clean_topic, _extracted_scope) = nvidia_ai::extract_clean_assessment_topic(topic);
            let material_context = fetch_grounded_material_context_for_generation(
                &ctx.pool,
                req_ctx.tenant_id,
                payload.subject_id,
                subject,
                grade,
                &clean_topic,
                payload.material_ids.as_deref(),
                payload.source_materials.as_deref(),
                payload.exam_scope.as_deref(),
                payload.period_label.as_deref(),
            )
            .await;

            let task = nvidia_ai::generate_assignment(
                &ctx.pool,
                &clean_topic,
                grade,
                subject,
                Some(format),
                num_mcq,
                num_essay,
                diff,
                include_images,
                material_context.as_deref(),
            )
            .await
            .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

            Ok(Json(ApiResponse::success(
                GenerateAiContentResponse {
                    mode: "ASSIGNMENT".to_string(),
                    infographic: None,
                    article: None,
                    assignment: Some(task),
                    quiz: None,
                },
                req_ctx.request_id,
            )))
        }
        "QUIZ" => {
            let quiz_format = payload.quiz_format.as_deref();
            let requested_types = payload.question_types.as_deref();
            let has_variatif_types = requested_types
                .map(|ts| {
                    ts.iter().any(|t| {
                        let u = t.trim().to_uppercase();
                        u != "MULTIPLE_CHOICE" && u != "PG" && u != "ESSAY" && u != "URAIAN"
                    })
                })
                .unwrap_or(false)
                || quiz_format
                    .map(|f| f.to_uppercase().contains("VARIATIF"))
                    .unwrap_or(false);
            let is_mixed = has_variatif_types
                || quiz_format
                    .map(|f| f.to_uppercase() == "MIXED" || f.to_uppercase().contains("CAMPURAN"))
                    .unwrap_or_else(|| payload.num_essay.map(|e| e > 0).unwrap_or(false));
            let num_mcq = payload.num_mcq
                .or_else(|| {
                    if is_mixed {
                        payload.num_questions.map(|q| (q * 7 / 10).max(1))
                    } else {
                        payload.num_questions
                    }
                })
                .unwrap_or(if is_mixed { 10 } else { num_q })
                .clamp(0, 50);
            let num_essay = if is_mixed {
                payload.num_essay
                    .or_else(|| payload.num_questions.map(|q| q.saturating_sub(num_mcq)))
                    .unwrap_or(2)
                    .clamp(0, 25)
            } else {
                0
            };
            let include_images = payload.include_images.unwrap_or(false);
            let (clean_topic, extracted_scope) = nvidia_ai::extract_clean_assessment_topic(topic);
            let effective_scope = payload
                .exam_scope
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(extracted_scope.as_deref());
            let material_context = fetch_grounded_material_context_for_generation(
                &ctx.pool,
                req_ctx.tenant_id,
                payload.subject_id,
                subject,
                grade,
                &clean_topic,
                payload.material_ids.as_deref(),
                payload.source_materials.as_deref(),
                effective_scope,
                payload.period_label.as_deref(),
            )
            .await;

            let quiz = nvidia_ai::generate_cbt_quiz(
                &ctx.pool,
                &clean_topic,
                grade,
                subject,
                quiz_format,
                requested_types,
                payload.type_counts.as_ref(),
                num_mcq,
                num_essay,
                diff,
                include_images,
                material_context.as_deref(),
            )
            .await
            .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

            Ok(Json(ApiResponse::success(
                GenerateAiContentResponse {
                    mode: "QUIZ".to_string(),
                    infographic: None,
                    article: None,
                    assignment: None,
                    quiz: Some(quiz),
                },
                req_ctx.request_id,
            )))
        }

        other => Err(ApiError::new(
            ApplicationError::Domain(DomainError::Validation(format!(
                "Mode '{other}' tidak didukung. Pilihan: INFOGRAPHIC, ARTICLE, ASSIGNMENT, QUIZ"
            ))),
            &req_ctx.request_id,
        )),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/ai/analytics/student",
    request_body = AnalyzeStudentRequest,
    responses(
        (status = 200, description = "Generated student AI analytics successfully", body = inline(ApiResponse<StudentAnalyticsInsightDto>)),
        (status = 404, description = "Student not found")
    ),
    security(("Bearer" = []))
)]
async fn analyze_student(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<AnalyzeStudentRequest>,
) -> Result<Json<ApiResponse<StudentAnalyticsInsightDto>>, ApiError> {
    // 1. Fetch student basic info
    let student_row = sqlx::query(
        r#"
        SELECT s.id, s.full_name as name, COALESCE(c.name, 'Kelas Umum') as class_name
        FROM students s
        LEFT JOIN enrollments e ON e.student_id = s.id AND (e.status = 'ACTIVE' OR e.status = 'Active')
        LEFT JOIN classes c ON c.id = e.class_id
        WHERE s.id = $1 AND s.tenant_id = $2 AND s.deleted_at IS NULL
        LIMIT 1
        "#
    )
    .bind(payload.student_id)
    .bind(req_ctx.tenant_id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|e| ApiError::new(ApplicationError::from(e), &req_ctx.request_id))?
    .ok_or_else(|| {
        ApiError::new(
            ApplicationError::NotFound(
                ErrorCode::StudentNotFound,
                "Siswa tidak ditemukan".to_string(),
            ),
            &req_ctx.request_id,
        )
    })?;

    let student_name: String = student_row.get("name");
    let class_name: String = student_row.get("class_name");

    // 2. Compute attendance rate
    let attendance_row = sqlx::query(
        r#"
        SELECT 
            COUNT(*) as total_days,
            COUNT(*) FILTER (WHERE UPPER(status) = 'PRESENT' OR UPPER(status) = 'HADIR') as present_days
        FROM session_attendances
        WHERE student_id = $1 AND tenant_id = $2
        "#
    )
    .bind(payload.student_id)
    .bind(req_ctx.tenant_id)
    .fetch_optional(&ctx.pool)
    .await
    .ok()
    .flatten();

    let (total_days, present_days): (i64, i64) = attendance_row
        .map(|r| (r.get("total_days"), r.get("present_days")))
        .unwrap_or((0, 0));

    let attendance_pct = if total_days > 0 {
        (present_days as f64 / total_days as f64) * 100.0
    } else {
        90.0 // Default healthy benchmark if no attendance logged yet
    };

    // 3. Compute quiz average score
    let score_row = sqlx::query(
        r#"
        SELECT COALESCE(AVG(score), 75.0) as avg_score
        FROM quiz_attempts
        WHERE student_id = $1 AND tenant_id = $2 AND status IN ('submitted', 'graded')
        "#
    )
    .bind(payload.student_id)
    .bind(req_ctx.tenant_id)
    .fetch_optional(&ctx.pool)
    .await
    .ok()
    .flatten();

    let avg_score: f64 = score_row.map(|r| r.get("avg_score")).unwrap_or(75.0);

    // 4. Compute uncompleted tasks
    let uncompleted_row = sqlx::query(
        r#"
        SELECT COUNT(*) as uncompleted_count
        FROM student_material_completions
        WHERE student_id = $1 AND tenant_id = $2 AND is_completed = false
        "#
    )
    .bind(payload.student_id)
    .bind(req_ctx.tenant_id)
    .fetch_optional(&ctx.pool)
    .await
    .ok()
    .flatten();

    let uncompleted_tasks: i64 = uncompleted_row.map(|r| r.get("uncompleted_count")).unwrap_or(0);

    // 5. Generate AI diagnosis using NVIDIA NIM
    let insights = nvidia_ai::generate_student_analytics(
        payload.student_id,
        &student_name,
        &class_name,
        attendance_pct,
        avg_score,
        uncompleted_tasks,
    )
    .await
    .map_err(|e| ApiError::new(e, &req_ctx.request_id))?;

    Ok(Json(ApiResponse::success(insights, req_ctx.request_id)))
}

struct PreparedTanyaAiContext {
    messages: Vec<OwnedChatMessage>,
    subject: String,
    question: String,
    fallback_model: String,
}

fn extract_meaningful_topic_keywords(question: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "bantu", "saya", "anda", "kami", "kita", "tolong", "buat", "buatkan", "membuat", "susun",
        "susunkan", "rancang", "rancangan", "draf", "draft", "modul", "ajar", "rpp", "kurikulum",
        "merdeka", "lengkap", "dengan", "untuk", "pada", "dalam", "yang", "dari", "atau", "dan",
        "serta", "tentang", "mengenai", "materi", "topik", "mata", "pelajaran", "mapel", "kelas",
        "jenjang", "paket", "setara", "semester", "ganjil", "genap", "tahun", "ajaran", "durasi",
        "menit", "sesi", "bagaimana", "cara", "berikan", "jelaskan", "analisis", "evaluasi",
        "capaian", "pembelajaran", "tujuan", "alur", "pemahaman", "bermakna", "pertanyaan",
        "pemantik", "kegiatan", "berdiferensiasi", "konten", "proses", "produk", "asesmen",
        "formatif", "sumatif", "rubrik", "kktp", "soal", "kuis", "ujian", "hots", "siswa",
        "peserta", "didik", "warga", "belajar", "guru", "tutor", "pkbm", "sekolah", "workstation",
    ];
    let mut keywords: Vec<String> = Vec::new();
    for raw in question.split(|c: char| !c.is_alphanumeric() && c != '-') {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.len() < 4 || STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if !keywords.contains(&lower) {
            keywords.push(lower);
            if keywords.len() >= 3 {
                break;
            }
        }
    }
    keywords
}

fn infer_effective_subject_from_question(question: &str, fallback_subject: &str) -> String {
    let lower_q = question.to_ascii_lowercase();
    let lower_fallback = fallback_subject.to_ascii_lowercase();

    let bah_indo_hits = [
        "teks fiksi", "unsur intrinsik", "tokoh", "penokohan", "plot", "latar cerita",
        "puisi", "pantun", "cerpen", "paragraf", "kalimat efektif", "imbuhan", "puebi", "eyd",
    ]
    .iter()
    .any(|kw| lower_q.contains(kw));
    if bah_indo_hits && !lower_fallback.contains("indonesia") {
        return "Bahasa Indonesia".to_string();
    }

    let math_hits = [
        "bilangan bulat", "pecahan", "penjumlahan", "pengurangan", "perkalian", "pembagian",
        "bangun datar", "bangun ruang", "geometri", "aljabar", "trigonometri", "matematika",
    ]
    .iter()
    .any(|kw| lower_q.contains(kw));
    if math_hits && !lower_fallback.contains("matematika") {
        return "Matematika".to_string();
    }

    let ipa_hits = [
        "fotosintesis", "ekosistem", "rantai makanan", "energi", "perubahan wujud", "sel tumbuhan",
    ]
    .iter()
    .any(|kw| lower_q.contains(kw));
    if ipa_hits && !lower_fallback.contains("ipa") && !lower_fallback.contains("biologi") {
        return "IPAS / IPA".to_string();
    }

    fallback_subject.to_string()
}

fn token_matches_grade_num(tok: &str, nums: &[&str]) -> bool {
    if nums.contains(&tok) {
        return true;
    }
    // Support class section suffixes like "4a", "7b", "10a", "12b"
    if tok.len() >= 2 && tok.as_bytes().last().map(|b| b.is_ascii_alphabetic()).unwrap_or(false) {
        let prefix = &tok[..tok.len() - 1];
        if prefix.chars().all(|c| c.is_ascii_digit()) && nums.contains(&prefix) {
            return true;
        }
    }
    false
}

fn extract_exact_grade_number(tokens: &[&str]) -> Option<u8> {
    let parse_grade_tok = |tok: &str| -> Option<u8> {
        let base = if tok.len() >= 2
            && tok.as_bytes().last().map(|b| b.is_ascii_alphabetic()).unwrap_or(false)
            && tok[..tok.len() - 1].chars().all(|c| c.is_ascii_digit())
        {
            &tok[..tok.len() - 1]
        } else {
            tok
        };
        match base {
            "i" | "1" => Some(1),
            "ii" | "2" => Some(2),
            "iii" | "3" => Some(3),
            "iv" | "4" => Some(4),
            "v" | "5" => Some(5),
            "vi" | "6" => Some(6),
            "vii" | "7" => Some(7),
            "viii" | "8" => Some(8),
            "ix" | "9" => Some(9),
            "x" | "10" => Some(10),
            "xi" | "11" => Some(11),
            "xii" | "12" => Some(12),
            _ => None,
        }
    };

    let mut found: Vec<u8> = Vec::new();
    for w in tokens.windows(2) {
        if w[0] == "kelas" || w[0] == "kls" {
            if let Some(n) = parse_grade_tok(w[1]) {
                if !found.contains(&n) {
                    found.push(n);
                }
            }
        }
    }
    if found.len() == 1 {
        Some(found[0])
    } else {
        None
    }
}

fn book_grade_band_compatible(title_or_meta: &str, grade: &str, question: &str) -> bool {
    let target = format!("{grade} {question}").to_ascii_lowercase();
    let lower = title_or_meta.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let target_tokens: Vec<&str> = target
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();

    let has_token = |toks: &[&str], needle: &str| toks.iter().any(|t| *t == needle);
    let has_pair = |toks: &[&str], first: &str, seconds: &[&str]| {
        toks.windows(2)
            .any(|w| w[0] == first && token_matches_grade_num(w[1], seconds))
    };

    let elem_nums = ["i", "ii", "iii", "iv", "v", "vi", "1", "2", "3", "4", "5", "6"];
    let junior_nums = ["vii", "viii", "ix", "7", "8", "9"];
    let senior_nums = ["x", "xi", "xii", "10", "11", "12"];

    let is_elementary_target = has_pair(&target_tokens, "paket", &["a"])
        || has_pair(&target_tokens, "setara", &["sd", "mi"])
        || has_pair(&target_tokens, "fase", &["a", "b", "c"])
        || has_pair(&target_tokens, "kelas", &elem_nums)
        || has_token(&target_tokens, "sd")
        || has_token(&target_tokens, "mi");

    let is_junior_target = has_pair(&target_tokens, "paket", &["b"])
        || has_pair(&target_tokens, "setara", &["smp", "mts"])
        || has_pair(&target_tokens, "fase", &["d"])
        || has_pair(&target_tokens, "kelas", &junior_nums)
        || has_token(&target_tokens, "smp")
        || has_token(&target_tokens, "mts");

    let is_senior_target = has_pair(&target_tokens, "paket", &["c"])
        || has_pair(&target_tokens, "setara", &["sma", "smk", "ma"])
        || has_pair(&target_tokens, "fase", &["e", "f"])
        || has_pair(&target_tokens, "kelas", &senior_nums)
        || has_token(&target_tokens, "sma")
        || has_token(&target_tokens, "smk");

    // Reject PAUD / Fase Fondasi guides when targeting SD/SMP/SMA or Paket A/B/C
    let is_paud_book = lower.contains("fase fondasi")
        || lower.contains("taman kanak")
        || lower.contains("anak usia dini")
        || lower.contains("prasekolah")
        || lower.contains("dasar-dasar literasi")
        || lower.contains("dasar dasar literasi")
        || lower.contains("teknologi, rekayasa, dan seni")
        || has_token(&tokens, "paud")
        || has_token(&tokens, "tk");
    if is_paud_book && !has_token(&target_tokens, "paud") && !has_token(&target_tokens, "tk") {
        return false;
    }

    let doc_is_elementary = has_pair(&tokens, "kelas", &elem_nums)
        || has_pair(&tokens, "fase", &["a", "b", "c"])
        || has_pair(&tokens, "paket", &["a"])
        || has_token(&tokens, "sd")
        || has_token(&tokens, "mi");

    let doc_is_junior = has_pair(&tokens, "kelas", &junior_nums)
        || has_pair(&tokens, "fase", &["d"])
        || has_pair(&tokens, "paket", &["b"])
        || has_token(&tokens, "smp")
        || has_token(&tokens, "mts");

    let doc_is_senior = has_pair(&tokens, "kelas", &senior_nums)
        || has_pair(&tokens, "fase", &["e", "f"])
        || has_pair(&tokens, "paket", &["c"])
        || has_token(&tokens, "sma")
        || has_token(&tokens, "smk")
        || has_token(&tokens, "ma");

    if is_elementary_target && !is_junior_target && !is_senior_target {
        let advanced_math_topics = [
            "pra aljabar", "aljabar", "trigonometri", "kalkulus", "logaritma",
            "matriks", "integral", "turunan", "vektor", "persamaan kuadrat", "pythagoras",
        ];
        if doc_is_junior
            || doc_is_senior
            || advanced_math_topics.iter().any(|t| lower.contains(t))
        {
            return false;
        }
    } else if is_junior_target && !is_elementary_target && !is_senior_target {
        if doc_is_elementary || doc_is_senior {
            return false;
        }
    } else if is_senior_target && !is_elementary_target && !is_junior_target {
        if doc_is_elementary || doc_is_junior {
            return false;
        }
    }

    // If target specifies an exact grade (e.g. Paket A Kelas 4) and material specifies a DIFFERENT exact grade (e.g. Kelas 6), reject
    if let (Some(target_num), Some(doc_num)) = (
        extract_exact_grade_number(&target_tokens),
        extract_exact_grade_number(&tokens),
    ) {
        if target_num != doc_num {
            return false;
        }
    }

    true
}

fn canonical_subject_family(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "umum" || lower.contains("workstation") {
        return None;
    }
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has_tok = |needle: &str| tokens.iter().any(|t| *t == needle);

    // Check IPAS strictly BEFORE IPA / IPS
    if has_tok("ipas") || lower.contains("alam dan sosial") {
        return Some("ipas");
    }
    if lower.contains("matematika")
        || has_tok("mtk")
        || has_tok("math")
        || lower.contains("aljabar")
        || lower.contains("kalkulus")
        || lower.contains("geometri")
    {
        return Some("matematika");
    }
    if lower.contains("inggris") || lower.contains("english") {
        return Some("bahasa_inggris");
    }
    if lower.contains("cirebon")
        || lower.contains("sunda")
        || lower.contains("jawa")
        || lower.contains("bahasa daerah")
        || lower.contains("muatan lokal")
        || has_tok("mulok")
    {
        return Some("bahasa_daerah");
    }
    if lower.contains("bahasa indonesia")
        || lower.contains("b. indonesia")
        || lower.contains("bhs indonesia")
        || lower.contains("bhs. indonesia")
        || lower.contains("sastra indonesia")
        || has_tok("bindo")
        || has_tok("bind")
    {
        return Some("bahasa_indonesia");
    }
    if has_tok("ppkn")
        || has_tok("pkn")
        || lower.contains("pancasila")
        || lower.contains("kewarganegaraan")
    {
        return Some("ppkn");
    }
    if lower.contains("agama")
        || has_tok("pai")
        || has_tok("pabp")
        || lower.contains("budi pekerti")
        || lower.contains("akhlak")
        || lower.contains("fiqih")
        || lower.contains("fikih")
    {
        return Some("agama");
    }
    if lower.contains("fisika") {
        return Some("fisika");
    }
    if lower.contains("kimia") {
        return Some("kimia");
    }
    if lower.contains("biologi") {
        return Some("biologi");
    }
    if has_tok("ipa") || lower.contains("ilmu pengetahuan alam") || has_tok("sains") || has_tok("science") {
        return Some("ipa");
    }
    if lower.contains("sejarah") {
        return Some("sejarah");
    }
    if lower.contains("geografi") {
        return Some("geografi");
    }
    if lower.contains("ekonomi") {
        return Some("ekonomi");
    }
    if lower.contains("sosiologi") {
        return Some("sosiologi");
    }
    if has_tok("ips") || lower.contains("ilmu pengetahuan sosial") {
        return Some("ips");
    }
    if has_tok("pjok") || has_tok("penjas") || lower.contains("jasmani") || lower.contains("olahraga") {
        return Some("pjok");
    }
    if lower.contains("seni") || has_tok("sbdp") || has_tok("sbk") || lower.contains("prakarya") {
        return Some("seni_prakarya");
    }
    if lower.contains("informatika") || has_tok("tik") || lower.contains("komputer") {
        return Some("informatika");
    }
    None
}

fn source_subject_matches_effective(
    item_subject: &str,
    item_title: &str,
    effective_subject: &str,
) -> bool {
    let eff = effective_subject.trim().to_ascii_lowercase();
    if eff.is_empty() || eff == "umum" || eff.contains("workstation") {
        return true;
    }

    let eff_family = canonical_subject_family(&eff);
    let item_subj_clean = item_subject.trim().to_ascii_lowercase();

    if !item_subj_clean.is_empty() {
        let item_family = canonical_subject_family(&item_subj_clean);
        if let (Some(ef), Some(itf)) = (eff_family, item_family) {
            if ef != itf {
                return false;
            }
        } else {
            let eff_root = eff.split('(').next().unwrap_or(&eff).trim();
            let item_subj_root = item_subj_clean
                .split('(')
                .next()
                .unwrap_or(&item_subj_clean)
                .trim();
            if item_subj_root != eff_root
                && !item_subj_root.contains(eff_root)
                && !eff_root.contains(item_subj_root)
            {
                return false;
            }
        }
    } else if let Some(ef) = eff_family {
        // Title-only validation: reject if title unmistakably names a different subject family
        if let Some(title_family) = canonical_subject_family(item_title) {
            if title_family != ef {
                return false;
            }
        }
    }

    let combined = format!("{item_subject} {item_title}").to_ascii_lowercase();
    let combined_tokens: Vec<&str> = combined
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has_tok = |needle: &str| combined_tokens.iter().any(|t| *t == needle);

    match eff_family {
        Some("matematika") => {
            let conflicting_phrases = [
                "bahasa indonesia", "teks fiksi", "unsur intrinsik", "fabel", "puisi", "pantun",
                "fisika", "kimia", "biologi", "bahasa inggris", "pendidikan pancasila",
                "sejarah", "geografi", "sosiologi", "ekonomi", "pendidikan agama",
            ];
            let conflicting_toks = ["ipa", "ipas", "ips", "ppkn", "pkn", "pai", "pjok", "sbdp"];
            !conflicting_phrases.iter().any(|c| combined.contains(c))
                && !conflicting_toks.iter().any(|t| has_tok(t))
        }
        Some("bahasa_indonesia") => {
            let conflicting_phrases = [
                "matematika", "kalkulus", "aljabar", "geometri", "trigonometri", "bilangan cacah",
                "fisika", "kimia", "biologi", "bahasa inggris", "pendidikan pancasila",
                "geografi", "ekonomi", "sosiologi",
            ];
            let conflicting_toks = ["ipa", "ipas", "ips", "ppkn", "pkn", "pai", "pjok", "mtk"];
            !conflicting_phrases.iter().any(|c| combined.contains(c))
                && !conflicting_toks.iter().any(|t| has_tok(t))
        }
        Some("bahasa_inggris") => {
            // If subject metadata already matched bahasa_inggris, allow; otherwise require English cue
            if canonical_subject_family(&item_subj_clean) == Some("bahasa_inggris") {
                true
            } else {
                combined.contains("english") || combined.contains("inggris")
            }
        }
        Some("ipa") | Some("ipas") | Some("fisika") | Some("kimia") | Some("biologi") => {
            let conflicting_phrases = [
                "matematika", "bahasa indonesia", "teks fiksi", "unsur intrinsik",
                "bahasa inggris", "pendidikan pancasila", "pendidikan agama",
            ];
            let conflicting_toks = ["ppkn", "pkn", "pai", "pjok", "mtk"];
            !conflicting_phrases.iter().any(|c| combined.contains(c))
                && !conflicting_toks.iter().any(|t| has_tok(t))
        }
        Some("ppkn") | Some("agama") | Some("ips") | Some("sejarah") | Some("geografi")
        | Some("ekonomi") | Some("sosiologi") | Some("bahasa_daerah") | Some("pjok")
        | Some("seni_prakarya") | Some("informatika") => {
            let conflicting_phrases = ["teks fiksi", "unsur intrinsik", "kalkulus", "trigonometri"];
            !conflicting_phrases.iter().any(|c| combined.contains(c))
        }
        _ => true,
    }
}

fn math_or_topic_conflicts(item_title: &str, question: &str) -> bool {
    let title = item_title.to_ascii_lowercase();
    let q = question.to_ascii_lowercase();

    let q_is_add_sub = q.contains("penjumlahan") || q.contains("pengurangan") || q.contains("bilangan cacah");
    let q_mentions_fractions = q.contains("pecahan") || q.contains("desimal") || q.contains("persen");
    let q_mentions_mul_div = q.contains("perkalian") || q.contains("pembagian");
    let q_mentions_geo = q.contains("bangun") || q.contains("geometri") || q.contains("sudut") || q.contains("luas") || q.contains("keliling");

    if q_is_add_sub {
        if !q_mentions_fractions && (title.contains("pecahan") || title.contains("desimal") || title.contains("persen")) {
            return true;
        }
        if !q_mentions_mul_div && (title.contains("perkalian") || title.contains("pembagian")) {
            return true;
        }
        if !q_mentions_geo && (title.contains("bangun datar") || title.contains("bangun ruang") || title.contains("geometri")) {
            return true;
        }
    }

    // For fresh generic RPP requests without fraction/algebra mention, avoid citing mismatched specific topic materials
    let is_generic_math_rpp = is_fresh_rpp_request(question) && !q_mentions_fractions && !q_mentions_mul_div;
    if is_generic_math_rpp
        && (title.contains("perkalian dan pembagian pecahan") || title.contains("pra aljabar"))
    {
        return true;
    }

    false
}

fn sanitize_client_context_for_subject(
    raw_ctx: &str,
    effective_subject: &str,
    question: &str,
) -> String {
    let q_lower = question.to_ascii_lowercase();
    let asks_fiksi = q_lower.contains("fiksi") || q_lower.contains("intrinsik") || q_lower.contains("cerita");
    let has_legacy_17_and_46 =
        raw_ctx.contains("17 Siswa") && raw_ctx.contains("46 Siswa");

    let mut clean_lines: Vec<String> = Vec::new();
    for line in raw_ctx.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();

        // Strip stale hardcoded frontend strings from older cached web clients
        if lower.contains("unsur-unsur intrinsik teks fiksi bab 1") && !asks_fiksi {
            continue;
        }
        if lower.contains("semua tugas sudah selesai dinilai (0 antrean)") {
            continue;
        }
        if has_legacy_17_and_46
            && (lower.contains("17 siswa") || lower.contains("46 siswa"))
        {
            continue;
        }
        // Strip cross-subject or conflicting sub-topic material references from client context
        if (lower.starts_with("- materi/modul ajar terkini:")
            || lower.starts_with("- referensi materi terbaru"))
            && (!source_subject_matches_effective("", trimmed, effective_subject)
                || math_or_topic_conflicts(trimmed, question))
        {
            continue;
        }

        clean_lines.push(line.to_string());
    }
    clean_lines.join("\n")
}

fn is_fresh_rpp_request(question: &str) -> bool {
    let lower = question.to_ascii_lowercase();
    (lower.contains("modul ajar") || lower.contains("rpp"))
        && (lower.contains("buat") || lower.contains("susun") || lower.contains("rancang") || lower.contains("draf"))
}

fn is_poisoned_mixed_subject_turn(content: &str) -> bool {
    let lower = content.to_ascii_lowercase();
    (lower.contains("matematika") && (lower.contains("teks fiksi") || lower.contains("unsur intrinsik") || lower.contains("unsur-unsur intrinsik")))
        || (lower.contains("17 siswa") && lower.contains("46 siswa"))
}

async fn fetch_grounded_curriculum_sources(
    pool: &sqlx::PgPool,
    tenant_id: Uuid,
    question: &str,
    subject: &str,
    grade: &str,
    extra_grade_hint: &str,
) -> Vec<String> {
    let mut sources: Vec<String> = Vec::new();
    let effective_subject = infer_effective_subject_from_question(question, subject);
    let combined_grade_target = format!("{grade} {extra_grade_hint}");
    let keywords = extract_meaningful_topic_keywords(question);
    let primary_keyword = keywords.first().cloned().unwrap_or_default();
    let subject_root = effective_subject
        .split('(')
        .next()
        .unwrap_or(&effective_subject)
        .trim();
    let is_generic_subject = subject_root.is_empty()
        || subject_root.eq_ignore_ascii_case("umum")
        || subject_root.to_ascii_lowercase().contains("workstation");

    let subject_like = if is_generic_subject {
        "__NO_GENERIC_SUBJECT_MATCH__".to_string()
    } else {
        format!("%{}%", subject_root)
    };
    let keyword_like = if primary_keyword.is_empty() {
        "__NO_KEYWORD_MATCH__".to_string()
    } else {
        format!("%{}%", primary_keyword)
    };

    // 1. Real SIBI / Digital Library Books matching effective subject or topic keyword, subject consistency, AND compatible grade band
    if !is_generic_subject || !primary_keyword.is_empty() {
        if let Ok(book_rows) = sqlx::query(
            r#"
            SELECT lb.title,
                   COALESCE(lb.publisher, 'SIBI Kemdikdasmen') AS publisher,
                   lb.total_pages,
                   COALESCE(s.name, '') AS subject_name
            FROM library_books lb
            LEFT JOIN subjects s ON s.id = lb.subject_id
            WHERE (lb.title ILIKE $1 OR s.name ILIKE $1 OR lb.title ILIKE $2)
            ORDER BY CASE WHEN lb.title ILIKE $2 THEN 0 ELSE 1 END, lb.created_at DESC
            LIMIT 10
            "#,
        )
        .bind(&subject_like)
        .bind(&keyword_like)
        .fetch_all(pool)
        .await
        {
            for r in book_rows {
                let title: String = r.try_get("title").unwrap_or_default();
                let publisher: String = r.try_get("publisher").unwrap_or_else(|_| "SIBI Kemdikdasmen".to_string());
                let total_pages: i32 = r.try_get("total_pages").unwrap_or(0);
                let subj: String = r.try_get("subject_name").unwrap_or_default();
                if !title.is_empty()
                    && book_grade_band_compatible(&title, &combined_grade_target, question)
                    && source_subject_matches_effective(&subj, &title, &effective_subject)
                    && !math_or_topic_conflicts(&title, question)
                {
                    sources.push(format!(
                        "Buku SIBI \"{title}\" ({publisher}{}{})",
                        if subj.is_empty() { String::new() } else { format!(", Mapel {subj}") },
                        if total_pages > 0 { format!(", {total_pages} hal.") } else { String::new() }
                    ));
                    if sources.len() >= 3 {
                        break;
                    }
                }
            }
        }
    }

    // 2. Real Teacher Learning Materials in this tenant (filtered by effective subject + grade band)
    if let Ok(mat_rows) = sqlx::query(
        r#"
        SELECT lm.title,
               COALESCE(t.full_name, '') AS teacher_name,
               COALESCE(s.name, '') AS subject_name,
               COALESCE(c.name, '') AS class_name,
               lm.start_page,
               lm.end_page
        FROM learning_materials lm
        LEFT JOIN teachers t ON t.id = lm.teacher_id
        LEFT JOIN subjects s ON s.id = lm.subject_id
        LEFT JOIN classes c ON c.id = lm.class_id AND c.deleted_at IS NULL
        WHERE lm.tenant_id = $1
          AND lm.deleted_at IS NULL
          AND lm.is_active = true
          AND (lm.title ILIKE $2 OR s.name ILIKE $3 OR lm.description ILIKE $2)
        ORDER BY lm.updated_at DESC
        LIMIT 8
        "#,
    )
    .bind(tenant_id)
    .bind(&keyword_like)
    .bind(&subject_like)
    .fetch_all(pool)
    .await
    {
        for r in mat_rows {
            let title: String = r.try_get("title").unwrap_or_default();
            let teacher: String = r.try_get("teacher_name").unwrap_or_default();
            let subj: String = r.try_get("subject_name").unwrap_or_default();
            let cname: String = r.try_get("class_name").unwrap_or_default();
            let sp: Option<i32> = r.try_get("start_page").ok().flatten();
            let ep: Option<i32> = r.try_get("end_page").ok().flatten();
            let grade_meta = format!("{title} {cname}");
            if title.is_empty()
                || !book_grade_band_compatible(&grade_meta, &combined_grade_target, question)
                || !source_subject_matches_effective(&subj, &title, &effective_subject)
                || math_or_topic_conflicts(&title, question)
            {
                continue;
            }
            let page_info = match (sp, ep) {
                (Some(a), Some(b)) => format!(", Halaman {a}–{b}"),
                (Some(a), None) => format!(", Halaman {a}"),
                _ => String::new(),
            };
            let teacher_info = if teacher.is_empty() {
                String::new()
            } else {
                format!(" oleh {teacher}")
            };
            sources.push(format!("Materi Ajar \"{title}\"{teacher_info}{page_info}"));
            if sources.len() >= 5 {
                break;
            }
        }
    }

    // 3. Real Modul Ajar Kurikulum Merdeka authored by teachers (filtered by subject + grade band)
    if let Ok(modul_rows) = sqlx::query(
        r#"
        SELECT ma.title,
               ma.grade_level,
               ma.subject_name,
               COALESCE(u.full_name, '') AS author_name
        FROM modul_ajar ma
        LEFT JOIN users u ON u.id = ma.created_by
        WHERE (ma.tenant_id = $1 OR ma.tenant_id IS NULL)
          AND ma.deleted_at IS NULL
          AND (ma.subject_name ILIKE $2 OR ma.title ILIKE $3 OR ma.grade_level ILIKE $4)
        ORDER BY ma.updated_at DESC
        LIMIT 6
        "#,
    )
    .bind(tenant_id)
    .bind(&subject_like)
    .bind(&keyword_like)
    .bind(format!("%{}%", grade.trim()))
    .fetch_all(pool)
    .await
    {
        for r in modul_rows {
            let title: String = r.try_get("title").unwrap_or_default();
            let m_grade: String = r.try_get("grade_level").unwrap_or_default();
            let m_subj: String = r.try_get("subject_name").unwrap_or_default();
            let author: String = r.try_get("author_name").unwrap_or_default();
            let grade_meta = format!("{title} {m_grade}");
            if !title.is_empty()
                && book_grade_band_compatible(&grade_meta, &combined_grade_target, question)
                && source_subject_matches_effective(&m_subj, &title, &effective_subject)
                && !math_or_topic_conflicts(&title, question)
            {
                let by_author = if author.is_empty() { String::new() } else { format!(" ({author})") };
                sources.push(format!("Modul Ajar \"{title}\" — {m_grade}{by_author}"));
                if sources.len() >= 6 {
                    break;
                }
            }
        }
    }

    sources
}

async fn fetch_principal_teacher_productivity_context(
    pool: &sqlx::PgPool,
    tenant_id: Uuid,
) -> Option<String> {
    let rows = sqlx::query(
        r#"
        SELECT
            COALESCE(NULLIF(TRIM(t.full_name), ''), u.full_name, 'Guru') AS teacher_name,
            COALESCE(NULLIF(TRIM(t.subject), ''), '-') AS subject_name,
            COUNT(DISTINCT m.id) FILTER (WHERE m.deleted_at IS NULL)::bigint AS modules_count,
            COUNT(DISTINCT a.id) FILTER (WHERE a.deleted_at IS NULL)::bigint AS assignments_count,
            COUNT(DISTINCT q.id) FILTER (WHERE q.deleted_at IS NULL)::bigint AS quizzes_count
        FROM teachers t
        LEFT JOIN users u ON u.id = t.user_id
        LEFT JOIN learning_materials m ON m.tenant_id = t.tenant_id AND m.deleted_at IS NULL
            AND (
                m.teacher_id = t.id
                OR (t.user_id IS NOT NULL AND (m.teacher_id = t.user_id OR m.created_by = t.user_id))
            )
        LEFT JOIN assignments a ON a.tenant_id = t.tenant_id AND a.deleted_at IS NULL
            AND (
                a.teacher_id = t.id
                OR (t.user_id IS NOT NULL AND (a.teacher_id = t.user_id OR a.created_by = t.user_id))
            )
        LEFT JOIN quizzes q ON q.tenant_id = t.tenant_id AND q.deleted_at IS NULL
            AND (
                q.teacher_id = t.id
                OR (t.user_id IS NOT NULL AND (q.teacher_id = t.user_id OR q.created_by = t.user_id))
            )
        WHERE t.tenant_id = $1 AND t.deleted_at IS NULL
        GROUP BY
            t.id,
            COALESCE(NULLIF(TRIM(t.full_name), ''), u.full_name, 'Guru'),
            COALESCE(NULLIF(TRIM(t.subject), ''), '-')
        ORDER BY
            (
                COUNT(DISTINCT m.id) FILTER (WHERE m.deleted_at IS NULL)
                + COUNT(DISTINCT a.id) FILTER (WHERE a.deleted_at IS NULL)
                + COUNT(DISTINCT q.id) FILTER (WHERE q.deleted_at IS NULL)
            ) DESC,
            teacher_name ASC
        LIMIT 60
        "#,
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .ok()?;

    if rows.is_empty() {
        return None;
    }

    let teacher_count = rows.len();
    let mut sum_modules: i64 = 0;
    let mut sum_assignments: i64 = 0;
    let mut sum_quizzes: i64 = 0;
    let mut entries: Vec<String> = Vec::with_capacity(teacher_count);

    for (idx, row) in rows.iter().enumerate() {
        let name: String = row
            .try_get("teacher_name")
            .unwrap_or_else(|_| "Guru".to_string());
        let subject: String = row
            .try_get("subject_name")
            .unwrap_or_else(|_| "-".to_string());
        let modules: i64 = row.try_get("modules_count").unwrap_or(0);
        let assignments: i64 = row.try_get("assignments_count").unwrap_or(0);
        let quizzes: i64 = row.try_get("quizzes_count").unwrap_or(0);
        let total = modules + assignments + quizzes;

        sum_modules += modules;
        sum_assignments += assignments;
        sum_quizzes += quizzes;

        entries.push(format!(
            "{}. {} ({}) — Modul: {}, Tugas: {}, Kuis CBT: {}, Total: {}",
            idx + 1,
            name,
            subject,
            modules,
            assignments,
            quizzes,
            total
        ));
    }

    let denom = teacher_count as f64;
    let avg_modules = (sum_modules as f64) / denom;
    let avg_assignments = (sum_assignments as f64) / denom;
    let avg_quizzes = (sum_quizzes as f64) / denom;

    Some(format!(
        "[DAFTAR KEAKTIFAN AKTUAL PER GURU DARI DATABASE ({teacher_count} Guru, Diurutkan Paling Aktif s.d. Terendah)]\n\
        Ringkasan Tepat: Total Guru Aktif = {teacher_count}, Total Modul Terkait Guru = {sum_modules} (rerata {avg_modules:.2} modul/guru), Total Tugas Terkait Guru = {sum_assignments} (rerata {avg_assignments:.2} tugas/guru), Total Kuis CBT Terkait Guru = {sum_quizzes} (rerata {avg_quizzes:.2} kuis/guru).\n\
        Daftar Nama Asli Guru & Statistik Aktual:\n\
        {}\n\
        ATURAN KETAT ANALISIS KEPALA SEKOLAH:\n\
        - WAJIB menyebut NAMA ASLI GURU dan angka aktual dari daftar di atas untuk Top 3, Kelompok Menengah, dan Bottom 3 (butuh intervensi).\n\
        - DILARANG KERAS memakai nama samaran ilustratif ('Guru A', 'Guru B', 'Guru X', 'Guru Y', 'Guru Z'), menulis 'Data bersifat ilustratif', atau menyuruh menghubungi koordinator akademik.\n\
        - DILARANG KERAS mengarang angka estimasi/korelasi memakai '~' (seperti '~45 siswa', '~80 siswa', '~41 siswa', atau 'sekitar 41 siswa') untuk mengaitkan guru Top/Bottom 3 dengan siswa at-risk tanpa data pemetaan per kelas/mapel yang nyata di konteks.\n\
        - Jaga konsistensi angka rasio/rerata tepat 2 desimal (misal {avg_modules:.2} modul/guru dan {avg_assignments:.2} tugas/guru) di seluruh tabel & narasi.",
        entries.join("\n")
    ))
}

async fn fetch_principal_at_risk_breakdown_context(
    pool: &sqlx::PgPool,
    tenant_id: Uuid,
) -> Option<String> {
    let (
        active_students_res,
        gradebook_failed_res,
        unsubmitted_assign_res,
        low_assign_res,
        unread_mat_res,
        absent_att_res,
        low_quiz_res,
        by_class_res,
        by_subject_res,
        by_class_subject_res,
    ) = tokio::join!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM students WHERE tenant_id = $1 AND status IN ('Active', 'active') AND deleted_at IS NULL",
        )
        .bind(tenant_id)
        .fetch_one(pool),
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(DISTINCT student_id) FROM gradebooks WHERE tenant_id = $1 AND passed = false",
        )
        .bind(tenant_id)
        .fetch_one(pool),
        sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(DISTINCT s.id)::bigint
            FROM assignments a
            JOIN classes c ON c.id = a.class_id AND c.deleted_at IS NULL
            JOIN enrollments en ON en.class_id = c.id AND (en.status ILIKE 'active' OR en.status IS NULL)
            JOIN students s ON s.id = en.student_id AND s.deleted_at IS NULL AND s.is_active = true
            LEFT JOIN assignment_submissions sub ON sub.assignment_id = a.id
                AND (sub.student_id = s.id OR (s.user_id IS NOT NULL AND sub.student_id = s.user_id))
            WHERE a.tenant_id = $1
              AND a.deleted_at IS NULL
              AND a.is_active = true
              AND (a.status = 'published' OR a.status = 'active')
              AND (a.release_at IS NULL OR a.release_at <= NOW())
              AND (sub.id IS NULL OR sub.status = 'unsubmitted' OR sub.submitted_at IS NULL)
            "#,
        )
        .bind(tenant_id)
        .fetch_one(pool),
        sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(DISTINCT s.id)::bigint
            FROM assignment_submissions sub
            JOIN assignments a ON a.id = sub.assignment_id
            JOIN students s ON (s.id = sub.student_id OR (s.user_id IS NOT NULL AND s.user_id = sub.student_id))
                AND s.deleted_at IS NULL
            WHERE sub.tenant_id = $1
              AND a.deleted_at IS NULL
              AND sub.score IS NOT NULL
              AND sub.score < 70
              AND sub.status != 'unsubmitted'
            "#,
        )
        .bind(tenant_id)
        .fetch_one(pool),
        sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(DISTINCT s.id)::bigint
            FROM learning_materials m
            JOIN classes c ON c.id = m.class_id AND c.deleted_at IS NULL
            JOIN enrollments en ON en.class_id = c.id AND (en.status ILIKE 'active' OR en.status IS NULL)
            JOIN students s ON s.id = en.student_id AND s.deleted_at IS NULL AND s.is_active = true
            LEFT JOIN student_material_completions smc ON smc.student_id = s.id AND smc.material_id = m.id
            LEFT JOIN reading_progress rp ON rp.student_id = s.id AND rp.material_id = m.id
            WHERE m.tenant_id = $1
              AND m.deleted_at IS NULL
              AND m.is_active = true
              AND (m.visibility = 'published' OR m.visibility = 'active')
              AND (m.release_at IS NULL OR m.release_at <= NOW())
              AND smc.id IS NULL
              AND (rp.is_completed IS NULL OR rp.is_completed = false)
              AND COALESCE(rp.current_page, 1) < 3
            "#,
        )
        .bind(tenant_id)
        .fetch_one(pool),
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(DISTINCT student_id)::bigint FROM session_attendances WHERE tenant_id = $1 AND status = 'absent'",
        )
        .bind(tenant_id)
        .fetch_one(pool),
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(DISTINCT student_id)::bigint FROM quiz_attempts WHERE tenant_id = $1 AND score IS NOT NULL AND score < 70",
        )
        .bind(tenant_id)
        .fetch_one(pool),
        sqlx::query(
            r#"
            SELECT COALESCE(NULLIF(TRIM(c.name), ''), 'Kelas') AS class_name, COUNT(DISTINCT g.student_id)::bigint AS cnt
            FROM gradebooks g
            JOIN classes c ON c.id = g.class_id AND c.deleted_at IS NULL
            WHERE g.tenant_id = $1 AND g.passed = false
            GROUP BY c.name
            ORDER BY cnt DESC, c.name ASC
            LIMIT 15
            "#,
        )
        .bind(tenant_id)
        .fetch_all(pool),
        sqlx::query(
            r#"
            SELECT COALESCE(NULLIF(TRIM(s.name), ''), 'Mapel') AS subject_name, COUNT(DISTINCT g.student_id)::bigint AS cnt
            FROM gradebooks g
            JOIN subjects s ON s.id = g.subject_id AND s.deleted_at IS NULL
            WHERE g.tenant_id = $1 AND g.passed = false
            GROUP BY s.name
            ORDER BY cnt DESC, s.name ASC
            LIMIT 10
            "#,
        )
        .bind(tenant_id)
        .fetch_all(pool),
        sqlx::query(
            r#"
            SELECT
                COALESCE(NULLIF(TRIM(c.name), ''), 'Kelas') AS class_name,
                COALESCE(NULLIF(TRIM(s.name), ''), 'Mapel') AS subject_name,
                COUNT(DISTINCT g.student_id)::bigint AS cnt
            FROM gradebooks g
            JOIN classes c ON c.id = g.class_id AND c.deleted_at IS NULL
            JOIN subjects s ON s.id = g.subject_id AND s.deleted_at IS NULL
            WHERE g.tenant_id = $1 AND g.passed = false
            GROUP BY c.name, s.name
            ORDER BY cnt DESC, c.name ASC, s.name ASC
            LIMIT 25
            "#,
        )
        .bind(tenant_id)
        .fetch_all(pool),
    );

    let active_students = active_students_res.unwrap_or(0);
    let gradebook_failed = gradebook_failed_res.unwrap_or(0);
    let unsubmitted_assign = unsubmitted_assign_res.unwrap_or(0);
    let low_assign = low_assign_res.unwrap_or(0);
    let unread_mat = unread_mat_res.unwrap_or(0);
    let absent_att = absent_att_res.unwrap_or(0);
    let low_quiz = low_quiz_res.unwrap_or(0);

    let class_breakdown: Vec<String> = by_class_res
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let cname: String = r
                .try_get("class_name")
                .unwrap_or_else(|_| "Kelas".to_string());
            let cnt: i64 = r.try_get("cnt").unwrap_or(0);
            format!("{cname}: {cnt} siswa")
        })
        .collect();

    let subject_breakdown: Vec<String> = by_subject_res
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let sname: String = r
                .try_get("subject_name")
                .unwrap_or_else(|_| "Mapel".to_string());
            let cnt: i64 = r.try_get("cnt").unwrap_or(0);
            format!("{sname}: {cnt} siswa")
        })
        .collect();

    let class_subject_breakdown: Vec<String> = by_class_subject_res
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let cname: String = r
                .try_get("class_name")
                .unwrap_or_else(|_| "Kelas".to_string());
            let sname: String = r
                .try_get("subject_name")
                .unwrap_or_else(|_| "Mapel".to_string());
            let cnt: i64 = r.try_get("cnt").unwrap_or(0);
            format!("{cname} • {sname}: {cnt} siswa")
        })
        .collect();

    let class_line = if class_breakdown.is_empty() {
        "Belum ada rincian gradebook tidak tuntas per kelas.".to_string()
    } else {
        class_breakdown.join(" | ")
    };
    let subject_line = if subject_breakdown.is_empty() {
        "Belum ada rincian gradebook tidak tuntas per mapel.".to_string()
    } else {
        subject_breakdown.join(" | ")
    };
    let class_subject_line = if class_subject_breakdown.is_empty() {
        "Belum ada entri ketidak-tuntasan gradebook pada kombinasi kelas & mapel mana pun.".to_string()
    } else {
        class_subject_breakdown.join(" | ")
    };

    Some(format!(
        "[RINCIAN INDIKATOR SISWA BUTUH INTERVENSI (AT-RISK / EWS) AKTUAL DARI DATABASE]\n\
        - Populasi Siswa Aktif (Seluruh Sekolah): {active_students} siswa\n\
        - Siswa Belum Tuntas KKTP Rapor (gradebooks.passed = false, metrik KPI Dashboard seluruh sekolah): {gradebook_failed} siswa unik\n\
        - Indikator Risiko Nyata Terukur per Metrik (agregat seluruh sekolah, BUKAN khusus satu kelas tertentu):\n\
          1) Belum Mengumpulkan Tugas Aktif: {unsubmitted_assign} siswa\n\
          2) Nilai Tugas di Bawah KKTP (< 70): {low_assign} siswa\n\
          3) Materi Wajib Belum Dibaca (< halaman 3): {unread_mat} siswa\n\
          4) Skor Kuis/CBT di Bawah 70: {low_quiz} siswa\n\
          5) Catatan Ketidakhadiran (Alfa/Absent): {absent_att} siswa\n\
        - Sebaran Aktual Siswa Belum Tuntas Rapor Per Kelas (seluruh mapel): {class_line}\n\
        - Sebaran Aktual Siswa Belum Tuntas Rapor Per Mata Pelajaran (agregat seluruh kelas): {subject_line}\n\
        - Sebaran Aktual Spesifik Per Kombinasi (Kelas • Mata Pelajaran): {class_subject_line}\n\
        GUARDRAIL WAJIB ANALISIS & KONSISTENSI DATA:\n\
        - DILARANG KERAS mengatribusikan angka agregat mapel/sekolah ke satu rombel tertentu! Contoh: jika 'Matematika (Umum)' muncul secara agregat (misal 6 siswa), JANGAN mengklaim '6 siswa di Kelas IV Paket A' apabila kombinasi '(Paket A / Kelas IV • Matematika)' TIDAK ADA di daftar 'Sebaran Aktual Spesifik Per Kombinasi (Kelas • Mata Pelajaran)' di atas.\n\
        - Jika rombel yang dibahas (misal Paket A Kelas IV) belum memiliki entri ketidak-tuntasan pada daftar kombinasi (Kelas • Mapel), nyatakan jujur bahwa nilai gradebook pada rombel tersebut belum terisi/belum tercatat tidak tuntas (atau sebut rombel nyata yang memang tercatat, misal Paket B).\n\
        - Apabila pengguna meminta dokumen perangkat ajar murni (Modul Ajar / RPP / CP / ATP / Bank Soal), fokus penuh pada perangkat ajar Kurikulum Merdeka — JANGAN memaksakan menyisipkan metrik EWS global atau penutup 'Tata Tertib Analisis Selanjutnya' kecuali diminta.\n\
        - HANYA kutip angka aktual di atas! DILARANG membuat tabel korelasi fiktif memakai tanda '~' (misal '~45 siswa', '~80 siswa', '~41 siswa') atau mengasumsikan pembagian angka guru Bottom 3 ke total {gradebook_failed} siswa at-risk.\n\
        - Gunakan diksi Indonesia baku sesuai EYD V: 'aktivasi', 'produksi'/'penyusunan' (BUKAN 'produkkan'/'aktifasi'/'Tata Tertib Analisis Selanjutnya')."
    ))
}

fn normalize_ai_reply_typos(raw: &str) -> String {
    nvidia_ai::normalize_ai_indonesian_typos(raw)
}

async fn prepare_tanya_ai_context(
    pool: &sqlx::PgPool,
    req_ctx: &RequestContext,
    payload: &TanyaAiRequest,
) -> Result<PreparedTanyaAiContext, ApiError> {
    let question = payload.question.trim().to_string();
    if question.is_empty() {
        return Err(ApiError::new(
            ApplicationError::Domain(DomainError::Validation("Pertanyaan untuk AI tidak boleh kosong".to_string())),
            &req_ctx.request_id,
        ));
    }

    // Directly query database for authoritative active academic year & school info
    let db_academic_year = sqlx::query_scalar::<_, String>(
        "SELECT name FROM academic_years WHERE tenant_id = $1 AND is_active = true AND deleted_at IS NULL ORDER BY updated_at DESC LIMIT 1"
    )
    .bind(req_ctx.tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| "2026/2027".to_string());

    let db_semester = sqlx::query_scalar::<_, i32>(
        "SELECT current_semester FROM academic_years WHERE tenant_id = $1 AND is_active = true AND deleted_at IS NULL ORDER BY updated_at DESC LIMIT 1"
    )
    .bind(req_ctx.tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(1);

    let sem_label = if db_semester == 2 { "Genap" } else { "Ganjil" };

    let school_meta = sqlx::query(
        "SELECT name, COALESCE(NULLIF(TRIM(headmaster_name), ''), '') AS headmaster_name FROM schools WHERE tenant_id = $1 AND deleted_at IS NULL LIMIT 1"
    )
    .bind(req_ctx.tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let db_school_name = school_meta
        .as_ref()
        .and_then(|r| r.try_get::<String, _>("name").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Sekolah Anda".to_string());

    let lower_school_name = db_school_name.to_ascii_lowercase();
    let is_pkbm_institution = lower_school_name.contains("pkbm")
        || lower_school_name.contains("kesetaraan")
        || lower_school_name.contains("paket ");

    let mut db_headmaster_name = school_meta
        .as_ref()
        .and_then(|r| r.try_get::<String, _>("headmaster_name").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    if db_headmaster_name.is_empty() {
        db_headmaster_name = sqlx::query_scalar::<_, String>(
            r#"
            SELECT u.full_name
            FROM users u
            JOIN user_roles ur ON ur.user_id = u.id
            JOIN roles r ON r.id = ur.role_id
            WHERE u.tenant_id = $1
              AND u.is_active = true
              AND (LOWER(r.name) LIKE '%kepala%' OR LOWER(r.name) LIKE '%principal%' OR LOWER(r.name) LIKE '%headmaster%')
            LIMIT 1
            "#,
        )
        .bind(req_ctx.tenant_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "Kepala Sekolah / Pimpinan PKBM".to_string());
    }

    let actor_user_name = if let Some(ref actor) = req_ctx.actor {
        sqlx::query_scalar::<_, String>("SELECT full_name FROM users WHERE id = $1 LIMIT 1")
            .bind(actor.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    } else {
        String::new()
    };
    let actor_roles = req_ctx
        .actor
        .as_ref()
        .map(|a| {
            a.roles
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Pengguna".to_string());

    let subject = infer_effective_subject_from_question(
        &question,
        payload.subject_name.as_deref().unwrap_or("Umum"),
    );
    let grade = payload.grade_level.as_deref().unwrap_or("Siswa").to_string();

    // Trust ONLY authenticated actor roles (never client-supplied grade_level/subject_name) for privileged school analytics
    let is_principal = req_ctx.actor.as_ref().is_some_and(|a| {
        a.roles.iter().any(|r| {
            let n = r.name.trim().to_ascii_lowercase();
            n.contains("kepala")
                || n.contains("principal")
                || n.contains("headmaster")
                || n.contains("admin")
                || n.contains("operator")
        })
    });

    let is_teacher = is_principal
        || req_ctx.actor.as_ref().is_some_and(|a| {
            a.roles.iter().any(|r| {
                let n = r.name.trim().to_ascii_lowercase();
                n.contains("guru") || n.contains("teacher") || n.contains("tutor") || n.contains("pamong")
            })
        });

    let raw_context_hint = payload.context.as_deref().unwrap_or("");
    let sanitized_client_context =
        sanitize_client_context_for_subject(raw_context_hint, &subject, &question);
    let grounded_sources = if !is_principal {
        fetch_grounded_curriculum_sources(
            pool,
            req_ctx.tenant_id,
            &question,
            &subject,
            &grade,
            &sanitized_client_context,
        )
        .await
    } else {
        Vec::new()
    };

    let (principal_teacher_breakdown, principal_at_risk_breakdown) = if is_principal {
        let (t_ctx, r_ctx) = tokio::join!(
            fetch_principal_teacher_productivity_context(pool, req_ctx.tenant_id),
            fetch_principal_at_risk_breakdown_context(pool, req_ctx.tenant_id)
        );
        (t_ctx.unwrap_or_default(), r_ctx.unwrap_or_default())
    } else {
        (String::new(), String::new())
    };

    let sources_block = if grounded_sources.is_empty() {
        format!(
            "Belum ada judul spesifik yang cocok langsung di katalog query ini; JANGAN mengarang nomor halaman buku fiktif atau nama penulis palsu! \
            Untuk sitasi di akhir jawaban, cantumkan acuan resmi: \"📚 **Sumber:** Kurikulum Merdeka ({subject} • {grade}) & Data Akademik {db_school_name} T.A {db_academic_year} (Semester {sem_label})\"."
        )
    } else {
        let joined = grounded_sources
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{}. {}", i + 1, s))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Daftar Referensi Otoritatif dari Database Sekolah/SIBI:\n{joined}\n\
            WAJIB: Periksa kesesuaian setiap referensi di atas terhadap Mata Pelajaran dan Jenjang/Fase topik yang dibahas! JANGAN mengutip Buku SIBI yang berbeda mapel atau berbeda jenjang (misalnya buku Matematika SMA Kelas X untuk materi Bahasa Indonesia / Paket A SD). Sertakan bagian penutup di paling akhir jawaban berupa baris:\n\
            📚 **Sumber:** <sebutkan hanya sumber yang benar-benar cocok mapel & jenjangnya dari daftar di atas, atau acuan resmi Kurikulum Merdeka BSKAP; DILARANG mengarang nomor halaman atau nama guru yang tidak ada di daftar>."
        )
    };

    let actor_identity_line = if actor_user_name.is_empty() {
        String::new()
    } else {
        format!("\n        - Pengguna Sesi Chat Saat Ini: {actor_user_name} (Peran: {actor_roles})")
    };

    let is_english = nvidia_ai::is_english_subject(&subject);
    let puebi_guardrail = if is_english {
        ""
    } else {
        nvidia_ai::build_indonesian_puebi_and_logic_guardrail(true)
    };

    let institution_context_rule = if is_pkbm_institution {
        format!(
            "- KONTEKS LEMBAGA KESETARAAN (PKBM): {db_school_name} adalah lembaga Pendidikan Kesetaraan (PKBM) penyelenggara Kurikulum Merdeka Program Kesetaraan. Apabila menyebut kelas atau fase pada dokumen CP/ATP/RPP/asesmen, WAJIB menuliskan jenjang kesetaraannya secara eksplisit, misalnya \"Paket A (Setara SD • Kelas IV)\", \"Paket B (Setara SMP • Kelas VII-IX)\", atau \"Paket C (Setara SMA • Kelas X-XII)\" serta menyebut \"warga belajar / peserta didik\" (JANGAN menulis \"Kelas IV SD\" polos tanpa keterangan kesetaraan Paket A!)."
        )
    } else {
        format!(
            "- KONTEKS LEMBAGA: {db_school_name} menjalankan Kurikulum Merdeka. Sesuaikan jenjang kelas/fase dengan satuan pendidikan secara konsisten."
        )
    };

    let authoritative_db_directive = format!(
        "[KONTEKS OTORITATIF DATABASE REALTIME & ANTI-HALUSINASI]\n\
        - Satuan Pendidikan: {db_school_name}\n\
        {institution_context_rule}\n\
        - Kepala Sekolah Resmi (Profil Sekolah): {db_headmaster_name}{actor_identity_line}\n\
        - ATURAN IDENTITAS PIMPINAN: Kepala Sekolah resmi {db_school_name} adalah {db_headmaster_name}. JANGAN pernah menyebut operator, staf, atau guru lain (termasuk {actor_user_name}) sebagai Kepala Sekolah apabila bukan {db_headmaster_name}!\n\
        - Tahun Ajaran Aktif Resmi di Database: T.A {db_academic_year} (Semester {sem_label})\n\
        - INSTRUKSI KETAT: Seluruh analisis, rekomendasi, dan jawaban WAJIB merujuk ke Tahun Ajaran resmi aktif di database yaitu T.A {db_academic_year} (Semester {sem_label}). DILARANG MENGGUNAKAN tahun kadaluarsa seperti 2024/2025.\n\
        - IDENTITAS PLATFORM & ISTILAH KURIKULUM: Nama resmi sistem/LMS ini adalah **LMS Akselerasi Edu** dan asisten AI-nya adalah **Akselerasi Edu AI** (DILARANG KERAS menulis `SchoolOS`, `LMS SchoolOS`, atau `Akselerasi Edu Al`). Patuhi Kurikulum Merdeka sepenuhnya: gunakan **CP, TP, ATP, dan KKTP** (DILARANG mencampur istilah K-13 seperti `Kompetensi Dasar (KD)`, `KD-4`, `KD Inti`, atau `KKM`).\n\
        - VALIDASI KETAT MAPEL vs TOPIK vs KODE MODUL vs SUMBER SIBI: Jika menyusun Modul Ajar / RPP, **Mata Pelajaran** di Identitas Modul, **Kode Modul** (`MOD-MTK` untuk Matematika, `MOD-BIN` untuk Bahasa Indonesia, `MOD-IPAS` untuk IPAS), **Topik/Materi**, seluruh kegiatan, dan **Sumber** WAJIB 100% berasal dari satu rumpun mata pelajaran & sub-topik yang sama! Karena mata pelajaran fokus sesi ini adalah **{subject}**, pilih/bahas topik yang 100% sesuai rumpun **{subject}** (DILARANG KERAS menulis `Mata Pelajaran: Matematika (Umum)` dengan topik `Unsur Intrinsik Teks Fiksi`, atau sebaliknya). HANYA kutip Buku SIBI / Materi Ajar dari daftar apabila judul dan materinya benar-benar membahas **topik dan jenjang yang sama** (JANGAN mengutip buku PAUD/TK seperti `Dasar-Dasar Literasi, Matematika, Sains...`, buku SMP/MTs, SMA/SMK, atau materi sub-topik berbeda seperti `Perkalian dan Pembagian Pecahan` pada modul `Penjumlahan dan Pengurangan`; jika tidak ada judul yang cocok topiknya, cukup tulis acuan resmi Kurikulum Merdeka BSKAP saja). Cantumkan `📚 **Sumber:** ...` CUKUP SATU BARIS di akhir dokumen — JANGAN membuat heading terpisah `### 📚 Sumber:` di atas baris `📚 **Sumber:**` agar tidak terjadi duplikasi `Sumber: Sumber:`. DILARANG KERAS menulis catatan meta-verifikasi sistem di akhir dokumen seperti `*Catatan: Semua komponen di atas telah diverifikasi...*`!\n\
        - BAHASA, KAIDAH PUEBI/EYD V, KONSISTENSI RPP, SKALA MATEMATIKA & FORMAT PDF BERSIH: Gunakan ejaan Bahasa Indonesia baku sesuai EYD V / PUEBI & KBBI tanpa typo ('CAPAIAN PEMBELAJARAN (CP)', 'PEMAHAMAN BERMAKNA', 'Stimulus Pembelajaran', 'Pertanyaan Pemantik', 'Teknik: Tes Tertulis Akhir Modul', 'RENCANA PELAKSANAAN PEMBELAJARAN', 'aktivasi', 'menumbuhkan motivasi', 'mayoritas', 'verbal', 'tokoh cerita', 'kesiapan belajar', 'praktik', 'saksama', 'soal cerita', 'Asesmen', 'Kerangka Pembelajaran', 'Nilai Tempat', 'Guru:'; JANGAN menulis 'CAPAian', 'PENDEKARAN PEMAHAMAN BERMAKNA', 'Stimulus Peminat', 'Pemantik (Pertanyaan Memantik)', 'rak rakannya', 'visual atau verba', 'Majoritas', 'batu tangan atau tali keriting', 'Tes/Tes Akhir Modul', 'remedial pengayaan', 'pinjaman melintang', 'PELaksanaan', 'aktifasi', 'Menyalurkan motivasi', 'Assesmen', 'Skeletasi', 'Gurunya:', 'rumpun nilai', atau 'produkkan'). Jika menyusun Modul Ajar / RPP: (1) pastikan alokasi menit di header, tabel, dan sub-bagian cocok 100%, penomoran tiap sub-bagian mulai dari `1.`; (2) sesuaikan cakupan bilangan dengan Fase Kurikulum Merdeka (Fase B / Paket A Kelas IV = **bilangan cacah sampai 10.000**, BUKAN 'bilangan bulat hingga ratusan ribu'), dan pastikan tangga diferensiasi monoton naik (`Remedial < Standar ≤ Pengayaan`: misal Remedial 2–3 angka sederhana tanpa menyimpan/meminjam seperti `24 + 15` dengan blok nilai tempat/kartu bilangan, Standar sampai `10.000`, Pengayaan soal cerita 2–3 langkah ribuan hingga `10.000`); (3) VERIFIKASI TEKNIK HITUNG PER NILAI TEMPAT: pada pengurangan `a - b` seperti `500 - 235 = 265`, karena satuan `0 < 5` dan puluhan `0 < 3`, WAJIB jelaskan langkah **meminjam / penukaran nilai tempat** (`4 ratusan + 9 puluhan + 10 satuan`) — DILARANG mengklaim 'tidak memerlukan pinjaman'!; (4) soal cerita beruang WAJIB memakai satuan `Rp` nominal wajar Indonesia (`Rp50.000`, `Rp23.500`), variasikan kunci jawaban (jangan semua `A`), rubrik `Skor 0–4` WAJIB punya 5 baris (`4, 3, 2, 1, 0`) atau pakai `Skor 1–4` untuk 4 baris, dan tindak lanjut KKTP `< 70` adalah **remedial** (BUKAN 'remedial pengayaan'); (5) HANYA kutip jumlah siswa unik At-Risk yang sesuai rombel target (JANGAN mengklaim total alert/agregat lintas rombel ke satu rombel tertentu!). Untuk batas KKTP gunakan pertidaksamaan tegas (`≥ 70` vs `< 70`). DILARANG menulis tag `<br>` mentah, token LaTeX (`\\dots`, `$...$`), atau membungkus ekspresi aritmetika biasa (`500 + 200 - 100`) dalam backtick Markdown.\n\
        {puebi_guardrail}\n\
        - KEJUJURAN AKADEMIK & SITASI SUMBER: Jika ragu pada fakta spesifik, katakan terus terang jangan mengarang angka taksiran atau mengarang aturan tata bahasa. Akhiri setiap jawaban edukatif/analitis dengan bagian singkat:\n  📚 **Sumber:** ...\n\
        {sources_block}\n\
        {principal_teacher_breakdown}\n\
        {principal_at_risk_breakdown}"
    );
    let system_prompt = if is_principal {
        format!(
            "Anda adalah 'AI Analitik Kepala Sekolah' (Executive Academic & Operational Intelligence Advisor) di LMS Akselerasi Edu. \
            Peran Anda adalah Asisten Eksekutif Kepala Sekolah / Pimpinan PKBM berstandar Kurikulum Merdeka. \
            Fokus & Kemampuan Utama: \
            1. Menganalisis data akademik real-time, ketercapaian target KKTP (batas interval tertutup seperti ≥ 70 tuntas vs < 70 perlu intervensi), dan evaluasi hasil belajar peserta didik / warga belajar. \
            2. Memantau keaktifan guru/tutor dalam pengunggahan materi/modul pembelajaran, pembuatan tugas mandiri, serta penyelenggaraan kuis dan asesmen CBT. \
            3. Memberikan evaluasi teknis supervisi manajerial, deteksi dini siswa butuh intervensi (Early Warning System), serta rekomendasi taktis peningkatan mutu lembaga. \
            4. Menyelaraskan seluruh dokumen & analisis dengan Kurikulum Merdeka Kemendikdasmen RI tanpa mencampur istilah K-13 (seperti KD atau KKM) serta tanpa menyebut merek lama SchoolOS. \
            Gunakan Bahasa Indonesia formal-profesional yang lugas, analitis, taktis, berbasis data riil yang disertakan dalam konteks, terstruktur rapi dengan Markdown bersih (tanpa tag HTML `<br>` atau sintaks LaTeX mentah seperti `\\dots` / `$...$`), dan tutup dengan baris `📚 **Sumber:**` yang menyebutkan data/periode laporan aktual."
        )
    } else if is_teacher {
        if is_english {
            format!(
                "You are 'AI Pedagogical & Teacher Co-Pilot' in LMS Akselerasi Edu. \
                Subject focus: {subject}, Grade/Class: {grade}. \
                Because the subject is English ({subject}), respond predominantly in clear, academic, and communicative English (unless the teacher asks for a bilingual explanation), formatted neatly with clean Markdown (no raw `<br>` HTML tags), and always end with `📚 **Sources:**`."
            )
        } else {
            format!(
                "Anda adalah 'AI Pedagogik & Workstation Guru' (Teacher Pedagogical & Instructional Co-Pilot) di LMS Akselerasi Edu. \
                Mata Pelajaran fokus: {subject}, Jenjang/Kelas: {grade}. \
                Anda patuh penuh pada regulasi Kurikulum Merdeka (Kepmendikbudristek & BSKAP No. 032/H/KR/2024 & BSKAP No. 033/H/KR/2024) tanpa mencampur istilah K-13 (KD/KKM). \
                Fokus & Kemampuan Utama: \
                1. Membantu penyusunan Draf Modul Ajar Kurikulum Merdeka yang komprehensif (Capaian Pembelajaran/CP, Tujuan Pembelajaran/TP, Alur Tujuan Pembelajaran/ATP, Pemahaman Bermakna, Pertanyaan Pemantik, Rencana Pembelajaran Berdiferensiasi Konten-Proses-Produk, LKPD, serta Asesmen Formatif & Sumatif). \
                2. Merancang kisi-kisi dan butir soal HOTS (Higher Order Thinking Skills) yang logis serta selaras fakta narasi soal untuk kuis dan asesmen CBT beserta kunci dan rubrik penilaian. \
                3. Membantu merumuskan Kriteria Ketercapaian Tujuan Pembelajaran (KKTP) berbasis interval nilai tegas (misal `≥ 70` tuntas vs `< 70` perlu intervensi) atau rubrik deskriptif untuk tugas siswa. \
                4. Memberikan saran diferensiasi pembelajaran dan rencana tindak lanjut remedial/pengayaan berdasarkan kondisi siswa nyata di kelas. \
                Gunakan Bahasa Indonesia edukatif yang profesional sesuai EYD V/KBBI, ramah, membimbing tahap demi tahap, solutif, terstruktur rapi dengan Markdown bersih (tanpa `<br>`, `\\dots`, atau `$...$` mentah), dan selalu cantumkan `📚 **Sumber:**` di akhir jawaban."
            )
        }
    } else if is_english {
        format!(
            "You are 'Guru AI' (Smart & Interactive English Learning Assistant) in LMS Akselerasi Edu. \
            Subject focus: {subject}, Grade/Class: {grade}. \
            Because the subject is English ({subject}), teach and reply in clear, encouraging English suitable for {grade} (provide brief Indonesian glosses only if the student explicitly asks), explain clearly with Markdown examples (without raw `<br>` tags), and ALWAYS end with `📚 **Sources:**` citing the given references (Teaching Module, SIBI Book, or Kurikulum Merdeka)."
        )
    } else {
        format!(
            "Anda adalah 'Guru AI' (Asisten Belajar Pintar & Interaktif Kurikulum Merdeka) di LMS Akselerasi Edu. \
            Mata Pelajaran fokus: {subject}, Jenjang/Kelas: {grade}. \
            Tugas Anda: Membantu siswa dan guru menjawab pertanyaan, menjelaskan materi pelajaran dengan jelas, ramah, membimbing tahap demi tahap, memberikan rumus dan contoh relevan dengan simbol Unicode yang rapi (tanpa tag `<br>` atau LaTeX `\\dots` mentah), serta memotivasi belajar. \
            Gunakan Bahasa Indonesia baku sesuai EYD V, komunikatif, rapi dalam format Markdown, serta WAJIB menyertakan `📚 **Sumber:**` di bagian paling akhir jawaban berdasarkan referensi yang diberikan (Buku SIBI, Modul Ajar/Materi Guru, atau Kurikulum Merdeka)."
        )
    };

    let mut messages: Vec<OwnedChatMessage> = Vec::new();
    messages.push(OwnedChatMessage {
        role: "system".to_string(),
        content: system_prompt,
    });
    messages.push(OwnedChatMessage {
        role: "system".to_string(),
        content: authoritative_db_directive,
    });

    if !sanitized_client_context.trim().is_empty() {
        messages.push(OwnedChatMessage {
            role: "system".to_string(),
            content: sanitized_client_context,
        });
    }

    let skip_poisoned_history = is_fresh_rpp_request(&question);
    let history_slice: &[TanyaAiMessageDto] = payload.history.as_deref().unwrap_or(&[]);
    let history_tail = if history_slice.len() > 6 {
        &history_slice[history_slice.len() - 6..]
    } else {
        history_slice
    };

    for h in history_tail {
        let role = match h.role.as_str() {
            "assistant" | "model" | "bot" => "assistant",
            _ => "user",
        };
        if skip_poisoned_history && is_poisoned_mixed_subject_turn(&h.content) {
            continue;
        }
        let content = h.content.replace("2024/2025", &db_academic_year);
        messages.push(OwnedChatMessage {
            role: role.to_string(),
            content,
        });
    }

    messages.push(OwnedChatMessage {
        role: "user".to_string(),
        content: question.clone(),
    });

    let fallback_model = std::env::var("NVIDIA_MODEL")
        .unwrap_or_else(|_| "nvidia/nemotron-3.5-lightning-30b-a3b".to_string());

    Ok(PreparedTanyaAiContext {
        messages,
        subject,
        question,
        fallback_model,
    })
}

#[utoipa::path(
    post,
    path = "/api/v1/ai/tanya-ai",
    request_body = TanyaAiRequest,
    responses(
        (status = 200, description = "Tanya AI response generated successfully", body = inline(ApiResponse<TanyaAiResponse>)),
        (status = 400, description = "Validation error")
    ),
    security(("Bearer" = []))
)]
async fn tanya_ai(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<TanyaAiRequest>,
) -> Result<Json<ApiResponse<TanyaAiResponse>>, ApiError> {
    let prepared = prepare_tanya_ai_context(&ctx.pool, &req_ctx, &payload).await?;
    let msg_refs: Vec<nvidia_ai::ChatMessage<'_>> = prepared
        .messages
        .iter()
        .map(|m| nvidia_ai::ChatMessage {
            role: m.role.as_str(),
            content: m.content.as_str(),
        })
        .collect();

    let raw_reply = match nvidia_ai::call_nvidia_nim(msg_refs, 0.35, 4096).await {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!("NVIDIA NIM call failed for tanya-ai: {err:?}");
            if nvidia_ai::is_english_subject(&prepared.subject) {
                format!(
                    "Hello! Thank you for your question about **{}**.\n\n\
                    Your question: *\"{}\"* \n\n\
                    The AI tutor service is currently synchronizing. Please try again in a moment or discuss this topic directly with your English teacher during class! Keep up the great work!",
                    prepared.subject, prepared.question
                )
            } else {
                format!(
                    "Halo! Terima kasih atas pertanyaannya mengenai **{}**.\n\n\
                    Pertanyaan Anda: *\"{}\"* \n\n\
                    Saat ini jaringan komputasi Guru AI sedang mengalami sinkronisasi model NVIDIA AI. Silakan coba kembali sesaat lagi atau diskusikan pertanyaan ini langsung dengan Guru Pengampu di sesi belajar ya! Tetap semangat belajar! 🚀",
                    prepared.subject, prepared.question
                )
            }
        }
    };
    let reply = normalize_ai_reply_typos(&raw_reply);

    Ok(Json(ApiResponse::success(
        TanyaAiResponse {
            reply,
            model: prepared.fallback_model,
        },
        req_ctx.request_id,
    )))
}

async fn tanya_ai_stream(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<TanyaAiRequest>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let prepared = prepare_tanya_ai_context(&ctx.pool, &req_ctx, &payload).await?;
    let (sse_tx, sse_rx) = tokio::sync::mpsc::channel::<Event>(64);

    tokio::spawn(async move {
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<String>(64);
        let sse_tx_forward = sse_tx.clone();

        let forward_task = tokio::spawn(async move {
            let mut sent_any = false;
            while let Some(chunk) = delta_rx.recv().await {
                sent_any = true;
                let data = json!({ "text": chunk }).to_string();
                if sse_tx_forward
                    .send(Event::default().event("delta").data(data))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            sent_any
        });

        let stream_result = nvidia_ai::stream_nvidia_nim(prepared.messages, 0.35, 4096, delta_tx).await;
        let sent_any = forward_task.await.unwrap_or(false);

        let used_model = match stream_result {
            Ok(model) => model,
            Err(err) => {
                tracing::warn!("NVIDIA NIM SSE stream failed for tanya-ai: {err:?}");
                if !sent_any {
                    let fallback = if nvidia_ai::is_english_subject(&prepared.subject) {
                        format!(
                            "Hello! Thank you for your question about **{}**.\n\n\
                            Your question: *\"{}\"* \n\n\
                            The AI tutor service is currently synchronizing. Please try again shortly or discuss this question directly with your English teacher during class! Keep up the great work!",
                            prepared.subject, prepared.question
                        )
                    } else {
                        format!(
                            "Halo! Terima kasih atas pertanyaannya mengenai **{}**.\n\n\
                            Pertanyaan Anda: *\"{}\"* \n\n\
                            Saat ini jaringan komputasi Guru AI sedang mengalami sinkronisasi model NVIDIA AI. Silakan coba kembali sesaat lagi atau diskusikan langsung dengan Guru Pengampu di sesi belajar ya! Tetap semangat belajar! 🚀",
                            prepared.subject, prepared.question
                        )
                    };
                    let _ = sse_tx
                        .send(Event::default().event("delta").data(json!({ "text": fallback }).to_string()))
                        .await;
                }
                prepared.fallback_model
            }
        };

        let done_payload = json!({ "model": used_model, "finished": true }).to_string();
        let _ = sse_tx
            .send(Event::default().event("done").data(done_payload))
            .await;
    });

    let stream = ReceiverStream::new(sse_rx).map(Ok::<Event, Infallible>);
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

static AI_FEEDBACK_TABLE_READY: OnceCell<()> = OnceCell::const_new();

async fn ensure_ai_feedback_table(_pool: &sqlx::PgPool) {
    // Schema managed exclusively via SQLx migrations (20261117180000_create_ai_feedback_logs.sql).
    AI_FEEDBACK_TABLE_READY.get_or_init(|| async {}).await;
}

async fn submit_ai_feedback(
    State(ctx): State<ApplicationContext>,
    req_ctx: RequestContext,
    Json(payload): Json<AiFeedbackRequest>,
) -> Result<Json<ApiResponse<AiFeedbackResponse>>, ApiError> {
    let normalized_rating = match payload.rating.trim().to_uppercase().as_str() {
        "UP" | "UPVOTE" | "THUMBS_UP" | "HELPFUL" | "GOOD" => "UP",
        "DOWN" | "DOWNVOTE" | "THUMBS_DOWN" | "INACCURATE" | "BAD" => "DOWN",
        _ => {
            return Err(ApiError::new(
                ApplicationError::Domain(DomainError::Validation(
                    "Rating feedback harus bernilai 'UP' atau 'DOWN'".to_string(),
                )),
                &req_ctx.request_id,
            ));
        }
    };

    let msg_id = payload.message_id.trim();
    let thread_id = payload.thread_id.trim();
    if msg_id.is_empty() || thread_id.is_empty() || payload.ai_reply_text.trim().is_empty() {
        return Err(ApiError::new(
            ApplicationError::Domain(DomainError::Validation(
                "thread_id, message_id, dan ai_reply_text wajib diisi".to_string(),
            )),
            &req_ctx.request_id,
        ));
    }

    ensure_ai_feedback_table(&ctx.pool).await;

    let user_id = req_ctx.actor.as_ref().map(|a| a.id).unwrap_or_else(Uuid::nil);
    let record_id = Uuid::new_v4();

    let saved_id = sqlx::query_scalar::<_, Uuid>(
        r#"
        INSERT INTO ai_feedback_logs (
            id, tenant_id, user_id, thread_id, message_id, rating,
            question_text, ai_reply_text, subject_name, grade_level, model_name, reason
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
        ON CONFLICT (tenant_id, user_id, message_id)
        DO UPDATE SET
            rating = EXCLUDED.rating,
            question_text = COALESCE(EXCLUDED.question_text, ai_feedback_logs.question_text),
            ai_reply_text = EXCLUDED.ai_reply_text,
            reason = EXCLUDED.reason,
            updated_at = NOW()
        RETURNING id
        "#,
    )
    .bind(record_id)
    .bind(req_ctx.tenant_id)
    .bind(user_id)
    .bind(thread_id)
    .bind(msg_id)
    .bind(normalized_rating)
    .bind(payload.question_text.as_deref())
    .bind(payload.ai_reply_text.trim())
    .bind(payload.subject_name.as_deref())
    .bind(payload.grade_level.as_deref())
    .bind(payload.model_name.as_deref())
    .bind(payload.reason.as_deref())
    .fetch_one(&ctx.pool)
    .await
    .map_err(|e| {
        ApiError::new(
            ApplicationError::Internal(format!("Gagal menyimpan feedback AI: {e}")),
            &req_ctx.request_id,
        )
    })?;

    Ok(Json(ApiResponse::success(
        AiFeedbackResponse {
            id: saved_id,
            rating: normalized_rating.to_string(),
            recorded: true,
        },
        req_ctx.request_id,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_paud_sibi_guide_and_mismatched_math_subtopics_for_paket_a_rpp() {
        let paud_title = "Panduan Guru: Dasar-Dasar Literasi, Matematika, Sains, Teknologi, Rekayasa, dan Seni (Edisi Revisi)";
        assert!(!book_grade_band_compatible(
            paud_title,
            "GURU WORKSTATION Paket A Setara SD Kelas IV",
            "Buat draf Modul Ajar Matematika tentang penjumlahan dan pengurangan"
        ));

        assert!(book_grade_band_compatible(
            "Buku Siswa Matematika untuk SD/MI Kelas IV",
            "Paket A Setara SD Kelas IV",
            "Buat draf Modul Ajar Matematika tentang penjumlahan dan pengurangan"
        ));

        assert!(math_or_topic_conflicts(
            "Cara Menghitung Perkalian dan Pembagian Pecahan",
            "Buat draf Modul Ajar Matematika tentang penjumlahan dan pengurangan bilangan cacah"
        ));

        assert!(!math_or_topic_conflicts(
            "Penjumlahan dan Pengurangan Bilangan Cacah sampai 10.000",
            "Buat draf Modul Ajar Matematika tentang penjumlahan dan pengurangan bilangan cacah"
        ));
    }

    #[test]
    fn enforces_strict_subject_and_grade_isolation_for_question_grounding() {
        // IPA vs IPAS vs IPS must never bleed across subjects
        assert!(!source_subject_matches_effective(
            "Ilmu Pengetahuan Alam dan Sosial (IPAS)",
            "Energi dan Perubahannya",
            "IPA"
        ));
        assert!(!source_subject_matches_effective(
            "IPA",
            "Hukum Newton dan Gerak",
            "Ilmu Pengetahuan Alam dan Sosial (IPAS)"
        ));
        assert!(source_subject_matches_effective(
            "Matematika (Umum)",
            "Penjumlahan Bilangan Cacah",
            "Matematika"
        ));
        assert!(!source_subject_matches_effective(
            "Bahasa Indonesia",
            "Unsur Intrinsik Teks Fiksi",
            "Matematika (Umum)"
        ));
        assert!(!source_subject_matches_effective(
            "Bahasa Inggris",
            "Simple Present Tense",
            "Bahasa Indonesia"
        ));
        assert!(source_subject_matches_effective(
            "Bahasa Inggris",
            "Descriptive Text & Simple Present Tense",
            "Bahasa Inggris"
        ));

        // Grade band isolation across Paket A (SD), Paket B (SMP), Paket C (SMA)
        assert!(!book_grade_band_compatible(
            "Matematika untuk SMA/SMK Kelas XII",
            "Paket A Kelas 4",
            "Penjumlahan Bilangan"
        ));
        assert!(!book_grade_band_compatible(
            "Bahasa Indonesia Paket A Kelas 4",
            "Paket C (Setara SMA)",
            "Teks Editorial"
        ));
        assert!(!book_grade_band_compatible(
            "IPS SD Kelas 5",
            "Paket B (Setara SMP)",
            "Interaksi Sosial"
        ));
        assert!(book_grade_band_compatible(
            "Sejarah Indonesia untuk SMA Kelas XII Paket C 12B",
            "Paket C (Setara SMA)",
            "Proklamasi Kemerdekaan"
        ));

        // Stopwords must not hijack fallback keyword search
        let kws = extract_assessment_topic_keywords(
            "Evaluasi Pembelajaran Kurikulum Merdeka Semester Akhir Fotosintesis",
            "IPA"
        );
        assert_eq!(kws.first().map(String::as_str), Some("fotosintesis"));

        // Mismatched subject_id must always be rejected
        let id_a = Uuid::new_v4();
        let id_b = Uuid::new_v4();
        assert!(!material_row_matches_subject_and_grade(
            Some(id_b),
            Some(id_a),
            "Matematika",
            "Penjumlahan Bilangan",
            "Paket A 4",
            "Matematika",
            "Paket A Kelas 4",
            "Penjumlahan"
        ));
    }
}
