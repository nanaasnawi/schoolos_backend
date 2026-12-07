use chrono::Datelike;
use sqlx::{PgPool, Row};
use tokio::sync::OnceCell;
use uuid::Uuid;

static GRADE_SYNC_SCHEMA_READY: OnceCell<()> = OnceCell::const_new();

/// Schema is maintained exclusively by migrations; kept as a zero-DDL compatibility shim.
pub async fn ensure_grade_sync_schema(_pool: &PgPool) {
    GRADE_SYNC_SCHEMA_READY.get_or_init(|| async {}).await;
}

/// Normalizes an explicit or title-inferred assessment category into canonical values:
/// `'FORMATIVE' | 'SUMMATIVE_M1' | 'SUMMATIVE_M2' | 'SUMMATIVE_M3' | 'ATS' | 'SAS'`.
pub fn normalize_assessment_category(raw: Option<&str>, title_hint: Option<&str>) -> String {
    if let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        let up = val.to_uppercase();
        if up == "SAS" || up == "PAS" || up == "UAS" || up == "ASAS" || up == "SUMMATIVE_SEMESTER" {
            return "SAS".to_string();
        }
        if up == "ATS" || up == "UTS" || up == "PTS" || up == "EXAM_MID" {
            return "ATS".to_string();
        }
        if up == "SUMMATIVE_M1" || up == "M1" || up == "MODUL_1" {
            return "SUMMATIVE_M1".to_string();
        }
        if up == "SUMMATIVE_M2" || up == "M2" || up == "MODUL_2" {
            return "SUMMATIVE_M2".to_string();
        }
        if up == "SUMMATIVE_M3" || up == "M3" || up == "MODUL_3" {
            return "SUMMATIVE_M3".to_string();
        }
        if up == "FORMATIVE" || up == "FORMATIF" || up == "DAILY" || up == "TUGAS" {
            return "FORMATIVE".to_string();
        }
    }

    if let Some(title) = title_hint {
        let up = title.to_uppercase();
        let has_sas = up.contains("SAS")
            || up.contains("ASAS")
            || up.contains("PAS")
            || up.contains("SUMATIF AKHIR")
            || up.contains("PENILAIAN AKHIR")
            || up.contains("UJIAN AKHIR");
        if has_sas {
            return "SAS".to_string();
        }
        let has_ats = up.contains("UTS")
            || up.contains("ATS")
            || up.contains("PTS")
            || up.contains("TENGAH SEMESTER");
        if has_ats {
            return "ATS".to_string();
        }
        if up.contains("SUMATIF MODUL 3") || up.contains("SUMATIF M3") || up.contains("BAB 3") {
            return "SUMMATIVE_M3".to_string();
        }
        if up.contains("SUMATIF MODUL 2") || up.contains("SUMATIF M2") || up.contains("BAB 2") {
            return "SUMMATIVE_M2".to_string();
        }
        if up.contains("SUMATIF MODUL 1") || up.contains("SUMATIF M1") || up.contains("SUMATIF") {
            return "SUMMATIVE_M1".to_string();
        }
    }

    "FORMATIVE".to_string()
}

pub fn qualitative_level_from_score(score: f64) -> &'static str {
    if score >= 88.0 {
        "SB"
    } else if score >= 75.0 {
        "BSH"
    } else if score >= 60.0 {
        "MB"
    } else {
        "BM"
    }
}

/// Keeps teacher's custom manual notes while refreshing the `[Auto-Formatif: ...]` summary line.
pub fn merge_auto_formative_notes(existing: Option<&str>, auto_summary: Option<String>) -> Option<String> {
    let custom_lines: Vec<&str> = existing
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("[Auto-Formatif"))
        .collect();

    match (auto_summary, custom_lines.is_empty()) {
        (Some(auto), true) => Some(auto),
        (Some(auto), false) => Some(format!("{}\n{}", auto, custom_lines.join("\n"))),
        (None, true) => None,
        (None, false) => Some(custom_lines.join("\n")),
    }
}

pub fn normalize_subject_match_text(input: &str) -> String {
    let replaced = input.to_lowercase().replace('&', " dan ");
    let cleaned: String = replaced
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    match collapsed.as_str() {
        "pai" => "pendidikan agama islam dan budi pekerti".to_string(),
        "ppkn" | "pkn" => "pendidikan pancasila dan kewarganegaraan".to_string(),
        "pjok" | "penjas" | "penjaskes" => "pendidikan jasmani olahraga dan kesehatan".to_string(),
        "mtk" => "matematika".to_string(),
        "b indo" | "bindo" => "bahasa indonesia".to_string(),
        "b ing" | "b inggris" | "bing" => "bahasa inggris".to_string(),
        "ipa" => "ilmu pengetahuan alam".to_string(),
        "ips" => "ilmu pengetahuan sosial".to_string(),
        _ => collapsed,
    }
}

pub fn subject_matches_hint(
    subject_name: &str,
    subject_code: &str,
    description: Option<&str>,
    title: Option<&str>,
) -> bool {
    let norm_sub = normalize_subject_match_text(subject_name);
    let norm_code = normalize_subject_match_text(subject_code);
    if norm_sub.is_empty() {
        return false;
    }

    let mut candidates: Vec<String> = Vec::new();
    if let Some(desc) = description {
        let first_part = desc.split('•').next().map(str::trim).unwrap_or("");
        if !first_part.is_empty() && !first_part.eq_ignore_ascii_case("Umum") {
            candidates.push(normalize_subject_match_text(first_part));
        }
        let full_desc = normalize_subject_match_text(desc);
        if !full_desc.is_empty() {
            candidates.push(full_desc);
        }
    }
    if let Some(t) = title {
        let norm_t = normalize_subject_match_text(t);
        if !norm_t.is_empty() {
            candidates.push(norm_t);
        }
    }

    candidates.into_iter().any(|cand| {
        cand == norm_sub
            || (!norm_code.is_empty() && norm_code.len() >= 2 && cand == norm_code)
            || cand.contains(&norm_sub)
            || (cand.len() >= 4 && norm_sub.contains(&cand))
    })
}

pub fn normalize_raw_score_pct(raw_score: i32, max_score: i32, feedback: Option<&str>) -> f64 {
    let is_auto_pct = feedback
        .map(|f| f.contains("Penilaian otomatis Misi Game Interaktif"))
        .unwrap_or(false);
    if max_score <= 0 || is_auto_pct || (raw_score > max_score && raw_score <= 100) {
        (raw_score as f64).clamp(0.0, 100.0)
    } else {
        ((raw_score as f64) * 100.0 / (max_score as f64)).clamp(0.0, 100.0)
    }
}

/// Fills empty Sumatif Lingkup Materi slots (M1..M3) with chronologically ordered
/// graded formative assignment/quiz scores so regular Tugas scores immediately show in Buku Nilai.
/// Explicit `SUMMATIVE_M1..M3` and manual teacher entries keep priority.
pub fn map_formative_scores_into_empty_slots(
    m1: &mut Option<f64>,
    m2: &mut Option<f64>,
    m3: &mut Option<f64>,
    formatif_scores: &[f64],
) -> [bool; 3] {
    let mut auto_filled = [false; 3];
    if formatif_scores.is_empty() {
        return auto_filled;
    }

    let mut empty_indices: Vec<usize> = Vec::new();
    if m1.is_none() {
        empty_indices.push(0);
    }
    if m2.is_none() {
        empty_indices.push(1);
    }
    if m3.is_none() {
        empty_indices.push(2);
    }
    if empty_indices.is_empty() {
        return auto_filled;
    }

    let slot_count = empty_indices.len();
    for (idx, &slot_idx) in empty_indices.iter().enumerate() {
        let score_val = if formatif_scores.len() <= slot_count {
            formatif_scores.get(idx).copied()
        } else if idx + 1 < slot_count {
            Some(formatif_scores[idx])
        } else {
            let tail = &formatif_scores[idx..];
            let avg = tail.iter().sum::<f64>() / tail.len() as f64;
            Some((avg * 10.0).round() / 10.0)
        };

        if let Some(val) = score_val {
            let rounded = (val * 10.0).round() / 10.0;
            match slot_idx {
                0 => *m1 = Some(rounded),
                1 => *m2 = Some(rounded),
                2 => *m3 = Some(rounded),
                _ => {}
            }
            auto_filled[slot_idx] = true;
        }
    }

    auto_filled
}

#[derive(Debug, Clone)]
pub struct ActiveAcademicContext {
    pub academic_year_id: Option<Uuid>,
    pub academic_year_name: String,
    pub semester_code: String, // "ODD" | "EVEN"
}

pub async fn resolve_active_academic_context(pool: &PgPool, tenant_id: Uuid) -> ActiveAcademicContext {
    let row = sqlx::query(
        r#"
        SELECT id, name, COALESCE(current_semester, 1) AS current_semester
        FROM academic_years
        WHERE tenant_id = $1 AND is_active = true AND deleted_at IS NULL
        ORDER BY updated_at DESC
        LIMIT 1
        "#,
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    if let Some(r) = row {
        let ay_id: Option<Uuid> = r.try_get("id").ok();
        let ay_name: String = r.try_get("name").unwrap_or_else(|_| "2026/2027".to_string());
        let sem_num: i16 = r.try_get("current_semester").unwrap_or(1);
        let sem_code = if sem_num == 2 { "EVEN" } else { "ODD" }.to_string();
        ActiveAcademicContext {
            academic_year_id: ay_id,
            academic_year_name: ay_name,
            semester_code: sem_code,
        }
    } else {
        let now = chrono::Utc::now();
        let sem_code = if (1..=6).contains(&now.month()) { "EVEN" } else { "ODD" }.to_string();
        ActiveAcademicContext {
            academic_year_id: None,
            academic_year_name: "2026/2027".to_string(),
            semester_code: sem_code,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_gradebook_snapshot(
    pool: &PgPool,
    tenant_id: Uuid,
    academic_year: &str,
    semester_code: &str,
    class_id: Uuid,
    student_id: Uuid,
    subject_code: &str,
    subject_name: &str,
    avg_summative_tp: Option<f64>,
    ats_score: Option<f64>,
    sas_score: Option<f64>,
    final_score: Option<f64>,
    kktp: f64,
    highest_desc: &str,
    lowest_desc: &str,
) {
    let Some(final_val) = final_score else {
        return;
    };

    ensure_grade_sync_schema(pool).await;

    let clean_sub_code: String = subject_code.trim().chars().take(50).collect();
    let clean_sub_name: String = subject_name.trim().chars().take(100).collect();
    let clean_sem = if semester_code.eq_ignore_ascii_case("EVEN") {
        "EVEN"
    } else {
        "ODD"
    };
    let status_kktp = if final_val >= kktp { "TUNTAS" } else { "PERLU_REMEDIAL" };
    let avg_tp_val = avg_summative_tp.unwrap_or(0.0);

    let res = sqlx::query(
        r#"
        INSERT INTO gradebook_snapshots (
            tenant_id, academic_year, semester, class_id, student_id,
            subject_code, subject_name,
            avg_summative_tp, ats_score, sas_score, final_score, status_kktp,
            highest_achievement_desc, lowest_improvement_desc,
            is_stale, calculated_at, updated_at
        ) VALUES (
            $1, $2, $3, $4, $5,
            $6, $7,
            $8::float8::numeric, $9::float8::numeric, $10::float8::numeric, $11::float8::numeric, $12,
            $13, $14,
            false, NOW(), NOW()
        )
        ON CONFLICT (tenant_id, academic_year, semester, student_id, subject_code) DO UPDATE
        SET class_id = EXCLUDED.class_id,
            subject_name = EXCLUDED.subject_name,
            avg_summative_tp = EXCLUDED.avg_summative_tp,
            ats_score = COALESCE(EXCLUDED.ats_score, gradebook_snapshots.ats_score),
            sas_score = COALESCE(EXCLUDED.sas_score, gradebook_snapshots.sas_score),
            final_score = EXCLUDED.final_score,
            status_kktp = EXCLUDED.status_kktp,
            highest_achievement_desc = EXCLUDED.highest_achievement_desc,
            lowest_improvement_desc = EXCLUDED.lowest_improvement_desc,
            is_stale = false,
            calculated_at = NOW(),
            updated_at = NOW()
        "#,
    )
    .bind(tenant_id)
    .bind(academic_year)
    .bind(clean_sem)
    .bind(class_id)
    .bind(student_id)
    .bind(&clean_sub_code)
    .bind(&clean_sub_name)
    .bind(avg_tp_val)
    .bind(ats_score)
    .bind(sas_score)
    .bind(final_val)
    .bind(status_kktp)
    .bind(highest_desc)
    .bind(lowest_desc)
    .execute(pool)
    .await;

    if let Err(e) = res {
        tracing::warn!("upsert_gradebook_snapshot failed for student {student_id}: {e}");
    }
}

async fn resolve_canonical_student_and_class(
    pool: &PgPool,
    tenant_id: Uuid,
    raw_student_or_user_id: Uuid,
    hint_class_id: Option<Uuid>,
) -> Option<(Uuid, Uuid)> {
    let row = sqlx::query(
        r#"
        SELECT s.id AS student_id,
               COALESCE(
                   $3::uuid,
                   (SELECT en.class_id FROM enrollments en
                    WHERE en.student_id = s.id
                      AND (en.status ILIKE 'active' OR en.status IS NULL)
                    ORDER BY en.enrolled_at DESC NULLS LAST LIMIT 1)
               ) AS resolved_class_id
        FROM students s
        WHERE s.tenant_id = $1
          AND s.deleted_at IS NULL
          AND (s.id = $2 OR s.user_id = $2)
        LIMIT 1
        "#,
    )
    .bind(tenant_id)
    .bind(raw_student_or_user_id)
    .bind(hint_class_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;

    let student_id: Uuid = row.get("student_id");
    let class_id: Option<Uuid> = row.try_get("resolved_class_id").ok().flatten();
    class_id.map(|cid| (student_id, cid))
}

async fn resolve_canonical_subject(
    pool: &PgPool,
    tenant_id: Uuid,
    hint_subject_id: Option<Uuid>,
    description_hint: Option<&str>,
    title_hint: Option<&str>,
    hint_teacher_id: Option<Uuid>,
    hint_class_id: Option<Uuid>,
) -> Option<(Uuid, String, String)> {
    if let Some(sid) = hint_subject_id {
        if let Ok(Some(row)) = sqlx::query(
            "SELECT id, COALESCE(NULLIF(TRIM(code), ''), id::text) AS code, name FROM subjects WHERE id = $1 AND tenant_id = $2 LIMIT 1",
        )
        .bind(sid)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        {
            return Some((row.get("id"), row.get("code"), row.get("name")));
        }
    }

    let subjects = sqlx::query(
        "SELECT id, COALESCE(NULLIF(TRIM(code), ''), id::text) AS code, name FROM subjects WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let first_part = description_hint
        .and_then(|d| d.split('•').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("Umum"))
        .map(normalize_subject_match_text)
        .unwrap_or_default();

    if !first_part.is_empty() {
        if let Some(exact) = subjects.iter().find(|r| {
            let name: String = r.get("name");
            let code: String = r.get("code");
            normalize_subject_match_text(&name) == first_part
                || normalize_subject_match_text(&code) == first_part
        }) {
            return Some((exact.get("id"), exact.get("code"), exact.get("name")));
        }
    }

    if let Some(matched) = subjects.iter().find(|r| {
        let name: String = r.get("name");
        let code: String = r.get("code");
        subject_matches_hint(&name, &code, description_hint, title_hint)
    }) {
        return Some((matched.get("id"), matched.get("code"), matched.get("name")));
    }

    if let Some(tid) = hint_teacher_id {
        let sched_subject_ids: Vec<Uuid> = sqlx::query_scalar(
            r#"
            SELECT DISTINCT cs.subject_id
            FROM class_schedules cs
            WHERE cs.tenant_id = $1
              AND cs.teacher_id = $2
              AND ($3::uuid IS NULL OR cs.class_id = $3)
              AND cs.deleted_at IS NULL
            "#,
        )
        .bind(tenant_id)
        .bind(tid)
        .bind(hint_class_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();

        if sched_subject_ids.len() == 1 {
            let sid = sched_subject_ids[0];
            if let Some(found) = subjects.iter().find(|r| r.get::<Uuid, _>("id") == sid) {
                return Some((found.get("id"), found.get("code"), found.get("name")));
            }
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
async fn upsert_pedagogical_source_result(
    pool: &PgPool,
    tenant_id: Uuid,
    academic_ctx: &ActiveAcademicContext,
    class_id: Uuid,
    subject_code: &str,
    subject_name: &str,
    source_type: &str,
    source_id: Uuid,
    title: &str,
    assessment_category: &str,
    method: &str,
    student_id: Uuid,
    score: f64,
    feedback_notes: Option<&str>,
) {
    let taxonomy_type = match assessment_category {
        "SUMMATIVE_M1" | "SUMMATIVE_M2" | "SUMMATIVE_M3" => "SUMMATIVE_MATERIAL",
        "ATS" | "SAS" => "SUMMATIVE_SEMESTER",
        _ => "FORMATIVE",
    };

    let assess_title: String = format!("[Otomatis] {}", title.trim())
        .chars()
        .take(255)
        .collect();
    let sub_code: String = subject_code.trim().chars().take(50).collect();
    let sub_name: String = subject_name.trim().chars().take(100).collect();

    let assess_row = sqlx::query(
        r#"
        INSERT INTO pedagogical_assessments (
            tenant_id, academic_year, semester, class_id,
            subject_code, subject_name, title, taxonomy_type,
            assessment_method, passing_threshold, status,
            source_type, source_id
        ) VALUES (
            $1, $2, $3, $4,
            $5, $6, $7, $8,
            $9, 75.0, 'COMPLETED',
            $10, $11
        )
        ON CONFLICT (tenant_id, source_type, source_id) WHERE source_id IS NOT NULL AND deleted_at IS NULL DO UPDATE
        SET title = EXCLUDED.title,
            taxonomy_type = EXCLUDED.taxonomy_type,
            subject_code = EXCLUDED.subject_code,
            subject_name = EXCLUDED.subject_name,
            updated_at = NOW()
        RETURNING id
        "#,
    )
    .bind(tenant_id)
    .bind(&academic_ctx.academic_year_name)
    .bind(&academic_ctx.semester_code)
    .bind(class_id)
    .bind(&sub_code)
    .bind(&sub_name)
    .bind(&assess_title)
    .bind(taxonomy_type)
    .bind(method)
    .bind(source_type)
    .bind(source_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let Some(arow) = assess_row else {
        return;
    };
    let assessment_id: Uuid = arow.get("id");
    let qual_level = qualitative_level_from_score(score);

    let _ = sqlx::query(
        r#"
        INSERT INTO assessment_student_results (
            tenant_id, assessment_id, student_id, raw_score,
            qualitative_level, feedback_notes
        ) VALUES ($1, $2, $3, $4::float8::numeric, $5, $6)
        ON CONFLICT (assessment_id, student_id) DO UPDATE
        SET raw_score = EXCLUDED.raw_score,
            qualitative_level = EXCLUDED.qualitative_level,
            feedback_notes = COALESCE(EXCLUDED.feedback_notes, assessment_student_results.feedback_notes),
            updated_at = NOW()
        "#,
    )
    .bind(tenant_id)
    .bind(assessment_id)
    .bind(student_id)
    .bind(score)
    .bind(qual_level)
    .bind(feedback_notes)
    .execute(pool)
    .await;
}

/// Rebuilds a student's `gradebooks`, `gradebook_entries`, and `gradebook_snapshots` row
/// for `(student_id, class_id, subject_id)` by merging synced graded Assignments + Quizzes/CBT
/// with any existing manually-entered slots in `gradebook_entries`.
pub async fn recompute_student_subject_gradebook(
    pool: &PgPool,
    tenant_id: Uuid,
    student_id: Uuid,
    class_id: Uuid,
    subject_id: Uuid,
    subject_code: &str,
    subject_name: &str,
) -> Result<(), sqlx::Error> {
    ensure_grade_sync_schema(pool).await;
    let academic_ctx = resolve_active_academic_context(pool, tenant_id).await;

    let student_user_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM students WHERE id = $1 AND tenant_id = $2 LIMIT 1",
    )
    .bind(student_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    // 1. Collect all graded assignments for this student & subject (ordered chronologically)
    let asg_rows = sqlx::query(
        r#"
        SELECT * FROM (
            SELECT DISTINCT ON (a.id)
                a.id AS item_id,
                a.title,
                a.description,
                a.subject_id,
                (
                    a.subject_id IS NULL
                    AND a.teacher_id IS NOT NULL
                    AND EXISTS (
                        SELECT 1 FROM class_schedules cs
                        WHERE cs.tenant_id = $1
                          AND cs.teacher_id = a.teacher_id
                          AND cs.class_id = $5
                          AND cs.subject_id = $4
                          AND cs.deleted_at IS NULL
                    )
                    AND (
                        SELECT COUNT(DISTINCT cs2.subject_id)
                        FROM class_schedules cs2
                        WHERE cs2.tenant_id = $1
                          AND cs2.teacher_id = a.teacher_id
                          AND cs2.class_id = $5
                          AND cs2.deleted_at IS NULL
                    ) = 1
                ) AS matched_by_teacher,
                COALESCE(NULLIF(TRIM(a.assessment_category), ''), 'FORMATIVE') AS assessment_category,
                sub.score,
                GREATEST(COALESCE(a.max_score, 100), 1) AS max_score,
                sub.feedback,
                COALESCE(a.created_at, sub.graded_at, sub.updated_at) AS item_created_at
            FROM assignment_submissions sub
            JOIN assignments a ON a.id = sub.assignment_id
            WHERE a.tenant_id = $1
              AND a.deleted_at IS NULL
              AND (sub.student_id = $2 OR ($3::uuid IS NOT NULL AND sub.student_id = $3))
              AND (sub.status ILIKE 'graded' OR sub.score IS NOT NULL)
              AND (a.subject_id = $4 OR a.subject_id IS NULL)
            ORDER BY a.id, sub.graded_at DESC NULLS LAST, sub.updated_at DESC NULLS LAST
        ) latest_asg
        ORDER BY item_created_at ASC, title ASC
        "#,
    )
    .bind(tenant_id)
    .bind(student_id)
    .bind(student_user_id)
    .bind(subject_id)
    .bind(class_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    // 2. Collect all graded quizzes/CBT for this student & subject (ordered chronologically)
    let quiz_rows = sqlx::query(
        r#"
        SELECT * FROM (
            SELECT DISTINCT ON (q.id)
                q.id AS item_id,
                q.title,
                q.description,
                q.subject_id,
                (
                    q.subject_id IS NULL
                    AND q.teacher_id IS NOT NULL
                    AND EXISTS (
                        SELECT 1 FROM class_schedules cs
                        WHERE cs.tenant_id = $1
                          AND cs.teacher_id = q.teacher_id
                          AND cs.class_id = $5
                          AND cs.subject_id = $4
                          AND cs.deleted_at IS NULL
                    )
                    AND (
                        SELECT COUNT(DISTINCT cs2.subject_id)
                        FROM class_schedules cs2
                        WHERE cs2.tenant_id = $1
                          AND cs2.teacher_id = q.teacher_id
                          AND cs2.class_id = $5
                          AND cs2.deleted_at IS NULL
                    ) = 1
                ) AS matched_by_teacher,
                COALESCE(NULLIF(TRIM(q.assessment_category), ''), 'FORMATIVE') AS assessment_category,
                qa.score,
                qa.total_points,
                q.max_score,
                COALESCE(q.created_at, qa.updated_at) AS item_created_at
            FROM quiz_attempts qa
            JOIN quizzes q ON q.id = qa.quiz_id
            WHERE qa.tenant_id = $1
              AND q.tenant_id = $1
              AND q.deleted_at IS NULL
              AND (qa.student_id = $2 OR ($3::uuid IS NOT NULL AND qa.student_id = $3))
              AND LOWER(TRIM(COALESCE(qa.status, ''))) IN ('graded', 'auto_graded', 'reviewed')
              AND qa.score IS NOT NULL
              AND (q.subject_id = $4 OR q.subject_id IS NULL)
            ORDER BY q.id, qa.updated_at DESC NULLS LAST
        ) latest_quiz
        ORDER BY item_created_at ASC, title ASC
        "#,
    )
    .bind(tenant_id)
    .bind(student_id)
    .bind(student_user_id)
    .bind(subject_id)
    .bind(class_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    // Group synced scores into buckets
    let mut formatif_scores: Vec<f64> = Vec::new();
    let mut formatif_titles: Vec<String> = Vec::new();
    let mut m1_scores: Vec<f64> = Vec::new();
    let mut m2_scores: Vec<f64> = Vec::new();
    let mut m3_scores: Vec<f64> = Vec::new();
    let mut ats_scores: Vec<f64> = Vec::new();
    let mut sas_scores: Vec<f64> = Vec::new();

    for r in &asg_rows {
        let row_sub_id: Option<Uuid> = r.try_get("subject_id").ok().flatten();
        let matched_by_teacher: bool = r.try_get("matched_by_teacher").unwrap_or(false);
        let title: String = r.get("title");
        let desc: Option<String> = r.try_get("description").ok().flatten();
        if row_sub_id.is_none()
            && !matched_by_teacher
            && !subject_matches_hint(subject_name, subject_code, desc.as_deref(), Some(&title))
        {
            continue;
        }
        let raw_score: Option<i32> = r.try_get("score").ok().flatten();
        let Some(sc) = raw_score else { continue };
        let max_sc: i32 = r.try_get("max_score").unwrap_or(100).max(1);
        let feedback: Option<String> = r.try_get("feedback").ok().flatten();
        let raw_cat: String = r.get("assessment_category");
        let cat = normalize_assessment_category(Some(&raw_cat), Some(&title));
        let pct = normalize_raw_score_pct(sc, max_sc, feedback.as_deref());
        match cat.as_str() {
            "SUMMATIVE_M1" => m1_scores.push(pct),
            "SUMMATIVE_M2" => m2_scores.push(pct),
            "SUMMATIVE_M3" => m3_scores.push(pct),
            "ATS" => ats_scores.push(pct),
            "SAS" => sas_scores.push(pct),
            _ => {
                formatif_scores.push(pct);
                formatif_titles.push(title);
            }
        }
    }

    for r in &quiz_rows {
        let row_sub_id: Option<Uuid> = r.try_get("subject_id").ok().flatten();
        let matched_by_teacher: bool = r.try_get("matched_by_teacher").unwrap_or(false);
        let title: String = r.get("title");
        let desc: Option<String> = r.try_get("description").ok().flatten();
        if row_sub_id.is_none()
            && !matched_by_teacher
            && !subject_matches_hint(subject_name, subject_code, desc.as_deref(), Some(&title))
        {
            continue;
        }
        let raw_score: Option<i32> = r.try_get("score").ok().flatten();
        let Some(sc) = raw_score else { continue };
        let total_pts: i32 = r.try_get::<Option<i32>, _>("total_points").ok().flatten().unwrap_or(0);
        let max_sc: i32 = r.try_get::<Option<i32>, _>("max_score").ok().flatten().unwrap_or(0);
        let eff_max = if total_pts > 0 {
            total_pts
        } else if max_sc > 0 {
            max_sc
        } else {
            100
        };
        let raw_cat: String = r.get("assessment_category");
        let cat = normalize_assessment_category(Some(&raw_cat), Some(&title));
        let pct = normalize_raw_score_pct(sc, eff_max, None);
        match cat.as_str() {
            "SUMMATIVE_M1" => m1_scores.push(pct),
            "SUMMATIVE_M2" => m2_scores.push(pct),
            "SUMMATIVE_M3" => m3_scores.push(pct),
            "ATS" => ats_scores.push(pct),
            "SAS" => sas_scores.push(pct),
            _ => {
                formatif_scores.push(pct);
                formatif_titles.push(title);
            }
        }
    }

    let avg_of = |vals: &[f64]| -> Option<f64> {
        if vals.is_empty() {
            None
        } else {
            Some((vals.iter().sum::<f64>() / vals.len() as f64 * 10.0).round() / 10.0)
        }
    };

    // 3. Preserve manual entries from gradebook_entries / gradebooks for slots without synced scores
    let existing_gb = sqlx::query(
        r#"
        SELECT ats_score::float8 AS ats_score,
               sas_score::float8 AS sas_score,
               COALESCE(kktp::float8, 75.0) AS kktp,
               highest_competency_desc,
               lowest_competency_desc,
               formatif_notes
        FROM gradebooks
        WHERE student_id = $1 AND class_id = $2 AND subject_id = $3
        LIMIT 1
        "#,
    )
    .bind(student_id)
    .bind(class_id)
    .bind(subject_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let existing_entries = sqlx::query(
        r#"
        SELECT component_name, source_type, raw_score::float8 AS raw_score
        FROM gradebook_entries
        WHERE student_id = $1 AND class_id = $2 AND subject_id = $3
        "#,
    )
    .bind(student_id)
    .bind(class_id)
    .bind(subject_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let mut manual_m1: Option<f64> = None;
    let mut manual_m2: Option<f64> = None;
    let mut manual_m3: Option<f64> = None;
    let mut manual_m4: Option<f64> = None;
    let mut manual_ats: Option<f64> = existing_gb.as_ref().and_then(|r| r.try_get("ats_score").ok().flatten());
    let mut manual_sas: Option<f64> = existing_gb.as_ref().and_then(|r| r.try_get("sas_score").ok().flatten());
    let existing_notes: Option<String> = existing_gb.as_ref().and_then(|r| r.try_get("formatif_notes").ok().flatten());
    let kktp: f64 = existing_gb
        .as_ref()
        .and_then(|r| r.try_get("kktp").ok())
        .unwrap_or(75.0);

    for er in &existing_entries {
        let cname: String = er.get("component_name");
        let stype: String = er.try_get("source_type").unwrap_or_default();
        let raw: Option<f64> = er.try_get("raw_score").ok().flatten();
        let Some(v) = raw.filter(|x| *x > 0.0) else { continue };
        if cname == "Sumatif M1" && stype != "auto_formative" {
            manual_m1 = Some(v);
        } else if cname == "Sumatif M2" && stype != "auto_formative" {
            manual_m2 = Some(v);
        } else if cname == "Sumatif M3" && stype != "auto_formative" {
            manual_m3 = Some(v);
        } else if cname == "Sumatif M4" && stype != "auto_formative" {
            manual_m4 = Some(v);
        } else if cname.starts_with("ATS") && manual_ats.is_none() {
            manual_ats = Some(v);
        } else if cname.starts_with("SAS") && manual_sas.is_none() {
            manual_sas = Some(v);
        }
    }

    let mut m1 = avg_of(&m1_scores).or(manual_m1);
    let mut m2 = avg_of(&m2_scores).or(manual_m2);
    let mut m3 = avg_of(&m3_scores).or(manual_m3);
    let m4 = manual_m4;
    let auto_filled = map_formative_scores_into_empty_slots(&mut m1, &mut m2, &mut m3, &formatif_scores);
    let ats_val = avg_of(&ats_scores).or(manual_ats);
    let sas_val = avg_of(&sas_scores).or(manual_sas);
    let formatif_avg = avg_of(&formatif_scores);

    let mut sumatif_list: Vec<(String, String, f64)> = Vec::new();
    if let Some(v) = m1 {
        let src = if auto_filled[0] { "auto_formative" } else { "summative_module" };
        sumatif_list.push(("Sumatif M1".to_string(), src.to_string(), v));
    }
    if let Some(v) = m2 {
        let src = if auto_filled[1] { "auto_formative" } else { "summative_module" };
        sumatif_list.push(("Sumatif M2".to_string(), src.to_string(), v));
    }
    if let Some(v) = m3 {
        let src = if auto_filled[2] { "auto_formative" } else { "summative_module" };
        sumatif_list.push(("Sumatif M3".to_string(), src.to_string(), v));
    }
    if let Some(v) = m4 {
        sumatif_list.push(("Sumatif M4".to_string(), "summative_module".to_string(), v));
    }

    let avg_sumatif = if !sumatif_list.is_empty() {
        Some((sumatif_list.iter().map(|(_, _, s)| *s).sum::<f64>() / sumatif_list.len() as f64 * 100.0).round() / 100.0)
    } else {
        None
    };

    let mut components: Vec<(String, String, f64, f64, f64)> = Vec::new();
    let final_score_opt = match (avg_sumatif, ats_val, sas_val) {
        (Some(avg_m), Some(ats), Some(sas)) => {
            let w_m = 60.0;
            let w_ats = 20.0;
            let w_sas = 20.0;
            let per_m_w = w_m / sumatif_list.len() as f64;
            for (name, src, sc) in &sumatif_list {
                components.push((name.clone(), src.clone(), *sc, *sc * (per_m_w / 100.0), per_m_w));
            }
            components.push(("ATS (Tengah Semester)".to_string(), "exam_mid".to_string(), ats, ats * (w_ats / 100.0), w_ats));
            components.push(("SAS (Akhir Semester)".to_string(), "exam_final".to_string(), sas, sas * (w_sas / 100.0), w_sas));
            Some((avg_m * w_m + ats * w_ats + sas * w_sas) / 100.0)
        }
        (Some(avg_m), Some(ats), None) => {
            let w_m = 60.0;
            let w_ats = 40.0;
            let per_m_w = w_m / sumatif_list.len() as f64;
            for (name, src, sc) in &sumatif_list {
                components.push((name.clone(), src.clone(), *sc, *sc * (per_m_w / 100.0), per_m_w));
            }
            components.push(("ATS (Tengah Semester)".to_string(), "exam_mid".to_string(), ats, ats * (w_ats / 100.0), w_ats));
            Some((avg_m * w_m + ats * w_ats) / 100.0)
        }
        (Some(avg_m), None, Some(sas)) => {
            let w_m = 60.0;
            let w_sas = 40.0;
            let per_m_w = w_m / sumatif_list.len() as f64;
            for (name, src, sc) in &sumatif_list {
                components.push((name.clone(), src.clone(), *sc, *sc * (per_m_w / 100.0), per_m_w));
            }
            components.push(("SAS (Akhir Semester)".to_string(), "exam_final".to_string(), sas, sas * (w_sas / 100.0), w_sas));
            Some((avg_m * w_m + sas * w_sas) / 100.0)
        }
        (Some(avg_m), None, None) => {
            let per_m_w = 100.0 / sumatif_list.len() as f64;
            for (name, src, sc) in &sumatif_list {
                components.push((name.clone(), src.clone(), *sc, *sc * (per_m_w / 100.0), per_m_w));
            }
            Some(avg_m)
        }
        (None, Some(ats), Some(sas)) => {
            components.push(("ATS (Tengah Semester)".to_string(), "exam_mid".to_string(), ats, ats * 0.5, 50.0));
            components.push(("SAS (Akhir Semester)".to_string(), "exam_final".to_string(), sas, sas * 0.5, 50.0));
            Some((ats + sas) / 2.0)
        }
        (None, Some(ats), None) => {
            components.push(("ATS (Tengah Semester)".to_string(), "exam_mid".to_string(), ats, ats, 100.0));
            Some(ats)
        }
        (None, None, Some(sas)) => {
            components.push(("SAS (Akhir Semester)".to_string(), "exam_final".to_string(), sas, sas, 100.0));
            Some(sas)
        }
        (None, None, None) => None,
    };

    if let Some(favg) = formatif_avg {
        components.push(("Formatif Harian (Tugas & Kuis)".to_string(), "formative_qualitative".to_string(), favg, 0.0, 0.0));
    }

    let auto_summary = formatif_avg.map(|favg| {
        let count = formatif_scores.len();
        let latest_title = formatif_titles.last().map(String::as_str).unwrap_or("Tugas Harian");
        format!("[Auto-Formatif: Rata-rata {:.0} ({} tugas/kuis dinilai, terakhir: {})]", favg.round(), count, latest_title)
    });
    let merged_notes = merge_auto_formative_notes(existing_notes.as_deref(), auto_summary);

    let final_score = final_score_opt.map(|na| na.round());
    let letter_grade = match final_score {
        Some(s) if s >= 88.0 => "A",
        Some(s) if s >= 75.0 => "B",
        Some(s) if s >= 65.0 => "C",
        Some(_) => "D",
        None => "-",
    };
    let passed = final_score.map(|s| s >= kktp).unwrap_or(false);
    let status = match final_score {
        Some(_) if passed => "Tuntas KKTP",
        Some(_) => "Perlu Remedial",
        None => "Belum Diinput",
    };

    let (highest_desc, lowest_desc) = if !sumatif_list.is_empty() {
        let max_elem = sumatif_list.iter().max_by(|a, b| a.2.total_cmp(&b.2)).unwrap();
        let min_elem = sumatif_list.iter().min_by(|a, b| a.2.total_cmp(&b.2)).unwrap();
        let h = if max_elem.2 >= 85.0 {
            format!("Menunjukkan penguasaan yang sangat baik dalam mencapai capaian pembelajaran {} ({}).", subject_name, max_elem.0)
        } else if max_elem.2 >= 75.0 {
            format!("Menunjukkan penguasaan yang baik dalam mencapai capaian pembelajaran {} ({}).", subject_name, max_elem.0)
        } else {
            format!("Mencapai penguasaan cukup dalam {} ({}).", subject_name, max_elem.0)
        };
        let l = if min_elem.2 < kktp {
            format!("Perlu bimbingan dan pendampingan intensif dalam meningkatkan kompetensi {} ({}).", subject_name, min_elem.0)
        } else if min_elem.2 < 80.0 {
            format!("Perlu penguatan dan latihan berkala untuk memperdalam pemahaman {} ({}).", subject_name, min_elem.0)
        } else {
            format!("Menunjukkan konsistensi penguasaan kompetensi yang merata pada mata pelajaran {}.", subject_name)
        };
        (h, l)
    } else if let Some(sc) = final_score {
        let h = if sc >= 85.0 {
            format!("Menunjukkan penguasaan yang sangat baik pada evaluasi mata pelajaran {}.", subject_name)
        } else if sc >= 75.0 {
            format!("Menunjukkan penguasaan yang baik pada evaluasi mata pelajaran {}.", subject_name)
        } else {
            format!("Mencapai pemahaman dasar mata pelajaran {}.", subject_name)
        };
        let l = if sc < kktp {
            format!("Perlu pendampingan belajar intensif pada kompetensi {}.", subject_name)
        } else {
            "Perlu penguatan latihan secara berkala.".to_string()
        };
        (h, l)
    } else {
        (
            format!("Aktif mengikuti penugasan formatif harian {}.", subject_name),
            "Menunggu penilaian sumatif / evaluasi semester.".to_string(),
        )
    };

    let gb_id = Uuid::now_v7();
    let final_str = final_score.map(|v| format!("{:.2}", v));
    let avg_s_str = avg_sumatif.map(|v| format!("{:.2}", v));
    let ats_str = ats_val.map(|v| format!("{:.2}", v));
    let sas_str = sas_val.map(|v| format!("{:.2}", v));
    let kktp_str = format!("{:.2}", kktp);

    sqlx::query(
        r#"
        INSERT INTO gradebooks (
            id, tenant_id, student_id, class_id, subject_id, academic_year_id,
            final_score, letter_grade, passed, status,
            avg_sumatif, ats_score, sas_score, kktp,
            highest_competency_desc, lowest_competency_desc, formatif_notes,
            created_at, updated_at
        ) VALUES (
            $1, $2, $3, $4, $5, $6,
            $7::text::numeric, $8, $9, $10,
            $11::text::numeric, $12::text::numeric, $13::text::numeric, $14::text::numeric,
            $15, $16, $17,
            NOW(), NOW()
        )
        ON CONFLICT (student_id, class_id, subject_id) DO UPDATE
        SET final_score = COALESCE(EXCLUDED.final_score, gradebooks.final_score),
            letter_grade = COALESCE(EXCLUDED.letter_grade, gradebooks.letter_grade),
            passed = EXCLUDED.passed,
            status = EXCLUDED.status,
            avg_sumatif = COALESCE(EXCLUDED.avg_sumatif, gradebooks.avg_sumatif),
            ats_score = COALESCE(EXCLUDED.ats_score, gradebooks.ats_score),
            sas_score = COALESCE(EXCLUDED.sas_score, gradebooks.sas_score),
            kktp = COALESCE(EXCLUDED.kktp, gradebooks.kktp),
            highest_competency_desc = COALESCE(EXCLUDED.highest_competency_desc, gradebooks.highest_competency_desc),
            lowest_competency_desc = COALESCE(EXCLUDED.lowest_competency_desc, gradebooks.lowest_competency_desc),
            formatif_notes = COALESCE(EXCLUDED.formatif_notes, gradebooks.formatif_notes),
            updated_at = NOW()
        "#,
    )
    .bind(gb_id)
    .bind(tenant_id)
    .bind(student_id)
    .bind(class_id)
    .bind(subject_id)
    .bind(academic_ctx.academic_year_id)
    .bind(&final_str)
    .bind(letter_grade)
    .bind(passed)
    .bind(status)
    .bind(&avg_s_str)
    .bind(&ats_str)
    .bind(&sas_str)
    .bind(&kktp_str)
    .bind(&highest_desc)
    .bind(&lowest_desc)
    .bind(&merged_notes)
    .execute(pool)
    .await?;

    // Refresh component entries cleanly
    let _ = sqlx::query(
        "DELETE FROM gradebook_entries WHERE student_id = $1 AND class_id = $2 AND subject_id = $3",
    )
    .bind(student_id)
    .bind(class_id)
    .bind(subject_id)
    .execute(pool)
    .await;

    for (comp_name, src_type, raw, weighted, weight_pct) in components {
        let _ = sqlx::query(
            r#"
            INSERT INTO gradebook_entries (
                id, tenant_id, student_id, class_id, subject_id,
                component_name, source_type, raw_score, max_raw_score,
                weighted_score, weight_percentage, calculated_at, created_at
            ) VALUES (
                $1, $2, $3, $4, $5,
                $6, $7, $8::text::numeric, 100.0,
                $9::text::numeric, $10::text::numeric, NOW(), NOW()
            )
            "#,
        )
        .bind(Uuid::now_v7())
        .bind(tenant_id)
        .bind(student_id)
        .bind(class_id)
        .bind(subject_id)
        .bind(&comp_name)
        .bind(&src_type)
        .bind(format!("{:.2}", raw))
        .bind(format!("{:.2}", weighted))
        .bind(format!("{:.2}", weight_pct))
        .execute(pool)
        .await;
    }

    // Also keep materialized snapshot synced for e-Rapor (/dashboard/grading/final-grades & /dashboard/reports/cards)
    upsert_gradebook_snapshot(
        pool,
        tenant_id,
        &academic_ctx.academic_year_name,
        &academic_ctx.semester_code,
        class_id,
        student_id,
        subject_code,
        subject_name,
        avg_sumatif,
        ats_val,
        sas_val,
        final_score,
        kktp,
        &highest_desc,
        &lowest_desc,
    )
    .await;

    Ok(())
}

/// Syncs a graded assignment submission to `pedagogical_assessments`, `gradebooks`, and `gradebook_snapshots`.
pub async fn sync_assignment_submission_to_gradebook(
    pool: &PgPool,
    tenant_id: Uuid,
    submission_id: Uuid,
) {
    let _ = sync_assignment_submission_to_gradebook_scoped(pool, tenant_id, submission_id, None, None).await;
}

pub async fn sync_assignment_submission_to_gradebook_scoped(
    pool: &PgPool,
    tenant_id: Uuid,
    submission_id: Uuid,
    filter_class_id: Option<Uuid>,
    filter_subject_id: Option<Uuid>,
) -> bool {
    ensure_grade_sync_schema(pool).await;

    let row = sqlx::query(
        r#"
        SELECT sub.student_id,
               sub.score,
               sub.feedback,
               a.id AS assignment_id,
               a.title,
               a.description,
               a.class_id,
               a.subject_id,
               a.teacher_id,
               GREATEST(COALESCE(a.max_score, 100), 1) AS max_score,
               a.assignment_type,
               COALESCE(NULLIF(TRIM(a.assessment_category), ''), 'FORMATIVE') AS assessment_category
        FROM assignment_submissions sub
        JOIN assignments a ON a.id = sub.assignment_id
        WHERE sub.id = $1 AND a.tenant_id = $2
        LIMIT 1
        "#,
    )
    .bind(submission_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let Some(r) = row else { return false };
    let raw_score_opt: Option<i32> = r.try_get("score").ok().flatten();
    let Some(raw_score) = raw_score_opt else { return false };

    let raw_student_id: Uuid = r.get("student_id");
    let hint_class_id: Option<Uuid> = r.try_get("class_id").ok().flatten();
    let hint_subject_id: Option<Uuid> = r.try_get("subject_id").ok().flatten();
    let hint_teacher_id: Option<Uuid> = r.try_get("teacher_id").ok().flatten();
    let desc: Option<String> = r.try_get("description").ok().flatten();
    let title: String = r.get("title");
    let assignment_id: Uuid = r.get("assignment_id");
    let feedback: Option<String> = r.try_get("feedback").ok().flatten();
    let max_score: i32 = r.try_get("max_score").unwrap_or(100).max(1);
    let asg_type: String = r.try_get("assignment_type").unwrap_or_default();
    let raw_cat: String = r.get("assessment_category");

    let Some((student_id, class_id)) =
        resolve_canonical_student_and_class(pool, tenant_id, raw_student_id, hint_class_id).await
    else {
        return false;
    };
    if let Some(fcid) = filter_class_id {
        if class_id != fcid {
            return false;
        }
    }

    let Some((subject_id, subject_code, subject_name)) = resolve_canonical_subject(
        pool,
        tenant_id,
        hint_subject_id,
        desc.as_deref(),
        Some(&title),
        hint_teacher_id,
        Some(class_id),
    )
    .await
    else {
        return false;
    };
    if let Some(fsid) = filter_subject_id {
        if subject_id != fsid {
            return false;
        }
    }

    let category = normalize_assessment_category(Some(&raw_cat), Some(&title));
    let scaled_score = normalize_raw_score_pct(raw_score, max_score, feedback.as_deref());
    let method = if asg_type.eq_ignore_ascii_case("HOMEWORK") {
        "PORTFOLIO"
    } else {
        "WRITTEN_TEST"
    };
    let academic_ctx = resolve_active_academic_context(pool, tenant_id).await;

    upsert_pedagogical_source_result(
        pool,
        tenant_id,
        &academic_ctx,
        class_id,
        &subject_code,
        &subject_name,
        "ASSIGNMENT",
        assignment_id,
        &title,
        &category,
        method,
        student_id,
        scaled_score,
        feedback.as_deref(),
    )
    .await;

    if let Err(e) = recompute_student_subject_gradebook(
        pool,
        tenant_id,
        student_id,
        class_id,
        subject_id,
        &subject_code,
        &subject_name,
    )
    .await
    {
        tracing::warn!("sync_assignment_submission_to_gradebook recompute error: {e}");
        return false;
    }

    true
}

/// Syncs a graded CBT / quiz attempt to `pedagogical_assessments`, `gradebooks`, and `gradebook_snapshots`.
pub async fn sync_quiz_attempt_to_gradebook(
    pool: &PgPool,
    tenant_id: Uuid,
    attempt_id: Uuid,
) {
    let _ = sync_quiz_attempt_to_gradebook_scoped(pool, tenant_id, attempt_id, None, None).await;
}

pub async fn sync_quiz_attempt_to_gradebook_scoped(
    pool: &PgPool,
    tenant_id: Uuid,
    attempt_id: Uuid,
    filter_class_id: Option<Uuid>,
    filter_subject_id: Option<Uuid>,
) -> bool {
    ensure_grade_sync_schema(pool).await;

    let row = sqlx::query(
        r#"
        SELECT qa.student_id,
               qa.score,
               qa.total_points,
               q.id AS quiz_id,
               q.title,
               q.description,
               q.class_id,
               q.subject_id,
               q.teacher_id,
               q.max_score,
               COALESCE(NULLIF(TRIM(q.assessment_category), ''), 'FORMATIVE') AS assessment_category
        FROM quiz_attempts qa
        JOIN quizzes q ON q.id = qa.quiz_id
        WHERE qa.id = $1 AND qa.tenant_id = $2
        LIMIT 1
        "#,
    )
    .bind(attempt_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let Some(r) = row else { return false };
    let raw_score_opt: Option<i32> = r.try_get("score").ok().flatten();
    let Some(raw_score) = raw_score_opt else { return false };

    let raw_student_id: Uuid = r.get("student_id");
    let hint_class_id: Option<Uuid> = r.try_get("class_id").ok().flatten();
    let hint_subject_id: Option<Uuid> = r.try_get("subject_id").ok().flatten();
    let hint_teacher_id: Option<Uuid> = r.try_get("teacher_id").ok().flatten();
    let desc: Option<String> = r.try_get("description").ok().flatten();
    let title: String = r.get("title");
    let quiz_id: Uuid = r.get("quiz_id");
    let total_pts: i32 = r.try_get::<Option<i32>, _>("total_points").ok().flatten().unwrap_or(0);
    let max_sc: i32 = r.try_get::<Option<i32>, _>("max_score").ok().flatten().unwrap_or(0);
    let eff_max = if total_pts > 0 {
        total_pts
    } else if max_sc > 0 {
        max_sc
    } else {
        100
    };
    let raw_cat: String = r.get("assessment_category");

    let Some((student_id, class_id)) =
        resolve_canonical_student_and_class(pool, tenant_id, raw_student_id, hint_class_id).await
    else {
        return false;
    };
    if let Some(fcid) = filter_class_id {
        if class_id != fcid {
            return false;
        }
    }

    let Some((subject_id, subject_code, subject_name)) = resolve_canonical_subject(
        pool,
        tenant_id,
        hint_subject_id,
        desc.as_deref(),
        Some(&title),
        hint_teacher_id,
        Some(class_id),
    )
    .await
    else {
        return false;
    };
    if let Some(fsid) = filter_subject_id {
        if subject_id != fsid {
            return false;
        }
    }

    let category = normalize_assessment_category(Some(&raw_cat), Some(&title));
    let scaled_score = normalize_raw_score_pct(raw_score, eff_max, None);
    let academic_ctx = resolve_active_academic_context(pool, tenant_id).await;

    upsert_pedagogical_source_result(
        pool,
        tenant_id,
        &academic_ctx,
        class_id,
        &subject_code,
        &subject_name,
        "QUIZ",
        quiz_id,
        &title,
        &category,
        "WRITTEN_TEST",
        student_id,
        scaled_score,
        None,
    )
    .await;

    if let Err(e) = recompute_student_subject_gradebook(
        pool,
        tenant_id,
        student_id,
        class_id,
        subject_id,
        &subject_code,
        &subject_name,
    )
    .await
    {
        tracing::warn!("sync_quiz_attempt_to_gradebook recompute error: {e}");
        return false;
    }

    true
}

/// Retroactively syncs all already-graded assignment submissions and CBT quiz attempts
/// for the tenant (optionally scoped by class_id or subject_id) into `pedagogical_assessments`,
/// `gradebooks`, `gradebook_entries`, and `gradebook_snapshots`. Returns count of actually synced records.
pub async fn sync_all_graded_sources(
    pool: &PgPool,
    tenant_id: Uuid,
    filter_class_id: Option<Uuid>,
    filter_subject_id: Option<Uuid>,
) -> usize {
    ensure_grade_sync_schema(pool).await;
    let mut synced_count = 0usize;

    let sub_ids: Vec<Uuid> = sqlx::query_scalar(
        r#"
        SELECT sub.id
        FROM assignment_submissions sub
        JOIN assignments a ON a.id = sub.assignment_id
        WHERE a.tenant_id = $1
          AND a.deleted_at IS NULL
          AND (sub.status ILIKE 'graded' OR sub.score IS NOT NULL)
          AND ($2::uuid IS NULL OR a.class_id = $2 OR a.class_id IS NULL)
          AND ($3::uuid IS NULL OR a.subject_id = $3 OR a.subject_id IS NULL)
        ORDER BY sub.updated_at DESC
        LIMIT 2000
        "#,
    )
    .bind(tenant_id)
    .bind(filter_class_id)
    .bind(filter_subject_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    for sid in sub_ids {
        if sync_assignment_submission_to_gradebook_scoped(
            pool,
            tenant_id,
            sid,
            filter_class_id,
            filter_subject_id,
        )
        .await
        {
            synced_count += 1;
        }
    }

    let attempt_ids: Vec<Uuid> = sqlx::query_scalar(
        r#"
        SELECT qa.id
        FROM quiz_attempts qa
        JOIN quizzes q ON q.id = qa.quiz_id
        WHERE qa.tenant_id = $1
          AND q.tenant_id = $1
          AND q.deleted_at IS NULL
          AND LOWER(TRIM(COALESCE(qa.status, ''))) IN ('graded', 'auto_graded', 'reviewed')
          AND qa.score IS NOT NULL
          AND ($2::uuid IS NULL OR q.class_id = $2 OR q.class_id IS NULL)
          AND ($3::uuid IS NULL OR q.subject_id = $3 OR q.subject_id IS NULL)
        ORDER BY qa.updated_at DESC
        LIMIT 2000
        "#,
    )
    .bind(tenant_id)
    .bind(filter_class_id)
    .bind(filter_subject_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    for aid in attempt_ids {
        if sync_quiz_attempt_to_gradebook_scoped(
            pool,
            tenant_id,
            aid,
            filter_class_id,
            filter_subject_id,
        )
        .await
        {
            synced_count += 1;
        }
    }

    synced_count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_assessment_category_explicit_and_title_inference() {
        assert_eq!(normalize_assessment_category(Some("ats"), None), "ATS");
        assert_eq!(normalize_assessment_category(Some("PAS"), None), "SAS");
        assert_eq!(normalize_assessment_category(Some("ASAS"), None), "SAS");
        assert_eq!(normalize_assessment_category(Some("m2"), None), "SUMMATIVE_M2");
        assert_eq!(normalize_assessment_category(None, Some("UTS Bahasa Indonesia 7 Des")), "ATS");
        assert_eq!(normalize_assessment_category(None, Some("ASAS Ganjil Matematika")), "SAS");
        assert_eq!(normalize_assessment_category(None, Some("Latihan Harian Bab 1")), "FORMATIVE");
    }

    #[test]
    fn test_subject_matches_hint_and_formative_slot_mapping() {
        assert!(subject_matches_hint(
            "Pendidikan Agama Islam dan Budi Pekerti",
            "PAI",
            Some("Pendidikan Agama Islam & Budi Pekerti • PAKET C 12B"),
            Some("Tugas Harian Bab 1"),
        ));
        assert!(!subject_matches_hint(
            "Pendidikan Agama Islam dan Budi Pekerti",
            "PAI",
            Some("Matematika • PAKET C 12B"),
            Some("Tugas Aljabar"),
        ));
        assert!((normalize_raw_score_pct(85, 40, None) - 85.0).abs() < 0.01);
        assert!((normalize_raw_score_pct(32, 40, None) - 80.0).abs() < 0.01);

        let mut m1 = None;
        let mut m2 = None;
        let mut m3 = None;
        let flags = map_formative_scores_into_empty_slots(&mut m1, &mut m2, &mut m3, &[80.0, 90.0, 84.0, 88.0]);
        assert_eq!(flags, [true, true, true]);
        assert_eq!(m1, Some(80.0));
        assert_eq!(m2, Some(90.0));
        assert_eq!(m3, Some(86.0));
    }

    #[test]
    fn test_merge_auto_formative_notes_preserves_manual_notes() {
        let merged = merge_auto_formative_notes(
            Some("[Auto-Formatif: Rata-rata 70 (1 tugas)]\nAktif berdiskusi di kelas"),
            Some("[Auto-Formatif: Rata-rata 85 (2 tugas)]".to_string()),
        );
        assert_eq!(
            merged.as_deref(),
            Some("[Auto-Formatif: Rata-rata 85 (2 tugas)]\nAktif berdiskusi di kelas")
        );
    }
}
