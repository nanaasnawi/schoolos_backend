use school_core::common::error::{ApplicationError, DomainError};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

const DEFAULT_NVIDIA_MODEL: &str = "nvidia/nemotron-3.5-lightning-30b-a3b";
const DEFAULT_NVIDIA_URL: &str = "https://integrate.api.nvidia.com/v1/chat/completions";

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ChatMessage<'a> {
    pub role: &'a str,
    pub content: &'a str,
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnedChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    temperature: f32,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessageResponse,
}

#[derive(Debug, Deserialize)]
struct ChatMessageResponse {
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

fn get_config() -> Result<(String, String, String), ApplicationError> {
    // Strictly load NVIDIA API key from environment variable (Never hardcode secrets!)
    let key = std::env::var("NVIDIA_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(|| {
            ApplicationError::Infrastructure(school_core::common::error::InfrastructureError::System(
                "NVIDIA_API_KEY environment variable is not configured or revoked".to_string(),
            ))
        })?;

    let model = std::env::var("NVIDIA_MODEL").unwrap_or_else(|_| DEFAULT_NVIDIA_MODEL.to_string());
    let url = std::env::var("NVIDIA_API_URL").unwrap_or_else(|_| DEFAULT_NVIDIA_URL.to_string());
    Ok((key, model, url))
}

static SHARED_AI_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

fn get_ai_client() -> &'static reqwest::Client {
    SHARED_AI_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(65))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Call NVIDIA NIM API with model fallback
pub async fn call_nvidia_nim(
    messages: Vec<ChatMessage<'_>>,
    temperature: f32,
    max_tokens: u32,
) -> Result<String, ApplicationError> {
    let (api_key, configured_model, api_url) = get_config()?;
    let client = get_ai_client();

    let mut candidate_models = vec![configured_model.as_str()];
    let active_models = [
        "nvidia/nemotron-3.5-lightning-30b-a3b",
        "nvidia/nemotron-3.5-super-vl-120b-a12b",
        "nvidia/nemotron-3-ultra-550b-a55b",
    ];
    for m in active_models {
        if !candidate_models.contains(&m) {
            candidate_models.push(m);
        }
    }

    let mut last_error = String::new();

    for candidate in candidate_models {
        let payload = ChatCompletionRequest {
            model: candidate,
            messages: messages.clone(),
            temperature,
            max_tokens,
            reasoning_effort: Some("none"),
            stream: None,
        };

        let resp = match client
            .post(&api_url)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_error = format!("Failed to send request to NVIDIA NIM ({candidate}): {e}");
                continue;
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            last_error = format!("NVIDIA NIM API ({candidate}) responded with HTTP {status}: {err_body}");
            continue;
        }

        let parsed: ChatCompletionResponse = match resp.json().await {
            Ok(p) => p,
            Err(e) => {
                last_error = format!("Failed to parse NVIDIA NIM response ({candidate}): {e}");
                continue;
            }
        };

        if let Some(choice) = parsed.choices.into_iter().next() {
            let msg = choice.message;
            if let Some(content) = msg.content.filter(|c| !c.trim().is_empty()) {
                return Ok(content);
            }
            if let Some(reasoning) = msg.reasoning_content.filter(|r| !r.trim().is_empty()) {
                if reasoning.contains('{') && reasoning.contains('}') {
                    return Ok(reasoning);
                }
            }
        }
    }

    Err(ApplicationError::Internal(if last_error.is_empty() {
        "NVIDIA NIM returned empty response across all candidate models".to_string()
    } else {
        last_error
    }))
}

fn extract_stream_delta_from_sse_line(line: &str) -> Option<Result<String, ()>> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return None;
    }
    let data = trimmed.strip_prefix("data:")?.trim();
    if data == "[DONE]" {
        return Some(Err(()));
    }
    let val: serde_json::Value = serde_json::from_str(data).ok()?;
    let choices = val.get("choices")?.as_array()?;
    let first = choices.first()?;
    let delta_text = first
        .get("delta")
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
        .or_else(|| {
            first
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
        })?;
    if delta_text.is_empty() {
        None
    } else {
        Some(Ok(delta_text.to_string()))
    }
}

/// Streams NVIDIA NIM chat completion token deltas in real time over `tx`.
pub async fn stream_nvidia_nim(
    messages: Vec<OwnedChatMessage>,
    temperature: f32,
    max_tokens: u32,
    tx: tokio::sync::mpsc::Sender<String>,
) -> Result<String, ApplicationError> {
    let (api_key, configured_model, api_url) = get_config()?;
    let client = get_ai_client();

    let mut candidate_models = vec![configured_model.as_str()];
    let active_models = [
        "nvidia/nemotron-3.5-lightning-30b-a3b",
        "nvidia/nemotron-3.5-super-vl-120b-a12b",
        "nvidia/nemotron-3-ultra-550b-a55b",
    ];
    for m in active_models {
        if !candidate_models.contains(&m) {
            candidate_models.push(m);
        }
    }

    let msg_refs: Vec<ChatMessage<'_>> = messages
        .iter()
        .map(|m| ChatMessage {
            role: m.role.as_str(),
            content: m.content.as_str(),
        })
        .collect();

    let mut last_error = String::new();

    for candidate in candidate_models {
        let payload = ChatCompletionRequest {
            model: candidate,
            messages: msg_refs.clone(),
            temperature,
            max_tokens,
            reasoning_effort: Some("none"),
            stream: Some(true),
        };

        let mut resp = match client
            .post(&api_url)
            .timeout(Duration::from_secs(90))
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_error = format!("Failed to stream from NVIDIA NIM ({candidate}): {e}");
                continue;
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            last_error = format!("NVIDIA NIM stream ({candidate}) HTTP {status}: {err_body}");
            continue;
        }

        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let mut streamed_any = false;
        let mut stream_done = false;

        while let Some(chunk_res) = match resp.chunk().await {
            Ok(opt) => opt.map(Ok),
            Err(e) => Some(Err(e)),
        } {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    last_error = format!("Stream read interrupted ({candidate}): {e}");
                    break;
                }
            };

            buf.extend_from_slice(&chunk);

            while let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = buf.drain(..=nl_pos).collect();
                let line = String::from_utf8_lossy(&raw_line);
                if let Some(parsed) = extract_stream_delta_from_sse_line(&line) {
                    match parsed {
                        Ok(delta) => {
                            streamed_any = true;
                            if tx.send(delta).await.is_err() {
                                // Client disconnected
                                return Ok(candidate.to_string());
                            }
                        }
                        Err(()) => {
                            stream_done = true;
                            break;
                        }
                    }
                }
            }

            if stream_done {
                break;
            }
        }

        // Flush any trailing unterminated SSE line
        if !stream_done && !buf.is_empty() {
            let line = String::from_utf8_lossy(&buf);
            if let Some(Ok(delta)) = extract_stream_delta_from_sse_line(&line) {
                streamed_any = true;
                let _ = tx.send(delta).await;
            }
        }

        if streamed_any {
            return Ok(candidate.to_string());
        }
    }

    Err(ApplicationError::Internal(if last_error.is_empty() {
        "NVIDIA NIM stream returned empty response across all candidate models".to_string()
    } else {
        last_error
    }))
}

pub fn extract_clean_json(text: &str) -> &str {
    let mut trimmed = text.trim();
    if trimmed.starts_with("```json") {
        trimmed = trimmed.trim_start_matches("```json").trim();
    } else if trimmed.starts_with("```") {
        trimmed = trimmed.trim_start_matches("```").trim();
    }
    if trimmed.ends_with("```") {
        trimmed = trimmed.trim_end_matches("```").trim();
    }

    if let (Some(first), Some(last)) = (
        trimmed.find(|c| c == '{' || c == '['),
        trimmed.rfind(|c| c == '}' || c == ']'),
    ) {
        if last >= first {
            return &trimmed[first..=last];
        }
    }
    trimmed
}

/// Sanitasi string JSON terhadap karakter kontrol unescaped (RFC 8259: newline, carriage return, tab, ASCII < 0x20)
/// yang sering dihasilkan oleh LLM dalam teks multi-baris sehingga menyebabkan serde_json error.
pub fn sanitize_json_control_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 64);
    let mut in_string = false;
    let mut escaped = false;

    for c in input.chars() {
        if !in_string {
            if c == '"' {
                in_string = true;
            }
            out.push(c);
        } else {
            if escaped {
                out.push(c);
                escaped = false;
            } else if c == '\\' {
                out.push(c);
                escaped = true;
            } else if c == '"' {
                in_string = false;
                out.push(c);
            } else if c == '\n' {
                out.push_str("\\n");
            } else if c == '\r' {
                out.push_str("\\r");
            } else if c == '\t' {
                out.push_str("\\t");
            } else if (c as u32) < 0x20 {
                out.push(' ');
            } else {
                out.push(c);
            }
        }
    }

    out
}

/// Membersihkan `topic` penugasan/kuis dari metadata UI seperti `Materi: ...`, `— Sumatif...`,
/// `(Bagian 2/4)`, `| Cakupan: ...`, atau `| Periode: ...`, lalu memisahkannya ke catatan konteks
/// agar metadata batch tidak ikut tercetak mentah ke dalam soal maupun judul.
pub fn extract_clean_assessment_topic(raw_topic: &str) -> (String, Option<String>) {
    let mut notes: Vec<String> = Vec::new();
    let mut pipe_parts = raw_topic.split('|');
    let first_segment = pipe_parts.next().unwrap_or(raw_topic).trim();
    for extra in pipe_parts {
        let t = extra.trim();
        if !t.is_empty() {
            notes.push(t.to_string());
        }
    }

    // Hapus penanda batch seperti `(Bagian 2/4)` dari judul utama topik
    let mut base = first_segment.to_string();
    loop {
        let lower = base.to_lowercase();
        let Some(pos) = lower.rfind("(bagian ") else {
            break;
        };
        let Some(rel_end) = base[pos..].find(')') else {
            break;
        };
        let end_idx = pos + rel_end + 1;
        let inner = &base[pos + 8..pos + rel_end];
        if inner.contains('/') {
            let before = base[..pos].trim_end();
            let after = base[end_idx..].trim_start();
            base = if after.is_empty() {
                before.to_string()
            } else {
                format!("{before} {after}")
            };
        } else {
            break;
        }
    }

    // Pisahkan suffix cakupan ujian seperti `— Sumatif Akhir Semester...` ke context_notes
    for marker in [
        " — Sumatif ",
        " — Asesmen Tengah Semester ",
        " — Ujian Sumatif ",
        " — Evaluasi Kustom ",
        " - Sumatif Akhir Semester",
    ] {
        if let Some(idx) = base.find(marker) {
            let scope_tail = base[idx..].trim_start_matches([' ', '—', '-']).trim();
            if !scope_tail.is_empty() {
                notes.push(scope_tail.to_string());
            }
            base = base[..idx].trim().to_string();
            break;
        }
    }

    let cleaned = base
        .trim()
        .trim_start_matches("Materi:")
        .trim_start_matches("Rangkuman Materi:")
        .trim()
        .trim_matches('.')
        .trim()
        .to_string();

    let final_topic = if cleaned.is_empty() {
        raw_topic.trim().to_string()
    } else {
        cleaned
    };

    let ctx_note = if notes.is_empty() {
        None
    } else {
        Some(notes.join(" | "))
    };
    (final_topic, ctx_note)
}

/// Mendeteksi soal template meta-generik / halusinasi yang hanya mengulang judul materi
/// atau menyisipkan opsi/metadata dummy.
pub fn is_hallucinated_meta_question(
    question_text: &str,
    choices: &[CbtQuestionChoiceDto],
) -> bool {
    let lower_q = question_text.trim().to_lowercase();
    if lower_q.is_empty() {
        return true;
    }

    const FORBIDDEN_STEM_MARKERS: &[&str] = &[
        "konsep fundamental yang menjadi inti bahasan materi",
        "ciri utama yang menandai penguasaan kompetensi",
        "dalam menghadapi permasalahan kontekstual mengenai",
        "penerapan etika, integritas, dan kolaborasi positif saat mempelajari",
        "langkah reflektif yang paling konstruktif untuk memperdalam pemahaman materi",
        "what is the primary function of learning '",
        "which of the following best exemplifies an accurate application of '",
        "when analyzing a reading text concerning '",
        "in communicative tasks, how should students evaluate their presentation on '",
        "how does mastering '",
        "cakupan: sas",
        "cakupan: ats",
        "(bagian 1/",
        "(bagian 2/",
        "(bagian 3/",
        "(bagian 4/",
        "(butir ",
    ];

    if FORBIDDEN_STEM_MARKERS
        .iter()
        .any(|marker| lower_q.contains(marker))
    {
        return true;
    }

    choices.iter().any(|c| {
        let lc = c.choice_text.trim().to_lowercase();
        lc == "opsi a (sesuai konsep kurikulum)"
            || lc == "opsi b"
            || lc == "opsi c"
            || lc == "opsi d"
            || lc == "landasan konseptual terstruktur yang menghubungkan pemahaman teori dengan pemecahan masalah kontekstual"
            || lc == "kumpulan hafalan definisi tanpa kaitan dengan penerapan kehidupan nyata"
    })
}

fn build_substantive_assessment_rules(
    subject_name: &str,
    grade_level: &str,
    material_context: Option<&str>,
    scope_notes: Option<&str>,
    is_english: bool,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    if let Some(scope) = scope_notes.filter(|s| !s.trim().is_empty()) {
        sections.push(format!("Cakupan Evaluasi: {scope}"));
    }
    if let Some(mat) = material_context.filter(|m| !m.trim().is_empty()) {
        sections.push(format!(
            "[SUMBER MATERI AKTUAL DARI DATABASE SEKOLAH — JADIKAN RUJUKAN UTAMA BUTIR SOAL]:\n{mat}"
        ));
    }
    let context_block = if sections.is_empty() {
        String::new()
    } else {
        format!("\n{}\n", sections.join("\n"))
    };

    if is_english {
        format!(
            "{context_block}\n### STRICT ANTI-HALLUCINATION & SUBSTANTIVE ITEM RULES:\n\
            - FORBIDDEN META-QUESTIONS: NEVER write vague meta-questions asking \"What is the fundamental concept of topic X?\" or \"How should ethics/collaboration be applied while studying X?\". Every question MUST test concrete English grammar, vocabulary, reading comprehension, or communication skills appropriate for {grade_level}.\n\
            - NEVER EMBED GRADE/PROGRAM LABELS IN QUESTION TEXT: Keep `{grade_level}`, `Paket A`, `Paket B`, `Paket C`, `PKBM`, or class metadata ONLY as calibration for difficulty — NEVER mention them as characters or subjects inside `question_text` or options. Use natural student names (e.g., Rani, Budi, a study group).\n\
            - NEVER copy batch/scope metadata labels (like `(Bagian 2/4)`, `Cakupan:`, or date ranges) into any question stem or answer choice."
        )
    } else {
        let grade_lower = grade_level.to_lowercase();
        let elementary_guard = if grade_lower.contains("sd")
            || grade_lower.contains("paket a")
            || grade_lower.contains("kelas 1")
            || grade_lower.contains("kelas 2")
            || grade_lower.contains("kelas 3")
            || grade_lower.contains("kelas 4")
            || grade_lower.contains("kelas 5")
            || grade_lower.contains("kelas 6")
        {
            "\n- KALIBRASI KETAT JENJANG SD / PAKET A: Gunakan bahasa, kosakata, dan tingkat kognitif yang sesuai usia SD/Paket A! Untuk Bahasa Indonesia wajib berbasis teks bacaan singkat, kata sifat/imbuhan, sinonim-antonim, majas, ide pokok, kalimat efektif, atau EYD V; untuk Matematika wajib operasi hitung/bilangan/bangun/soal cerita konkret (DILARANG keras menyisipkan aljabar SMA/kuadrat)."
        } else {
            ""
        };
        format!(
            "{context_block}\n### ATURAN MUTLAK ANTI-HALUSINASI BUTIR SOAL ({subject_name} • {grade_level}):\n\
            - DILARANG KERAS MENYEBUT LABEL JENJANG/KELAS/PAKET DI DALAM TEKS SOAL: Parameter jenjang (`{grade_level}`, seperti \"Paket A\", \"Paket A kelas IV\", \"Paket B\", \"Paket C\", \"Kelas IV SD\", \"PKBM\", \"Rombel ...\") HANYA acuan kalibrasi kesulitan bagi pembuat soal — DILARANG KERAS ditulis di dalam `question_text` maupun opsi jawaban! Gunakan subjek alami seperti nama tokoh atau siswa (\"Rani\", \"Budi\", \"Dimas dan teman-temannya\", \"Para siswa\", \"Sebuah kelompok belajar\"); JANGAN pernah menulis kalimat tidak profesional seperti \"Paket A kelas IV melakukan aktivitas kelompok...\".\n\
            - DILARANG SOAL META-GENERIK & FRASA \"dalam materi\": Jangan menulis soal abstrak kosong (\"Konsep fundamental yang menjadi inti bahasan...\") atau frasa kaku \"sebagaimana diajarkan dalam materi\" / typo \"sahabat karakternya\"; sajikan stimulus cerita/kasus konkret secara alami.\n\
            - KETEPATAN KUNCI JAWABAN TERHADAP INTI PERTANYAAN: Opsi yang ditandai benar (`is_correct: true` / `correct_key`) WAJIB menjawab inti pertanyaan secara spesifik dan tepat sasaran (misal bila soal menanyakan \"aturan kelas yang menghormati perbedaan\", opsi benar HARUS tentang menghargai perbedaan/keragaman teman, BUKAN aturan disiplin umum seperti \"Dilarang bicara saat guru sedang menjelaskan\").\n\
            - WAJIB MENGUJI MATERI NYATA: Setiap butir soal HARUS menyajikan stimulus konkret (kutipan paragraf/kalimat, data, kasus, perhitungan, atau konsep spesifik {subject_name}) yang langsung menguji kompetensi topik.\n\
            - DILARANG MENYALIN METADATA UI: Jangan menulis label teknis seperti `(Bagian 1/4)`, `Cakupan: SAS / PAS`, rentang tanggal periodik, atau `Materi: ... — Sumatif...` di dalam teks soal atau opsi A-D.{elementary_guard}"
        )
    }
}

/// Menyelamatkan objek soal JSON yang utuh apabila respons LLM terpotong di akhir array `"questions"`.
pub fn recover_questions_array_objects(sanitized_json: &str) -> Vec<serde_json::Value> {
    let Some(q_key_pos) = sanitized_json.find("\"questions\"") else {
        return Vec::new();
    };
    let after_key = &sanitized_json[q_key_pos + "\"questions\"".len()..];
    let Some(arr_start_rel) = after_key.find('[') else {
        return Vec::new();
    };
    let slice = &after_key[arr_start_rel + 1..];

    let mut out = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut depth: i32 = 0;
    let mut obj_start: Option<usize> = None;

    for (idx, ch) in slice.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(start) = obj_start.take() {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&slice[start..=idx]) {
                                out.push(val);
                            }
                        }
                    }
                }
            }
            ']' if depth == 0 => break,
            _ => {}
        }
    }
    out
}

fn recover_json_string_field(sanitized_json: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{key}\"");
    let pos = sanitized_json.find(&pattern)?;
    let after_key = &sanitized_json[pos + pattern.len()..];
    let colon_pos = after_key.find(':')?;
    let after_colon = after_key[colon_pos + 1..].trim_start();
    if !after_colon.starts_with('"') {
        return None;
    }
    let rest = &after_colon[1..];
    let mut escaped = false;
    let mut raw = String::new();
    for ch in rest.chars() {
        if escaped {
            match ch {
                'n' => raw.push('\n'),
                't' => raw.push('\t'),
                'r' => raw.push('\r'),
                other => raw.push(other),
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(raw.trim().to_string()).filter(|s| !s.is_empty());
        } else {
            raw.push(ch);
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. INFOGRAPHIC GENERATION DTOs & FUNCTION
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct InfographicBlockDto {
    pub id: String,
    #[serde(rename = "type", alias = "block_type")]
    pub block_type: String, // "TEXT" | "IMAGE"
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct GeneratedInfographicDto {
    pub title: String,
    pub description: String,
    pub blocks: Vec<InfographicBlockDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_warning: Option<String>,
}

// ── Subject-Pedagogical Prompt Intelligence ──
pub fn is_english_subject(subject: &str) -> bool {
    let lower = subject.trim().to_lowercase();
    lower.contains("inggris") || lower.contains("english")
}

/// Normalisasi kata tidak baku, sisa merek lama, token LaTeX mentah, & halusinasi ejaan khas LLM
/// tanpa merusak kontras contoh soal PUEBI.
pub fn normalize_ai_indonesian_typos(raw: &str) -> String {
    const REPLACEMENTS: &[(&str, &str)] = &[
        ("Produkturnya", "Produktivitasnya"),
        ("produkturnya", "produktivitasnya"),
        ("Produktifitasnya", "Produktivitasnya"),
        ("produktifitasnya", "produktivitasnya"),
        ("Produktifitas", "Produktivitas"),
        ("produktifitas", "produktivitas"),
        ("Aktifasi", "Aktivasi"),
        ("aktifasi", "aktivasi"),
        ("Memprodukkan", "Memproduksi"),
        ("memprodukkan", "memproduksi"),
        ("Produkkan", "Produksi"),
        ("produkkan", "produksi"),
        ("Komarasi", "Kolaborasi"),
        ("komarasi", "kolaborasi"),
        ("Mengklafisikasikan", "Mengklasifikasikan"),
        ("mengklafisikasikan", "mengklasifikasikan"),
        ("Efektifitas", "Efektivitas"),
        ("efektifitas", "efektivitas"),
        ("Kwalitas", "Kualitas"),
        ("kwalitas", "kualitas"),
        ("Sistim", "Sistem"),
        ("sistim", "sistem"),
        ("PELaksanaan", "PELAKSANAAN"),
        ("Pelaksanaan Pembelajaran", "Pelaksanaan Pembelajaran"),
        ("PEMBelajaran", "PEMBELAJARAN"),
        ("CAPAian PEMBELAJARAN", "CAPAIAN PEMBELAJARAN"),
        ("CAPAian", "CAPAIAN"),
        ("PENDEKARAN PEMAHAMAN BERMAKNA", "PEMAHAMAN BERMAKNA"),
        ("Pendekaran Pemahaman Bermakna", "Pemahaman Bermakna"),
        ("PENDEKARAN", "PENDEKATAN"),
        ("Pendekaran", "Pendekatan"),
        ("pendekaran", "pendekatan"),
        ("Stimulus Peminat", "Stimulus Pembelajaran"),
        ("stimulus peminat", "stimulus pembelajaran"),
        ("Pemantik (Pertanyaan Memantik)", "Pertanyaan Pemantik"),
        ("rak rakannya", "rak bukunya"),
        ("rak-rakannya", "rak bukunya"),
        ("visual atau verba ", "visual atau verbal "),
        ("visual atau verba.", "visual atau verbal."),
        ("visual atau verba,", "visual atau verbal,"),
        ("Majoritas", "Mayoritas"),
        ("majoritas", "mayoritas"),
        ("batu tangan atau tali keriting", "blok nilai tempat atau kartu bilangan"),
        ("batu tangan", "blok nilai tempat"),
        ("tali keriting", "kartu bilangan"),
        ("Tes/Tes Akhir Modul", "Tes Tertulis Akhir Modul"),
        ("Tes/Tes ", "Tes Tertulis "),
        ("remedial pengayaan", "remedial"),
        ("Remedial pengayaan", "Remedial"),
        ("pinjaman melintang", "teknik meminjam"),
        ("Sumber: Sumber:", "Sumber:"),
        ("Sumber: **Sumber:**", "Sumber:"),
        ("Menyalurkan motivasi", "Menumbuhkan motivasi"),
        ("menyalurkan motivasi", "menumbuhkan motivasi"),
        ("Mengerjakan masalah menyelenggarakan operasi hitung", "Menyelesaikan soal menggunakan operasi hitung"),
        ("mengerjakan masalah menyelenggarakan operasi hitung", "menyelesaikan soal menggunakan operasi hitung"),
        ("masalah kata (story problem)", "soal cerita"),
        ("Masalah kata (story problem)", "Soal cerita"),
        ("plot/plot", "plot/alur"),
        ("Plot/Plot", "Plot/Alur"),
        ("terhadap intrinsik teks", "terhadap unsur intrinsik teks"),
        ("unsur manapun", "unsur mana pun"),
        ("penyanyi cerita", "tokoh cerita"),
        ("Penyanyi cerita", "Tokoh cerita"),
        ("ketataman hati", "kesiapan belajar"),
        ("Ketataman hati", "Kesiapan belajar"),
        ("Ujian Capai", "Ujian Capaian"),
        ("Praktek Terbimbing", "Praktik Terbimbing"),
        ("Praktek ", "Praktik "),
        ("praktek ", "praktik "),
        ("seksama", "saksama"),
        ("Seksama", "Saksama"),
        ("kosa kata", "kosakata"),
        ("Kosa kata", "Kosakata"),
        ("bantu buku gambar", "bantuan buku gambar"),
        ("sahabat karakternya", "sahabat karibnya"),
        ("Sahabat karakternya", "Sahabat karibnya"),
        ("bantuans", "bantuan"),
        ("Bantuans", "Bantuan"),
        ("intrigue", "konflik"),
        ("Intrigue", "Konflik"),
        ("vocab kunci", "kosakata kunci"),
        ("memahami vocab", "memahami kosakata"),
        ("Membuat Collage", "Membuat kolase"),
        ("membuat Collage", "membuat kolase"),
        ("Capaian Pembelajaran CP Tercapai", "Capaian Pembelajaran (CP) Tercapai"),
        ("( selama", "(selama"),
        ("0: belum ", "0: Belum "),
        ("1: belum ", "1: Belum "),
        ("Tata Tertib Analisis Selanjutnya", "Tindak Lanjut Analisis Selanjutnya"),
        ("Akselerasi Edu Al", "Akselerasi Edu AI"),
        ("CAPAI PEMBELAJARAN", "CAPAIAN PEMBELAJARAN"),
        ("Capai Pembelajaran", "Capaian Pembelajaran"),
        ("capai pembelajaran", "capaian pembelajaran"),
        ("ASSESMEN", "ASESMEN"),
        ("Assesmen", "Asesmen"),
        ("assesmen", "asesmen"),
        ("SKELETASI SKEMA PEMBELAJARAN", "KERANGKA SKEMA PEMBELAJARAN"),
        ("Skeletasi Skema Pembelajaran", "Kerangka Skema Pembelajaran"),
        ("Skeletasi", "Kerangka"),
        ("skeletasi", "kerangka"),
        ("Gurunya:", "Guru:"),
        ("gurunya:", "guru:"),
        ("Alat Rumpun Nilai", "Alat Bantu Nilai Tempat"),
        ("alat rumpun nilai", "alat bantu nilai tempat"),
        ("Kartu rumpun nilai", "Kartu nilai tempat"),
        ("kartu rumpun nilai", "kartu nilai tempat"),
        ("Rumpun Nilai", "Nilai Tempat"),
        ("rumpun nilai", "nilai tempat"),
        ("rangkuman nilai", "tabel nilai tempat"),
        ("LMS SchoolOS", "LMS Akselerasi Edu"),
        ("lms schoolos", "LMS Akselerasi Edu"),
        ("SchoolOS (Akselerasi Edu)", "Akselerasi Edu"),
        ("\\ldots", "..."),
        ("\\dots", "..."),
    ];

    let mut out = REPLACEMENTS
        .iter()
        .fold(raw.to_string(), |acc, (bad, good)| acc.replace(bad, good));

    // Pastikan emoji 📚 yang langsung menempel ke `**Sumber:` atau `Sumber:` tetap memiliki spasi pemisah
    if out.contains("📚**") {
        out = out.replace("📚**", "📚 **");
    }
    if out.contains("📚Sumber:") {
        out = out.replace("📚Sumber:", "📚 Sumber:");
    }
    // Hapus duplikasi heading + baris `📚 **Sumber:**` atau `📚 Sumber:` (termasuk `### 📚 Sumber:\n\n📚 **Sumber:** ...`)
    let mut deduped_lines: Vec<String> = Vec::new();
    let raw_lines: Vec<&str> = out.lines().collect();
    let is_standalone_sumber_header = |line: &str| -> bool {
        let stripped = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_start_matches("📚")
            .trim()
            .trim_matches('*')
            .trim();
        stripped.eq_ignore_ascii_case("sumber:") || stripped.eq_ignore_ascii_case("sumber")
    };
    let is_sumber_content_line = |line: &str| -> bool {
        let stripped = line
            .trim()
            .trim_start_matches("📚")
            .trim()
            .trim_matches('*')
            .trim()
            .to_ascii_lowercase();
        stripped.starts_with("sumber:") && stripped.len() > "sumber:".len()
    };
    for (idx, line) in raw_lines.iter().enumerate() {
        if is_standalone_sumber_header(line) {
            let next_non_empty = raw_lines[idx + 1..]
                .iter()
                .find(|l| !l.trim().is_empty())
                .copied();
            if next_non_empty.is_some_and(|n| is_sumber_content_line(n) || is_standalone_sumber_header(n)) {
                continue;
            }
        }
        let cleaned_line = if is_sumber_content_line(line) {
            let trimmed = line.trim();
            // Collapse accidental inline `📚 **Sumber:** Sumber:` or `Sumber: Sumber:`
            trimmed
                .replace("📚 **Sumber:** Sumber:", "📚 **Sumber:**")
                .replace("📚 **Sumber:** **Sumber:**", "📚 **Sumber:**")
                .replace("📚 Sumber: Sumber:", "📚 **Sumber:**")
                .replace("📚 Sumber: 📚 Sumber:", "📚 **Sumber:**")
        } else {
            (*line).to_string()
        };
        deduped_lines.push(cleaned_line);
    }
    out = deduped_lines.join("\n");
    out = out
        .replace("📚 **Sumber:**\n\n📚 **Sumber:**", "📚 **Sumber:**")
        .replace("📚 **Sumber:**\n📚 **Sumber:**", "📚 **Sumber:**")
        .replace("📚 Sumber:\n\n📚 Sumber:", "📚 Sumber:")
        .replace("📚 Sumber:\n📚 Sumber:", "📚 Sumber:");

    // Hapus catatan meta-verifikasi prompt yang bocor di akhir output LLM
    if let Some(meta_idx) = out.find("*Catatan: Semua komponen di atas telah diverifikasi") {
        out = out[..meta_idx].trim_end().to_string();
    } else if let Some(meta_idx) = out.find("Catatan: Semua komponen di atas telah diverifikasi") {
        out = out[..meta_idx].trim_end().to_string();
    }
    out
}

/// Guardrail ketat kaidah PUEBI / EYD Edisi V, Kurikulum Merdeka, & anti-halusinasi logika untuk AI.
pub fn build_indonesian_puebi_and_logic_guardrail(for_assessment: bool) -> &'static str {
    if for_assessment {
        r#"### GUARDRAIL KETAT KAIDAH PUEBI / EYD V, KURIKULUM MERDEKA & ANTI-HALUSINASI LOGIKA:
1. PEMBUKTIAN LOGIKA & KOHERENSI FAKTA SOAL CERITA (WAJIB SEBELUM MENENTUKAN KUNCI):
   - Selesaikan perhitungan matematis, analisis ilmiah, atau penelaahan kaidah PUEBI secara langkah demi langkah dan tuliskan buktinya dengan jelas di pembahasan/"explanation".
   - Cocokkan "correct_key" / "is_correct" / "accepted_answers" agar 100% KONSISTEN dengan hasil pembuktian.
   - KOHERENSI SOAL CERITA: Kata kerja & objek pada kalimat tanya WAJIB 100% sesuai fakta narasi soal. Jika cerita menyebut "memanen 5.200 kg pagi dan 3.150 kg sore" tanpa proses pengemasan, tanyakan "Berapa total kg yang dipanen?" — DILARANG mengarang kata kerja baru yang tidak ada di teks (seperti "yang dipaketkan").
   - DILARANG membuat premis soal yang saling berkontradiksi, angka yang menghasilkan jawaban tidak ada di opsi A-D, atau opsi kembar/sinonim yang sama-sama benar.
   - Untuk PG (MULTIPLE_CHOICE): WAJIB TEPAT 1 opsi benar dan 3 pengecoh (distraktor) masuk akal namun terbukti salah secara faktual/kaidah.
2. KAIDAH BAKU PUEBI / EYD EDISI V & KBBI (DILARANG KERAS MENGARANG ATURAN TATA BAHASA!):
   - Kata depan "di", "ke", "dari" penunjuk tempat/arah/asal WAJIB ditulis terpisah ("di sekolah", "ke pasar", "dari rumah"); awalan/imbuhan pasif "di-" dan "ke-" WAJIB serangkai ("ditulis", "dibaca", "kelima", "kehendak").
   - Partikel "-lah", "-kah", "-tah" ditulis serangkai; partikel "pun" ditulis TERPISAH ("apa pun", "siapa pun", "satu pun"), KECUALI 12 kata penghubung padu ("adapun, andaipun, ataupun, bagaimanapun, biarpun, kalaupun, kendatipun, maupun, meskipun, sekalipun [bermakna walaupun], sungguhpun, walaupun").
   - Gabungan kata hanya mendapat awalan ATAU akhiran saja ditulis TERPISAH ("bertanggung jawab", "bertepuk tangan", "garis bawahi", "sebar luaskan"); ditulis SERANGKAI hanya jika mendapat awalan DAN akhiran sekaligus ("dipertanggungjawabkan", "menggarisbawahi", "menyebarluaskan").
   - Peluluhan K-T-S-P ("meN-" + kata dasar k/t/s/p + vokal) WAJIB luluh ("memengaruhi", "memesona", "menafsirkan", "mengonsumsi", "menerjemahkan", "menyukseskan"), KECUALI gugus konsonan ("mengkritik", "memproduksi", "memproses").
   - Huruf kapital dipakai untuk nama diri/geografi/bulan/hari/jabatan diikuti nama/sapaan ("Bapak, Ibu, Saudara, Anda"); nama jenis seperti "gula jawa", "pisang ambon", "kacang bogor" tetap huruf kecil.
   - Tanda baca: koma wajib sebelum konjungsi pertentangan intrakalimat ("melainkan", "sedangkan", "tetapi"), di belakang penghubung antarkalimat ("Oleh karena itu,", "Namun,"), serta sebelum "dan/atau" pada rincian >= 3 unsur; DILARANG koma sebelum "bahwa/agar/supaya/karena" jika anak kalimat setelah induk; DILARANG titik dua (":") tepat setelah kata kerja transitif/kopula ("adalah:", "meliputi:") di kalimat formal.
   - Kosakata baku KBBI: gunakan "aktivasi", "aktivitas", "analisis", "apotek", "asesmen", "atlet", "capaian pembelajaran", "diagnosis", "efektivitas", "hakikat", "hipotesis", "izin", "jadwal", "karier", "kerangka", "kualitas", "konkret", "kreativitas", "mayoritas", "metode", "nasihat", "nilai tempat", "objek", "pendekatan", "praktik", "produksi", "produktivitas", "risiko", "sekadar", "sistem", "soal cerita", "subjek", "teknik", "verbal", "mengubah", "memengaruhi", "menumbuhkan motivasi".
   - DILARANG mengarang istilah/typo AI atau terjemahan kaku seperti "PELaksanaan", "CAPAian", "PENDEKARAN PEMAHAMAN BERMAKNA", "Stimulus Peminat", "Pemantik (Pertanyaan Memantik)", "rak rakannya", "visual atau verba", "Majoritas", "batu tangan atau tali keriting", "Tes/Tes Akhir Modul", "remedial pengayaan", "pinjaman melintang", "aktifasi", "Menyalurkan motivasi", "masalah kata (story problem)", "Mengerjakan masalah menyelenggarakan...", "Tata Tertib Analisis Selanjutnya", "Capai Pembelajaran", "CP Capai", "Assesmen", "Skeletasi", "Gurunya:", "rumpun nilai", "rangkuman nilai", atau "produkkan".
   - Khusus soal tata bahasa/PUEBI: JANGAN pernah membuat soal ambigu dengan 2 jawaban benar atau mengklaim kaidah PUEBI palsu!
3. KONSISTENSI KURIKULUM MERDEKA, IDENTITAS SISTEM, BATAS KKTP & FORMAT PDF BERSIH:
   - KONSISTENSI ALOKASI WAKTU, PENOMORAN, ATP, MAPEL & CERITA RPP/MODUL AJAR: Jika menyusun RPP/Modul Ajar: (1) VALIDASI MAPEL & SUMBER: pastikan Mata Pelajaran di Identitas Modul, Kode Modul (`MOD-MTK` vs `MOD-BIN`), Topik/Materi, dan Buku SIBI/referensi 100% cocok mapel, sub-topik, & jenjang/fasenya — JANGAN mencampur mapel `Matematika` dengan topik `Teks Fiksi`, JANGAN mengutip buku PAUD/TK (`Dasar-Dasar Literasi, Matematika, Sains...`), buku SMP/SMA, atau materi sub-topik lain (seperti `Perkalian dan Pembagian Pecahan` pada modul `Penjumlahan dan Pengurangan`), dan DILARANG merasionalisasi sumber yang salah; (2) DURASI PRESISI & PENOMORAN: cantumkan Alokasi Waktu Total (`70 menit (2 x 35 menit)`) cukup SEKALI di Identitas Modul, pastikan rincian sub-menit pada SEMUA tahap (Pendahuluan, Inti, Penutup) dijumlahkan tepat sama dengan durasi tahap & total sesi, setiap sub-bagian memulai penomoran dari `1.`, serta gunakan judul baku (`CAPAIAN PEMBELAJARAN (CP)`, `PEMAHAMAN BERMAKNA`, `Stimulus Pembelajaran`, `Pertanyaan Pemantik`, `Teknik: Tes Tertulis Akhir Modul`); (3) bagian **Alur Tujuan Pembelajaran (ATP)** WAJIB berisi urutan bertahap tujuan belajar siswa (`1. Mengidentifikasi... -> 2. Menganalisis... -> 3. Menyajikan...`), BUKAN langkah administratif guru menyusun RPP; (4) DATA SISWA AT-RISK AKURAT: hanya kutip jumlah siswa unik At-Risk yang sesuai rombel target modul ini (DILARANG mengutip total alert mentah atau angka agregat lintas rombel seolah berada di satu rombel, dan DILARANG menulis himpunan bagian melebihi totalnya); (5) RUBRIK & KKTP KONSISTEN: jika rubrik berjudul `Skor 0–4`, WAJIB sertakan 5 baris lengkap (`4, 3, 2, 1, 0`) atau gunakan `Skor 1–4` bila 4 baris (`4, 3, 2, 1`), awali setiap deskripsi rubrik dengan huruf kapital, dan pada tindak lanjut KKTP `< 70` tulis **remedial / pendampingan khusus** (DILARANG menulis kontradiksi `"remedial pengayaan"` — pengayaan hanya untuk peserta didik tuntas `≥ 70`); (6) CONTOH SOAL NYATA, REALISTIS & BERVARIASI: DILARANG menulis placeholder (`[Teks Cerita Singkat]`, `A. B. C. D.`), variasikan kunci jawaban antar soal (jangan semua `A`), dan jika soal memakai konteks uang WAJIB pakai satuan `Rp` dengan nominal wajar Indonesia (mis. `Rp50.000` dan `Rp23.500`, BUKAN `"500 uang saku"` atau `"harga buku 235"`). Tulis sitasi `📚 **Sumber:** ...` CUKUP SATU BARIS di akhir dokumen (JANGAN buat heading terpisah `### 📚 Sumber:` di atasnya sehingga terjadi `Sumber: Sumber:`), dan DILARANG menulis catatan meta-verifikasi sistem di akhir jawaban.
   - KOHERENSI SKALA BILANGAN, DIFERENSIASI & TEKNIK HITUNG MATEMATIKA: (1) Sesuaikan cakupan bilangan dengan Fase Kurikulum Merdeka BSKAP No. 032/H/KR/2024: Fase A (Kelas I–II) bilangan cacah sampai 100; Fase B (Kelas III–IV / Paket A Kelas IV) **bilangan cacah sampai 10.000** (BUKAN "bilangan bulat hingga ratusan ribu"); Fase C (Kelas V–VI) bilangan cacah sampai 1.000.000. (2) TANGGA DIFERENSIASI HARUS MONOTON NAIK (`Remedial < Standar ≤ Pengayaan`): contoh untuk Paket A Kelas IV, Remedial memakai bilangan cacah 2–3 angka sederhana tanpa menyimpan/meminjam (mis. `24 + 15` atau `125 + 114`, BUKAN mundur drastis ke satu digit `3 + 4`) dengan alat peraga konkret lazim (*blok nilai tempat / balok Dienes, kartu bilangan, lidi, atau garis bilangan* — BUKAN *"batu tangan"* atau *"tali keriting"*); Standar sampai `10.000`; Pengayaan soal cerita 2–3 langkah pada rentang ribuan hingga `10.000` (DILARANG rentang pengayaan lebih kecil dari standar seperti `500 + 200 - 100` ketika standar `10.000`!). (3) VERIFIKASI TEKNIK MENYIMPAN/MEMINJAM PER NILAI TEMPAT: Sebelum menulis alasan/pembahasan operasi hitung, cek SETIAP nilai tempat (satuan, puluhan, ratusan, ribuan) dari kanan ke kiri! Untuk pengurangan `a - b`, HANYA boleh disebut "tanpa meminjam" jika SEMUA digit atas >= digit bawah pada seluruh nilai tempat (mis. `587 - 235`). Jika ada satu saja digit atas < digit bawah (seperti `500 - 235` di mana satuan `0 < 5` dan puluhan `0 < 3`), WAJIB jelaskan **teknik meminjam / penukaran nilai tempat** secara tepat (`500 = 4 ratusan + 9 puluhan + 10 satuan`, lalu `10 - 5 = 5`, `9 - 3 = 6`, `4 - 2 = 2` → `265`) — DILARANG KERAS mengklaim "tidak memerlukan pinjaman"! (4) DILARANG membungkus ekspresi aritmetika biasa (`500 + 200 - 100`, `24 + 15`) atau frasa biasa (`Diketahui ... Dicari ...`) dengan backtick Markdown agar operator tidak terputus di PDF.
   - DILARANG mencampur istilah Kurikulum 2013 (K-13): JANGAN menulis "Kompetensi Dasar (KD)", "KD Inti", "KD-4", "KI/KD", atau "KKM (Kriteria Ketuntasan Minimal)" di dalam dokumen Kurikulum Merdeka. Gunakan secara konsisten: "Capaian Pembelajaran (CP)", "Tujuan Pembelajaran (TP)", "Alur Tujuan Pembelajaran (ATP)", dan "KKTP (Kriteria Ketercapaian Tujuan Pembelajaran)".
   - IDENTITAS SISTEM RESMI: Seluruh dokumen & sumber belajar platform ini merujuk ke "LMS Akselerasi Edu" dan asistennya "Akselerasi Edu AI" (huruf I kapital, BUKAN `Al`). DILARANG KERAS menulis nama lama "SchoolOS" atau "LMS SchoolOS".
   - BATAS NILAI KETUNTASAN TANPA CELAH (CLOSED INTERVAL): Jika menetapkan ambang ketuntasan (misal 70 atau 75), WAJIB pakai tanda pertidaksamaan tegas tanpa celah: "Skor ≥ 70 (70 ke atas): CP Tercapai / Tuntas KKTP" dan "Skor < 70 (di bawah 70): Perlu Intervensi / EWS Remedial". JANGAN menulis "di atas 70" dan "di bawah 70" secara ambigu!
   - FORMAT MARKDOWN & PDF BERSIH: Jaga kapitalisasi judul tetap konsisten ("RENCANA PELAKSANAAN PEMBELAJARAN (RPP)", jangan ada huruf campur seperti `PELaksanaan`). DILARANG menulis tag HTML mentah seperti `<br>` atau `<br/>` di dalam sel tabel Markdown maupun paragraf (tuliskan butir dalam satu sel dengan penomoran ringkas `1) ...; 2) ...`). DILARANG menulis sintaks LaTeX mentah seperti `\dots`, `\ldots`, atau pembungkus `$...$` / `$$...$$` untuk aritmetika biasa—gunakan simbol Unicode bersih dan utuh (`...`, `< , > , =`, `≥`, `≤`, `×`, `÷`, contoh: `4.899 ... 4.989` dan `2.345 + 4.567 = ...`, serta tulis rangkaian simbol perbandingan `<, >, atau =` secara utuh tanpa terputus). Selalu beri 1 spasi sesudah emoji (`📚 **Sumber:** ...`). JANGAN menutup dokumen resmi RPP/Modul Ajar dengan kalimat ajakan obrolan yang memicu halaman tambahan kosong seperti `"Tata Tertib Analisis Selanjutnya: ... hubungi saya untuk generate laporan terstruktur"`."#
    } else {
        r#"### GUARDRAIL KAIDAH PUEBI / EYD EDISI V, KURIKULUM MERDEKA & FORMAT BERSIH:
- Patuhi 100% pedoman EYD Edisi V & KBBI (jangan mengarang aturan tata bahasa): bedakan kata depan "di/ke/dari" (terpisah) vs imbuhan "di-/ke-" (serangkai); pisahkan partikel "pun" kecuali 12 kata hubung padu; terapkan peluluhan K-T-S-P ("memengaruhi", "memesona", "menerjemahkan", "mengonsumsi"); gunakan kosakata baku ("aktivasi", "aktivitas", "analisis", "asesmen", "efektivitas", "produktivitas", "produksi", "praktik", "risiko", "sistem", "soal cerita", "kualitas", "teknik", "objek", "metode", "izin", "nasihat", "jadwal", "sekadar", "mengubah", "menumbuhkan motivasi").
- Jangan menulis typo/istilah palsu atau terjemahan mentah seperti "PELaksanaan", "CAPAian", "PENDEKARAN PEMAHAMAN BERMAKNA", "Stimulus Peminat", "rak rakannya", "visual atau verba", "Majoritas", "batu tangan atau tali keriting", "Tes/Tes Akhir Modul", "remedial pengayaan", "pinjaman melintang", "aktifasi", "Menyalurkan motivasi", "masalah kata (story problem)", "Tata Tertib Analisis Selanjutnya", "produkkan", "komarasi", "efektifitas", "produktifitas", "mengklafisikasikan", "Capai Pembelajaran", "Assesmen", "Skeletasi", "Gurunya:", "rumpun nilai", atau "rangkuman nilai".
- Untuk Modul Ajar / RPP: pastikan Mapel Identitas, sub-topik & Sumber SIBI cocok 100% dengan topik & jenjangnya (jangan kutip buku PAUD/SMP/SMA atau materi Pecahan untuk modul Penjumlahan/Pengurangan); ATP harus berisi urutan tujuan belajar siswa; pastikan tangga skala bilangan diferensiasi monoton naik sesuai fase (`Remedial < Standar ≤ Pengayaan`), cek teknik menyimpan/meminjam per nilai tempat (contoh `500 - 235` wajib memakai teknik meminjam!), gunakan nominal Rupiah wajar jika memakai uang, tulis rubrik `Skor 0–4` lengkap 5 baris (atau `Skor 1–4` untuk 4 baris), serta cantumkan sitasi `📚 **Sumber:**` cukup satu baris tanpa heading ganda.
- Gunakan istilah Kurikulum Merdeka (CP, TP, ATP, KKTP; JANGAN campur KD atau KKM), merek resmi "LMS Akselerasi Edu" dan "Akselerasi Edu AI" (bukan "SchoolOS" atau "Akselerasi Edu Al"), batas nilai tegas (`≥` vs `<`), serta simbol matematika Unicode bersih tanpa tag HTML `<br>` atau kode LaTeX mentah (`\dots`, `$...$`)."#
    }
}

/// Guardrail penilaian ringkas & fokus mapel agar soal non-Bahasa Indonesia tidak ter-hijack
/// menjadi soal kaidah PUEBI/EYD V atau kata sapaan, sementara Bahasa Indonesia tetap mematuhi EYD V resmi.
pub fn build_assessment_logic_guardrail(subject_name: &str) -> String {
    let lower = subject_name.trim().to_ascii_lowercase();
    let is_bahasa_indonesia = lower.contains("indonesia")
        || lower.contains("literasi")
        || lower.contains("sastra");

    if is_bahasa_indonesia {
        r#"### GUARDRAIL KETAT ASESMEN BAHASA INDONESIA (EYD EDISI V / PUEBI & KBBI):
1. PEMBUKTIAN LOGIKA & KETUNGGALAN KUNCI:
   - Analisis kaidah/teks langkah demi langkah di "explanation" SEBELUM menetapkan kunci jawaban, dan pastikan kunci 100% konsisten dengan "explanation".
   - Untuk PG (MULTIPLE_CHOICE): WAJIB 4 opsi unik, TEPAT 1 opsi benar secara mutlak, dan 3 pengecoh salah secara tegas (tanpa opsi kembar/ambigu).
2. KAIDAH BAKU PUEBI / EYD EDISI V & KBBI (DILARANG MENGARANG ATURAN PALSU!):
   - Kata depan "di/ke/dari" penunjuk tempat/arah ditulis terpisah ("di sekolah", "ke pasar"); awalan "di-/ke-" ditulis serangkai ("ditulis", "kelima").
   - Partikel "pun" ditulis terpisah ("apa pun", "siapa pun") KECUALI 12 kata hubung padu ("adapun, andaipun, ataupun, bagaimanapun, biarpun, kalaupun, kendatipun, maupun, meskipun, sekalipun, sungguhpun, walaupun").
   - Peluluhan K-T-S-P wajib luluh ("memengaruhi", "memesona", "mengonsumsi", "menerjemahkan") kecuali gugus konsonan ("mengkritik", "memproduksi").
   - Huruf kapital dipakai pada nama diri, geografi, bulan/hari, serta kata sapaan yang didahului tanda koma ("Selamat datang, Saudara", "Terima kasih, Ibu").
   - Gunakan kosakata baku KBBI ("aktivitas", "analisis", "efektivitas", "praktik", "risiko", "sistem", "teknik", "izin", "nasihat", "sekadar", "mengubah", "memengaruhi")."#.to_string()
    } else {
        format!(
            r#"### GUARDRAIL KETAT LOGIKA, KETUNGGALAN KUNCI & ISOLASI SUBSTANSI MAPEL ({subject_name}):
1. PEMBUKTIAN LOGIKA & KOHERENSI FAKTA (WAJIB SEBELUM MENENTUKAN KUNCI):
   - Selesaikan perhitungan matematis atau analisis konsep {subject_name} secara runtut di "explanation" SEBELUM menentukan kunci jawaban, lalu pastikan "correct_key" / "is_correct" / "accepted_answers" 100% KONSISTEN dengan "explanation".
   - Pastikan opsi yang ditandai benar menjawab PERTANYAAN SPESIFIK pada kalimat soal (bukan pernyataan umum yang tidak nyambung dengan pertanyaan).
   - Untuk PG (MULTIPLE_CHOICE): WAJIB 4 opsi unik dengan TEPAT 1 jawaban benar dan 3 pengecoh yang masuk akal tetapi pasti salah secara faktual/konseptual.
   - KOHERENSI SOAL CERITA: Kata kerja & objek pada kalimat tanya wajib sesuai fakta cerita (jangan mengarang kejadian yang tidak ada di narasi).
2. LARANGAN KERAS HIJACK EJAAN/EYD DI LUAR MAPEL BAHASA INDONESIA:
   - Gunakan bahasa Indonesia yang jelas, baku, dan alami dalam penulisan soal, TETAPI DILARANG KERAS membuat pertanyaan yang menanyakan kaidah ejaan, PUEBI, EYD V, kata baku, tanda baca, atau kata sapaan ("Selamat datang pak/ibu/saudara") pada mata pelajaran {subject_name}!
   - 100% butir soal WAJIB menguji materi substansi keilmuan {subject_name} yang nyata.
   - DILARANG menuliskan label administratif jenjang seperti "Paket A", "Paket A kelas IV", atau "Guru kelas IV Paket A" di dalam kalimat soal.
   - Jika terdapat nominal uang, WAJIB gunakan Rupiah ("Rp "), DILARANG simbol "$"."#
        )
    }
}

pub fn build_subject_pedagogical_instructions(subject: &str, grade: &str) -> String {
    if is_english_subject(subject) {
        return format!(
            r#"### MANDATORY SUBJECT RULE (ENGLISH LANGUAGE / {subject}):
- EVERY part of the generated output — title, description, instructions, rubric, headings, summaries, reading passages, dialogues, questions, interactive game items, options (A, B, C, D), and explanations — MUST BE WRITTEN 100% IN NATURAL ENGLISH.
- STRICTLY FORBIDDEN to use Indonesian words anywhere in student-facing content, headings, titles, descriptions, questions, or options.
- STRICT SUBJECT ISOLATION: 100% of items must strictly test English language competence (Reading Comprehension, Grammar in Context, Vocabulary, Functional Expressions, or text genres such as Narrative, Descriptive, Recount, Report, Procedure) calibrated to {grade}. NEVER drift into Mathematics, Science, History, or Indonesian Civics.
- STEM-TO-KEY CONSISTENCY: Before marking `is_correct: true`, verify that the marked choice directly answers the EXACT question in the stem and prove it clearly in `explanation`."#
        );
    }

    let lower_subject = subject.trim().to_lowercase();
    let tokens: Vec<&str> = lower_subject
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has_tok = |needle: &str| tokens.iter().any(|t| *t == needle);

    let specific_rule = if has_tok("ipas") || lower_subject.contains("alam dan sosial") {
        format!(
            r#"### ATURAN WAJIB MAPEL (IPAS — ILMU PENGETAHUAN ALAM DAN SOSIAL TERPADU):
- Fokus pada keterpaduan sains alam dasar (tumbuhan, hewan, energi, wujud zat, siklus air, gaya, tata surya, ekosistem) DAN kajian sosial lingkungan (peta, bentang alam, keragaman budaya, kegiatan ekonomi dasar, interaksi sosial) sesuai jenjang {grade}.
- Gunakan konteks pengamatan konkret sehari-hari yang mudah dipahami siswa {grade}; JANGAN memakai rumus Fisika/Kimia tingkat SMA atau soal sastra Bahasa Indonesia."#
        )
    } else if lower_subject.contains("matematika")
        || has_tok("mtk")
        || has_tok("math")
        || lower_subject.contains("aljabar")
        || lower_subject.contains("geometri")
        || lower_subject.contains("kalkulus")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (MATEMATIKA / MATHEMATICS):
- Matematika adalah ilmu eksak terapan, BUKAN esai naratif umum atau soal sastra/PPKn.
- Materi & soal WAJIB menyertakan angka konkret, operasi hitung, rumus, persamaan/pertidaksamaan, bangun datar/ruang, statistik, atau soal cerita numerik (word problems) yang terkalibrasi ketat sesuai jenjang {grade}.
- Untuk jenjang SD / Paket A: JANGAN menyisipkan aljabar variabel tingkat SMP/SMA, trigonometri, logaritma, atau kalkulus.
- Opsi jawaban A, B, C, D harus berupa nilai kuantitatif/ekspresi matematis yang presisi dan unik (tidak boleh ada 2 opsi bernilai sama). Hitung dulu langkah demi langkah di `explanation` sebelum menentukan kunci jawaban!"#
        )
    } else if lower_subject.contains("cirebon")
        || lower_subject.contains("daerah")
        || lower_subject.contains("jawa")
        || lower_subject.contains("sunda")
        || lower_subject.contains("muatan lokal")
        || has_tok("mulok")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (BAHASA DAERAH / MUATAN LOKAL — {subject}):
- Gunakan kosakata dan ragam bahasa daerah yang tepat ({subject}) serta nilai kearifan lokal (tradisi, seni, aksara/paribasan, tatakrama/unggah-ungguh basa).
- Lengkapi konteks arti kata agar siswa {grade} dapat memahami dengan optimal; JANGAN berubah menjadi soal PPKn atau Bahasa Indonesia umum."#
        )
    } else if lower_subject.contains("fisika") {
        format!(
            r#"### ATURAN WAJIB MAPEL (FISIKA):
- Fokus murni pada konsep fisika (kinematika, dinamika/Hukum Newton, usaha-energi, fluida, termodinamika, gelombang-optik, listrik-magnet, fisika modern) dengan besaran, satuan SI, dan perhitungan matematis akurat sesuai jenjang {grade}.
- Verifikasi perhitungan rumus dan satuan di `explanation` sebelum menentukan kunci jawaban."#
        )
    } else if lower_subject.contains("kimia") {
        format!(
            r#"### ATURAN WAJIB MAPEL (KIMIA):
- Fokus murni pada konsep kimia (struktur atom, sistem periodik, ikatan kimia, stoikiometri, reaksi kimia, larutan/asam-basa, termokimia, kesetimbangan, kimia organik) dengan notasi rumus kimia yang akurat sesuai jenjang {grade}."#
        )
    } else if lower_subject.contains("biologi") {
        format!(
            r#"### ATURAN WAJIB MAPEL (BIOLOGI):
- Fokus murni pada ilmu hayati (sel, jaringan, sistem organ, klasifikasi makhluk hidup, genetika, evolusi, bioteknologi, ekosistem) dengan istilah biologis baku sesuai jenjang {grade}."#
        )
    } else if has_tok("ipa")
        || lower_subject.contains("ilmu pengetahuan alam")
        || has_tok("sains")
        || has_tok("science")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (IPA / ILMU PENGETAHUAN ALAM):
- Gunakan prinsip ilmiah yang akurat: fenomena alam nyata, proses biologis, konsep fisika/zat, serta metode ilmiah sesuai jenjang {grade}.
- Jelaskan konsep sebab-akibat (kausalitas) dan aplikasi nyata dalam kehidupan sehari-hari siswa {grade}; JANGAN campur dengan soal IPS/Sejarah atau sastra."#
        )
    } else if lower_subject.contains("indonesia") {
        format!(
            r#"### ATURAN WAJIB MAPEL (BAHASA INDONESIA — PATUH KETAT EYD V / PUEBI & KBBI):
- Fokus murni pada keterampilan literasi berbahasa: pemahaman teks bacaan (fiksi/nonfiksi), kaidah kebahasaan (EYD Edisi V / PUEBI & KBBI VI), struktur jenis teks, ide pokok, kalimat efektif, majas, dan kosakata baku sesuai jenjang {grade}.
- DILARANG KERAS mengarang aturan tata bahasa PUEBI/EYD palsu! Pastikan kaidah kata depan vs awalan ("di sekolah" vs "ditulis"), partikel ("apa pun" vs "walaupun"), peluluhan K-T-S-P ("memengaruhi", "memesona"), tanda baca koma/titik dua/petik, serta huruf kapital/miring sesuai EYD V resmi.
- Untuk soal PUEBI/ejaan/kata baku, HANYA boleh ada 1 opsi yang benar secara mutlak, dan bagian "explanation" wajib mengutip kaidah EYD V/KBBI yang akurat.
- DILARANG mencampur soal perhitungan Matematika atau hafalan IPA/PPKn ke dalam mapel Bahasa Indonesia."#
        )
    } else if has_tok("ppkn")
        || has_tok("pkn")
        || lower_subject.contains("pancasila")
        || lower_subject.contains("kewarganegaraan")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (PENDIDIKAN PANCASILA / PPKN):
- Fokus murni pada pengamalan sila-sila Pancasila, UUD NRI 1945, Bhinneka Tunggal Ika, NKRI, hak dan kewajiban warga negara, norma sosial/hukum, musyawarah, dan toleransi sesuai jenjang {grade}.
- KUALITAS SOAL KASUS SIKAP: Jika soal menanyakan aturan/sikap terkait nilai tertentu (misal "menghormati perbedaan"), maka opsi yang ditandai benar WAJIB secara eksplisit mencerminkan nilai tersebut (misal menghargai pendapat/latar belakang teman yang berbeda), BUKAN aturan tata tertib umum yang tidak relevan dengan inti pertanyaan!"#
        )
    } else if lower_subject.contains("agama")
        || has_tok("pai")
        || has_tok("pabp")
        || lower_subject.contains("akhlak")
        || lower_subject.contains("budi pekerti")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (PENDIDIKAN AGAMA & BUDI PEKERTI):
- Fokus murni pada nilai keimanan, ibadah praktis, sejarah nabi/agama, akhlak mulia, serta penerapan keteladanan dalam kehidupan sehari-hari siswa {grade}. Pastikan akurasi istilah keagamaan dan dalil/kisah yang dikutip."#
        )
    } else if lower_subject.contains("sejarah") {
        format!(
            r#"### ATURAN WAJIB MAPEL (SEJARAH):
- Fokus murni pada kronologi peristiwa sejarah, tokoh, lokasi, penyebab-dampak, sumber sejarah, dan dinamika peradaban/perjuangan bangsa sesuai jenjang {grade}. Pastikan akurasi tahun dan fakta historis."#
        )
    } else if lower_subject.contains("geografi") {
        format!(
            r#"### ATURAN WAJIB MAPEL (GEOGRAFI):
- Fokus murni pada konsep ruang, peta/penginderaan jauh/SIG, litosfer-atmosfer-hidrosfer-biosfer, dinamika kependudukan, wilayah, dan mitigasi bencana sesuai jenjang {grade}."#
        )
    } else if lower_subject.contains("ekonomi") {
        format!(
            r#"### ATURAN WAJIB MAPEL (EKONOMI):
- Fokus murni pada konsep kelangkaan, permintaan-penawaran, pasar, lembaga keuangan, akuntansi dasar, APBN/APBD, perdagangan internasional, dan perhitungan ekonomi konkret (wajib gunakan Rupiah "Rp ") sesuai jenjang {grade}."#
        )
    } else if lower_subject.contains("sosiologi") {
        format!(
            r#"### ATURAN WAJIB MAPEL (SOSIOLOGI):
- Fokus murni pada interaksi sosial, nilai dan norma sosial, sosialisasi, kelompok sosial, stratifikasi/mobilitas sosial, konflik-integrasi, dan perubahan sosial sesuai jenjang {grade}."#
        )
    } else if has_tok("ips") || lower_subject.contains("ilmu pengetahuan sosial") {
        format!(
            r#"### ATURAN WAJIB MAPEL (IPS / ILMU PENGETAHUAN SOSIAL):
- Fokus murni pada keterkaitan ruang geografis, sejarah masyarakat, interaksi sosial, dan kegiatan ekonomi (produksi, distribusi, konsumsi) yang relevan bagi siswa {grade}."#
        )
    } else if has_tok("pjok")
        || has_tok("penjas")
        || lower_subject.contains("jasmani")
        || lower_subject.contains("olahraga")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (PJOK / PENDIDIKAN JASMANI, OLAHRAGA, DAN KESEHATAN):
- Fokus murni pada gerak dasar (lokomotor, nonlokomotor, manipulatif), teknik & peraturan cabang olahraga, kebugaran jasmani, pola hidup sehat, dan keselamatan/P3K sesuai jenjang {grade}."#
        )
    } else if lower_subject.contains("seni")
        || has_tok("sbdp")
        || has_tok("sbk")
        || lower_subject.contains("prakarya")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (SENI BUDAYA / SBDP / PRAKARYA):
- Fokus murni pada unsur seni rupa, musik, tari, teater, apresiasi karya seni Nusantara, serta teknik berkarya/kerajinan tangan sesuai jenjang {grade}."#
        )
    } else if lower_subject.contains("informatika")
        || has_tok("tik")
        || lower_subject.contains("komputer")
    {
        format!(
            r#"### ATURAN WAJIB MAPEL (INFORMATIKA / TIK):
- Fokus murni pada berpikir komputasional (dekomposisi, pola, abstraksi, algoritma), sistem komputer, jaringan internet, pengolahan data, serta literasi & etika keamanan digital sesuai jenjang {grade}."#
        )
    } else {
        format!(
            r#"### ATURAN MAPEL ({subject}):
- Sesuaikan materi, kedalaman konsep, dan bahasa pengantar secara ketat dengan karakteristik mata pelajaran {subject} pada jenjang {grade}."#
        )
    };

    format!(
        "{specific_rule}\n\n### ISOLASI MATA PELAJARAN KETAT & KONSISTENSI KUNCI JAWABAN:\n- 100% butir soal, stimulus, opsi jawaban, dan pembahasan WAJIB berada murni di dalam disiplin ilmu {subject} pada jenjang {grade}. DILARANG KERAS mencampur materi atau pertanyaan dari mata pelajaran lain.\n- KONSISTENSI STEM ↔ KUNCI JAWABAN: Pastikan opsi yang ditandai `is_correct: true` benar-benar menjawab PERTANYAAN SPESIFIK pada kalimat soal (bukan pernyataan umum yang tidak nyambung dengan pertanyaan!), buktikan alasannya di `explanation`, dan pastikan tidak ada dua opsi yang sama-sama benar.\n- DILARANG menuliskan kode jenjang/program (seperti \"Paket A kelas IV\", \"Paket B\", \"Setara SD\") di dalam badan kalimat soal.\n\n### ATURAN WAJIB MATA UANG INDONESIA (RUPIAH):\n- DALAM SEMUA SOAL (MATEMATIKA, EKONOMI, IPS, MAUPUN SOAL CERITA LAINNYA), JIKA TERDAPAT NOMINAL UANG, BIAYA, HARGA, ATAU ANGGARAN, WAJIB MENGGUNAKAN RUPIAH INDONESIA (\"Rp \" atau \"Rupiah\").\n- DILARANG KERAS MENGGUNAKAN SIMBOL ATAU MATA UANG DOLLAR ($) UNTUK NOMINAL UANG!\n- Gunakan nominal Rupiah yang realistis dan wajar di Indonesia (misal: \"Rp 10.000\", \"Rp 50.000\", \"Rp 100.000\", \"Rp 150.000\", \"Rp 1.000.000\").\n- Simbol tanda dollar ($) HANYA diizinkan untuk formula matematika LaTeX (misal: $x^2 + y = 10$). Untuk nominal uang, WAJIB tuliskan \"Rp \" bukan \"$\"."
    )
}

// ── Educational Visual Engine (Powered by Cloudflare FLUX AI, zero random web/Wikipedia images) ──
pub fn get_safe_curated_educational_image(_subject: &str, _query: &str) -> String {
    String::new()
}

pub async fn search_real_educational_image(_query: &str, _subject_name: &str) -> String {
    String::new()
}

#[derive(Deserialize)]
struct RawInfographicCard {
    step_number: u32,
    headline: String,
    summary: String,
    image_prompt: Option<String>,
    image_search_keyword: Option<String>,
    image_suggestion: Option<String>,
}

#[derive(Deserialize)]
struct RawInfographicResponse {
    title: String,
    description: String,
    cards: Vec<RawInfographicCard>,
}

async fn generate_infographic_images_batch(
    pool: &sqlx::PgPool,
    topic: &str,
    subject_name: &str,
    grade_level: &str,
    card_prompts: &[String],
) -> (Option<String>, Vec<Option<String>>, Option<String>) {
    use crate::infrastructure::cloudflare_ai::{generate_card_image, generate_hero_image};

    let hero_prompt = format!(
        "A rich wordless 3D Pixar-style visual scene depicting the core concept of {topic} in {subject_name} through expressive characters, symbolic objects, and vibrant scenery; pure clean illustration with no text, no typography, no words, no letters, and no banners"
    );

    let (hero_url, cf_cfg) = match generate_hero_image(pool, &hero_prompt, subject_name, grade_level).await {
        Ok((url, cfg)) => (Some(url), cfg),
        Err(warn_msg) => {
            return (None, vec![None; card_prompts.len()], Some(warn_msg));
        }
    };

    let fut_c0 = async {
        match card_prompts.first() {
            Some(p) => generate_card_image(pool, &cf_cfg, p, subject_name, grade_level).await,
            None => None,
        }
    };
    let fut_c1 = async {
        match card_prompts.get(1) {
            Some(p) => generate_card_image(pool, &cf_cfg, p, subject_name, grade_level).await,
            None => None,
        }
    };

    let (c0, c1) = tokio::join!(fut_c0, fut_c1);

    let fut_c2 = async {
        match card_prompts.get(2) {
            Some(p) => generate_card_image(pool, &cf_cfg, p, subject_name, grade_level).await,
            None => None,
        }
    };
    let fut_c3 = async {
        match card_prompts.get(3) {
            Some(p) => generate_card_image(pool, &cf_cfg, p, subject_name, grade_level).await,
            None => None,
        }
    };

    let (c2, c3) = tokio::join!(fut_c2, fut_c3);
    (hero_url, vec![c0, c1, c2, c3], None)
}

pub async fn generate_infographic(
    pool: &sqlx::PgPool,
    topic: &str,
    grade_level: &str,
    subject_name: &str,
    include_images: bool,
) -> Result<GeneratedInfographicDto, ApplicationError> {
    let is_english = is_english_subject(subject_name);
    let subject_guideline = build_subject_pedagogical_instructions(subject_name, grade_level);
    let prompt = if is_english {
        format!(
            r#"You are an educational visual media designer creating an INTERACTIVE INFOGRAPHIC module for {grade_level} students studying "{subject_name}" on the topic: "{topic}".

{subject_guideline}

Output MUST be strictly valid JSON using this exact schema (with EVERY value — title, description, headline, and summary — written 100% in natural English, NO Indonesian words):
{{
  "title": "Engaging Infographic Title on {topic}",
  "description": "Concise 1-2 sentence overview of this English visual learning module.",
  "cards": [
    {{
      "step_number": 1,
      "headline": "Introduction & Core Vocabulary",
      "summary": "Clear 2-3 sentence student-friendly explanation in natural English with relevant examples.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO posters, NO signs, NO captions, pure clean illustration)"
    }},
    {{
      "step_number": 2,
      "headline": "Key Concepts & Expressions",
      "summary": "Clear 2-3 sentence student-friendly explanation in natural English showing sentence patterns or grammar in context.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO labels, pure clean illustration)"
    }},
    {{
      "step_number": 3,
      "headline": "Real-Life Usage & Dialogue",
      "summary": "Clear 2-3 sentence student-friendly explanation in natural English showing practical usage.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO labels, pure clean illustration)"
    }},
    {{
      "step_number": 4,
      "headline": "Conclusion & Did You Know?",
      "summary": "Interesting insight and key takeaway written 100% in English.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO labels, pure clean illustration)"
    }}
  ]
}}

SPECIAL RULE for image_prompt: Describe ONLY concrete visual objects, characters, expressions, and environment in English. NEVER ask for posters, chalkboards with writing, banners, speech bubbles, labels, or any text inside the illustration.
Output ONLY pure JSON with no leading or trailing prose."#
        )
    } else {
        format!(
            r#"Anda adalah pendidik spesialis penyusun media pembelajaran visual Kurikulum Merdeka di Indonesia.
Buatkan materi INFOGRAFIS INTERAKTIF untuk siswa jenjang {grade_level} pada mata pelajaran {subject_name} dengan topik: "{topic}".

{subject_guideline}

Format output HARUS berupa JSON murni dengan skema persis:
{{
  "title": "Judul Infografis Menarik",
  "description": "Deskripsi singkat modul 1-2 kalimat.",
  "cards": [
    {{
      "step_number": 1,
      "headline": "Judul Poin Visual 1",
      "summary": "Penjelasan ringkas 2-3 kalimat yang mendalam dan mudah dipahami siswa.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO posters, NO signs, NO captions, pure clean illustration)"
    }},
    {{
      "step_number": 2,
      "headline": "Judul Poin Visual 2",
      "summary": "Penjelasan ringkas 2-3 kalimat yang mendalam dan mudah dipahami siswa.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO labels, pure clean illustration)"
    }},
    {{
      "step_number": 3,
      "headline": "Judul Poin Visual 3",
      "summary": "Penjelasan ringkas 2-3 kalimat yang mendalam dan mudah dipahami siswa.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO labels, pure clean illustration)"
    }},
    {{
      "step_number": 4,
      "headline": "Kesimpulan & Tahukah Kamu?",
      "summary": "Fakta menarik dan intisari penting untuk diingat siswa.",
      "image_prompt": "Detailed wordless visual scene in English describing ONLY physical objects, characters, actions, and setting (strictly NO text, NO words, NO letters, NO labels, pure clean illustration)"
    }}
  ]
}}

ATURAN KHUSUS image_prompt: Deskripsikan HANYA objek visual nyata, karakter, ekspresi, dan suasana alam/ruang secara konkret dalam bahasa Inggris. DILARANG meminta poster, papan tulis bertulisan, spanduk, balon kata, label, atau teks apa pun di dalam gambar agar ilustrasi bersih (no text, no typography, no words, no letters, pure clean illustration).
Output HANYA JSON tanpa teks pembuka/penutup."#
        )
    };

    let system_prompt = if is_english {
        "You are an English curriculum visual designer creating structured English infographic cards in strict JSON. Every title, description, headline, and summary MUST be written 100% in natural English (zero Indonesian). For every image_prompt field, write a concrete wordless English visual scene with no text, no typography, no words, no letters, and no labels."
    } else {
        "You are an educational designer creating structured infographic cards in strict JSON, strictly respecting the subject matter rules. For every image_prompt field, write a concrete wordless English visual scene with no text, no typography, no words, no letters, and no labels."
    };

    let messages = vec![
        ChatMessage {
            role: "system",
            content: system_prompt,
        },
        ChatMessage {
            role: "user",
            content: &prompt,
        },
    ];

    let raw = match call_nvidia_nim(messages, 0.3, 1800).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("call_nvidia_nim failed for infographic: {e}. Utilizing pedagogical fallback.");
            return Ok(fallback_generate_infographic(pool, topic, grade_level, subject_name, include_images).await);
        }
    };
    let cleaned = extract_clean_json(&raw);

    let parsed: RawInfographicResponse = match serde_json::from_str(cleaned) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Failed to parse AI Infographic JSON ({e}). Utilizing pedagogical fallback.");
            return Ok(fallback_generate_infographic(pool, topic, grade_level, subject_name, include_images).await);
        }
    };

    let now_ts = chrono::Utc::now().timestamp_millis();
    let mut blocks = Vec::new();

    let card_prompts: Vec<String> = parsed
        .cards
        .iter()
        .take(4)
        .map(|c| {
            c.image_prompt
                .as_deref()
                .or(c.image_search_keyword.as_deref())
                .or(c.image_suggestion.as_deref())
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!("{}: {} ({})", c.headline, s, topic))
                .unwrap_or_else(|| format!("{}: {} ({})", c.headline, c.summary, topic))
        })
        .collect();

    let (hero_url, card_urls, image_warning) = if include_images {
        generate_infographic_images_batch(pool, topic, subject_name, grade_level, &card_prompts).await
    } else {
        (None, vec![None; card_prompts.len()], None)
    };

    if let Some(cover_url) = hero_url {
        blocks.push(InfographicBlockDto {
            id: format!("ai-block-hero-cover-{}", now_ts),
            block_type: "IMAGE".to_string(),
            content: cover_url,
        });
    }

    for (idx, card) in parsed.cards.into_iter().enumerate() {
        if let Some(Some(image_url)) = card_urls.get(idx) {
            if !image_url.trim().is_empty() {
                blocks.push(InfographicBlockDto {
                    id: format!("ai-block-img-{}-{}", idx + 1, now_ts),
                    block_type: "IMAGE".to_string(),
                    content: image_url.clone(),
                });
            }
        }

        blocks.push(InfographicBlockDto {
            id: format!("ai-block-text-{}-{}", idx + 1, now_ts),
            block_type: "TEXT".to_string(),
            content: format!(
                "### 📌 {}. {}\n\n{}",
                card.step_number, card.headline, card.summary
            ),
        });
    }

    Ok(GeneratedInfographicDto {
        title: parsed.title,
        description: parsed.description,
        blocks,
        image_warning,
    })
}

pub async fn fallback_generate_infographic(
    pool: &sqlx::PgPool,
    topic: &str,
    grade_level: &str,
    subject_name: &str,
    include_images: bool,
) -> GeneratedInfographicDto {
    let now_ts = chrono::Utc::now().timestamp_millis();
    let is_english = is_english_subject(subject_name);
    let mut blocks = Vec::new();

    let cards = if is_english {
        [
            (
                1,
                format!("Introduction to {topic}"),
                format!("Learning the fundamentals and core vocabulary of {topic} in {subject_name} ({grade_level}) to build confident English understanding."),
            ),
            (
                2,
                "Core Concepts & Language Patterns".to_string(),
                format!("Key concepts in {topic} connect essential vocabulary, sentence structures, and everyday communication contexts."),
            ),
            (
                3,
                "Real-Life Usage & Examples".to_string(),
                format!("In daily communication, expressions and examples around {topic} help students describe situations, share ideas, and interact clearly in English."),
            ),
            (
                4,
                "Summary & Did You Know?".to_string(),
                format!("Mastering {topic} strengthens reading comprehension, vocabulary range, and confident English communication."),
            ),
        ]
    } else {
        [
            (
                1,
                format!("Pengenalan {topic}"),
                format!("Mempelajari dasar-dasar {topic} pada mata pelajaran {subject_name} ({grade_level}) guna membangun pemahaman konseptual yang kokoh."),
            ),
            (
                2,
                "Prinsip Utama & Karakteristik".to_string(),
                format!("Konsep {topic} memiliki karakteristik spesifik yang menghubungkan teori dasar dengan fenomena yang terjadi di lingkungan sekitar."),
            ),
            (
                3,
                "Aplikasi & Penerapan Nyata".to_string(),
                format!("Dalam kehidupan sehari-hari, prinsip {topic} diterapkan untuk menyelesaikan berbagai tantangan dan masalah kontekstual secara analitis."),
            ),
            (
                4,
                "Kesimpulan & Refleksi Belajar".to_string(),
                format!("Penguasaan materi {topic} membentuk kecakapan bernalar kritis sesuai capaian pembelajaran Kurikulum Merdeka."),
            ),
        ]
    };

    let card_prompts: Vec<String> = cards
        .iter()
        .map(|(_, h, s)| format!("{h}: {s} ({topic})"))
        .collect();

    let (hero_url, card_urls, image_warning) = if include_images {
        generate_infographic_images_batch(pool, topic, subject_name, grade_level, &card_prompts).await
    } else {
        (None, vec![None; 4], None)
    };

    if let Some(cover_url) = hero_url {
        blocks.push(InfographicBlockDto {
            id: format!("ai-block-hero-cover-{}", now_ts),
            block_type: "IMAGE".to_string(),
            content: cover_url,
        });
    }

    for (idx, (step_no, headline, summary)) in cards.into_iter().enumerate() {
        if let Some(Some(img_url)) = card_urls.get(idx) {
            if !img_url.trim().is_empty() {
                blocks.push(InfographicBlockDto {
                    id: format!("ai-block-img-{}-{}", step_no, now_ts),
                    block_type: "IMAGE".to_string(),
                    content: img_url.clone(),
                });
            }
        }
        blocks.push(InfographicBlockDto {
            id: format!("ai-block-text-{}-{}", step_no, now_ts),
            block_type: "TEXT".to_string(),
            content: format!("### 📌 {}. {}\n\n{}", step_no, headline, summary),
        });
    }

    GeneratedInfographicDto {
        title: if is_english {
            format!("Module Infographic: {topic}")
        } else {
            format!("Infografis Modul: {topic}")
        },
        description: if is_english {
            format!("Interactive English visual learning module for {grade_level} ({subject_name}).")
        } else {
            format!("Media pembelajaran visual Kurikulum Merdeka jenjang {grade_level} ({subject_name}).")
        },
        blocks,
        image_warning,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. ARTICLE GENERATION DTOs & FUNCTION
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct GeneratedArticleDto {
    pub title: String,
    pub description: String,
    pub article_content: String,
}

#[derive(Deserialize)]
struct RawArticleResponse {
    title: String,
    description: String,
    markdown_article: String,
}

fn extract_json_string_until_closing_quote(after_opening_quote: &str) -> String {
    let mut out = String::with_capacity(after_opening_quote.len());
    let mut chars = after_opening_quote.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => {}
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => break,
            }
        } else if c == '"' {
            // Stop cleanly at the unescaped closing quote of this JSON string
            break;
        } else {
            out.push(c);
        }
    }
    out
}

fn sanitize_article_markdown(raw_md: &str) -> String {
    let mut text = raw_md.replace("\r\n", "\n").trim().to_string();
    // Strip accidental leaked sibling JSON keys if present at tail
    for marker in [
        "\", \"glossary\"",
        "\",\"glossary\"",
        "\",\n  \"glossary\"",
        "\",\n\"glossary\"",
        "\", \"soal_essay\"",
        "\",\"soal_essay\"",
        "\",\n  \"soal_essay\"",
        "\",\n\"soal_essay\"",
        "\", \"soal_pilihan_ganda\"",
        "\",\"soal_pilihan_ganda\"",
        "\",\n  \"soal_pilihan_ganda\"",
        "\",\n\"soal_pilihan_ganda\"",
        "\", \"questions\"",
        "\",\"questions\"",
        "\",\n  \"questions\"",
        "\",\n\"questions\"",
        "\",\n  \"quiz\"",
        "\",\n\"quiz\"",
    ] {
        if let Some(pos) = text.find(marker) {
            text.truncate(pos);
        }
    }
    // Catch any generic `",` line followed by `"<json_key>":`
    let mut byte_offset = 0usize;
    let lines_snapshot: Vec<&str> = text.split('\n').collect();
    for i in 0..lines_snapshot.len().saturating_sub(1) {
        let cur = lines_snapshot[i].trim();
        let next = lines_snapshot[i + 1].trim();
        let is_json_key_line = next.starts_with('"') && next.contains("\":");
        if (cur == "\"," || cur == "\" ,") && is_json_key_line {
            text.truncate(byte_offset);
            break;
        }
        byte_offset += lines_snapshot[i].len() + 1;
    }
    text = text.trim_end_matches(|c| c == '}' || c == ',' || c == ' ' || c == '"').trim().to_string();

    // Expand collapsed single-line Markdown tables (`| Col | | :--- | | Val |`) onto separate lines
    // and repair unclosed trailing `**` on standalone heading/label lines
    let mut out_lines: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.contains("| :---") || line.contains("|:---") || line.contains("| ---") || line.contains("|---") {
            let expanded = line.replace("| |", "|\n|");
            for sub in expanded.lines() {
                let s = sub.trim();
                if !s.is_empty() {
                    out_lines.push(s.to_string());
                }
            }
        } else {
            let mut repaired = line.to_string();
            let trimmed = repaired.trim();
            if trimmed.matches("**").count() % 2 == 1 && trimmed.starts_with("**") && !trimmed[2..].contains('*') {
                repaired.push_str("**");
            }
            out_lines.push(repaired);
        }
    }
    out_lines.join("\n")
}

fn parse_or_extract_article(
    raw: &str,
    default_topic: &str,
    default_subject: &str,
) -> GeneratedArticleDto {
    let cleaned = extract_clean_json(raw);
    if let Ok(parsed) = serde_json::from_str::<RawArticleResponse>(cleaned) {
        return GeneratedArticleDto {
            title: parsed.title,
            description: parsed.description,
            article_content: sanitize_article_markdown(&parsed.markdown_article),
        };
    }

    // Jika parse langsung gagal (misal EOF parsing string karena token terpotong):
    // Coba tutup string dan JSON object
    let mut repaired = cleaned.to_string();
    if !repaired.ends_with('}') {
        repaired.push_str("\"}");
        if let Ok(parsed) = serde_json::from_str::<RawArticleResponse>(&repaired) {
            return GeneratedArticleDto {
                title: parsed.title,
                description: parsed.description,
                article_content: sanitize_article_markdown(&parsed.markdown_article),
            };
        }
    }

    // Fallback: Ekstraksi manual aman dengan scanning escape-sequence JSON (anti bocor sibling field)
    let title = if let Some(idx) = raw.find("\"title\"") {
        let rest = &raw[idx + 7..];
        if let Some(start) = rest.find('"') {
            let extracted = extract_json_string_until_closing_quote(&rest[start + 1..]);
            if extracted.trim().is_empty() {
                default_topic.to_string()
            } else {
                extracted
            }
        } else {
            default_topic.to_string()
        }
    } else {
        default_topic.to_string()
    };

    let description = if let Some(idx) = raw.find("\"description\"") {
        let rest = &raw[idx + 13..];
        if let Some(start) = rest.find('"') {
            let extracted = extract_json_string_until_closing_quote(&rest[start + 1..]);
            if !extracted.trim().is_empty() {
                extracted
            } else if is_english_subject(default_subject) {
                format!("Educational learning article for {default_subject}")
            } else {
                format!("Naskah artikel pembelajaran {default_subject}")
            }
        } else if is_english_subject(default_subject) {
            format!("Educational learning article for {default_subject}")
        } else {
            format!("Naskah artikel pembelajaran {default_subject}")
        }
    } else if is_english_subject(default_subject) {
        format!("Educational learning article for {default_subject}")
    } else {
        format!("Naskah artikel pembelajaran {default_subject}")
    };

    let raw_article = if let Some(idx) = raw.find("\"markdown_article\"") {
        let rest = &raw[idx + 18..];
        if let Some(start) = rest.find('"') {
            extract_json_string_until_closing_quote(&rest[start + 1..])
        } else {
            raw.to_string()
        }
    } else {
        raw.to_string()
    };

    GeneratedArticleDto {
        title,
        description,
        article_content: sanitize_article_markdown(&raw_article),
    }
}

pub async fn generate_article(
    topic: &str,
    grade_level: &str,
    subject_name: &str,
) -> Result<GeneratedArticleDto, ApplicationError> {
    let is_english = is_english_subject(subject_name);
    let subject_guideline = build_subject_pedagogical_instructions(subject_name, grade_level);
    let prompt = if is_english {
        format!(
            r#"You are an expert English curriculum author.
Write a complete LEARNING ARTICLE for {grade_level} students studying "{subject_name}" on the topic: "{topic}".

{subject_guideline}

Output MUST be strictly valid JSON with ONLY these 3 keys: "title", "description", "markdown_article" (do NOT add separate JSON keys like "glossary", "soal_essay", "soal_pilihan_ganda", or "questions" anywhere inside or outside "markdown_article"). If you include Markdown tables, put EACH row on its own line separated by \n.
Every field — title, description, and the entire markdown_article — MUST be written 100% in natural English (NO Indonesian words):
{{
  "title": "Engaging English Learning Article Title on {topic}",
  "description": "Concise 1-2 sentence introduction to this learning module.",
  "markdown_article": "Full structured learning article in Markdown:\n# Title\n## 1. Introduction & Warm-Up\n## 2. Core Concepts & Language Focus (include clear rules, examples, or an authentic English reading passage/dialogue)\n## 3. Contextual Examples & Guided Practice\n## 4. Key Takeaways\n## 5. Vocabulary Glossary"
}}

Make sure the writing is thorough, clear, well-escaped valid JSON with properly closed quotes and braces. Output ONLY JSON with no other text."#
        )
    } else {
        let puebi_guard = build_indonesian_puebi_and_logic_guardrail(false);
        format!(
            r#"Anda adalah guru ahli Kurikulum Merdeka di Indonesia.
Tuliskan naskah ARTIKEL PEMBELAJARAN lengkap untuk jenjang {grade_level} mata pelajaran {subject_name} dengan topik: "{topic}".

{subject_guideline}

{puebi_guard}

Format output HARUS berupa JSON murni dengan HANYA 3 key ini saja: "title", "description", dan "markdown_article" (DILARANG menambahkan key JSON tambahan seperti "glossary", "soal_essay", "soal_pilihan_ganda", atau "questions" di luar maupun di dalam "markdown_article"; masukkan glosarium langsung sebagai teks Markdown di dalam markdown_article). Jika membuat tabel perbandingan Markdown, tuliskan SETIAP baris tabel di baris baru yang dipisah \n (bukan digabung dalam satu baris).
{{
  "title": "Judul Naskah Pembelajaran",
  "description": "Deskripsi pengantar singkat 1-2 kalimat.",
  "markdown_article": "Isi lengkap artikel berformat Markdown terstruktur:\n# Judul\n## 1. Pengantar & Apersepsi Menarik\n## 2. Pembahasan Konsep Inti (Disertai contoh nyata, rumus bila eksak, atau bacaan bahasa)\n## 3. Contoh Kasus & Aplikasi Nyata / Langkah Perhitungan\n## 4. Rangkuman Intisari\n## 5. Glosarium / Kamus Kata Kunci"
}}

Pastikan teks padat, mendalam, format JSON valid dengan escape karakter benar, dan selalu ditutup sempurna. Output HANYA JSON tanpa teks lain."#
        )
    };

    let system_prompt = if is_english {
        "You are an expert English educational content writer creating deep, engaging learning articles in strict JSON. Write 100% in natural English with zero Indonesian."
    } else {
        "You are an expert educational content writer creating deep, subject-specific learning articles in strict JSON."
    };

    let messages = vec![
        ChatMessage {
            role: "system",
            content: system_prompt,
        },
        ChatMessage {
            role: "user",
            content: &prompt,
        },
    ];

    let raw = match call_nvidia_nim(messages, 0.4, 4000).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("call_nvidia_nim failed for article: {e}. Utilizing pedagogical fallback.");
            return Ok(fallback_generate_article(topic, grade_level, subject_name));
        }
    };
    let result = parse_or_extract_article(&raw, topic, subject_name);

    Ok(result)
}

pub fn fallback_generate_article(
    topic: &str,
    grade_level: &str,
    subject_name: &str,
) -> GeneratedArticleDto {
    if is_english_subject(subject_name) {
        let article_md = format!(
            r#"# Learning Module: {topic}
**Subject:** {subject_name} | **Grade Level:** {grade_level} | **Curriculum:** Kurikulum Merdeka

---

## 1. Introduction & Warm-Up
Have you ever noticed how **{topic}** appears in everyday English conversations and reading texts? Understanding this topic helps students build stronger reading comprehension, vocabulary range, and confident communication skills in real-life contexts for {grade_level}.

## 2. Core Concepts & Language Focus
In studying **{topic}** ({subject_name}), focus on these three essential pillars:
1. **Key Vocabulary & Expressions:** Recognize important words, phrases, and expressions related to {topic} accurately in context.
2. **Sentence Structure & Grammar Patterns:** Observe how sentences around {topic} are constructed clearly and naturally in spoken and written English.
3. **Communicative Purpose:** Understand how speakers and writers use {topic} to share ideas, describe people or activities, and ask or answer questions.

> 💡 **Learning Tip:** Meaningful English mastery comes from understanding how words and expressions work in real communication, not just memorizing isolated lists.

## 3. Contextual Examples & Guided Analysis
Apply your understanding through a structured approach:
- **Context:** Reading a short dialogue or descriptive text focused on {topic}.
- **Step-by-Step Practice:**
  1. *Observe:* Identify the key words, main idea, and supporting details about {topic}.
  2. *Connect:* Relate the expressions to real situations in your daily routine at home or school.
  3. *Produce:* Write or speak two to three clear English sentences using the expressions you just learned.

## 4. Key Takeaways
- **{topic}** is a core communicative topic in {subject_name} for {grade_level}.
- Combining vocabulary recognition with authentic sentence practice leads to lasting fluency.
- Reviewing examples and practicing aloud strengthens both accuracy and confidence.

## 5. Key Vocabulary & Self-Reflection
- **{topic}:** The central theme integrating vocabulary, grammar in context, and everyday English communication.
- **Contextual Clue:** Information in a surrounding sentence or passage that helps clarify an unfamiliar word's meaning.
- **Self-Reflection:** Which new English words or expressions from "{topic}" can you start using in a conversation today?
"#
        );

        return GeneratedArticleDto {
            title: format!("Learning Module: {topic}"),
            description: format!("Structured English learning module for {grade_level} ({subject_name})."),
            article_content: article_md,
        };
    }

    let article_md = format!(
        r#"# Modul Pembelajaran: {topic}
**Mata Pelajaran:** {subject_name} | **Jenjang:** {grade_level} | **Standar:** Kurikulum Merdeka

---

## 1. Pengantar & Apersepsi
Pernahkah Anda memperhatikan bagaimana konsep **{topic}** bekerja dan diterapkan dalam kehidupan sehari-hari? Memahami konsep ini memberikan landasan berpikir analitis dan kritis dalam memecahkan masalah kontekstual. Modul ini disusun untuk membimbing siswa {grade_level} dalam memahami konsep secara bertahap, mendalam, dan aplikatif.

## 2. Pemahaman Konsep Inti
Secara mendasar, kajian **{topic}** dalam mata pelajaran {subject_name} mencakup pilar-pilar penting sebagai berikut:
1. **Landasan Teoretis:** Pemahaman definisi, kaidah dasar, dan batasan ruang lingkup materi.
2. **Karakteristik & Hubungan Antar-Konsep:** Bagaimana unsur-unsur di dalamnya saling mempengaruhi dan membentuk kesatuan sistem.
3. **Mekanisme & Kaidah Operasional:** Langkah runtut dan pembuktian logis yang melandasi fenomena atau perhitungan terkait.

> 💡 **Kunci Pedagogis Kurikulum Merdeka:** Belajar bermakna berakar pada pemahaman konseptual dan penalaran logis, bukan sekadar menghafal rumus atau istilah tanpa makna.

## 3. Contoh Terapan & Analisis Kasus
Untuk memperkuat pemahaman aplikatif, perhatikan skenario berikut:
- **Konteks Masalah:** Penerapan nyata prinsip {topic} dalam lingkungan akademik, sosial, atau teknologi di sekitar kita.
- **Langkah Pemecahan Sistematis:**
  1. *Identifikasi:* Telaah parameter utama dan informasi penting yang diketahui.
  2. *Analisis:* Gunakan konsep {subject_name} yang relevan untuk merancang alur pemecahan.
  3. *Verifikasi:* Uji kembali keabsahan hasil atau kesimpulan agar tepat sasaran.

## 4. Rangkuman Intisari
- **{topic}** adalah kompetensi krusial pada mata pelajaran {subject_name} jenjang {grade_level}.
- Penguasaan konsep ini melatih kemandirian, nalar kritis, dan keterampilan memecahkan masalah kompleks.
- Kolaborasi antara teori terstruktur dan studi kasus kontekstual menghasilkan pemahaman yang mendalam dan berdaya guna.

## 5. Glosarium & Refleksi Mandiri
- **{topic}:** Tema sentral pembelajaran yang mengintegrasikan kompetensi pengetahuan dan keterampilan.
- **Pendekatan Saintifik:** Pola berpikir sistematis berbasis pengamatan, penalaran, dan evaluasi logis.
- **Refleksi Pembelajaran:** Apa wawasan paling berharga yang Anda peroleh dari topik ini, dan bagaimana Anda dapat menerapkannya dalam memecahkan persoalan nyata?
"#
    );

    GeneratedArticleDto {
        title: format!("Materi Pembelajaran: {topic}"),
        description: format!("Naskah modul belajar terstruktur Kurikulum Merdeka untuk {subject_name} ({grade_level})."),
        article_content: article_md,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────
// 3. SHARED QUESTION & ASSIGNMENT GENERATION DTOs & FUNCTION
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CbtQuestionChoiceDto {
    pub choice_text: String,
    pub is_correct: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AssignmentQuestionDto {
    pub id: String,
    pub question_text: String,
    pub question_type: String, // "MULTIPLE_CHOICE" | "ESSAY" | "MATCHING" | "ORDERING" | "FILL_BLANK" | "CROSSWORD"
    pub points: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default)]
    pub choices: Vec<CbtQuestionChoiceDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_config: Option<serde_json::Value>,
    #[serde(default)]
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct GeneratedAssignmentDto {
    pub title: String,
    pub instructions: String,
    pub assignment_type: String,
    pub rubric: String,
    #[serde(default)]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub questions: Vec<AssignmentQuestionDto>,
}

fn json_value_to_string(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                let v_str = match v {
                    serde_json::Value::String(s) => s.clone(),
                    _ => v.to_string(),
                };
                format!("{k}: {v_str}")
            })
            .collect::<Vec<_>>()
            .join("\n"),
        serde_json::Value::Array(arr) => arr
            .iter()
            .map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                _ => v.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => String::new(),
    }
}

pub fn sanitize_currency_to_idr(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 32);
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0;

    while i < n {
        if chars[i] == '$' {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            let digit_start = j;
            while j < n {
                if chars[j].is_ascii_digit() {
                    j += 1;
                } else if (chars[j] == '.' || chars[j] == ',') && (j + 1 < n && chars[j + 1].is_ascii_digit()) {
                    j += 1;
                } else {
                    break;
                }
            }
            if j > digit_start {
                let is_math_var = if j < n {
                    let next_c = chars[j];
                    next_c.is_ascii_alphabetic() || next_c == '^' || next_c == '_'
                } else {
                    false
                };

                if !is_math_var {
                    let num_digits: String = chars[digit_start..j]
                        .iter()
                        .filter(|c| c.is_ascii_digit())
                        .collect();
                    if let Ok(mut val) = num_digits.parse::<i64>() {
                        if val < 1000 {
                            val *= 1000;
                        } else if val == 1000 {
                            val = 1_000_000;
                        }
                        let s = val.to_string();
                        let rem = s.len() % 3;
                        let mut formatted = String::with_capacity(s.len() + 4);
                        for (idx, ch) in s.chars().enumerate() {
                            if idx > 0 && (idx % 3 == rem || (rem == 0 && idx % 3 == 0)) {
                                formatted.push('.');
                            }
                            formatted.push(ch);
                        }
                        result.push_str("Rp ");
                        result.push_str(&formatted);
                        i = j;
                        continue;
                    }
                }
            }
        }
        result.push(chars[i]);
        i += 1;
    }

    result
}

pub fn clean_choice_text(raw: &str) -> String {
    let sanitized = sanitize_currency_to_idr(raw);
    let trimmed = sanitized.trim();
    if trimmed.len() >= 2 {
        let first = trimmed.chars().next().unwrap();
        if first.is_ascii_alphabetic() {
            let rest = &trimmed[first.len_utf8()..];
            let mut chars = rest.chars();
            if let Some(punct) = chars.next() {
                if punct == '.' || punct == ')' || punct == ':' || punct == '-' {
                    return chars.as_str().trim_start().to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

fn is_grade_numeral_token(tok: &str) -> bool {
    let clean = tok
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "i" | "ii"
            | "iii"
            | "iv"
            | "v"
            | "vi"
            | "vii"
            | "viii"
            | "ix"
            | "x"
            | "xi"
            | "xii"
            | "1"
            | "2"
            | "3"
            | "4"
            | "5"
            | "6"
            | "7"
            | "8"
            | "9"
            | "10"
            | "11"
            | "12"
    ) || {
        let bytes = clean.as_bytes();
        (bytes.len() == 2 && bytes[0].is_ascii_digit() && bytes[1].is_ascii_alphabetic())
            || (bytes.len() == 3
                && bytes[0] == b'1'
                && matches!(bytes[1], b'0' | b'1' | b'2')
                && bytes[2].is_ascii_alphabetic())
    }
}

fn strip_parenthetical_grade_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find('(') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open..];
        if let Some(close) = after_open.find(')') {
            let inner = after_open[1..close].trim().to_ascii_lowercase();
            let is_grade_tag = inner.len() <= 40
                && (inner.starts_with("paket a")
                    || inner.starts_with("paket b")
                    || inner.starts_with("paket c")
                    || inner.starts_with("setara sd")
                    || inner.starts_with("setara smp")
                    || inner.starts_with("setara sma")
                    || inner.starts_with("kelas ")
                    || inner.starts_with("fase "));
            if is_grade_tag {
                rest = &after_open[close + 1..];
                continue;
            }
        }
        out.push('(');
        rest = &rest[open + 1..];
    }
    out.push_str(rest);
    out
}

/// Removes awkward leaked program/grade metadata (e.g. "Paket A kelas IV melakukan...")
/// from generated student question stems without altering ordinary words like "paket buku".
pub fn sanitize_grade_metadata_in_question_stem(raw: &str) -> String {
    let no_parens = strip_parenthetical_grade_tags(raw);
    let words: Vec<&str> = no_parens.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }

    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0usize;
    while i < words.len() {
        let w_clean = words[i]
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        let next_is_abc = i + 1 < words.len()
            && matches!(
                words[i + 1]
                    .trim_end_matches(|c: char| !c.is_alphanumeric())
                    .to_ascii_lowercase()
                    .as_str(),
                "a" | "b" | "c"
            );

        if w_clean == "paket" && next_is_abc {
            let mut end = i + 2;
            if end + 1 < words.len()
                && words[end].eq_ignore_ascii_case("setara")
                && matches!(
                    words[end + 1]
                        .trim_end_matches(|c: char| !c.is_alphanumeric())
                        .to_ascii_lowercase()
                        .as_str(),
                    "sd" | "smp" | "sma" | "mi" | "mts" | "ma"
                )
            {
                end += 2;
            }
            if end < words.len() && matches!(words[end], "•" | "-" | "/" | "|") {
                end += 1;
            }
            if end + 1 < words.len()
                && words[end].eq_ignore_ascii_case("kelas")
                && is_grade_numeral_token(words[end + 1])
            {
                end += 2;
            } else if end < words.len() && is_grade_numeral_token(words[end]) {
                end += 1;
            }

            let last_tok = words[end - 1];
            let trailing_punct: String = last_tok
                .chars()
                .rev()
                .take_while(|c| !c.is_alphanumeric())
                .collect::<String>()
                .chars()
                .rev()
                .collect();

            let prev_lower = out
                .last()
                .map(|p| {
                    p.trim_matches(|c: char| !c.is_alphanumeric())
                        .to_ascii_lowercase()
                })
                .unwrap_or_default();
            let at_sentence_start = out.is_empty()
                || out.last().is_some_and(|p| {
                    p.ends_with('.') || p.ends_with('?') || p.ends_with('!') || p.ends_with(':')
                });

            if at_sentence_start {
                out.push(format!("Para siswa{trailing_punct}"));
            } else if matches!(
                prev_lower.as_str(),
                "siswa"
                    | "peserta"
                    | "didik"
                    | "warga"
                    | "belajar"
                    | "murid"
                    | "anak"
                    | "anak-anak"
                    | "teman-teman"
                    | "kelas"
                    | "rombel"
                    | "kelompok"
                    | "guru"
                    | "tingkat"
                    | "jenjang"
                    | "untuk"
                    | "bagi"
                    | "pada"
            ) || is_grade_numeral_token(&prev_lower)
            {
                if !trailing_punct.is_empty() {
                    if let Some(last_out) = out.last_mut() {
                        last_out.push_str(&trailing_punct);
                    }
                }
            } else if prev_lower == "di" {
                out.push(format!("kelas{trailing_punct}"));
            } else {
                // Avoid producing broken phrases like "Guru kelas IV para siswa"; strip cleanly
                if !trailing_punct.is_empty() {
                    if let Some(last_out) = out.last_mut() {
                        last_out.push_str(&trailing_punct);
                    }
                }
            }

            i = end;
            continue;
        }

        // Collapse awkward leaked "Guru kelas IV" -> "Guru" when followed by an action/clause
        if w_clean == "guru"
            && i + 2 < words.len()
            && words[i + 1].eq_ignore_ascii_case("kelas")
            && is_grade_numeral_token(words[i + 2])
        {
            let punct: String = words[i + 2]
                .chars()
                .rev()
                .take_while(|c| !c.is_alphanumeric())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            out.push(format!("{}{punct}", words[i]));
            i += 3;
            continue;
        }

        out.push(words[i].to_string());
        i += 1;
    }

    let mut joined = out.join(" ");
    for (bad, good) in [
        ("Guru kelas IV para siswa", "Guru"),
        ("guru kelas IV para siswa", "guru"),
        ("sahabat karakternya", "sahabat karibnya"),
        ("Sahabat karakternya", "Sahabat karibnya"),
        ("sebagaimana diajarkan dalam materi adalah", "adalah"),
        ("sebagaimana yang diajarkan dalam materi adalah", "adalah"),
        ("sebagaimana diajarkan dalam materi,", ""),
        ("sebagaimana diajarkan dalam materi", ""),
        ("berdasarkan materi yang dipelajari adalah", "adalah"),
        ("... .", "..."),
        (".... .", "..."),
    ] {
        if joined.contains(bad) {
            joined = joined.replace(bad, good);
        }
    }
    joined
        .replace(" ,", ",")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn clean_question_stem(raw: &str) -> String {
    let meta_cleaned = strip_leaked_meta_notes(raw);
    let grade_cleaned = sanitize_grade_metadata_in_question_stem(&meta_cleaned);
    let sanitized = sanitize_currency_to_idr(&grade_cleaned);
    let lines: Vec<&str> = sanitized.lines().collect();
    if lines.len() <= 1 {
        return sanitized.trim().to_string();
    }

    let mut cut_idx = lines.len();
    for i in (0..lines.len()).rev() {
        let line = lines[i].trim();
        if line.is_empty() {
            continue;
        }
        let is_choice_line = if line.len() >= 2 {
            let first = line.chars().next().unwrap();
            if first.is_ascii_alphabetic() {
                let rest = &line[first.len_utf8()..];
                if let Some(punct) = rest.chars().next() {
                    punct == '.' || punct == ')' || punct == ':' || punct == '-'
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if is_choice_line {
            cut_idx = i;
        } else {
            break;
        }
    }

    if cut_idx > 0 && cut_idx < lines.len() {
        lines[..cut_idx].join("\n").trim().to_string()
    } else {
        sanitized.trim().to_string()
    }
}

fn strip_leaked_diagram_bracket_tag(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let lower_prefixes = ["[diagram:", "[grafik:", "[bagan:", "[gambar:", "[chart:"];
    while let Some(open_idx) = rest.find('[') {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx..];
        let lower_slice: String = after_open.chars().take(12).collect::<String>().to_lowercase();
        if lower_prefixes.iter().any(|p| lower_slice.starts_with(p)) {
            if let Some(close_idx) = after_open.find(']') {
                rest = after_open[close_idx + 1..].trim_start();
                continue;
            }
        }
        out.push('[');
        rest = &rest[open_idx + 1..];
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn strip_leaked_meta_notes(raw: &str) -> String {
    let mut cleaned = raw.trim().to_string();
    for phrase in [
        "(Gambar dipresentasikan secara deskriptif untuk AI generasi)",
        "(gambar dipresentasikan secara deskriptif untuk ai generasi)",
        "(Gambar dipresentasikan secara deskriptif)",
        "(AI generasi)",
    ] {
        cleaned = cleaned.replace(phrase, "");
    }
    // Strip any case variation of "(...dipresentasikan secara deskriptif...)"
    while let Some(start) = cleaned.to_lowercase().find("(gambar dipresentasikan") {
        if let Some(rel_end) = cleaned[start..].find(')') {
            let before = cleaned[..start].trim_end();
            let after = cleaned[start + rel_end + 1..].trim_start();
            cleaned = if before.is_empty() {
                after.to_string()
            } else if after.is_empty() {
                before.to_string()
            } else {
                format!("{before} {after}")
            };
        } else {
            break;
        }
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn contains_leaked_visual_meta(raw: &str) -> bool {
    let lower = raw.to_lowercase();
    lower.contains("flux ai")
        || lower.contains("flux_ai")
        || lower.contains("ai generasi")
        || lower.contains("dipresentasikan secara deskriptif")
        || lower.contains("pilihlah gambar yang sesuai")
        || lower.contains("pilihan gambar yang tepat")
        || lower.contains("gambar visual flux")
        || lower.contains("[gambar:")
        || lower.contains("[diagram:")
}

fn is_suspicious_section_header_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    lower.starts_with("a. pilihan ganda")
        || lower.starts_with("b. uraian")
        || lower.starts_with("b. esai")
        || lower.starts_with("bagian a")
        || lower.starts_with("bagian b")
        || lower == "pilihan ganda"
        || lower == "soal pilihan ganda"
        || (lower.contains("pilihan ganda") && lower.contains("nomor "))
}

fn extract_and_normalize_assignment_choices(q_val: &serde_json::Value) -> Vec<CbtQuestionChoiceDto> {
    let correct_key = q_val
        .get("correct_key")
        .or_else(|| q_val.get("answer_key"))
        .and_then(|k| k.as_str())
        .map(|s| s.trim().to_uppercase())
        .unwrap_or_default();

    let mut raw_choices: Vec<CbtQuestionChoiceDto> = Vec::new();
    let raw_choices_val = q_val
        .get("choices")
        .or_else(|| q_val.get("options"))
        .or_else(|| q_val.get("pilihan"))
        .or_else(|| q_val.get("opsi"));

    if let Some(val) = raw_choices_val {
        if let Some(c_arr) = val.as_array() {
            for (c_idx, c_item) in c_arr.iter().enumerate() {
                let letter = ((b'A' + (c_idx as u8).min(25)) as char).to_string();
                let c_text_raw = if let Some(obj) = c_item.as_object() {
                    obj.get("choice_text")
                        .or_else(|| obj.get("text"))
                        .or_else(|| obj.get("statement"))
                        .map(json_value_to_string)
                        .unwrap_or_else(|| json_value_to_string(c_item))
                } else {
                    json_value_to_string(c_item)
                };
                let c_text = clean_choice_text(&c_text_raw);
                if c_text.trim().is_empty() {
                    continue;
                }
                let explicit_flag = c_item
                    .as_object()
                    .and_then(|obj| obj.get("is_correct").or_else(|| obj.get("isCorrect")))
                    .and_then(|b| b.as_bool());
                let is_correct = match explicit_flag {
                    Some(flag) => flag,
                    None if !correct_key.is_empty() => letter == correct_key,
                    None => false,
                };
                raw_choices.push(CbtQuestionChoiceDto {
                    choice_text: c_text,
                    is_correct,
                });
            }
        } else if let Some(map) = val.as_object() {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by_key(|(k, _)| k.trim().to_uppercase());
            for (k, v) in entries {
                let raw_v = json_value_to_string(v);
                let c_text = clean_choice_text(&raw_v);
                if c_text.trim().is_empty() {
                    continue;
                }
                let is_correct = !correct_key.is_empty()
                    && k.trim().eq_ignore_ascii_case(correct_key.trim());
                raw_choices.push(CbtQuestionChoiceDto {
                    choice_text: c_text,
                    is_correct,
                });
            }
        }
    }

    // Deduplicate choices case-insensitively
    let mut deduped: Vec<CbtQuestionChoiceDto> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for c in raw_choices {
        let key = c.choice_text.trim().to_lowercase();
        if !key.is_empty() && seen.insert(key) {
            deduped.push(c);
        }
    }

    if !deduped.is_empty() {
        let key_idx = correct_key
            .chars()
            .next()
            .and_then(|ch| {
                if ('A'..='E').contains(&ch) {
                    Some((ch as u8 - b'A') as usize)
                } else {
                    None
                }
            });
        let true_count = deduped.iter().filter(|c| c.is_correct).count();
        let winner_idx = if true_count == 1 {
            deduped.iter().position(|c| c.is_correct).unwrap_or(0)
        } else if let Some(ki) = key_idx.filter(|&i| i < deduped.len()) {
            ki
        } else {
            deduped.iter().position(|c| c.is_correct).unwrap_or(0)
        };
        for (i, c) in deduped.iter_mut().enumerate() {
            c.is_correct = i == winner_idx;
        }
    }

    deduped
}

fn strip_orphaned_visual_lead(raw: &str) -> String {
    let base = strip_leaked_meta_notes(raw);
    let trimmed = base.trim();
    let lower = trimmed.to_lowercase();
    let visual_leads = [
        "perhatikan gambar berikut",
        "perhatikan gambar di atas",
        "perhatikan gambar ini",
        "amati gambar berikut",
        "amati gambar di atas",
        "amati gambar ini",
        "perhatikan ilustrasi berikut",
        "perhatikan ilustrasi di atas",
        "observe the image above",
        "observe the picture above",
        "look at the picture above",
    ];
    for lead in visual_leads {
        if lower.starts_with(lead) {
            let after = &trimmed[lead.len()..];
            let cleaned = after.trim_start_matches(|c: char| {
                c.is_whitespace() || c == '!' || c == '.' || c == ':' || c == ',' || c == '-'
            });
            if cleaned.len() >= 12 {
                return cleaned.to_string();
            }
        }
    }
    trimmed.to_string()
}

fn build_visual_diagram_prompt_instructions(is_english: bool, include_images: bool) -> &'static str {
    let game_and_text_guard = if is_english {
        "\nSTRICT ANTI-PLACEHOLDER RULE:\n- NEVER write 'FLUX AI', 'Gambar visual FLUX AI', 'AI generasi', 'represented descriptively', or text descriptions pretending an image exists!\n- For INTERACTIVE GAME questions (MATCHING, ORDERING, FILL_BLANK, CROSSWORD), NEVER attach 'image_prompt' and NEVER ask students to 'choose an image'. Interactive games MUST be pure text/concept tasks (for FILL_BLANK, 'blanks' and 'distractors' MUST be concise 1-4 word concept terms matching the cloze sentence, and never leak the exact answer inside a hint)."
    } else {
        "\nATURAN KETAT ANTI-PLACEHOLDER TEKS:\n- DILARANG KERAS menulis kata 'FLUX AI', 'Gambar visual FLUX AI', 'AI generasi', 'dipresentasikan secara deskriptif', atau deskripsi teks yang berpura-pura menjadi gambar!\n- Khusus soal GAME INTERAKTIF (MATCHING, ORDERING, FILL_BLANK, CROSSWORD), DILARANG menyertakan 'image_prompt' dan DILARANG menyuruh siswa 'memilih gambar'. Seluruh game interaktif WAJIB berbasis teks konsep/kosakata materi (untuk FILL_BLANK, isi 'blanks' dan 'distractors' HARUS berupa istilah/frasa singkat 1-4 kata yang melengkapi kalimat materi, tanpa membocorkan kunci jawaban di dalam 'Petunjuk')."
    };

    if !include_images {
        return game_and_text_guard;
    }
    if is_english {
        r#"
ACCURATE FLUX AI EDUCATIONAL IMAGE REQUIREMENT:
- ONLY on MULTIPLE_CHOICE or ESSAY items (at most 1-2 items per quiz) that genuinely require observing a concrete physical object, anatomy specimen, landform, laboratory apparatus, or clean unlabeled scene, include `"image_prompt"` with a specific 1-sentence English visual description ending with `"clean educational illustration, absolutely zero text, no words, no letters, no watermark"`.
- If the question is purely about grammar, reading comprehension passages, vocabulary, or mental arithmetic, OMIT `"image_prompt"` completely (do NOT attach decorative book covers or scenes with text).
- STRICTLY FORBIDDEN on MATCHING, ORDERING, FILL_BLANK, and CROSSWORD: keep interactive games 100% text-based and NEVER include `"image_prompt"` or image-selection prompts on them.
- STRICTLY FORBIDDEN to write `'FLUX AI'`, `'AI generasi'`, `'represented descriptively'`, `'Gambar visual FLUX AI'`, Wikipedia queries, SVG tags, or `[Diagram: ...]` inside any question or template text."#
    } else {
        r#"
ATURAN SOAL BERGAMBAR EDUKASI AKURAT:
- HANYA pada maksimal 1-2 butir soal MULTIPLE_CHOICE atau ESSAY yang benar-benar menguji pengamatan objek konkret nyata (anatomi, bagian tumbuhan/hewan, peristiwa alam, alat praktikum, rambu, peta buta), sertakan properti `"image_prompt"` berbahasa Inggris yang WAJIB diakhiri kalimat `"clean educational illustration, absolutely zero text, no words, no letters, no watermark"`.
- JIKA soal menguji bacaan/paragraf Bahasa Indonesia, kaidah EYD V, kosakata, atau perhitungan angka tanpa kebutuhan observasi gambar nyata, JANGAN sertakan `"image_prompt"` (biarkan tanpa gambar agar tidak muncul ilustrasi sampul acak bertulisan judul!).
- DILARANG KERAS menyertakan `"image_prompt"` ataupun menyuruh siswa "memilih gambar" pada soal game interaktif (MATCHING, ORDERING, FILL_BLANK, CROSSWORD) — game interaktif wajib 100% teks materi!
- DILARANG KERAS menuliskan kata `'FLUX AI'`, `'AI generasi'`, `'dipresentasikan secara deskriptif'`, `'Gambar visual'`, tag `[Diagram: ...]`, SVG acak, atau Wikipedia di dalam `question_text` maupun `template`!"#
    }
}

pub async fn generate_assignment(
    pool: &sqlx::PgPool,
    topic: &str,
    grade_level: &str,
    subject_name: &str,
    assignment_format: Option<&str>,
    num_mcq: usize,
    num_essay: usize,
    difficulty: &str,
    include_images: bool,
    material_context: Option<&str>,
) -> Result<GeneratedAssignmentDto, ApplicationError> {
    let (clean_topic_owned, scope_notes) = extract_clean_assessment_topic(topic);
    let topic = clean_topic_owned.as_str();
    let is_english = is_english_subject(subject_name);
    let visual_instructions = build_visual_diagram_prompt_instructions(is_english, include_images);
    let subject_guideline = build_subject_pedagogical_instructions(subject_name, grade_level);
    let substantive_rules = build_substantive_assessment_rules(
        subject_name,
        grade_level,
        material_context,
        scope_notes.as_deref(),
        is_english,
    );
    let fmt_upper = assignment_format.unwrap_or("STRUCTURED_QUESTIONS").to_uppercase();
    let is_homework = fmt_upper == "HOMEWORK_PR";
    let is_pure_game = fmt_upper == "INTERACTIVE_GAMES";
    let is_game_mixed = fmt_upper.contains("GAME") && !is_pure_game;
    let effective_num_mcq = if is_homework || is_pure_game { 0 } else { num_mcq };
    let effective_num_essay = if is_homework {
        num_essay.max(1)
    } else if is_pure_game || is_game_mixed {
        0
    } else if effective_num_mcq == 0 && num_essay == 0 {
        2
    } else {
        num_essay
    };
    let now_ts = chrono::Utc::now().timestamp_millis();

    let num_games: usize = if is_pure_game || is_game_mixed { 4 } else { 0 };

    let total_questions = if is_homework {
        effective_num_essay
    } else if is_pure_game {
        num_games
    } else {
        effective_num_mcq + effective_num_essay + num_games
    };

    let game_schema_hint = if is_english {
        r#"
MANDATORY JSON EXAMPLES FOR THE 4 INTERACTIVE GAME TYPES (WRITE EVERY ITEM 100% IN ENGLISH):
1) Type 'MATCHING' (4 pairs):
{
  "id": "g-match-1",
  "question_text": "Match each English word, expression, or concept below with its accurate meaning:",
  "question_type": "MATCHING",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "pairs": [
      { "id": "p1", "left": "Term A", "right": "Clear English definition A" },
      { "id": "p2", "left": "Term B", "right": "Clear English definition B" },
      { "id": "p3", "left": "Term C", "right": "Clear English definition C" },
      { "id": "p4", "left": "Term D", "right": "Clear English definition D" }
    ]
  },
  "explanation": "Short English explanation..."
}
2) Type 'ORDERING' (4 steps in correct chronological/logical order from first to last):
{
  "id": "g-order-1",
  "question_text": "Arrange the following steps or dialogue lines into the correct order:",
  "question_type": "ORDERING",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "items": [
      { "id": "o1", "text": "Correct first step in English..." },
      { "id": "o2", "text": "Correct second step in English..." },
      { "id": "o3", "text": "Correct third step in English..." },
      { "id": "o4", "text": "Correct fourth step in English..." }
    ]
  },
  "explanation": "Reason for the sequence..."
}
3) Type 'FILL_BLANK' (Cloze sentence with {{1}}, {{2}} placeholders + distractors):
{
  "id": "g-fill-1",
  "question_text": "Complete the blanks in the English sentence using the correct words from the word bank:",
  "question_type": "FILL_BLANK",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "template": "Complete English sentence with blank {{1}} and continuation {{2}}.",
    "blanks": ["answer_1", "answer_2"],
    "distractors": ["distractor_1", "distractor_2"]
  },
  "explanation": "Brief grammar or vocabulary explanation..."
}
4) Type 'CROSSWORD' (4 single-word uppercase A-Z answers without spaces + short English clues sharing common letters):
{
  "id": "g-crossword-1",
  "question_text": "Complete the crossword puzzle below using key vocabulary from the lesson:",
  "question_type": "CROSSWORD",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "words": [
      { "answer": "GRAMMAR", "clue": "System and structure of a language" },
      { "answer": "READING", "clue": "Skill of understanding written passages" },
      { "answer": "MEANING", "clue": "Definition or sense of a word" },
      { "answer": "EXAMPLE", "clue": "Specific sample used to clarify a rule" }
    ]
  },
  "explanation": "Vocabulary summary..."
}"#
    } else {
        r#"
CONTOH FORMAT WAJIB UNTUK 4 TIPE GAME INTERAKTIF:
1) Tipe 'MATCHING' (Menjodohkan 4 pasangan):
{
  "id": "g-match-1",
  "question_text": "Jodohkan konsep berikut dengan penjelasan atau pasangannya yang tepat:",
  "question_type": "MATCHING",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "pairs": [
      { "id": "p1", "left": "Istilah A", "right": "Definisi A yang tepat" },
      { "id": "p2", "left": "Istilah B", "right": "Definisi B yang tepat" },
      { "id": "p3", "left": "Istilah C", "right": "Definisi C yang tepat" },
      { "id": "p4", "left": "Istilah D", "right": "Definisi D yang tepat" }
    ]
  },
  "explanation": "Pembahasan singkat..."
}
2) Tipe 'ORDERING' (Urutkan 4 langkah/kronologi secara berurutan dari awal hingga akhir):
{
  "id": "g-order-1",
  "question_text": "Susunlah tahapan atau kronologi berikut sesuai urutan yang benar:",
  "question_type": "ORDERING",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "items": [
      { "id": "o1", "text": "Tahap pertama yang benar..." },
      { "id": "o2", "text": "Tahap kedua yang benar..." },
      { "id": "o3", "text": "Tahap ketiga yang benar..." },
      { "id": "o4", "text": "Tahap keempat yang benar..." }
    ]
  },
  "explanation": "Alasan urutan..."
}
3) Tipe 'FILL_BLANK' (Kalimat rumpang dengan placeholder {{1}}, {{2}} + distraktor):
{
  "id": "g-fill-1",
  "question_text": "Lengkapi bagian kalimat yang kosong menggunakan pilihan bank kata yang tepat:",
  "question_type": "FILL_BLANK",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "template": "Kalimat edukatif lengkap dengan bagian rumpang {{1}} serta lanjutan {{2}}.",
    "blanks": ["jawaban_1", "jawaban_2"],
    "distractors": ["pengecoh_1", "pengecoh_2"]
  },
  "explanation": "Penjelasan jawaban..."
}
4) Tipe 'CROSSWORD' (Teka-Teki Silang 4 kata kunci tunggal A-Z tanpa spasi + petunjuk singkat yang saling beririsan huruf):
{
  "id": "g-crossword-1",
  "question_text": "Isilah Teka-Teki Silang (TTS) berikut sesuai petunjuk mendatar dan menurun:",
  "question_type": "CROSSWORD",
  "points": 20,
  "choices": [],
  "interaction_config": {
    "words": [
      { "answer": "EVAPORASI", "clue": "Proses penguapan air akibat panas matahari" },
      { "answer": "KONDENSASI", "clue": "Perubahan uap air menjadi titik air di awan" },
      { "answer": "PRESIPITASI", "clue": "Turunnya titik air hujan ke permukaan bumi" },
      { "answer": "SIKLUS", "clue": "Rangkaian proses alam yang berulang" }
    ]
  },
  "explanation": "Ringkasan istilah penting pada Teka-Teki Silang..."
}"#
    };

    let slot_instructions = if is_english {
        if is_homework {
            format!(
                "Array 'questions' MUST contain EXACTLY {effective_num_essay} ESSAY / WORKSHEET items in natural English.\n- Items 1 to {effective_num_essay}: Type 'ESSAY' (writing, reading analysis, or contextual English task)."
            )
        } else if is_pure_game {
            format!(
                "Array 'questions' MUST contain EXACTLY 4 INTERACTIVE GAME TASKS IN ENGLISH (NO MULTIPLE_CHOICE & NO ESSAY):\n\
                - Item 1: question_type = 'MATCHING' (4 pairs in English).\n\
                - Item 2: question_type = 'ORDERING' (4 ordered steps/lines in English).\n\
                - Item 3: question_type = 'FILL_BLANK' (template in English containing {{{{1}}}} and {{{{2}}}}, 2 blanks, 2 distractors).\n\
                - Item 4: question_type = 'CROSSWORD' (4 single uppercase A-Z words sharing common letters + clear English clues).\n\
                - STRICTLY FORBIDDEN to include 'ESSAY' or 'MULTIPLE_CHOICE' items!\n\
                {game_schema_hint}"
            )
        } else if is_game_mixed {
            format!(
                "Array 'questions' MUST contain EXACTLY {total_questions} AUTO-GRADED ENGLISH QUESTIONS (NO ESSAY):\n\
                - {effective_num_mcq} 'MULTIPLE_CHOICE' items (4 options, strictly 1 is_correct: true)\n\
                - 1 'MATCHING' item (4 pairs in English)\n\
                - 1 'ORDERING' item (4 ordered items in English)\n\
                - 1 'FILL_BLANK' item (English template containing {{{{1}}}} and {{{{2}}}}, 2 blanks, 2 distractors)\n\
                - 1 'CROSSWORD' item (4 single uppercase A-Z vocabulary words sharing letters + clear English clues)\n\
                - STRICTLY FORBIDDEN to include 'ESSAY' items in this game format!\n\
                {game_schema_hint}"
            )
        } else if effective_num_mcq > 0 && effective_num_essay == 0 {
            format!(
                "Array 'questions' MUST contain EXACTLY {effective_num_mcq} MULTIPLE_CHOICE items ('question_type': 'MULTIPLE_CHOICE') in natural English with 4 choices and strictly 1 true.\nDo NOT include 'ESSAY' items! Exact length = {effective_num_mcq}."
            )
        } else if effective_num_mcq == 0 && effective_num_essay > 0 {
            format!(
                "Array 'questions' MUST contain EXACTLY {effective_num_essay} ESSAY items ('question_type': 'ESSAY') in natural English with clear English scoring rubrics.\nDo NOT include 'MULTIPLE_CHOICE' items! Exact length = {effective_num_essay}."
            )
        } else {
            format!(
                "Array 'questions' MUST contain EXACTLY {total_questions} ENGLISH QUESTIONS:\n- Items 1 to {effective_num_mcq}: MULTIPLE_CHOICE ('question_type': 'MULTIPLE_CHOICE') with 4 English choices.\n- Items {essay_start} to {total_questions}: ESSAY ('question_type': 'ESSAY') with English prompts and rubrics.",
                essay_start = effective_num_mcq + 1
            )
        }
    } else if is_homework {
        format!(
            "Array 'questions' WAJIB BERISI TEPAT {effective_num_essay} BUTIR SOAL ESSAY / LEMBAR KERJA.\n- Butir 1 sampai {effective_num_essay}: Tipe 'ESSAY' (analitis / tugas observasi kontekstual)."
        )
    } else if is_pure_game {
        format!(
            "Array 'questions' WAJIB BERISI TEPAT 4 BUTIR TUGAS GAME INTERAKTIF AKTIF (TANPA PG & TANPA ESSAY):\n\
            - Butir 1: question_type = 'MATCHING' (4 pasangan konsep).\n\
            - Butir 2: question_type = 'ORDERING' (4 langkah terurut dari awal hingga akhir).\n\
            - Butir 3: question_type = 'FILL_BLANK' (template berisi {{{{1}}}} dan {{{{2}}}}, 2 blanks, 2 distractors).\n\
            - Butir 4: question_type = 'CROSSWORD' (Teka-Teki Silang berisi 4 kata tunggal huruf kapital A-Z tanpa spasi yang beririsan huruf + clue singkat).\n\
            - DILARANG menyertakan soal 'ESSAY' maupun 'MULTIPLE_CHOICE'!\n\
            {game_schema_hint}"
        )
    } else if is_game_mixed {
        format!(
            "Array 'questions' WAJIB BERISI TEPAT {total_questions} BUTIR SOAL OTOMATIS (TANPA ESSAY):\n\
            - {effective_num_mcq} butir 'MULTIPLE_CHOICE' (4 opsi A-D, tepat 1 is_correct: true)\n\
            - 1 butir 'MATCHING' (4 pairs)\n\
            - 1 butir 'ORDERING' (4 items berurutan benar)\n\
            - 1 butir 'FILL_BLANK' (template berisi {{{{1}}}} dan {{{{2}}}}, 2 blanks, 2 distractors)\n\
            - 1 butir 'CROSSWORD' (4 kata kunci A-Z + petunjuk Teka-Teki Silang)\n\
            - DILARANG KERAS menyertakan soal bertipe 'ESSAY' pada format Game ini!\n\
            {game_schema_hint}"
        )
    } else if effective_num_mcq > 0 && effective_num_essay == 0 {
        format!(
            "Array 'questions' WAJIB BERISI TEPAT {effective_num_mcq} BUTIR SOAL PILIHAN GANDA MURNI ('question_type': 'MULTIPLE_CHOICE') dengan 4 pilihan A, B, C, D dan kunci is_correct tepat 1 true.\nDILARANG menyertakan soal bertipe 'ESSAY'! Jumlah soal di array questions harus PERSIS {effective_num_mcq} butir."
        )
    } else if effective_num_mcq == 0 && effective_num_essay > 0 {
        format!(
            "Array 'questions' WAJIB BERISI TEPAT {effective_num_essay} BUTIR SOAL URAIAN / ESSAY MURNI ('question_type': 'ESSAY') dengan rubrik pedoman penskoran komprehensif.\nDILARANG menyertakan soal bertipe 'MULTIPLE_CHOICE'! Jumlah soal di array questions harus PERSIS {effective_num_essay} butir."
        )
    } else {
        format!(
            "Array 'questions' WAJIB BERISI TEPAT {total_questions} BUTIR SOAL DENGAN PEMBAGIAN PERSIS:\n- Butir 1 sampai {effective_num_mcq}: SOAL PILIHAN GANDA ('question_type': 'MULTIPLE_CHOICE') dengan 4 pilihan A, B, C, D dan kunci is_correct tepat 1 true.\n- Butir {essay_start} sampai {total_questions}: SOAL URAIAN / ESSAY ('question_type': 'ESSAY') dengan rubrik pedoman penskoran komprehensif.\nDILARANG KERAS mengurangi jumlah soal! Jumlah soal di array questions harus PERSIS {total_questions} butir.",
            essay_start = effective_num_mcq + 1
        )
    };

    let assignment_type_val = if is_homework {
        "HOMEWORK_PR"
    } else {
        "STRUCTURED_QUESTIONS"
    };

    let prompt = if is_english {
        format!(
            r#"You are an expert English curriculum assessment designer.
Create a complete English student assignment package for subject: "{subject_name}", topic: "{topic}", grade level: "{grade_level}", difficulty: "{difficulty}" (Batch ID: {now_ts}).

{subject_guideline}
{substantive_rules}

STRUCTURE AND QUESTION COUNT RULES:
{slot_instructions}
{visual_instructions}

Output MUST be strictly valid pure JSON using this schema (EVERY text field MUST be 100% in natural English, NO Indonesian words):
{{
  "title": "English Assignment: {topic}",
  "instructions": "Clear step-by-step instructions in English...",
  "assignment_type": "{assignment_type_val}",
  "rubric": "Grading Rubric: 0-100 scale based on accuracy, comprehension, and completeness.",
  "tasks": [
    "Task 1: Clear measurable English task...",
    "Task 2: Contextual English communication practice..."
  ],
  "questions": [
    {{
      "id": "q1",
      "question_text": "Multiple-choice question stem written in English...",
      "question_type": "MULTIPLE_CHOICE",
      "points": 10,
      "choices": [
        {{ "choice_text": "Option A in English", "is_correct": true }},
        {{ "choice_text": "Option B in English", "is_correct": false }},
        {{ "choice_text": "Option C in English", "is_correct": false }},
        {{ "choice_text": "Option D in English", "is_correct": false }}
      ],
      "explanation": "Concise English explanation of the answer key..."
    }},
    {{
      "id": "q2",
      "question_text": "Analytical or communicative English essay prompt...",
      "question_type": "ESSAY",
      "points": 20,
      "choices": [],
      "explanation": "English essay grading rubric..."
    }}
  ]
}}

STRICT REQUIREMENTS:
- Write 100% in natural English appropriate for {grade_level}. ZERO Indonesian words.
- 'question_text' must contain ONLY the question stem (no A/B/C/D options inside 'question_text').
- 'choice_text' must NOT include prefix labels like 'A.', 'B.', 'C.', 'D.'.
- 'questions' length MUST be EXACTLY {total_questions}.
- 'rubric' and 'instructions' MUST be single plain strings (NOT nested JSON objects).
- Output ONLY pure JSON with escaped newlines (\n) inside strings."#
        )
    } else {
        let puebi_logic_guard = build_assessment_logic_guardrail(subject_name);
        format!(
            r#"Anda adalah pengembang asesmen resmi Kurikulum Merdeka Indonesia spesialis mata pelajaran {subject_name}.
Buatkan paket penugasan siswa terstruktur untuk mata pelajaran: "{subject_name}", topik: "{topic}", jenjang: "{grade_level}", tingkat kesulitan: "{difficulty}" (Batch ID: {now_ts}).

{subject_guideline}
{substantive_rules}

{puebi_logic_guard}

ATURAN WAJIB MATA UANG INDONESIA (RUPIAH):
- Jika soal melibatkan uang, harga, biaya, modal, untung/rugi, atau anggaran, WAJIB menggunakan Rupiah ("Rp " atau "Rupiah", contoh: "Rp 10.000", "Rp 50.000", "Rp 100.000", "Rp 150.000", "Rp 1.000.000").
- DILARANG KERAS MENGGUNAKAN SIMBOL ATAU MATA UANG DOLLAR ($) UNTUK NOMINAL UANG!

ATURAN STRUKTUR DAN JUMLAH SOAL:
{slot_instructions}
{visual_instructions}

Format output HARUS berupa JSON murni dengan skema:
{{
  "title": "Tugas Siswa: {topic}",
  "instructions": "Petunjuk pengerjaan penugasan langkah demi langkah...",
  "assignment_type": "{assignment_type_val}",
  "rubric": "Rubrik Penilaian: Skor 100 dengan kriteria penilaian...",
  "tasks": [
    "Tugas 1: Butir tugas operasional terukur...",
    "Tugas 2: Butir tugas pemecahan masalah / aplikasi nyata..."
  ],
  "questions": [
    {{
      "id": "q1",
      "question_text": "Teks butir soal pilihan ganda nomor 1...",
      "question_type": "MULTIPLE_CHOICE",
      "points": 10,
      "choices": [
        {{ "choice_text": "Pilihan A", "is_correct": true }},
        {{ "choice_text": "Pilihan B", "is_correct": false }},
        {{ "choice_text": "Pilihan C", "is_correct": false }},
        {{ "choice_text": "Pilihan D", "is_correct": false }}
      ],
      "explanation": "Pembuktian langkah hitung / analisis kaidah EYD V kunci jawaban..."
    }},
    {{
      "id": "q2",
      "question_text": "Teks butir soal uraian / essay analitis...",
      "question_type": "ESSAY",
      "points": 20,
      "choices": [],
      "explanation": "Rubrik pedoman penskoran essay..."
    }}
  ]
}}

PENTING & WAJIB:
- Pastikan teks soal, pembuktian di explanation, dan pilihan jawaban 100% konsisten secara logika dan sesuai kaidah PUEBI / EYD V serta aturan mapel ({subject_name}).
- 'question_text' HANYA BERISI TEKS PERTANYAAN UTAMA / STIMULUS SOAL. DILARANG KERAS MENYISIPKAN OPSI PILIHAN JAWABAN (A, B, C, D) KE DALAM 'question_text'. Seluruh opsi pilihan HANYA boleh ada di dalam array 'choices'!
- Nilai 'choice_text' di dalam 'choices' HANYA berisi kalimat jawaban tanpa menyertakan label prefix 'A.', 'B.', 'C.', atau 'D.'.
- Array 'questions' HARUS berisi TEPAT {total_questions} butir soal sesuai instruksi komposisi di atas. Jangan berhenti menulis sebelum mencapai {total_questions} butir!
- Nilai 'rubric' dan 'instructions' HARUS berupa STRING TEKS tunggal (BUKAN JSON object/map).
- Output HANYA JSON tanpa teks lain.
- Pastikan seluruh string multi-baris menggunakan escape sequence \n dan BUKAN karakter raw newline."#
        )
    };

    let system_prompt = if is_english {
        "You are an expert English curriculum assessor creating 100% English student assignments and interactive learning games in strict JSON with zero Indonesian."
    } else {
        "You are an expert educational assessor creating logically verified Indonesian Kurikulum Merdeka student assignments strictly compliant with PUEBI / EYD V and KBBI grammar rules in valid JSON."
    };

    #[derive(Deserialize)]
    struct RawAssignmentResponse {
        title: Option<serde_json::Value>,
        instructions: Option<serde_json::Value>,
        #[serde(default)]
        assignment_type: Option<String>,
        rubric: Option<serde_json::Value>,
        #[serde(default)]
        tasks: Option<serde_json::Value>,
        #[serde(default)]
        questions: Vec<serde_json::Value>,
    }

    let mut parsed_title: Option<String> = None;
    let mut parsed_instructions: Option<String> = None;
    let mut parsed_assignment_type: Option<String> = None;
    let mut parsed_rubric: Option<String> = None;
    let mut tasks_vec: Vec<String> = Vec::new();
    let mut raw_question_values: Vec<serde_json::Value> = Vec::new();
    let mut last_ai_error: Option<String> = None;

    for attempt in 0..=2usize {
        let attempt_prompt = if attempt == 0 {
            prompt.clone()
        } else {
            let need_now = total_questions.saturating_sub(raw_question_values.len()).max(1);
            let existing_preview: Vec<String> = raw_question_values
                .iter()
                .filter_map(|v| v.get("question_text").or_else(|| v.get("text")).and_then(|s| s.as_str()))
                .map(|s| s.chars().take(90).collect::<String>())
                .take(8)
                .collect();
            let avoid_section = if existing_preview.is_empty() {
                String::new()
            } else {
                format!("\nJANGAN MENGULANG butir soal yang sudah ada:\n- {}", existing_preview.join("\n- "))
            };
            format!(
                "{prompt}\n\nPERINGATAN RETRY/PELENGKAP (Pass {attempt}): Pastikan menghasilkan TEPAT {need_now} butir soal valid BARU dalam format JSON yang persis mengikuti skema (tanpa teks pengantar dan tanpa pemotongan JSON).{avoid_section}"
            )
        };

        let messages = vec![
            ChatMessage {
                role: "system",
                content: system_prompt,
            },
            ChatMessage {
                role: "user",
                content: &attempt_prompt,
            },
        ];

        let raw = match call_nvidia_nim(messages, if attempt == 0 { 0.25 } else { 0.32 }, 6000).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("call_nvidia_nim attempt {attempt} failed for assignment '{topic}': {e}");
                last_ai_error = Some(format!("{e:?}"));
                continue;
            }
        };
        let cleaned = extract_clean_json(&raw);
        let sanitized = sanitize_json_control_chars(cleaned);

        match serde_json::from_str::<RawAssignmentResponse>(&sanitized) {
            Ok(p) => {
                if parsed_title.is_none() {
                    parsed_title = p.title.map(|v| json_value_to_string(&v)).filter(|s| !s.is_empty());
                }
                if parsed_instructions.is_none() {
                    parsed_instructions = p.instructions.map(|v| json_value_to_string(&v)).filter(|s| !s.is_empty());
                }
                if parsed_assignment_type.is_none() {
                    parsed_assignment_type = p.assignment_type;
                }
                if parsed_rubric.is_none() {
                    parsed_rubric = p.rubric.map(|v| json_value_to_string(&v)).filter(|s| !s.is_empty());
                }
                if tasks_vec.is_empty() {
                    tasks_vec = match p.tasks {
                        Some(serde_json::Value::Array(arr)) => arr.into_iter().map(|v| json_value_to_string(&v)).collect(),
                        Some(serde_json::Value::String(s)) => vec![s],
                        _ => Vec::new(),
                    };
                }
                raw_question_values.extend(p.questions);
            }
            Err(e) => {
                tracing::warn!("Assignment JSON parse failed on attempt {attempt} ({e}); attempting partial object recovery.");
                if parsed_title.is_none() {
                    parsed_title = recover_json_string_field(&sanitized, "title");
                }
                if parsed_instructions.is_none() {
                    parsed_instructions = recover_json_string_field(&sanitized, "instructions");
                }
                if parsed_rubric.is_none() {
                    parsed_rubric = recover_json_string_field(&sanitized, "rubric");
                }
                let recovered = recover_questions_array_objects(&sanitized);
                if recovered.is_empty() {
                    last_ai_error = Some(format!("JSON parse error: {e}"));
                } else {
                    raw_question_values.extend(recovered);
                }
            }
        }

        if raw_question_values.len() >= total_questions {
            break;
        }
    }

    if raw_question_values.is_empty() && tasks_vec.is_empty() {
        tracing::error!("AI failed to generate valid assignment items for '{topic}': {:?}", last_ai_error);
        return Err(ApplicationError::Internal(format!(
            "Layanan AI gagal menyusun butir tugas valid untuk topik '{topic}'. Silakan coba kembali beberapa saat lagi (sistem menolak menyisipkan soal template generik agar mutu penugasan terjaga)."
        )));
    }

    let mut diagrams_attached = 0usize;

    let title_str = parsed_title.unwrap_or_else(|| {
        if is_english {
            format!("English Assignment: {topic}")
        } else {
            format!("Tugas Siswa: {topic}")
        }
    });
    let instructions_str = parsed_instructions.unwrap_or_else(|| {
        if is_english {
            "Complete each task and question below carefully and thoughtfully in English.".to_string()
        } else {
            "Kerjakan penugasan berikut dengan seksama dan teliti.".to_string()
        }
    });
    let rubric_str = parsed_rubric.unwrap_or_else(|| {
        if is_english {
            "Grading Rubric: 0 - 100 scale based on English comprehension, grammatical accuracy, and completeness.".to_string()
        } else {
            "Rubrik Penilaian: Skala Skor 0 - 100 berdasarkan ketepatan konsep dan kelengkapan analisis.".to_string()
        }
    });

    let mut questions: Vec<AssignmentQuestionDto> = Vec::new();
    let mut seen_stems: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (idx, q_val) in raw_question_values.into_iter().enumerate() {
        let q_id = q_val
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("asg-q-{}", idx + 1));
        let q_text_raw = q_val
            .get("question_text")
            .or_else(|| q_val.get("text"))
            .map(json_value_to_string)
            .unwrap_or_default();
        let q_text = clean_question_stem(&q_text_raw);
        if q_text.trim().is_empty() {
            continue;
        }

        let mut choices: Vec<CbtQuestionChoiceDto> = extract_and_normalize_assignment_choices(&q_val);

        let explicit_type = q_val.get("question_type").and_then(|v| v.as_str());
        let mut raw_interaction = q_val.get("interaction_config").cloned();
        let question_type = explicit_type.map(|t| t.trim().to_uppercase()).unwrap_or_else(|| {
            if raw_interaction.is_some() {
                if raw_interaction.as_ref().and_then(|v| v.get("pairs")).is_some() {
                    "MATCHING".to_string()
                } else if raw_interaction.as_ref().and_then(|v| v.get("items")).is_some() {
                    "ORDERING".to_string()
                } else if raw_interaction
                    .as_ref()
                    .and_then(|v| v.get("words").or_else(|| v.get("clues")))
                    .is_some()
                {
                    "CROSSWORD".to_string()
                } else {
                    "FILL_BLANK".to_string()
                }
            } else if choices.is_empty() {
                "ESSAY".to_string()
            } else {
                "MULTIPLE_CHOICE".to_string()
            }
        });

        if question_type == "MULTIPLE_CHOICE" && choices.len() < 2 {
            continue;
        }
        if question_type == "ESSAY" {
            choices.clear();
        }

        if question_type == "FILL_BLANK" {
            if let Some(cfg) = raw_interaction.as_ref() {
                raw_interaction = Some(normalize_fill_blank_interaction_config(cfg, &q_text));
            }
        } else if question_type == "CROSSWORD" {
            if let Some(cfg) = raw_interaction.as_ref() {
                raw_interaction = Some(
                    crate::presentation::learning::assignments::interactive_game::compile_crossword_interaction_config(cfg),
                );
            }
        }

        let default_points = if question_type == "MULTIPLE_CHOICE" {
            10
        } else {
            20
        };
        let points = q_val
            .get("points")
            .and_then(|p| p.as_i64())
            .map(|p| p as i32)
            .unwrap_or(default_points);

        let explanation = q_val
            .get("explanation")
            .map(json_value_to_string)
            .unwrap_or_default();
        let is_interactive_game = matches!(
            question_type.as_str(),
            "MATCHING" | "ORDERING" | "FILL_BLANK" | "CROSSWORD"
        );
        let img = if include_images && !is_interactive_game && diagrams_attached < 3 {
            let mut resolved = crate::infrastructure::visual_diagram::resolve_visual_diagram_url(
                pool,
                q_val.get("diagram_spec"),
                subject_name,
                grade_level,
            )
            .await;
            if resolved.is_none() {
                if let Some(flux_prompt) = extract_question_flux_prompt(&q_val) {
                    resolved = crate::infrastructure::cloudflare_ai::generate_quiz_question_image(
                        pool,
                        &flux_prompt,
                        subject_name,
                        grade_level,
                        None,
                    )
                    .await
                    .ok()
                    .map(|(url, _)| url);
                }
            }
            if resolved.is_some() {
                diagrams_attached += 1;
            }
            resolved
        } else {
            None
        };
        let clean_q_text_base = if img.is_some() {
            strip_leaked_diagram_bracket_tag(&strip_leaked_meta_notes(&q_text))
        } else {
            strip_leaked_diagram_bracket_tag(&strip_orphaned_visual_lead(&q_text))
        };
        let clean_q_text = if is_english {
            clean_q_text_base
        } else {
            normalize_ai_indonesian_typos(&clean_q_text_base)
        };
        let normalized_choices: Vec<CbtQuestionChoiceDto> = choices
            .into_iter()
            .map(|mut c| {
                if !is_english {
                    c.choice_text = normalize_ai_indonesian_typos(&c.choice_text);
                }
                c
            })
            .collect();
        let clean_explanation = if is_english {
            explanation
        } else {
            normalize_ai_indonesian_typos(&explanation)
        };

        if is_hallucinated_meta_question(&clean_q_text, &normalized_choices) {
            continue;
        }
        let stem_key: String = clean_q_text.trim().to_lowercase().chars().take(120).collect();
        if !seen_stems.insert(stem_key) {
            continue;
        }

        questions.push(AssignmentQuestionDto {
            id: q_id,
            question_text: clean_q_text,
            question_type,
            points,
            image_url: img,
            choices: normalized_choices,
            interaction_config: raw_interaction,
            explanation: clean_explanation,
        });
    }

    // Fallback if questions array was empty but real substantive tasks existed
    if questions.is_empty() && !tasks_vec.is_empty() {
        for (idx, task_str) in tasks_vec.iter().enumerate() {
            let task_clean = if is_english {
                task_str.clone()
            } else {
                normalize_ai_indonesian_typos(task_str)
            };
            if is_hallucinated_meta_question(&task_clean, &[]) {
                continue;
            }
            questions.push(AssignmentQuestionDto {
                id: format!("asg-task-{}", idx + 1),
                question_text: task_clean,
                question_type: "ESSAY".to_string(),
                points: 20,
                image_url: None,
                choices: Vec::new(),
                interaction_config: None,
                explanation: rubric_str.clone(),
            });
        }
    }

    // ── Keep ONLY Verified Substantive Questions (Zero Boilerplate Padding) ──
    if !is_homework {
        let mut final_mcqs: Vec<AssignmentQuestionDto> = Vec::new();
        let mut final_games: Vec<AssignmentQuestionDto> = Vec::new();
        let mut final_essays: Vec<AssignmentQuestionDto> = Vec::new();

        for q in questions {
            let qt = q.question_type.as_str();
            if qt == "MULTIPLE_CHOICE" && q.choices.len() >= 2 {
                final_mcqs.push(q);
            } else if matches!(qt, "MATCHING" | "ORDERING" | "FILL_BLANK" | "CROSSWORD")
                && q.interaction_config
                    .as_ref()
                    .map(|cfg| {
                        is_valid_game_interaction_config(qt, cfg)
                            && !(qt == "FILL_BLANK" && contains_leaked_visual_meta(&q.question_text))
                    })
                    .unwrap_or(false)
            {
                final_games.push(q);
            } else {
                final_essays.push(q);
            }
        }

        if is_pure_game {
            questions = final_games;
        } else {
            final_mcqs.truncate(effective_num_mcq);
            final_essays.truncate(effective_num_essay);

            questions = final_mcqs;
            questions.extend(final_games);
            questions.extend(final_essays);
        }
    } else {
        questions.truncate(effective_num_essay);
    }

    if questions.is_empty() {
        return Err(ApplicationError::Internal(format!(
            "AI gagal menghasilkan butir tugas yang valid untuk topik '{topic}'. Silakan coba ulangi beberapa saat lagi."
        )));
    }

    if include_images {
        ensure_assignment_visual_guarantee(
            pool,
            &mut questions,
            subject_name,
            topic,
            grade_level,
            is_english,
        )
        .await;
    }

    Ok(GeneratedAssignmentDto {
        title: title_str,
        instructions: instructions_str,
        assignment_type: parsed_assignment_type.unwrap_or_else(|| {
            if is_homework {
                "HOMEWORK_PR".to_string()
            } else {
                "STRUCTURED_QUESTIONS".to_string()
            }
        }),
        rubric: rubric_str,
        tasks: tasks_vec,
        questions,
    })
}

async fn ensure_assignment_visual_guarantee(
    _pool: &sqlx::PgPool,
    questions: &mut [AssignmentQuestionDto],
    _subject_name: &str,
    _topic: &str,
    _grade_level: &str,
    _is_english: bool,
) {
    // Strip orphaned visual lead-ins ("Perhatikan gambar di atas...") when no image is attached
    for q in questions.iter_mut() {
        if q.image_url.is_none() {
            q.question_text = strip_orphaned_visual_lead(&q.question_text);
        }
    }
}

fn extract_question_flux_prompt(q_val: &serde_json::Value) -> Option<String> {
    q_val
        .get("image_prompt")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.len() >= 3)
        .map(|s| s.to_string())
        .or_else(|| {
            q_val
                .get("diagram_spec")
                .filter(|v| v.is_object())
                .and_then(|spec| {
                    spec.get("prompt")
                        .or_else(|| spec.get("title"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| s.len() >= 3)
                        .map(|s| s.to_string())
                })
        })
        .or_else(|| {
            q_val
                .get("image_query")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| s.len() >= 3)
                .map(|s| s.to_string())
        })
}

async fn attach_flux_images_concurrently(
    pool: &sqlx::PgPool,
    questions: &mut Vec<CbtQuestionDto>,
    prompt_by_qid: &std::collections::HashMap<String, String>,
    subject_name: &str,
    topic: &str,
    grade_level: &str,
) {
    if questions.is_empty() {
        return;
    }

    let max_images = ((questions.len() * 35) / 100).clamp(1, 4).min(questions.len());
    let mut targets: Vec<(usize, String)> = Vec::new();

    for (idx, q) in questions.iter().enumerate() {
        if targets.len() >= max_images {
            break;
        }
        if q.image_url.is_some() {
            continue;
        }
        if let Some(p) = prompt_by_qid.get(&q.id) {
            // Only generate images for explicit visual prompts on MCQ / ESSAY / TRUE_FALSE_MATRIX
            if matches!(
                q.question_type.as_deref(),
                Some("MULTIPLE_CHOICE" | "ESSAY" | "TRUE_FALSE_MATRIX" | "MULTIPLE_SELECT") | None
            ) {
                targets.push((idx, format!("{p}, clean educational illustration, no text, no words, no letters, no watermark")));
            }
        }
    }

    if targets.is_empty() {
        return;
    }

    let mut join_set = tokio::task::JoinSet::new();
    for (idx, prompt) in targets {
        let pool_c = pool.clone();
        let subj_c = subject_name.to_string();
        let grade_c = grade_level.to_string();
        join_set.spawn(async move {
            let res = crate::infrastructure::cloudflare_ai::generate_quiz_question_image(
                &pool_c,
                &prompt,
                &subj_c,
                &grade_c,
                None,
            )
            .await;
            (idx, res)
        });
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((idx, Ok((url, _model)))) => {
                if let Some(q) = questions.get_mut(idx) {
                    q.image_url = Some(url);
                    q.question_text = strip_leaked_diagram_bracket_tag(&q.question_text);
                }
            }
            Ok((idx, Err(err))) => {
                tracing::warn!("FLUX AI quiz image generation failed for question #{idx}: {err}");
            }
            Err(join_err) => {
                tracing::warn!("FLUX AI quiz image task join error: {join_err}");
            }
        }
    }

    for q in questions.iter_mut() {
        if q.image_url.is_none() {
            q.question_text = strip_orphaned_visual_lead(&q.question_text);
        }
    }
}

async fn ensure_quiz_visual_guarantee(
    _pool: &sqlx::PgPool,
    questions: &mut [CbtQuestionDto],
    _subject_name: &str,
    _topic: &str,
    _grade_level: &str,
    _is_english: bool,
) {
    // Strip orphaned visual lead-ins ("Perhatikan gambar di atas...") when no verified diagram was attached
    for q in questions.iter_mut() {
        if q.image_url.is_none() {
            q.question_text = strip_orphaned_visual_lead(&q.question_text);
        }
    }
}

fn normalize_fill_blank_template_tokens(raw_tpl: &str) -> String {
    let mut result = String::with_capacity(raw_tpl.len() + 8);
    let chars: Vec<char> = raw_tpl.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut next_idx = 1usize;

    while i < len {
        // Preserve `{{n}}` as canonical placeholder
        if i + 4 < len && chars[i] == '{' && chars[i + 1] == '{' {
            if let Some(end_offset) = chars[i + 2..].windows(2).position(|w| w == ['}', '}']) {
                let inner: String = chars[i + 2..i + 2 + end_offset].iter().collect();
                if let Ok(num) = inner.trim().parse::<usize>() {
                    result.push_str(&format!("{{{{{num}}}}}"));
                    if num >= next_idx {
                        next_idx = num + 1;
                    }
                    i += 2 + end_offset + 2;
                    continue;
                }
            }
        }
        // Convert `{n}` (single brace number, e.g. from unescaped format! prompts) -> `{{n}}`
        if chars[i] == '{' {
            if let Some(end_offset) = chars[i + 1..].iter().position(|&c| c == '}') {
                let inner: String = chars[i + 1..i + 1 + end_offset].iter().collect();
                let trimmed = inner.trim();
                if let Ok(num) = trimmed.parse::<usize>() {
                    result.push_str(&format!("{{{{{num}}}}}"));
                    if num >= next_idx {
                        next_idx = num + 1;
                    }
                    i += 1 + end_offset + 1;
                    continue;
                }
                if trimmed.eq_ignore_ascii_case("blank") || trimmed.chars().all(|c| c == '_') && !trimmed.is_empty() {
                    result.push_str(&format!("{{{{{next_idx}}}}}"));
                    next_idx += 1;
                    i += 1 + end_offset + 1;
                    continue;
                }
            }
        }
        // Convert `[n]`, `[blank]`, `[___]` -> `{{k}}`
        if chars[i] == '[' {
            if let Some(end_offset) = chars[i + 1..].iter().position(|&c| c == ']') {
                let inner: String = chars[i + 1..i + 1 + end_offset].iter().collect();
                let trimmed = inner.trim();
                if let Ok(num) = trimmed.parse::<usize>() {
                    result.push_str(&format!("{{{{{num}}}}}"));
                    if num >= next_idx {
                        next_idx = num + 1;
                    }
                    i += 1 + end_offset + 1;
                    continue;
                }
                if trimmed.eq_ignore_ascii_case("blank") || (!trimmed.is_empty() && trimmed.chars().all(|c| c == '_')) {
                    result.push_str(&format!("{{{{{next_idx}}}}}"));
                    next_idx += 1;
                    i += 1 + end_offset + 1;
                    continue;
                }
            }
        }
        // Convert runs of 2+ underscores `__`, `___` -> sequential `{{k}}`
        if chars[i] == '_' && i + 1 < len && chars[i + 1] == '_' {
            while i < len && chars[i] == '_' {
                i += 1;
            }
            result.push_str(&format!("{{{{{next_idx}}}}}"));
            next_idx += 1;
            continue;
        }
        result.push(chars[i]);
        i += 1;
    }

    result
}

fn extract_clean_string_list(arr_opt: Option<&serde_json::Value>) -> Vec<String> {
    arr_opt
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        let t = s.trim();
                        if !t.is_empty() { Some(t.to_string()) } else { None }
                    } else {
                        item.get("word")
                            .or_else(|| item.get("answer"))
                            .or_else(|| item.get("text"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn normalize_fill_blank_interaction_config(cfg: &serde_json::Value, fallback_q_text: &str) -> serde_json::Value {
    let raw_tpl = cfg
        .get("template")
        .or_else(|| cfg.get("sentence"))
        .or_else(|| cfg.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let mut template = normalize_fill_blank_template_tokens(raw_tpl);
    if !template.contains("{{") {
        let fallback_tpl = normalize_fill_blank_template_tokens(fallback_q_text.trim());
        if fallback_tpl.contains("{{") {
            template = fallback_tpl;
        }
    }

    let mut blanks = extract_clean_string_list(
        cfg.get("blanks")
            .or_else(|| cfg.get("answers"))
            .or_else(|| cfg.get("correct_answers"))
            .or_else(|| cfg.get("keys")),
    );
    if blanks.is_empty() {
        blanks = extract_clean_string_list(cfg.get("word_bank"));
    }
    let distractors = extract_clean_string_list(cfg.get("distractors").or_else(|| cfg.get("wrong_options")));

    serde_json::json!({
        "template": template,
        "blanks": blanks,
        "distractors": distractors
    })
}

fn is_valid_game_interaction_config(question_type: &str, cfg: &serde_json::Value) -> bool {
    match question_type {
        "MATCHING" => cfg
            .get("pairs")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|p| {
                        let left = p.get("left").and_then(|v| v.as_str()).unwrap_or("").trim();
                        let right = p.get("right").and_then(|v| v.as_str()).unwrap_or("").trim();
                        !left.is_empty() && !right.is_empty()
                    })
                    .count()
                    >= 2
            })
            .unwrap_or(false),
        "ORDERING" => cfg
            .get("items")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|it| !it.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().is_empty())
                    .count()
                    >= 2
            })
            .unwrap_or(false),
        "FILL_BLANK" => {
            let tpl = cfg.get("template").and_then(|v| v.as_str()).unwrap_or("").trim();
            let has_slot = tpl.contains("___") || (tpl.contains("{{") && tpl.contains("}}"));
            if !has_slot || contains_leaked_visual_meta(tpl) {
                return false;
            }
            let blanks_arr = match cfg.get("blanks").and_then(|v| v.as_array()) {
                Some(arr) => arr,
                None => return false,
            };
            let has_valid_blanks = blanks_arr
                .iter()
                .any(|b| !b.as_str().unwrap_or("").trim().is_empty());
            let has_visual_prompt_blank = blanks_arr.iter().any(|b| {
                let text = b.as_str().unwrap_or("").trim();
                text.len() > 64 || text.split_whitespace().count() > 7 || contains_leaked_visual_meta(text)
            });
            has_valid_blanks && !has_visual_prompt_blank
        }
        "CROSSWORD" => {
            let valid_clues = cfg
                .get("clues")
                .and_then(|v| v.as_array())
                .map(|arr| arr.len() >= 2)
                .unwrap_or(false);
            let valid_words = cfg
                .get("words")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter(|w| {
                            let ans_len = w
                                .get("answer")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .chars()
                                .filter(|c| c.is_ascii_alphabetic())
                                .count();
                            let clue = w.get("clue").and_then(|v| v.as_str()).unwrap_or("").trim();
                            (2..=15).contains(&ans_len) && !clue.is_empty()
                        })
                        .count()
                        >= 2
                })
                .unwrap_or(false);
            valid_clues || valid_words
        }
        _ => false,
    }
}

#[allow(dead_code)]
fn build_fallback_matching_question(topic: &str, subject: &str, ts: i64) -> AssignmentQuestionDto {
    if is_english_subject(subject) {
        return AssignmentQuestionDto {
            id: format!("asg-match-fb-{ts}"),
            question_text: format!("Match each key concept of '{topic}' ({subject}) with its accurate explanation:"),
            question_type: "MATCHING".to_string(),
            points: 20,
            image_url: None,
            choices: Vec::new(),
            interaction_config: Some(serde_json::json!({
                "pairs": [
                    { "id": "p1", "left": format!("Core Concept of {topic}"), "right": "Main foundation and key vocabulary of this English topic" },
                    { "id": "p2", "left": "Contextual Meaning", "right": "Understanding words and phrases through real situations" },
                    { "id": "p3", "left": "Sentence Structure", "right": "Organizing expressions with accurate English grammar" },
                    { "id": "p4", "left": "Real-Life Practice", "right": "Using the expressions in everyday speaking and writing" }
                ]
            })),
            explanation: format!("Each pair represents a core learning stage for mastering {topic} in English."),
        };
    }

    AssignmentQuestionDto {
        id: format!("asg-match-fb-{ts}"),
        question_text: format!("Jodohkan konsep {topic} ({subject}) berikut dengan penjelasan yang paling sesuai:"),
        question_type: "MATCHING".to_string(),
        points: 20,
        image_url: None,
        choices: Vec::new(),
        interaction_config: Some(serde_json::json!({
            "pairs": [
                { "id": "p1", "left": format!("Konsep Dasar {topic}"), "right": "Fondasi teori utama pembelajaran topik ini" },
                { "id": "p2", "left": "Identifikasi Masalah", "right": "Mengamati persoalan nyata sesuai topik" },
                { "id": "p3", "left": "Analisis Kritis", "right": "Menghubungkan sebab akibat secara logis" },
                { "id": "p4", "left": "Penerapan Praktis", "right": "Implementasi langsung dalam keseharian" }
            ]
        })),
        explanation: format!("Setiap pasangan mencerminkan tahapan penguasaan konsep {topic}."),
    }
}

#[allow(dead_code)]
fn build_fallback_ordering_question(topic: &str, subject: &str, ts: i64) -> AssignmentQuestionDto {
    if is_english_subject(subject) {
        return AssignmentQuestionDto {
            id: format!("asg-order-fb-{ts}"),
            question_text: format!("Arrange the steps to learn and practice '{topic}' ({subject}) from first to last:"),
            question_type: "ORDERING".to_string(),
            points: 20,
            image_url: None,
            choices: Vec::new(),
            interaction_config: Some(serde_json::json!({
                "items": [
                    { "id": "o1", "text": format!("Recognize the key vocabulary and expressions for {topic}") },
                    { "id": "o2", "text": "Read sample sentences and short dialogues carefully" },
                    { "id": "o3", "text": "Complete guided grammar and usage exercises" },
                    { "id": "o4", "text": "Write or speak your own sentences fluently" }
                ]
            })),
            explanation: "Effective English learning moves from vocabulary recognition and reading examples to guided practice and communication.".to_string(),
        };
    }

    AssignmentQuestionDto {
        id: format!("asg-order-fb-{ts}"),
        question_text: format!("Urutkan tahapan mempelajari dan menerapkan '{topic}' ({subject}) dari awal hingga akhir:"),
        question_type: "ORDERING".to_string(),
        points: 20,
        image_url: None,
        choices: Vec::new(),
        interaction_config: Some(serde_json::json!({
            "items": [
                { "id": "o1", "text": format!("Memahami definisi inti materi {topic}") },
                { "id": "o2", "text": "Mengidentifikasi contoh dan komponen penting" },
                { "id": "o3", "text": "Menerapkan konsep untuk memecahkan latihan soal" },
                { "id": "o4", "text": "Menarik kesimpulan dan refleksi pembelajaran" }
            ]
        })),
        explanation: "Urutan belajar dimulai dari pemahaman konsep dasar hingga refleksi.".to_string(),
    }
}

#[allow(dead_code)]
fn build_fallback_fill_blank_question(topic: &str, subject: &str, ts: i64) -> AssignmentQuestionDto {
    if is_english_subject(subject) {
        return AssignmentQuestionDto {
            id: format!("asg-fill-fb-{ts}"),
            question_text: format!("Complete the English learning summary on '{topic}' ({subject}) using the correct words:"),
            question_type: "FILL_BLANK".to_string(),
            points: 20,
            image_url: None,
            choices: Vec::new(),
            interaction_config: Some(serde_json::json!({
                "template": format!("In {subject}, mastering {topic} begins with learning key {{1}} and applying it in real {{2}}."),
                "blanks": ["vocabulary", "conversation"],
                "distractors": ["silence", "confusion"]
            })),
            explanation: "Learning key vocabulary and practicing it in real conversation builds lasting fluency.".to_string(),
        };
    }

    AssignmentQuestionDto {
        id: format!("asg-fill-fb-{ts}"),
        question_text: format!("Lengkapi ringkasan konsep '{topic}' ({subject}) dengan pilihan kata yang tepat:"),
        question_type: "FILL_BLANK".to_string(),
        points: 20,
        image_url: None,
        choices: Vec::new(),
        interaction_config: Some(serde_json::json!({
            "template": format!("Dalam mata pelajaran {subject}, penguasaan topik {topic} diawali dengan memahami {{1}} lalu diterapkan lewat {{2}} nyata."),
            "blanks": ["konsep dasar", "latihan"],
            "distractors": ["hafalan pasif", "dugaan acak"]
        })),
        explanation: "Pemahaman konsep dasar dan latihan terarah adalah kunci penguasaan materi.".to_string(),
    }
}

#[allow(dead_code)]
fn build_fallback_crossword_question(topic: &str, subject: &str, ts: i64) -> AssignmentQuestionDto {
    let raw_cfg = if is_english_subject(subject) {
        serde_json::json!({
            "words": [
                { "answer": "CONCEPT", "clue": format!("Core idea learned in {topic}") },
                { "answer": "CONTEXT", "clue": "Situation in which an idea or phrase appears" },
                { "answer": "PRACTICE", "clue": "Repeated exercise to improve mastery" },
                { "answer": "EXAMPLE", "clue": "Concrete case illustrating a rule" }
            ]
        })
    } else {
        serde_json::json!({
            "words": [
                { "answer": "KONSEP", "clue": format!("Ide atau gagasan dasar pada materi {topic}") },
                { "answer": "PROSES", "clue": "Rangkaian tahapan atau perubahan peristiwa" },
                { "answer": "PRAKTIK", "clue": "Penerapan nyata konsep yang dipelajari" },
                { "answer": "ANALISIS", "clue": "Kegiatan menguraikan masalah untuk menemukan solusi" }
            ]
        })
    };
    let compiled = crate::presentation::learning::assignments::interactive_game::compile_crossword_interaction_config(&raw_cfg);
    AssignmentQuestionDto {
        id: format!("asg-cw-fb-{ts}"),
        question_text: if is_english_subject(subject) {
            format!("Complete the crossword puzzle about '{topic}' ({subject}) using the clues below:")
        } else {
            format!("Isilah Teka-Teki Silang (TTS) seputar topik '{topic}' ({subject}) berikut sesuai petunjuk:")
        },
        question_type: "CROSSWORD".to_string(),
        points: 20,
        image_url: None,
        choices: Vec::new(),
        interaction_config: Some(compiled),
        explanation: if is_english_subject(subject) {
            "Reviewing key terms strengthens vocabulary and comprehension.".to_string()
        } else {
            "Penguasaan kosakata dan istilah kunci memperkuat pemahaman konsep.".to_string()
        },
    }
}

#[allow(dead_code)]
pub fn generate_pedagogical_question_templates(
    subject: &str,
    topic: &str,
    grade_level: &str,
    difficulty: &str,
    count: usize,
) -> Vec<(String, Vec<String>, usize, String)> {
    let subject_name = subject;
    let lower = subject.trim().to_lowercase();
    let is_english = lower.contains("inggris") || lower.contains("english");
    let is_math = lower.contains("matematika") || lower.contains("math") || lower.contains("aljabar") || lower.contains("geometri") || lower.contains("kalkulus");
    let is_science = lower.contains("ipa") || lower.contains("sains") || lower.contains("fisika") || lower.contains("biologi") || lower.contains("kimia");
    let is_social = lower.contains("ips") || lower.contains("sejarah") || lower.contains("geografi") || lower.contains("sosiologi") || lower.contains("ekonomi");

    let base_templates: Vec<(String, Vec<String>, usize, String)> = if is_english {
        vec![
            (
                format!("What is the primary function of learning '{topic}' in {grade_level} English language studies?"),
                vec![
                    "To enhance contextual communicative competence and subject-specific vocabulary".to_string(),
                    "To memorize isolated grammatical rules without practical communication".to_string(),
                    "To replace modern sentence structures with archaic dialects".to_string(),
                    "To avoid formal writing conventions in academic discourse".to_string(),
                ],
                0,
                format!("Studying {topic} aims to foster authentic communicative proficiency and analytical expression in English."),
            ),
            (
                format!("Which of the following best exemplifies an accurate application of '{topic}'?"),
                vec![
                    "Ignoring cohesive markers and syntactic word order in discourse".to_string(),
                    "Employing appropriate terminology with consistent grammatical agreement".to_string(),
                    "Translating sentences verbatim without considering pragmatic meaning".to_string(),
                    "Using informal expressions exclusively in formal documentation".to_string(),
                ],
                1,
                format!("Accurate application of {topic} requires linguistic coherence, grammatical precision, and contextual awareness."),
            ),
            (
                format!("When analyzing a reading text concerning '{topic}', which analytical strategy is most recommended?"),
                vec![
                    "Relying strictly on personal assumptions without textual citations".to_string(),
                    "Skipping introductory and summary paragraphs entirely".to_string(),
                    "Identifying main ideas, supporting arguments, and contextual inferences".to_string(),
                    "Disregarding unfamiliar key terminology".to_string(),
                ],
                2,
                format!("Reading comprehension under Kurikulum Merdeka emphasizes evidence-based inference and critical text analysis."),
            ),
            (
                format!("In communicative tasks, how should students evaluate their presentation on '{topic}'?"),
                vec![
                    "By speaking rapidly regardless of audience comprehension".to_string(),
                    "By omitting logical transitions between concepts".to_string(),
                    "By avoiding interactive engagement with peers".to_string(),
                    "By assessing clarity of delivery, audience engagement, and logical organization".to_string(),
                ],
                3,
                format!("Effective communication is measured by structural clarity, coherence, and successful message transmission."),
            ),
            (
                format!("How does mastering '{topic}' contribute to interdisciplinary learning for {grade_level} students?"),
                vec![
                    "It equips students with communicative tools to analyze and synthesize global academic resources".to_string(),
                    "It limits analytical thinking strictly to localized vocabulary".to_string(),
                    "It prevents integration with scientific and mathematical concepts".to_string(),
                    "It replaces analytical discussion with repetitive mechanical drills".to_string(),
                ],
                0,
                format!("English serves as an academic bridge language for multidimensional knowledge acquisition."),
            ),
        ]
    } else if is_math {
        vec![
            (
                format!("Dalam mempelajari konsep '{topic}', manakah pernyataan matematis berikut yang paling tepat menggambarkan relasi antar-variabelnya?"),
                vec![
                    "Relasi proporsional terstruktur yang menghubungkan input dan output secara konsisten".to_string(),
                    "Hubungan acak tanpa pola keteraturan matematis".to_string(),
                    "Persamaan yang mengabaikan urutan hierarki operasi hitung baku".to_string(),
                    "Nilai konstan mutlak yang tidak dipengaruhi parameter kondisi awal".to_string(),
                ],
                0,
                format!("Konsep {topic} dalam matematika bertumpu pada relasi logis, pola fungsi, dan kaidah operasi hitung yang teruji."),
            ),
            (
                format!("Pada sebuah perhitungan kontekstual terkait '{topic}', jika suatu besaran awal bernilai 40 meningkat sebesar 25%, berapakah nilai akhirnya?"),
                vec![
                    "45".to_string(),
                    "50".to_string(),
                    "55".to_string(),
                    "60".to_string(),
                ],
                1,
                format!("Kenaikan 25% dari 40 adalah 0,25 x 40 = 10. Nilai akhir = 40 + 10 = 50."),
            ),
            (
                format!("Diberikan permasalahan kontekstual materi '{topic}': suatu persamaan linear memenuhi $2x - 6 = 18$. Berapakah nilai dari $x^2 - 14$?"),
                vec![
                    "116".to_string(),
                    "125".to_string(),
                    "130".to_string(),
                    "144".to_string(),
                ],
                2,
                format!("Dari persamaan $2x = 24$, diperoleh $x = 12$. Maka $x^2 - 14 = 144 - 14 = 130$."),
            ),
            (
                format!("Langkah awal yang paling sistematis dalam menyelesaikan soal cerita berbasis pemecahan masalah materi '{topic}' adalah..."),
                vec![
                    "Langsung menebak hasil akhir tanpa merumuskan variabel permasalahan".to_string(),
                    "Mengabaikan satuan besaran dan konteks cerita yang diberikan".to_string(),
                    "Mengalikan seluruh angka yang muncul tanpa membuat model persamaan".to_string(),
                    "Mengidentifikasi data yang diketahui, besaran yang ditanyakan, lalu menyusun model matematika".to_string(),
                ],
                3,
                format!("Pemecahan masalah matematis analitis diawali dengan dekomposisi parameter dan formulasi model matematika yang valid."),
            ),
            (
                format!("Sebuah kumpulan data pengamatan tentang '{topic}' memiliki rata-rata 80 dari 4 kali percobaan awal. Jika pada percobaan kelima diperoleh nilai 95, berapa rata-rata barunya?"),
                vec![
                    "83".to_string(),
                    "85".to_string(),
                    "87".to_string(),
                    "81".to_string(),
                ],
                0,
                format!("Total nilai awal = 4 x 80 = 320. Total nilai baru = 320 + 95 = 415. Rata-rata baru = 415 / 5 = 83."),
            ),
        ]
    } else if is_science {
        vec![
            (
                format!("Berdasarkan metode ilmiah, variabel bebas yang paling relevan dalam menyelidiki fenomena '{topic}' adalah..."),
                vec![
                    "Faktor perlakuan yang sengaja diubah oleh peneliti untuk mengamati respons sistem".to_string(),
                    "Parameter pengamatan yang dijaga tetap konstan sepanjang percobaan".to_string(),
                    "Hasil akhir yang dicatat setelah siklus reaksi berakhir".to_string(),
                    "Wadah eksperimen yang digunakan di laboratorium".to_string(),
                ],
                0,
                format!("Variabel bebas adalah perlakuan yang sengaja dimanipulasi untuk mengukur dampaknya terhadap variabel terikat."),
            ),
            (
                format!("Mekanisme keterkaitan sebab-akibat yang mendasari prinsip kerja materi '{topic}' ditunjukkan oleh peristiwa..."),
                vec![
                    "Perubahan energi spontan yang tidak mematuhi hukum kekekalan".to_string(),
                    "Interaksi sistemik di mana perubahan input memicu respons adaptif pada kesetimbangan sistem".to_string(),
                    "Terjadinya reaksi tanpa adanya gaya pemicu atau gradien konsentrasi".to_string(),
                    "Penyusutan massa zat tanpa konversi radiasi".to_string(),
                ],
                1,
                format!("Fenomena sains bekerja berdasarkan interaksi dinamis dan hukum kekekalan materi serta energi."),
            ),
            (
                format!("Bagaimana dampak penerapan teknologi ramah lingkungan berbasis prinsip '{topic}' terhadap keberlanjutan ekosistem?"),
                vec![
                    "Meningkatkan pelepasan emisi karbon dan polusi kimiawi".to_string(),
                    "Mengabaikan efisiensi daur ulang materi dan energi".to_string(),
                    "Mengoptimalkan efisiensi energi serta meminimalkan residu limbah pencemar lingkungan".to_string(),
                    "Menghentikan seluruh aktivitas riset laboratorium secara permanen".to_string(),
                ],
                2,
                format!("Teknologi sains Kurikulum Merdeka berorientasi pada keberlanjutan ekologis dan efisiensi sumber daya alam."),
            ),
            (
                format!("Dalam melakukan pengukuran eksperimental fenomena '{topic}', prosedur validasi data yang paling tepat adalah..."),
                vec![
                    "Mengandalkan taksiran visual sepintas tanpa kalibrasi alat".to_string(),
                    "Mencatat satu kali pembacaan skala tanpa uji pengulangan".to_string(),
                    "Memanipulasi angka agar selalu cocok dengan ekspektasi awal".to_string(),
                    "Menggunakan instrumen terkalibrasi dan melakukan pengukuran berulang untuk memperoleh data rerata yang presisi".to_string(),
                ],
                3,
                format!("Presisi dan reliabilitas saintifik diperoleh melalui kalibrasi instrumen dan replikasi pengukuran empiris."),
            ),
            (
                format!("Korelasi antara struktur dan fungsi pada komponen kajian '{topic}' menggambarkan prinsip bahwa..."),
                vec![
                    "Bentuk struktural materi atau organ dirancang spesifik untuk mengoptimalkan kinerja fungsionalnya".to_string(),
                    "Struktur material sama sekali tidak berhubungan dengan sifat fisik atau biologisnya".to_string(),
                    "Fungsi dapat berjalan optimal tanpa memerlukan keteraturan struktur".to_string(),
                    "Semua komponen penyusun memiliki sifat mekanis yang identik tanpa diferensiasi".to_string(),
                ],
                0,
                format!("Prinsip universal sains menyatakan bahwa karakteristik struktural menentukan kapabilitas fungsional."),
            ),
        ]
    } else if is_social {
        vec![
            (
                format!("Ditinjau dari perspektif interaksi keruangan, faktor pendorong utama terjadinya fenomena '{topic}' adalah..."),
                vec![
                    "Perbedaan potensi sumber daya dan kebutuhan saling melengkapi (komplementaritas) antarwilayah".to_string(),
                    "Keterisolasian mutlak yang menghambat komunikasi antar-kelompok masyarakat".to_string(),
                    "Keseragaman bentang alam yang menghilangkan motif pertukaran".to_string(),
                    "Penolakan terhadap segala bentuk inovasi dan pembangunan".to_string(),
                ],
                0,
                format!("Dinamika geografis dan sosial digerakkan oleh komplementaritas spasial akibat variasi potensi wilayah."),
            ),
            (
                format!("Bagaimana pengaruh dinamika historis dan kearifan lokal terkait '{topic}' terhadap kehidupan sosial masyarakat saat ini?"),
                vec![
                    "Menghapuskan seluruh identitas kultural generasi terdahulu".to_string(),
                    "Mewariskan nilai gotong royong, identitas kebangsaan, dan ketahanan sosial yang adaptif".to_string(),
                    "Menghalangi keterbukaan masyarakat terhadap ilmu pengetahuan modern".to_string(),
                    "Memicu fragmentasi sosial yang melemahkan persatuan".to_string(),
                ],
                1,
                format!("Nilai historis dan sosial memperkuat kohesi sosial dan Profil Pelajar Pancasila dalam bermasyarakat."),
            ),
            (
                format!("Dalam kerangka pembangunan berkelanjutan, pengelolaan potensi '{topic}' secara bijak harus mengedepankan..."),
                vec![
                    "Pemanfaatan sumber daya alam tanpa batas demi laba sesaat".to_string(),
                    "Pemusatan fasilitas publik hanya di wilayah perkotaan".to_string(),
                    "Keseimbangan proporsional antara kemajuan ekonomi, keadilan sosial, dan pelestarian lingkungan hidup".to_string(),
                    "Pengabaian aspirasi masyarakat lokal dalam penentuan kebijakan".to_string(),
                ],
                2,
                format!("Pembangunan berkelanjutan mensinergikan pilar ekonomi, keadilan sosial, dan kelestarian ekologi."),
            ),
            (
                format!("Peran proaktif yang dapat dijalankan oleh generasi muda dalam mengoptimalkan potensi '{topic}' di era globalisasi adalah..."),
                vec![
                    "Menjadi konsumen pasif produk luar tanpa daya saing".to_string(),
                    "Menolak perkembangan teknologi informasi terkini".to_string(),
                    "Mengabaikan kelestarian warisan budaya daerah sendiri".to_string(),
                    "Mengembangkan inovasi kreatif, literasi digital kritis, dan solusi nyata bagi kemajuan komunitas".to_string(),
                ],
                3,
                format!("Generasi muda Kurikulum Merdeka berperan sebagai agen perubahan yang kreatif, kritis, dan berwawasan kebangsaan."),
            ),
            (
                format!("Keterkaitan antara bentang alam fisik dan mata pencaharian penduduk pada materi '{topic}' membuktikan bahwa..."),
                vec![
                    "Kondisi geografis menyediakan peluang adaptasi yang membentuk pola sosio-ekonomi masyarakat setempat".to_string(),
                    "Aktivitas ekonomi manusia sama sekali tidak dipengaruhi oleh iklim dan topografi".to_string(),
                    "Manusia tidak memiliki kapasitas inovasi dalam menyesuaikan diri dengan lingkungan".to_string(),
                    "Pola permukiman selalu seragam di segala medan topografi".to_string(),
                ],
                0,
                format!("Pola sosio-ekonomi masyarakat berkembang sebagai respons adaptif terhadap karakteristik bentang alam geografis."),
            ),
        ]
    } else {
        vec![
            (
                format!("Konsep fundamental yang menjadi inti bahasan materi '{topic}' pada mata pelajaran {subject_name} adalah..."),
                vec![
                    "Landasan konseptual terstruktur yang menghubungkan pemahaman teori dengan pemecahan masalah kontekstual".to_string(),
                    "Kumpulan hafalan definisi tanpa kaitan dengan penerapan kehidupan nyata".to_string(),
                    "Kaidah teoritis semata yang tidak dapat diuji atau diterapkan secara praktis".to_string(),
                    "Asumsi subjektif yang belum terverifikasi secara metodologis".to_string(),
                ],
                0,
                format!("Pembelajaran bermakna Kurikulum Merdeka menitikberatkan pada pemahaman konseptual dan aplikasinya di dunia nyata."),
            ),
            (
                format!("Ciri utama yang menandai penguasaan kompetensi tingkat {difficulty} pada materi '{topic}' adalah kemampuan siswa untuk..."),
                vec![
                    "Menyalin teks materi secara berulang tanpa menganalisis maknanya".to_string(),
                    "Melakukan penalaran logis, mengevaluasi bukti, dan merumuskan kesimpulan analitis secara mandiri".to_string(),
                    "Menghindari pertanyaan reflektif yang memerlukan pertimbangan kritis".to_string(),
                    "Menjawab secara terburu-buru tanpa memperhatikan kaidah ilmu terkait".to_string(),
                ],
                1,
                format!("Karakteristik asesmen Kurikulum Merdeka adalah penguatan daya nalar kritis dan pemecahan masalah mandiri."),
            ),
            (
                format!("Dalam menghadapi permasalahan kontekstual mengenai '{topic}', tindakan awal yang paling tepat dilakukan adalah..."),
                vec![
                    "Menarik kesimpulan tanpa memeriksa data dan fakta pendukung".to_string(),
                    "Mengabaikan pandangan atau masukan yang berbeda dari pihak lain".to_string(),
                    "Menelaah situasi secara objektif, memetakan akar masalah, dan merancang alternatif pemecahan yang terukur".to_string(),
                    "Menyerahkan penyelesaian sepenuhnya kepada orang lain tanpa keterlibatan aktif".to_string(),
                ],
                2,
                format!("Pemecahan masalah sistematis menuntut observasi cermat, identifikasi akar persoalan, dan formulasi solusi."),
            ),
            (
                format!("Penerapan etika, integritas, dan kolaborasi positif saat mempelajari materi '{topic}' diwujudkan melalui..."),
                vec![
                    "Memanfaatkan pengetahuan hanya untuk keuntungan pribadi dengan mengabaikan norma bersama".to_string(),
                    "Menolak bekerja sama dengan rekan kelompok yang berbeda latar belakang".to_string(),
                    "Menyampaikan argumen secara sepihak tanpa menghargai etika komunikasi".to_string(),
                    "Menghargai keragaman pendapat, bertanggung jawab atas hasil kerja, dan mengutamakan kemaslahatan bersama".to_string(),
                ],
                3,
                format!("Profil Pelajar Pancasila menekankan integritas, gotong royong, dan akhlak mulia dalam penerapan ilmu."),
            ),
            (
                format!("Langkah reflektif yang paling konstruktif untuk memperdalam pemahaman materi '{topic}' secara berkelanjutan adalah..."),
                vec![
                    "Mengevaluasi proses belajar mandiri, mengidentifikasi ruang pengembangan, dan menindaklanjuti umpan balik".to_string(),
                    "Hanya mempelajari materi saat menjelang waktu evaluasi berkala".to_string(),
                    "Menghindari topik materi yang dirasa membutuhkan konsentrasi lebih".to_string(),
                    "Mengabaikan catatan evaluasi dari guru pengampu".to_string(),
                ],
                0,
                format!("Metakognisi dan evaluasi diri merupakan pilar utama pembelajaran sepanjang hayat."),
            ),
        ]
    };

    let mut result = Vec::with_capacity(count);
    for i in 0..count {
        let base = &base_templates[i % base_templates.len()];
        let q_num = i + 1;
        let mut q_text = base.0.clone();
        if i >= base_templates.len() {
            q_text = if is_english {
                format!("(Item {q_num}) {q_text}")
            } else {
                format!("(Butir {q_num}) {q_text}")
            };
        }
        result.push((q_text, base.1.clone(), base.2, base.3.clone()));
    }
    result
}

#[allow(dead_code)]
pub fn fallback_generate_assignment(
    topic: &str,
    grade_level: &str,
    subject_name: &str,
    assignment_format: Option<&str>,
    num_mcq: usize,
    num_essay: usize,
    difficulty: &str,
    _include_images: bool,
) -> GeneratedAssignmentDto {
    let now_ts = chrono::Utc::now().timestamp_millis();
    let is_english = is_english_subject(subject_name);
    let fmt_upper = assignment_format.unwrap_or("STRUCTURED_QUESTIONS").to_uppercase();
    let is_homework = fmt_upper == "HOMEWORK_PR";
    let is_pure_game = fmt_upper == "INTERACTIVE_GAMES";
    let is_game_mixed = fmt_upper.contains("GAME") && !is_pure_game;

    let safe_image: Option<String> = None;

    let mcq_templates = if is_homework || is_pure_game || num_mcq == 0 {
        Vec::new()
    } else {
        generate_pedagogical_question_templates(subject_name, topic, grade_level, difficulty, num_mcq)
    };
    let mut questions = Vec::new();

    if !is_homework && !is_pure_game && num_mcq > 0 {
        for (idx, (q_text, choices_text, correct_idx, expl)) in mcq_templates.into_iter().enumerate() {
            let choices = choices_text
                .into_iter()
                .enumerate()
                .map(|(c_idx, text)| CbtQuestionChoiceDto {
                    choice_text: text,
                    is_correct: c_idx == correct_idx,
                })
                .collect();

            questions.push(AssignmentQuestionDto {
                id: format!("asg-mcq-{}-{now_ts}", idx + 1),
                question_text: q_text,
                question_type: "MULTIPLE_CHOICE".to_string(),
                points: 10,
                image_url: safe_image.clone(),
                choices,
                interaction_config: None,
                explanation: expl,
            });
        }
    }

    if is_pure_game || is_game_mixed {
        questions.push(build_fallback_matching_question(topic, subject_name, now_ts));
        questions.push(build_fallback_ordering_question(topic, subject_name, now_ts));
        questions.push(build_fallback_fill_blank_question(topic, subject_name, now_ts));
        questions.push(build_fallback_crossword_question(topic, subject_name, now_ts));
    }

    let essay_count = if is_homework {
        num_essay.max(1)
    } else if is_pure_game || is_game_mixed {
        0
    } else {
        num_essay
    };
    let essay_pts = (100 / essay_count.max(1) as i32).max(15);

    let essay_prompts = if is_english {
        [
            format!("Write a clear paragraph in English explaining what you learned about '{topic}' ({subject_name}, {grade_level}), and include at least two real-life examples!"),
            format!("Create a short English dialogue (4-6 lines) featuring key vocabulary and expressions from '{topic}', and briefly explain its communicative purpose."),
            format!("Analyze how mastering vocabulary and expressions related to '{topic}' helps students communicate effectively in everyday English conversations."),
            format!("Write a brief self-reflection in English summarizing the most important expressions you learned in '{topic}' and how you will practice them."),
        ]
    } else {
        [
            format!("Jelaskan pemahaman komprehensif Anda mengenai konsep '{topic}' pada mata pelajaran {subject_name} ({grade_level}). Tuliskan minimal dua contoh penerapan nyata dalam kehidupan sehari-hari!"),
            format!("Lakukan analisis terhadap sebuah permasalahan kontekstual yang berkaitan dengan materi '{topic}'. Uraikan langkah-langkah pemecahan masalah secara terstruktur dan berikan kesimpulan logis!"),
            format!("Susunlah sebuah telaah kritis mengenai tantangan yang dihadapi dalam penguasaan materi '{topic}', serta usulkan ide inovatif untuk mengatasinya!"),
            format!("Buatlah refleksi pembelajaran mendalam mengenai nilai-nilai baru yang Anda peroleh setelah mempelajari '{topic}', dan bagaimana materi ini membentuk cara berpikir kritis Anda!"),
        ]
    };

    for idx in 0..essay_count {
        let prompt_text = essay_prompts[idx % essay_prompts.len()].clone();
        let q_num = questions.len() + 1;
        questions.push(AssignmentQuestionDto {
            id: format!("asg-essay-{}-{now_ts}", idx + 1),
            question_text: if essay_count > essay_prompts.len() {
                if is_english {
                    format!("(Essay {q_num}) {prompt_text}")
                } else {
                    format!("(Uraian {q_num}) {prompt_text}")
                }
            } else {
                prompt_text
            },
            question_type: "ESSAY".to_string(),
            points: essay_pts,
            image_url: None,
            choices: Vec::new(),
            interaction_config: None,
            explanation: if is_english {
                "Scoring Rubric: Full score is awarded for clear English grammar, accurate vocabulary usage, logical ideas, and relevant examples (0 - 100 scale).".to_string()
            } else {
                "Rubrik Penskoran: Skor maksimal diberikan bila siswa menjabarkan konsep secara tepat, argumentasi logis runtut, disertai contoh kontekstual yang relevan (Skala 0 - 100).".to_string()
            },
        });
    }

    if is_english {
        let tasks = vec![
            format!("Task 1: Review the key English vocabulary and sentence patterns for '{topic}' carefully."),
            format!("Task 2: Complete each question and activity below clearly in natural English."),
            format!("Task 3: Proofread your grammar, spelling, and punctuation before submitting."),
        ];

        return GeneratedAssignmentDto {
            title: format!("English Assignment: {topic}"),
            instructions: format!("Assignment Instructions ({grade_level} - {subject_name}):\n1. Read the prompts and key expressions about '{topic}' carefully.\n2. Answer all items clearly in natural English with accurate grammar and vocabulary.\n3. Difficulty level: {difficulty}. Double-check your answers before submitting."),
            assignment_type: if is_homework { "HOMEWORK_PR".to_string() } else { "STRUCTURED_QUESTIONS".to_string() },
            rubric: "Grading Rubric (0 - 100 Scale):\n- 85 - 100: Accurate English vocabulary, clear grammar, well-developed communicative response.\n- 70 - 84: Clear meaning with minor grammatical or spelling errors.\n- 55 - 69: Basic ideas conveyed; needs additional vocabulary and sentence practice.\n- < 55: Needs guided review of core English concepts.".to_string(),
            tasks,
            questions,
        };
    }

    let tasks = vec![
        format!("Tugas 1: Pelajari rangkuman materi pokok '{topic}' dengan seksama."),
        format!("Tugas 2: Kerjakan butir soal terstruktur sesuai instruksi dan rubrik yang ditetapkan."),
        format!("Tugas 3: Lakukan evaluasi mandiri terhadap jawaban Anda sebelum mengumpulkan tugas."),
    ];

    GeneratedAssignmentDto {
        title: format!("Tugas Siswa: {topic}"),
        instructions: format!("Petunjuk Pengerjaan ({grade_level} - {subject_name}):\n1. Bacalah materi tentang '{topic}' dengan teliti.\n2. Jawab setiap butir tugas dan soal dengan sistematis, teliti, dan mengedepankan nalar kritis.\n3. Tingkat kesulitan: {difficulty}. Periksa kembali pekerjaan sebelum diserahkan."),
        assignment_type: if is_homework { "HOMEWORK_PR".to_string() } else { "STRUCTURED_QUESTIONS".to_string() },
        rubric: "Rubrik Penilaian Kurikulum Merdeka (Skor 0 - 100):\n- 85 - 100: Pemahaman konsep akurat, analisis mendalam, argumen runtut.\n- 70 - 84: Konsep tepat, penjelasan jelas, sedikit kekurangan teknis.\n- 55 - 69: Konsep dasar dipahami, membutuhkan penguatan analisis.\n- < 55: Membutuhkan pendampingan remedial dan penguatan konsep dasar.".to_string(),
        tasks,
        questions,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. CBT QUIZ / EXAM GENERATION DTOs & FUNCTION
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CbtQuestionDto {
    pub id: String,
    pub question_text: String,
    #[serde(default)]
    pub question_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    pub choices: Vec<CbtQuestionChoiceDto>,
    pub correct_key: String,
    pub explanation: String,
    pub bloom_level: String,
    pub points: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_config: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct GeneratedCbtQuizDto {
    pub title: String,
    pub description: String,
    pub questions: Vec<CbtQuestionDto>,
}

pub async fn generate_cbt_quiz(
    pool: &sqlx::PgPool,
    topic: &str,
    grade_level: &str,
    subject_name: &str,
    quiz_format: Option<&str>,
    question_types: Option<&[String]>,
    type_counts: Option<&std::collections::HashMap<String, usize>>,
    num_mcq: usize,
    num_essay: usize,
    difficulty: &str,
    include_images: bool,
    material_context: Option<&str>,
) -> Result<GeneratedCbtQuizDto, ApplicationError> {
    let (clean_topic_owned, scope_notes) = extract_clean_assessment_topic(topic);
    let topic = clean_topic_owned.as_str();
    let is_english = is_english_subject(subject_name);
    let subject_guideline = build_subject_pedagogical_instructions(subject_name, grade_level);
    let visual_instructions = build_visual_diagram_prompt_instructions(is_english, include_images);
    let substantive_rules = build_substantive_assessment_rules(
        subject_name,
        grade_level,
        material_context,
        scope_notes.as_deref(),
        is_english,
    );
    let now_ts = chrono::Utc::now().timestamp_millis();

    let variatif_list: Vec<String> = question_types
        .map(|ts| {
            let mut deduped = Vec::new();
            for s in ts {
                let norm = s.trim().to_uppercase();
                if !norm.is_empty() && !deduped.contains(&norm) {
                    deduped.push(norm);
                }
            }
            deduped
        })
        .unwrap_or_default();

    let wants_variatif = !variatif_list.is_empty()
        && variatif_list.iter().any(|t| t != "MULTIPLE_CHOICE" && t != "ESSAY")
        || quiz_format
            .map(|f| f.to_uppercase().contains("VARIATIF"))
            .unwrap_or(false);

    let is_mixed = wants_variatif
        || num_essay > 0
        || quiz_format
            .map(|f| f.to_uppercase() == "MIXED" || f.to_uppercase().contains("CAMPURAN"))
            .unwrap_or(false);
    let total_questions = if is_mixed {
        (num_mcq + num_essay).max(1)
    } else {
        num_mcq.max(1)
    };

    let variatif_schema_rules = if wants_variatif {
        let active_types: Vec<String> = if variatif_list.is_empty() {
            vec![
                "MULTIPLE_CHOICE",
                "TRUE_FALSE_MATRIX",
                "MULTIPLE_SELECT",
                "SHORT_ANSWER",
                "MATCHING",
                "ORDERING",
                "ESSAY",
            ]
            .into_iter()
            .map(String::from)
            .collect()
        } else {
            variatif_list.clone()
        };
        let active_types_str = active_types.join(", ");
        let tf_true = if is_english { "True" } else { "Benar" };
        let tf_false = if is_english { "False" } else { "Salah" };

        let mut schema_lines = Vec::new();
        for t in &active_types {
            match t.as_str() {
                "MULTIPLE_CHOICE" => schema_lines.push(
                    "  - MULTIPLE_CHOICE: 'options' 4 item (A-D) atau 'choices' 4 item, tepat 1 benar, 'interaction_config': {}".to_string(),
                ),
                "TRUE_FALSE_MATRIX" => schema_lines.push(format!(
                    "  - TRUE_FALSE_MATRIX: Sajikan stimulus di 'question_text', lalu isi array 'choices' dengan 3 atau 4 pernyataan: [{{ \"choice_text\": \"Pernyataan 1...\", \"is_correct\": true }}, ...]. Isi 'interaction_config': {{ \"statement_label\": \"Pernyataan\", \"true_label\": \"{tf_true}\", \"false_label\": \"{tf_false}\" }}"
                )),
                "MULTIPLE_SELECT" => schema_lines.push(
                    "  - MULTIPLE_SELECT: Soal PG Kompleks dengan 'choices' 4-5 opsi dimana 2 atau 3 memiliki \"is_correct\": true.".to_string(),
                ),
                "SHORT_ANSWER" => schema_lines.push(
                    "  - SHORT_ANSWER: Isian singkat 1-3 kata atau angka pasti. 'choices': []. WAJIB isi 'interaction_config': { \"accepted_answers\": [\"kunci utama\", \"sinonim\"], \"case_sensitive\": false, \"placeholder\": \"Ketik jawaban singkat...\" }".to_string(),
                ),
                "MATCHING" => schema_lines.push(
                    "  - MATCHING: Menjodohkan. 'question_text' HANYA instruksi singkat (contoh: \"Pasangkan setiap istilah di kiri dengan jawaban yang sesuai di kanan.\"), DILARANG menulis soal PG bertitik-titik \"...\". 'choices': []. WAJIB isi minimal 3 pasangan di 'interaction_config': { \"pairs\": [{\"id\":\"p1\",\"left\":\"Konsep 1\",\"right\":\"Pasangan 1\"},{\"id\":\"p2\",\"left\":\"Konsep 2\",\"right\":\"Pasangan 2\"},{\"id\":\"p3\",\"left\":\"Konsep 3\",\"right\":\"Pasangan 3\"}], \"distractors\": [\"1 pengecoh opsional\"] }".to_string(),
                ),
                "ORDERING" => schema_lines.push(
                    "  - ORDERING: Urutkan 4 tahapan kronologi/algoritma secara tepat. 'question_text' HANYA instruksi tugas, DILARANG KERAS menulis daftar bernomor \"1. ... 2. ...\" di 'question_text'! Masukkan langkah HANYA di 'interaction_config': { \"instruction\": \"Urutkan tahapan secara tepat.\", \"items\": [{\"id\":\"s1\",\"text\":\"Tahap 1\",\"correct_order\":1},{\"id\":\"s2\",\"text\":\"Tahap 2\",\"correct_order\":2},{\"id\":\"s3\",\"text\":\"Tahap 3\",\"correct_order\":3},{\"id\":\"s4\",\"text\":\"Tahap 4\",\"correct_order\":4}] }".to_string(),
                ),
                "ESSAY" => schema_lines.push(
                    "  - ESSAY: Uraian analitis HOTS. 'choices': [], 'interaction_config': { \"rubric\": \"...\" }".to_string(),
                ),
                _ => {}
            }
        }

        let per_type_quota_text = if let Some(tc) = type_counts {
            let lines: Vec<String> = active_types
                .iter()
                .filter_map(|t| {
                    let cnt = tc.get(t).copied().unwrap_or(0);
                    if cnt > 0 {
                        Some(format!("  * {t}: TEPAT {cnt} butir"))
                    } else {
                        None
                    }
                })
                .collect();
            if lines.is_empty() {
                format!("- Distribusi seimbang untuk: [{active_types_str}] hingga total {total_questions} butir.")
            } else {
                format!("Kuota TEPAT per jenis soal:\n{}", lines.join("\n"))
            }
        } else {
            format!("- Distribusi merata dari tipe-tipe berikut: [{active_types_str}] hingga total {total_questions} butir.")
        };

        format!(
            "\nVARIATIF AKM ASSESSMENT MODE (WAJIB PATUH TIPE & JUMLAH):\n{per_type_quota_text}\n- ATURAN KETAT: DILARANG menyertakan question_type di luar [{active_types_str}].\n- Skema WAJIB per question_type terpilih:\n{}",
            schema_lines.join("\n")
        )
    } else {
        String::new()
    };

    let composition_instruction = if wants_variatif {
        format!(
            "Susun TEPAT {total_questions} butir soal CBT AKM variatif sesuai rincian jenis soal berikut.\n{variatif_schema_rules}"
        )
    } else if is_english {
        if is_mixed {
            format!(
                r#"CBT EXAM COMPOSITION RULES (MIXED MULTIPLE CHOICE & ESSAY — ALL IN ENGLISH):
- Multiple Choice Count: EXACTLY {num_mcq} items ('question_type': 'MULTIPLE_CHOICE').
  Each MCQ item MUST have 4 English options A, B, C, D, correct_key ('A', 'B', 'C', or 'D'), and an English explanation.
- Essay Count: EXACTLY {num_essay} items ('question_type': 'ESSAY').
  Each Essay item MUST include an English scoring rubric in 'explanation' and empty choices.
- Total length of 'questions' MUST be EXACTLY {total_questions} items ({num_mcq} MCQ + {num_essay} Essay)."#
            )
        } else {
            format!(
                r#"CBT EXAM COMPOSITION RULES (100% MULTIPLE CHOICE — ALL IN ENGLISH):
- Multiple Choice Count: EXACTLY {total_questions} items ('question_type': 'MULTIPLE_CHOICE').
  Each question MUST have 4 English options A, B, C, D, correct_key ('A', 'B', 'C', or 'D'), and an English explanation.
- Total length of 'questions' MUST be EXACTLY {total_questions} items."#
            )
        }
    } else if is_mixed {
        format!(
            r#"ATURAN KOMPOSISI SOAL CBT (CAMPURAN PG & ESSAY):
- Jumlah Soal Pilihan Ganda (PG): TEPAT {num_mcq} butir ('question_type': 'MULTIPLE_CHOICE').
  Setiap butir PG WAJIB memiliki 4 pilihan A, B, C, D dengan kunci jawaban correct_key ('A', 'B', 'C', atau 'D') dan penjelasan.
- Jumlah Soal Uraian / Essay: TEPAT {num_essay} butir ('question_type': 'ESSAY').
  Setiap butir Essay WAJIB memiliki rubrik pedoman penskoran di 'explanation', dan bagian 'options'/'choices' dikosongkan.
- Total butir dalam array 'questions' WAJIB TEPAT {total_questions} butir ({num_mcq} PG dan {num_essay} Essay). DILARANG KERAS mengurangi jumlah soal!"#
        )
    } else {
        format!(
            r#"ATURAN KOMPOSISI SOAL CBT (FULL PILIHAN GANDA):
- Jumlah Soal Pilihan Ganda (PG): TEPAT {total_questions} butir ('question_type': 'MULTIPLE_CHOICE').
  Setiap butir soal memiliki 4 pilihan A, B, C, D dengan kunci jawaban correct_key ('A', 'B', 'C', atau 'D') dan pembahasan ilmiah.
- Total butir dalam array 'questions' WAJIB TEPAT {total_questions} butir. DILARANG KERAS hanya membuat 1 atau 2 soal!"#
        )
    };

    let active_example_types: Vec<&str> = if wants_variatif && !variatif_list.is_empty() {
        variatif_list.iter().map(String::as_str).take(2).collect()
    } else if is_mixed && num_essay > 0 && num_mcq == 0 {
        vec!["ESSAY"]
    } else if is_mixed && num_essay > 0 {
        vec!["MULTIPLE_CHOICE", "ESSAY"]
    } else {
        vec!["MULTIPLE_CHOICE"]
    };
    let build_json_sample_item = |q_type: &str, idx_num: usize, eng: bool| -> String {
        match q_type {
            "SHORT_ANSWER" => {
                if eng {
                    format!(
                        r#"    {{
      "id": "q{idx_num}",
      "question_text": "Write a concise short-answer question requiring a 1-3 word/number answer...",
      "question_type": "SHORT_ANSWER",
      "choices": [],
      "interaction_config": {{
        "accepted_answers": ["exact answer", "synonym"],
        "case_sensitive": false,
        "placeholder": "Type short answer..."
      }},
      "explanation": "Concise English explanation proving the accepted answer...",
      "bloom_level": "C2",
      "points": 10
    }}"#
                    )
                } else {
                    format!(
                        r#"    {{
      "id": "q{idx_num}",
      "question_text": "Tuliskan pertanyaan isian singkat yang jawabannya pasti (1-3 kata atau angka)...",
      "question_type": "SHORT_ANSWER",
      "choices": [],
      "interaction_config": {{
        "accepted_answers": ["jawaban singkat utama", "sinonim/variasi"],
        "case_sensitive": false,
        "placeholder": "Ketik jawaban singkat..."
      }},
      "explanation": "Penjelasan singkat yang membuktikan kunci jawaban isian singkat...",
      "bloom_level": "C2",
      "points": 10
    }}"#
                    )
                }
            }
            "TRUE_FALSE_MATRIX" => format!(
                r#"    {{
      "id": "q{idx_num}",
      "question_text": "{}",
      "question_type": "TRUE_FALSE_MATRIX",
      "choices": [
        {{ "choice_text": "{}", "is_correct": true }},
        {{ "choice_text": "{}", "is_correct": false }},
        {{ "choice_text": "{}", "is_correct": true }}
      ],
      "interaction_config": {{
        "statement_label": "{}",
        "true_label": "{}",
        "false_label": "{}"
      }},
      "explanation": "{}",
      "bloom_level": "C3",
      "points": 10
    }}"#,
                if eng { "Determine whether each statement below is True or False." } else { "Tentukan apakah setiap pernyataan berikut Benar atau Salah." },
                if eng { "Statement 1..." } else { "Pernyataan 1..." },
                if eng { "Statement 2..." } else { "Pernyataan 2..." },
                if eng { "Statement 3..." } else { "Pernyataan 3..." },
                if eng { "Statement" } else { "Pernyataan" },
                if eng { "True" } else { "Benar" },
                if eng { "False" } else { "Salah" },
                if eng { "Explanation for each statement..." } else { "Pembahasan untuk setiap pernyataan..." },
            ),
            "MULTIPLE_SELECT" => format!(
                r#"    {{
      "id": "q{idx_num}",
      "question_text": "{}",
      "question_type": "MULTIPLE_SELECT",
      "choices": [
        {{ "choice_text": "Opsi 1", "is_correct": true }},
        {{ "choice_text": "Opsi 2", "is_correct": true }},
        {{ "choice_text": "Opsi 3", "is_correct": false }},
        {{ "choice_text": "Opsi 4", "is_correct": false }}
      ],
      "interaction_config": {{}},
      "explanation": "{}",
      "bloom_level": "C4",
      "points": 10
    }}"#,
                if eng { "Select all correct statements below (more than one answer)." } else { "Pilih semua pernyataan yang benar berikut ini (lebih dari satu jawaban)." },
                if eng { "Explanation of the correct statements..." } else { "Pembahasan pernyataan yang benar..." },
            ),
            "MATCHING" => format!(
                r#"    {{
      "id": "q{idx_num}",
      "question_text": "{}",
      "question_type": "MATCHING",
      "choices": [],
      "interaction_config": {{
        "pairs": [
          {{ "id": "p1", "left": "Premis 1", "right": "Pasangan 1" }},
          {{ "id": "p2", "left": "Premis 2", "right": "Pasangan 2" }},
          {{ "id": "p3", "left": "Premis 3", "right": "Pasangan 3" }}
        ]
      }},
      "explanation": "{}",
      "bloom_level": "C3",
      "points": 10
    }}"#,
                if eng { "Match each item on the left with its correct partner on the right." } else { "Pasangkan setiap istilah di kiri dengan penjelasan yang tepat di kanan." },
                if eng { "Rationale for each pair..." } else { "Pembahasan pasangan yang tepat..." },
            ),
            "ORDERING" => format!(
                r#"    {{
      "id": "q{idx_num}",
      "question_text": "{}",
      "question_type": "ORDERING",
      "choices": [],
      "interaction_config": {{
        "instruction": "{}",
        "items": [
          {{ "id": "s1", "text": "Tahap 1", "correct_order": 1 }},
          {{ "id": "s2", "text": "Tahap 2", "correct_order": 2 }},
          {{ "id": "s3", "text": "Tahap 3", "correct_order": 3 }}
        ]
      }},
      "explanation": "{}",
      "bloom_level": "C3",
      "points": 10
    }}"#,
                if eng { "Arrange the steps below in the correct order." } else { "Urutkan langkah-langkah berikut secara tepat dari awal hingga akhir." },
                if eng { "Arrange from first to last." } else { "Urutkan dari tahap pertama hingga akhir." },
                if eng { "Rationale for the sequence..." } else { "Penjelasan urutan langkah yang benar..." },
            ),
            "ESSAY" => format!(
                r#"    {{
      "id": "q{idx_num}",
      "question_text": "{}",
      "question_type": "ESSAY",
      "choices": [],
      "interaction_config": {{ "rubric": "{}" }},
      "explanation": "{}",
      "bloom_level": "C4",
      "points": 20
    }}"#,
                if eng { "Analytical open-ended essay question..." } else { "Pertanyaan uraian analitis kontekstual..." },
                if eng { "Key points expected in student's answer..." } else { "Poin utama jawaban yang diharapkan..." },
                if eng { "Model answer and scoring guide..." } else { "Pedoman jawaban dan rubrik penskoran..." },
            ),
            _ => format!(
                r#"    {{
      "id": "q{idx_num}",
      "question_text": "{}",
      "question_type": "MULTIPLE_CHOICE",
      "options": {{
        "A": "{}",
        "B": "{}",
        "C": "{}",
        "D": "{}"
      }},
      "correct_key": "B",
      "explanation": "{}",
      "bloom_level": "C3",
      "points": 10
    }}"#,
                if eng { "Clear contextual English question..." } else { "Teks butir soal pilihan ganda yang jelas dan kontekstual..." },
                if eng { "Option A" } else { "Pilihan A" },
                if eng { "Option B" } else { "Pilihan B" },
                if eng { "Option C" } else { "Pilihan C" },
                if eng { "Option D" } else { "Pilihan D" },
                if eng { "Concise explanation proving why B is correct..." } else { "Pembuktian langkah logis mengapa B benar dan A/C/D salah..." },
            ),
        }
    };
    let dynamic_samples_json = active_example_types
        .iter()
        .enumerate()
        .map(|(i, qt)| build_json_sample_item(qt, i + 1, is_english))
        .collect::<Vec<_>>()
        .join(",\n");
    let has_mcq_in_batch = !wants_variatif
        || variatif_list.is_empty()
        || variatif_list.iter().any(|t| t == "MULTIPLE_CHOICE");
    let mcq_balance_rule_en = if has_mcq_in_batch {
        "\n- Distribute correct_key evenly across 'A', 'B', 'C', and 'D' for MULTIPLE_CHOICE items."
    } else {
        ""
    };
    let mcq_balance_rule_id = if has_mcq_in_batch {
        "\n- Kunci jawaban PG (correct_key) harus didistribusikan secara acak dan seimbang antara 'A', 'B', 'C', dan 'D'."
    } else {
        ""
    };

    let prompt = if is_english {
        format!(
            r#"You are a school CBT exam author designing official English assessments.
Create EXACTLY {total_questions} DISTINCT, DYNAMIC English questions for {grade_level} subject "{subject_name}" on topic: "{topic}", difficulty: {difficulty} (Batch ID: {now_ts}).

{subject_guideline}
{substantive_rules}

{composition_instruction}
{visual_instructions}

CRITICAL REQUIREMENTS:
- EVERY text field (title, description, question_text, options/choices, interaction_config, and explanation) MUST be written 100% in natural English (ZERO Indonesian words).
- 'questions' MUST contain EXACTLY {total_questions} unique items matching ONLY the requested question_type(s).{mcq_balance_rule_en}

Output MUST be pure JSON matching this schema:
{{
  "title": "CBT Question Set: {topic}",
  "description": "CBT assessment with {total_questions} English questions on {topic} ({subject_name}).",
  "questions": [
{dynamic_samples_json}
  ]
}}

Output ONLY pure JSON with no extra text."#
        )
    } else {
        let assessment_logic_guard = build_assessment_logic_guardrail(subject_name);
        format!(
            r#"Anda adalah tim pembuat bank soal ujian CBT resmi sekolah (Kurikulum Merdeka) spesialis mata pelajaran {subject_name}.
Buatkan TEPAT {total_questions} butir soal yang BERBEDA, SAHIH SECARA LOGIKA, DINAMIS, dan BERVARIASI untuk jenjang {grade_level} mata pelajaran {subject_name} dengan topik: "{topic}" tingkat kesulitan: {difficulty} (ID Batch: {now_ts}).

{subject_guideline}
{substantive_rules}

{assessment_logic_guard}

{composition_instruction}
{visual_instructions}

PENTING & WAJIB:
- Array 'questions' HARUS BERISI TEPAT {total_questions} BUTIR SOAL LENGKAP yang 100% sesuai tipe soal diminta.
- Setiap soal harus unik, kontekstual, non-ambigu, dan menguji pemahaman nyata mata pelajaran {subject_name} pada materi {topic}.
- Lakukan verifikasi jawaban terlebih dahulu dan tuliskan pembuktian lengkapnya di 'explanation' agar kunci jawaban 100% cocok dengan pembahasan.{mcq_balance_rule_id}

Format output HARUS berupa JSON murni dengan skema:
{{
  "title": "Paket Soal CBT: {topic}",
  "description": "Ujian CBT {total_questions} butir soal materi {topic} ({subject_name}).",
  "questions": [
{dynamic_samples_json}
  ]
}}

Output HANYA JSON tanpa teks pembuka atau penutup."#
        )
    };

    let is_bahasa_indo = subject_name.to_ascii_lowercase().contains("indonesia");
    let system_prompt = if is_english {
        "You are a professional English CBT exam author producing 100% English question banks in strict valid JSON with zero Indonesian and logically verified answer keys."
    } else if is_bahasa_indo {
        "You are a professional Indonesian Language (Bahasa Indonesia) CBT exam author producing logically verified JSON question banks strictly adhering to PUEBI / EYD V and KBBI grammar rules."
    } else {
        "You are a professional Indonesian Kurikulum Merdeka CBT exam author producing subject-isolated, logically verified JSON question banks in exact requested question_type schemas with complete step-by-step explanations matching every answer key."
    };

    #[derive(Deserialize)]
    struct RawQuizResponse {
        title: Option<serde_json::Value>,
        description: Option<serde_json::Value>,
        #[serde(default)]
        questions: Vec<serde_json::Value>,
    }

    let default_pts = (100 / total_questions.max(1) as i32).max(5);
    let mut parsed_title: Option<String> = None;
    let mut parsed_desc: Option<String> = None;
    let mut raw_batches_q_vals: Vec<Vec<serde_json::Value>> = Vec::new();
    let mut questions: Vec<CbtQuestionDto> = Vec::new();
    let mut prompt_by_qid: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut seen_stems: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_ai_error: Option<String> = None;

    for attempt in 0..=2usize {
        let current_count = questions.len();
        if current_count >= total_questions && attempt > 0 {
            break;
        }
        let need_now = total_questions.saturating_sub(current_count).max(1);
        let attempt_prompt = if attempt == 0 {
            prompt.clone()
        } else {
            let need_hint = if wants_variatif {
                if let Some(tc) = type_counts {
                    let deficits: Vec<String> = variatif_list
                        .iter()
                        .filter_map(|t| {
                            let want = tc.get(t).copied().unwrap_or(0);
                            let have = questions
                                .iter()
                                .filter(|q| {
                                    q.question_type
                                        .as_deref()
                                        .unwrap_or("")
                                        .eq_ignore_ascii_case(t)
                                })
                                .count();
                            let miss = want.saturating_sub(have);
                            if miss > 0 {
                                Some(format!("{miss} {t}"))
                            } else {
                                None
                            }
                        })
                        .collect();
                    if deficits.is_empty() {
                        format!("{need_now} butir soal BARU")
                    } else {
                        deficits.join(", ")
                    }
                } else {
                    format!("{need_now} butir soal BARU")
                }
            } else if is_mixed {
                let cur_mcq = questions
                    .iter()
                    .filter(|q| q.question_type.as_deref() != Some("ESSAY"))
                    .count();
                let cur_essay = questions
                    .iter()
                    .filter(|q| q.question_type.as_deref() == Some("ESSAY"))
                    .count();
                let miss_mcq = num_mcq.saturating_sub(cur_mcq);
                let miss_essay = num_essay.saturating_sub(cur_essay);
                format!("{miss_mcq} butir MULTIPLE_CHOICE dan {miss_essay} butir ESSAY")
            } else {
                format!("{need_now} butir soal BARU")
            };
            let existing_preview: Vec<String> = questions
                .iter()
                .map(|q| q.question_text.chars().take(90).collect::<String>())
                .take(10)
                .collect();
            let avoid_section = if existing_preview.is_empty() {
                String::new()
            } else {
                format!("\nDILARANG MENGULANG butir soal yang sudah ada:\n- {}", existing_preview.join("\n- "))
            };
            format!(
                "{prompt}\n\nPERINGATAN RETRY/PELENGKAP (Pass {attempt}): Hasilkan TEPAT {need_hint} yang substantif (BUKAN template meta-generik!) dalam JSON valid sesuai skema.{avoid_section}"
            )
        };

        let messages = vec![
            ChatMessage {
                role: "system",
                content: system_prompt,
            },
            ChatMessage {
                role: "user",
                content: &attempt_prompt,
            },
        ];

        let raw = match call_nvidia_nim(messages, if attempt == 0 { 0.25 } else { 0.32 }, 6400).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("call_nvidia_nim attempt {attempt} failed for CBT quiz '{topic}': {e}");
                last_ai_error = Some(format!("{e:?}"));
                continue;
            }
        };
        let cleaned = extract_clean_json(&raw);
        let sanitized = sanitize_json_control_chars(cleaned);

        let batch_q_vals = match serde_json::from_str::<RawQuizResponse>(&sanitized) {
            Ok(p) => {
                if parsed_title.is_none() {
                    parsed_title = p.title.map(|v| json_value_to_string(&v)).filter(|s| !s.is_empty());
                }
                if parsed_desc.is_none() {
                    parsed_desc = p.description.map(|v| json_value_to_string(&v)).filter(|s| !s.is_empty());
                }
                p.questions
            }
            Err(e) => {
                tracing::warn!("CBT Quiz JSON parse failed on attempt {attempt} ({e}); attempting partial object recovery.");
                if parsed_title.is_none() {
                    parsed_title = recover_json_string_field(&sanitized, "title");
                }
                if parsed_desc.is_none() {
                    parsed_desc = recover_json_string_field(&sanitized, "description");
                }
                let recovered = recover_questions_array_objects(&sanitized);
                if recovered.is_empty() {
                    last_ai_error = Some(format!("JSON parse error: {e}"));
                }
                recovered
            }
        };

        if batch_q_vals.is_empty() {
            continue;
        }
        raw_batches_q_vals.push(batch_q_vals);

        // Normalize newly fetched batch immediately so count checks reflect valid, non-hallucinated items
        if let Some(latest_vals) = raw_batches_q_vals.pop() {
            for q_val in latest_vals {
                let idx = questions.len();
        let q_text_raw = q_val
            .get("question_text")
            .or_else(|| q_val.get("text"))
            .map(json_value_to_string)
            .unwrap_or_default();
        let q_text = clean_question_stem(&q_text_raw);
        if q_text.trim().is_empty() {
            continue;
        }

        let explicit_type = q_val
            .get("question_type")
            .and_then(|v| v.as_str())
            .map(|s| s.to_uppercase());

        let mut choices: Vec<CbtQuestionChoiceDto> = Vec::new();
        let mut correct_key = q_val
            .get("correct_key")
            .and_then(|k| k.as_str())
            .unwrap_or("A")
            .trim()
            .to_uppercase();

        let raw_choices_val = q_val
            .get("options")
            .or_else(|| q_val.get("choices"))
            .or_else(|| q_val.get("pilihan"))
            .or_else(|| q_val.get("opsi"));

        if let Some(opts) = raw_choices_val {
            if let Some(map) = opts.as_object() {
                let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
                entries.sort_by_key(|(k, _)| k.trim().to_uppercase());
                for (key, val) in entries {
                    let k_upper = key.trim().to_uppercase();
                    let is_correct = k_upper == correct_key;
                    let clean_val = clean_choice_text(&json_value_to_string(val));
                    if !clean_val.trim().is_empty() {
                        choices.push(CbtQuestionChoiceDto {
                            choice_text: clean_val,
                            is_correct,
                        });
                    }
                }
            } else if let Some(arr) = opts.as_array() {
                for (c_idx, c_item) in arr.iter().enumerate() {
                    let letter = ((b'A' + (c_idx as u8).min(25)) as char).to_string();
                    let c_text_raw = if let Some(obj) = c_item.as_object() {
                        obj.get("choice_text")
                            .or_else(|| obj.get("text"))
                            .or_else(|| obj.get("statement"))
                            .map(json_value_to_string)
                            .unwrap_or_else(|| json_value_to_string(c_item))
                    } else {
                        json_value_to_string(c_item)
                    };
                    let is_correct = if let Some(obj) = c_item.as_object() {
                        obj.get("is_correct")
                            .or_else(|| obj.get("isCorrect"))
                            .and_then(|b| b.as_bool())
                            .unwrap_or(letter == correct_key)
                    } else {
                        letter == correct_key
                    };
                    let clean_val = clean_choice_text(&c_text_raw);
                    if !clean_val.trim().is_empty() {
                        choices.push(CbtQuestionChoiceDto {
                            choice_text: clean_val,
                            is_correct,
                        });
                    }
                }
            }
        }

        let norm_explicit = explicit_type.as_deref().unwrap_or("MULTIPLE_CHOICE");
        let mut resolved_qtype = match norm_explicit {
            "TRUE_FALSE_MATRIX" | "TRUE_FALSE" | "BENAR_SALAH" | "MATRIX_TF" => "TRUE_FALSE_MATRIX",
            "MULTIPLE_SELECT" | "MULTI_SELECT" | "PG_KOMPLEKS" | "CHECKBOX" => "MULTIPLE_SELECT",
            "SHORT_ANSWER" | "ISIAN_SINGKAT" | "FILL_BLANK" => "SHORT_ANSWER",
            "MATCHING" | "MENJODOHKAN" => "MATCHING",
            "ORDERING" | "URUTAN" | "SEQUENCE" => "ORDERING",
            "ESSAY" | "URAIAN" => "ESSAY",
            _ => {
                if !choices.is_empty() {
                    "MULTIPLE_CHOICE"
                } else {
                    "ESSAY"
                }
            }
        };

        let mut clean_q_text_base = q_text.clone();
        let mut cfg_map: serde_json::Map<String, serde_json::Value> = q_val
            .get("interaction_config")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();

        if resolved_qtype == "ORDERING" {
            let mut items_vec: Vec<serde_json::Value> = cfg_map
                .get("items")
                .or_else(|| q_val.get("items"))
                .or_else(|| q_val.get("steps"))
                .or_else(|| cfg_map.get("steps"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .filter_map(|(s_idx, item)| {
                            let step_text = if let Some(s) = item.as_str() {
                                s.trim().to_string()
                            } else {
                                item.get("text")
                                    .or_else(|| item.get("step"))
                                    .or_else(|| item.get("label"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string()
                            };
                            if step_text.is_empty() {
                                return None;
                            }
                            let id = item
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("s-{idx}-{}", s_idx + 1));
                            let order = item
                                .get("correct_order")
                                .or_else(|| item.get("order"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or((s_idx + 1) as i64);
                            Some(serde_json::json!({
                                "id": id,
                                "text": step_text,
                                "correct_order": order
                            }))
                        })
                        .collect()
                })
                .unwrap_or_default();

            let mut extracted_numbered: Vec<String> = Vec::new();
            let mut lead_lines: Vec<String> = Vec::new();
            for line in clean_q_text_base.lines() {
                let t = line.trim();
                let maybe_step = t
                    .strip_prefix("- ")
                    .or_else(|| t.strip_prefix("• "))
                    .or_else(|| {
                        let dot_pos = t.find('.').or_else(|| t.find(')'))?;
                        if dot_pos > 0 && dot_pos <= 2 && t[..dot_pos].chars().all(|c| c.is_ascii_digit()) {
                            Some(t[dot_pos + 1..].trim())
                        } else {
                            None
                        }
                    });
                if let Some(step_s) = maybe_step.map(str::trim).filter(|s| !s.is_empty()) {
                    extracted_numbered.push(step_s.to_string());
                } else {
                    lead_lines.push(line.to_string());
                }
            }

            if items_vec.len() < 2 && extracted_numbered.len() >= 2 {
                items_vec = extracted_numbered
                    .iter()
                    .enumerate()
                    .map(|(s_idx, text)| {
                        serde_json::json!({
                            "id": format!("s-{idx}-{}", s_idx + 1),
                            "text": text,
                            "correct_order": s_idx + 1
                        })
                    })
                    .collect();
            }
            if items_vec.len() >= 2 && extracted_numbered.len() >= 2 {
                let stripped = lead_lines.join("\n").trim().to_string();
                if stripped.len() >= 8 {
                    clean_q_text_base = stripped;
                }
            }
            if items_vec.len() >= 2 {
                cfg_map.insert("items".to_string(), serde_json::Value::Array(items_vec));
                choices.clear();
                correct_key = String::new();
            } else {
                resolved_qtype = "ESSAY";
                cfg_map.remove("items");
            }
        } else if resolved_qtype == "MATCHING" {
            let mut pairs_vec: Vec<serde_json::Value> = cfg_map
                .get("pairs")
                .or_else(|| q_val.get("pairs"))
                .or_else(|| q_val.get("matches"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .filter_map(|(p_idx, p)| {
                            let left = p
                                .get("left")
                                .or_else(|| p.get("premise"))
                                .or_else(|| p.get("term"))
                                .or_else(|| p.get("question"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            let right = p
                                .get("right")
                                .or_else(|| p.get("match"))
                                .or_else(|| p.get("definition"))
                                .or_else(|| p.get("answer"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            if left.is_empty() || right.is_empty() {
                                return None;
                            }
                            let id = p
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("p-{idx}-{}", p_idx + 1));
                            Some(serde_json::json!({ "id": id, "left": left, "right": right }))
                        })
                        .collect()
                })
                .unwrap_or_default();

            if pairs_vec.len() < 2 && choices.len() >= 2 {
                let recovered: Vec<serde_json::Value> = choices
                    .iter()
                    .enumerate()
                    .filter_map(|(c_idx, c)| {
                        let sep = ["->", "→", "=>", "::", ":"]
                            .iter()
                            .find_map(|d| c.choice_text.split_once(d));
                        let (l, r) = sep?;
                        let lt = l.trim();
                        let rt = r.trim();
                        if lt.is_empty() || rt.is_empty() {
                            return None;
                        }
                        Some(serde_json::json!({
                            "id": format!("p-{idx}-{}", c_idx + 1),
                            "left": lt,
                            "right": rt
                        }))
                    })
                    .collect();
                if recovered.len() >= 2 {
                    pairs_vec = recovered;
                }
            }

            if pairs_vec.len() >= 2 {
                cfg_map.insert("pairs".to_string(), serde_json::Value::Array(pairs_vec));
                choices.clear();
                correct_key = String::new();
            } else if choices.len() >= 2 {
                resolved_qtype = if choices.iter().filter(|c| c.is_correct).count() > 1 {
                    "MULTIPLE_SELECT"
                } else {
                    "MULTIPLE_CHOICE"
                };
            } else {
                resolved_qtype = "ESSAY";
                cfg_map.remove("pairs");
            }
        } else if resolved_qtype == "SHORT_ANSWER" {
            let mut accepted: Vec<String> = Vec::new();
            let push_from_val = |val: &serde_json::Value, dst: &mut Vec<String>| {
                if let Some(arr) = val.as_array() {
                    for item in arr {
                        let s = json_value_to_string(item);
                        let t = s.trim();
                        if !t.is_empty() && !dst.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                            dst.push(t.to_string());
                        }
                    }
                } else if let Some(s) = val.as_str() {
                    for part in s.split([';', '|']) {
                        let t = part.trim();
                        if !t.is_empty() && !dst.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                            dst.push(t.to_string());
                        }
                    }
                } else if val.is_number() {
                    let s = val.to_string();
                    if !dst.iter().any(|x| x.eq_ignore_ascii_case(&s)) {
                        dst.push(s);
                    }
                }
            };

            for key in [
                "accepted_answers",
                "correct_answers",
                "answers",
                "answer",
                "correct_answer",
                "kunci_jawaban",
                "jawaban",
                "expected_answer",
            ] {
                if let Some(v) = cfg_map.get(key) {
                    push_from_val(v, &mut accepted);
                }
                if accepted.is_empty() {
                    if let Some(v) = q_val.get(key) {
                        push_from_val(v, &mut accepted);
                    }
                }
            }
            if accepted.is_empty() {
                if let Some(ck) = q_val.get("correct_key").and_then(|v| v.as_str()) {
                    let t = ck.trim();
                    let is_single_mcq_letter = t.len() == 1
                        && matches!(t.to_ascii_uppercase().as_str(), "A" | "B" | "C" | "D" | "E");
                    if !t.is_empty() && !is_single_mcq_letter {
                        accepted.push(t.to_string());
                    }
                }
            }
            if accepted.is_empty() && !choices.is_empty() {
                if let Some(marked) = choices.iter().find(|c| c.is_correct) {
                    if !marked.choice_text.trim().is_empty() {
                        accepted.push(marked.choice_text.trim().to_string());
                    }
                } else if choices.len() == 1 && !choices[0].choice_text.trim().is_empty() {
                    accepted.push(choices[0].choice_text.trim().to_string());
                }
            }
            if !accepted.is_empty() {
                cfg_map.insert(
                    "accepted_answers".to_string(),
                    serde_json::Value::Array(
                        accepted.into_iter().map(serde_json::Value::String).collect(),
                    ),
                );
                cfg_map
                    .entry("case_sensitive".to_string())
                    .or_insert(serde_json::Value::Bool(false));
                cfg_map
                    .entry("placeholder".to_string())
                    .or_insert(serde_json::Value::String(
                        if is_english {
                            "Type short answer..."
                        } else {
                            "Ketik jawaban singkat..."
                        }
                        .to_string(),
                    ));
                choices.clear();
                correct_key = String::new();
            } else {
                resolved_qtype = "ESSAY";
                cfg_map.remove("accepted_answers");
            }
        }

        // Enforce choice uniqueness, strictly 1 correct answer for PG, and >= 2 for PG Kompleks
        if resolved_qtype == "MULTIPLE_CHOICE" || resolved_qtype == "MULTIPLE_SELECT" {
            let mut deduped: Vec<CbtQuestionChoiceDto> = Vec::with_capacity(choices.len());
            let mut seen_texts = std::collections::HashSet::new();
            for c in choices {
                let norm = c.choice_text.trim().to_lowercase();
                if norm.is_empty() || !seen_texts.insert(norm) {
                    continue;
                }
                deduped.push(c);
            }
            choices = deduped;
        }

        if resolved_qtype == "MULTIPLE_CHOICE" {
            if choices.len() < 2 {
                continue;
            }
            let true_count = choices.iter().filter(|c| c.is_correct).count();
            let winner_idx = if true_count == 1 {
                choices.iter().position(|c| c.is_correct).unwrap_or(0)
            } else {
                let key_idx = match correct_key.as_str() {
                    "B" if choices.len() > 1 => Some(1),
                    "C" if choices.len() > 2 => Some(2),
                    "D" if choices.len() > 3 => Some(3),
                    "E" if choices.len() > 4 => Some(4),
                    "A" => Some(0),
                    _ => None,
                };
                key_idx
                    .or_else(|| choices.iter().position(|c| c.is_correct))
                    .unwrap_or(0)
            };
            for (c_idx, c) in choices.iter_mut().enumerate() {
                c.is_correct = c_idx == winner_idx;
            }
            correct_key = ((b'A' + (winner_idx as u8).min(25)) as char).to_string();
        } else if resolved_qtype == "MULTIPLE_SELECT" {
            let true_count = choices.iter().filter(|c| c.is_correct).count();
            if true_count == 1 && choices.len() >= 2 {
                resolved_qtype = "MULTIPLE_CHOICE";
            } else if true_count == choices.len() && choices.len() >= 3 {
                if let Some(last) = choices.last_mut() {
                    last.is_correct = false;
                }
            } else if true_count == 0 && choices.len() >= 3 {
                choices[0].is_correct = true;
                choices[1].is_correct = true;
            }
        } else if resolved_qtype == "ESSAY" {
            choices.clear();
            correct_key = String::new();
        }

        let is_essay = resolved_qtype == "ESSAY";
        let question_type = resolved_qtype.to_string();
        let interaction_config = if cfg_map.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(cfg_map))
        };

        let explanation = q_val
            .get("explanation")
            .map(json_value_to_string)
            .unwrap_or_default();
        let bloom_level = q_val
            .get("bloom_level")
            .and_then(|b| b.as_str())
            .unwrap_or("C3")
            .to_string();
        let points = q_val
            .get("points")
            .and_then(|p| p.as_i64())
            .map(|p| p as i32)
            .unwrap_or(if is_essay { 20 } else { default_pts });

        let q_id = format!("gen-q-{}-{}", idx + 1, now_ts);
        if include_images {
            if let Some(vis_prompt) = extract_question_flux_prompt(&q_val) {
                prompt_by_qid.insert(q_id.clone(), vis_prompt);
            }
        }
        let clean_q_text_base = strip_leaked_diagram_bracket_tag(&clean_q_text_base);
        let clean_q_text = if is_english {
            clean_q_text_base
        } else {
            normalize_ai_indonesian_typos(&clean_q_text_base)
        };
        let normalized_choices: Vec<CbtQuestionChoiceDto> = choices
            .into_iter()
            .map(|mut c| {
                if !is_english {
                    c.choice_text = normalize_ai_indonesian_typos(&c.choice_text);
                }
                c
            })
            .collect();
        let clean_explanation = if is_english {
            explanation
        } else {
            normalize_ai_indonesian_typos(&explanation)
        };

        if is_hallucinated_meta_question(&clean_q_text, &normalized_choices) {
            continue;
        }
        if !variatif_list.is_empty() && !variatif_list.contains(&question_type.trim().to_uppercase()) {
            continue;
        }
        let stem_key: String = clean_q_text.trim().to_lowercase().chars().take(120).collect();
        if !seen_stems.insert(stem_key) {
            continue;
        }

        questions.push(CbtQuestionDto {
            id: q_id,
            question_text: clean_q_text,
            question_type: Some(question_type),
            image_url: None,
            choices: normalized_choices,
            correct_key,
            explanation: clean_explanation,
            bloom_level,
            points,
            interaction_config,
        });
            }
        }

        // Check if we already satisfied target quota cleanly
        let reached_target = if wants_variatif {
            if let Some(tc) = type_counts {
                variatif_list.iter().all(|t| {
                    let want = tc.get(t).copied().unwrap_or(0);
                    let have = questions
                        .iter()
                        .filter(|q| q.question_type.as_deref().unwrap_or("").eq_ignore_ascii_case(t))
                        .count();
                    have >= want
                })
            } else {
                questions.len() >= total_questions
            }
        } else if is_mixed {
            let have_mcq = questions.iter().filter(|q| q.question_type.as_deref() != Some("ESSAY")).count();
            let have_essay = questions.iter().filter(|q| q.question_type.as_deref() == Some("ESSAY")).count();
            have_mcq >= num_mcq && have_essay >= num_essay
        } else {
            questions.len() >= total_questions
        };

        if reached_target {
            break;
        }
    }

    if questions.is_empty() {
        tracing::error!("AI failed to generate valid CBT questions for '{topic}': {:?}", last_ai_error);
        return Err(ApplicationError::Internal(format!(
            "Layanan AI gagal menyusun butir soal valid untuk topik '{topic}'. Silakan coba ulangi beberapa saat lagi (sistem menolak menyisipkan soal template generik agar mutu ujian terjaga)."
        )));
    }

    // ── Enforce Exact Allowed Types & Target Caps (Zero Boilerplate Padding) ──
    if !variatif_list.is_empty() {
        questions.retain(|q| {
            let qt = q
                .question_type
                .as_deref()
                .unwrap_or("MULTIPLE_CHOICE")
                .trim()
                .to_uppercase();
            variatif_list.contains(&qt)
        });
    }

    if wants_variatif {
        if let Some(tc) = type_counts {
            let mut kept = Vec::new();
            let mut per_type_counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for q in questions {
                let qt = q
                    .question_type
                    .clone()
                    .unwrap_or_else(|| "MULTIPLE_CHOICE".to_string())
                    .to_uppercase();
                let limit = tc.get(&qt).copied().unwrap_or(0);
                let cur = per_type_counts.get(&qt).copied().unwrap_or(0);
                if limit == 0 || cur < limit {
                    per_type_counts.insert(qt, cur + 1);
                    kept.push(q);
                }
            }
            questions = kept;
        }
        questions.truncate(total_questions);
    } else if is_mixed {
        let mut final_mcqs: Vec<CbtQuestionDto> = Vec::new();
        let mut final_essays: Vec<CbtQuestionDto> = Vec::new();

        for q in questions {
            if q.question_type.as_deref() != Some("ESSAY") {
                final_mcqs.push(q);
            } else {
                final_essays.push(q);
            }
        }

        final_mcqs.truncate(num_mcq);
        final_essays.truncate(num_essay);

        questions = final_mcqs;
        questions.extend(final_essays);
    } else {
        questions.truncate(total_questions);
    }

    if include_images {
        attach_flux_images_concurrently(
            pool,
            &mut questions,
            &prompt_by_qid,
            subject_name,
            topic,
            grade_level,
        )
        .await;
    }

    // Strip orphaned visual lead-ins ("Perhatikan gambar berikut...") on questions without an image
    for q in &mut questions {
        if q.image_url.is_none() {
            q.question_text = strip_orphaned_visual_lead(&q.question_text);
        }
    }

    let title_str = parsed_title
        .filter(|t| !is_suspicious_section_header_title(t))
        .unwrap_or_else(|| {
            if is_english {
                format!("CBT Question Set: {topic}")
            } else {
                format!("Paket Soal CBT: {topic}")
            }
        });
    let desc_str = parsed_desc.unwrap_or_else(|| {
        if is_english {
            format!("CBT assessment with {} questions on {topic} ({subject_name}).", questions.len())
        } else {
            format!("Ujian CBT {} butir soal materi {topic} ({subject_name}).", questions.len())
        }
    });

    Ok(GeneratedCbtQuizDto {
        title: title_str,
        description: desc_str,
        questions,
    })
}

#[allow(dead_code)]
pub fn fallback_generate_cbt_quiz(
    topic: &str,
    grade_level: &str,
    subject_name: &str,
    quiz_format: Option<&str>,
    num_mcq: usize,
    num_essay: usize,
    difficulty: &str,
    _include_images: bool,
) -> GeneratedCbtQuizDto {
    let now_ts = chrono::Utc::now().timestamp_millis();
    let is_english = is_english_subject(subject_name);
    let is_mixed = num_essay > 0
        || quiz_format
            .map(|f| f.to_uppercase() == "MIXED" || f.to_uppercase().contains("CAMPURAN"))
            .unwrap_or(false);
    let total_questions = if is_mixed { num_mcq + num_essay } else { num_mcq };
    let default_pts = (100 / total_questions.max(1) as i32).max(5);

    let templates = generate_pedagogical_question_templates(subject_name, topic, grade_level, difficulty, num_mcq);
    let key_labels = ["A", "B", "C", "D"];
    let bloom_levels = ["C2", "C3", "C4", "C3", "C4"];

    let mut questions = Vec::new();

    for (idx, (q_text, choices_text, correct_idx, expl)) in templates.into_iter().enumerate() {
        let choices = choices_text
            .into_iter()
            .enumerate()
            .map(|(c_idx, text)| CbtQuestionChoiceDto {
                choice_text: text,
                is_correct: c_idx == correct_idx,
            })
            .collect();

        questions.push(CbtQuestionDto {
            id: format!("cbt-q-{}-{now_ts}", idx + 1),
            question_text: q_text,
            question_type: Some("MULTIPLE_CHOICE".to_string()),
            image_url: None,
            choices,
            correct_key: key_labels[correct_idx % 4].to_string(),
            explanation: expl,
            bloom_level: bloom_levels[idx % bloom_levels.len()].to_string(),
            points: default_pts,
            interaction_config: None,
        });
    }

    if is_mixed && num_essay > 0 {
        let essay_prompts = if is_english {
            [
                format!("Analyze and explain clearly in English how key concepts of '{topic}' ({subject_name}) apply to everyday communication for {grade_level} students!"),
                format!("Write a short English dialogue or paragraph demonstrating accurate use of vocabulary and sentence patterns from '{topic}'."),
                format!("Reflect in English on the main ideas of '{topic}' and summarize two practical communication strategies you can use."),
            ]
        } else {
            [
                format!("Analisis dan uraikan secara mendalam bagaimana prinsip utama '{topic}' ({subject_name}) diterapkan dalam memecahkan masalah nyata bagi siswa {grade_level}!"),
                format!("Berdasarkan materi '{topic}', jelaskan hubungan sebab-akibat antar-komponen utama dan berikan satu studi kasus konkret beserta pembahasannya!"),
                format!("Evaluasilah kelebihan dan tantangan dalam penerapan konsep '{topic}' serta rumuskan rekomendasi solusi yang inovatif dan terukur!"),
            ]
        };

        for idx in 0..num_essay {
            let prompt = essay_prompts[idx % essay_prompts.len()].clone();
            let q_num = questions.len() + 1;
            questions.push(CbtQuestionDto {
                id: format!("cbt-essay-{}-{now_ts}", idx + 1),
                question_text: if num_essay > essay_prompts.len() {
                    if is_english {
                        format!("(Essay {q_num}) {prompt}")
                    } else {
                        format!("(Uraian {q_num}) {prompt}")
                    }
                } else {
                    prompt
                },
                question_type: Some("ESSAY".to_string()),
                image_url: None,
                choices: Vec::new(),
                correct_key: "ESSAY".to_string(),
                explanation: if is_english {
                    "Scoring Rubric: Full score awarded for accurate English expression, strong comprehension, and coherent supporting details.".to_string()
                } else {
                    "Rubrik Penskoran: Skor penuh diberikan bila jawaban memuat analisis konsep akurat, argumentasi logis runtut, dan bukti/contoh aplikatif yang valid.".to_string()
                },
                bloom_level: "C4".to_string(),
                points: 20,
                interaction_config: None,
            });
        }
    }

    GeneratedCbtQuizDto {
        title: if is_english {
            format!("CBT Question Set: {topic}")
        } else {
            format!("Paket Soal CBT: {topic}")
        },
        description: if is_english {
            format!("CBT exam with {total_questions} English questions on {topic} ({subject_name}), {grade_level} ({difficulty}).")
        } else {
            format!("Ujian CBT {total_questions} butir soal materi {topic} ({subject_name}) jenjang {grade_level} ({difficulty}).")
        },
        questions,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. STUDENT & AT-RISK ANALYTICS DTOs & FUNCTION
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct StudentAnalyticsInsightDto {
    pub student_id: Uuid,
    pub student_name: String,
    pub summary: String,
    pub strengths: Vec<String>,
    pub areas_for_improvement: Vec<String>,
    pub recommendations: Vec<String>,
    pub risk_level: String, // "RENDAH" | "SEDANG" | "TINGGI"
}

pub async fn generate_student_analytics(
    student_id: Uuid,
    student_name: &str,
    grade_level: &str,
    attendance_pct: f64,
    avg_score: f64,
    uncompleted_tasks: i64,
) -> Result<StudentAnalyticsInsightDto, ApplicationError> {
    let prompt = format!(
        r#"Anda adalah asisten konselor akademik AI berbasis analitik data siswa.
Analisis profil siswa berikut:
- Nama: {student_name}
- Jenjang: {grade_level}
- Tingkat Kehadiran: {attendance_pct:.1}%
- Rata-rata Nilai Kuis/Ujian: {avg_score:.1} / 100
- Tugas/Modul Belum Selesai: {uncompleted_tasks} tugas

Buatkan diagnosis analitik & rekomendasi tindakan untuk wali kelas dan orang tua.
Format output HARUS berupa JSON murni dengan skema:
{{
  "summary": "Ringkasan kondisi performa akademik siswa 2 kalimat.",
  "strengths": ["Kekuatan 1", "Kekuatan 2"],
  "areas_for_improvement": ["Hal yang perlu ditingkatkan 1", "Hal yang perlu ditingkatkan 2"],
  "recommendations": ["Saran tindakan guru/ortu 1", "Saran tindakan 2"],
  "risk_level": "RENDAH / SEDANG / TINGGI"
}}

Output HANYA JSON tanpa teks lain."#
    );

    let messages = vec![
        ChatMessage {
            role: "system",
            content: "You are an educational analytics counselor producing strict JSON insights.",
        },
        ChatMessage {
            role: "user",
            content: &prompt,
        },
    ];

    let raw = call_nvidia_nim(messages, 0.3, 1200).await?;
    let cleaned = extract_clean_json(&raw);

    #[derive(Deserialize)]
    struct RawAnalytics {
        summary: String,
        strengths: Vec<String>,
        areas_for_improvement: Vec<String>,
        recommendations: Vec<String>,
        risk_level: String,
    }

    let parsed: RawAnalytics = serde_json::from_str(cleaned).map_err(|e| {
        ApplicationError::Domain(DomainError::Validation(format!(
            "Invalid AI Analytics JSON: {e}"
        )))
    })?;

    Ok(StudentAnalyticsInsightDto {
        student_id,
        student_name: student_name.to_string(),
        summary: parsed.summary,
        strengths: parsed.strengths,
        areas_for_improvement: parsed.areas_for_improvement,
        recommendations: parsed.recommendations,
        risk_level: parsed.risk_level.to_uppercase(),
    })
}

/// Parses raw exam text (extracted from PDF / Word / TXT) into structured CBT quiz questions & answer keys.
pub async fn parse_quiz_document_from_text(
    raw_text: &str,
    file_name: Option<&str>,
    subject_hint: Option<&str>,
    grade_level_hint: Option<&str>,
) -> Result<GeneratedCbtQuizDto, ApplicationError> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return Err(ApplicationError::Domain(DomainError::Validation(
            "Teks naskah soal kosong".to_string(),
        )));
    }

    // Safely truncate at valid UTF-8 boundary around 22,000 bytes so request stays within model context.
    let truncated = if trimmed.len() > 22_000 {
        let mut end = 22_000;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        &trimmed[..end]
    } else {
        trimmed
    };

    let fn_hint = file_name.unwrap_or("naskah-ujian");
    let sub_hint = subject_hint.unwrap_or("Umum");
    let grade_hint = grade_level_hint.unwrap_or("Semua Jenjang");

    let prompt = format!(
        r#"Anda adalah parser naskah soal ujian CBT profesional Indonesia.
Tugas Anda: ekstrak seluruh butir soal beserta pilihan jawaban (jika pilihan ganda) dan KUNCI JAWABAN secara akurat dari teks dokumen berikut.

Metadata opsional:
- Nama file: {fn_hint}
- Mata pelajaran: {sub_hint}
- Jenjang/Kelas: {grade_hint}

ATURAN EKSTRAKSI KETAT:
1. Jangan mengarang soal baru; ekstrak hanya soal yang benar-benar ada di teks dokumen!
2. Jika ada bagian "KUNCI JAWABAN" di awal/tengah/akhir dokumen atau tabel kunci, cocokkan kunci tersebut ke nomor soal yang sesuai, lalu jangan masukkan blok daftar kunci menjadi teks soal.
3. Jika ada penanda seperti `[CORRECT_HINT]`, `(BENAR)`, `Kunci: A`, `Jawaban: C`, atau `*A.` pada opsi, tandai pilihan yang sesuai dengan `is_correct: true` dan isi `correct_key` (mis. "A", "B", "C", "D", atau "E"), lalu bersihkan penanda tersebut dari teks opsi/soal.
4. Bersihkan awalan huruf opsi ("A. ", "B) ") dari `choice_text`.
5. Untuk soal Uraian/Essay (tanpa opsi A-E), isi `question_type: "ESSAY"`, `choices: []`, dan isi `correct_key` dengan ringkasan kunci/pedoman penskoran jika tersedia.
6. Bagi poin secara wajar atau gunakan bobot dari naskah jika tertulis (mis. total mendekati 100 atau default 10).

Format output WAJIB berupa JSON murni tanpa markdown/komentar tambahan:
{{
  "title": "Judul ujian dari dokumen atau nama file",
  "description": "Deskripsi singkat mata pelajaran ujian",
  "questions": [
    {{
      "id": "q-doc-1",
      "question_text": "Pertanyaan lengkap soal",
      "question_type": "MULTIPLE_CHOICE",
      "choices": [
        {{ "choice_text": "Pilihan A", "is_correct": false }},
        {{ "choice_text": "Pilihan B", "is_correct": true }}
      ],
      "correct_key": "B",
      "explanation": "Pembahasan/kunci jika tertulis di dokumen atau kosong",
      "bloom_level": "C2",
      "points": 10
    }}
  ]
}}

TEKS DOKUMEN NASKAH SOAL:
\"\"\"
{truncated}
\"\"\"

Output HANYA JSON valid."#
    );

    let messages = vec![
        ChatMessage {
            role: "system",
            content: "You are a precise exam document parser that extracts existing Indonesian school questions, options, and answer keys into strict valid JSON.",
        },
        ChatMessage {
            role: "user",
            content: &prompt,
        },
    ];

    let raw = call_nvidia_nim(messages, 0.1, 4500).await?;
    let cleaned = extract_clean_json(&raw);

    let json_candidate = if let Ok(v) = serde_json::from_str::<GeneratedCbtQuizDto>(cleaned) {
        v
    } else if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
        serde_json::from_str::<GeneratedCbtQuizDto>(&cleaned[start..=end]).map_err(|e| {
            ApplicationError::Domain(DomainError::Validation(format!(
                "AI mengembalikan struktur JSON parser soal tidak valid: {e}"
            )))
        })?
    } else {
        return Err(ApplicationError::Domain(DomainError::Validation(
            "AI tidak menghasilkan JSON hasil ekstraksi soal.".to_string(),
        )));
    };

    let now_ts = chrono::Utc::now().timestamp_millis();
    let total_q = json_candidate.questions.len().max(1);
    let default_pts = ((100.0 / total_q as f64).round() as i32).max(1);

    let normalized_questions: Vec<CbtQuestionDto> = json_candidate
        .questions
        .into_iter()
        .enumerate()
        .filter(|(_, q)| !q.question_text.trim().is_empty())
        .map(|(idx, mut q)| {
            if q.id.trim().is_empty() {
                q.id = format!("q-doc-{}-{now_ts}", idx + 1);
            }
            if q.points <= 0 {
                q.points = default_pts;
            }
            if q.bloom_level.trim().is_empty() {
                q.bloom_level = "C2".to_string();
            }
            let is_essay = q.choices.is_empty()
                || q.question_type
                    .as_deref()
                    .map(|t| t.eq_ignore_ascii_case("ESSAY"))
                    .unwrap_or(false);
            if is_essay {
                q.question_type = Some("ESSAY".to_string());
                q.choices.clear();
            } else {
                q.question_type = Some("MULTIPLE_CHOICE".to_string());
                let key_upper = q.correct_key.trim().to_uppercase();
                let key_idx = key_upper
                    .chars()
                    .next()
                    .and_then(|c| ('A'..='E').position(|letter| letter == c));

                let already_has_true = q.choices.iter().any(|c| c.is_correct);
                if !already_has_true {
                    if let Some(k_idx) = key_idx {
                        if let Some(choice) = q.choices.get_mut(k_idx) {
                            choice.is_correct = true;
                        }
                    }
                } else if q.correct_key.trim().is_empty() {
                    if let Some(pos) = q.choices.iter().position(|c| c.is_correct) {
                        if let Some(letter) = ['A', 'B', 'C', 'D', 'E'].get(pos) {
                            q.correct_key = letter.to_string();
                        }
                    }
                }
            }
            q
        })
        .collect();

    Ok(GeneratedCbtQuizDto {
        title: if json_candidate.title.trim().is_empty() {
            format!("Ujian Impor: {fn_hint}")
        } else {
            json_candidate.title
        },
        description: if json_candidate.description.trim().is_empty() {
            format!("Hasil ekstraksi otomatis dari dokumen {fn_hint}")
        } else {
            json_candidate.description
        },
        questions: normalized_questions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_legacy_brand_typos_and_latex_dots() {
        let input = "NASKAH CAPAI PEMBELAJARAN (CP)\n\
            4. SKELETASI SKEMA PEMBELAJARAN\n\
            Gurunya: Siapkan alat rumpun nilai dan LMS SchoolOS.\n\
            5. ASSESMEN Formatif: 4.899 \\dots 4.989 dan 1.000 \\ldots 2.000\n\
            📚**Sumber:** Akselerasi Edu";
        let normalized = normalize_ai_indonesian_typos(input);
        assert!(normalized.contains("CAPAIAN PEMBELAJARAN (CP)"));
        assert!(normalized.contains("KERANGKA SKEMA PEMBELAJARAN"));
        assert!(normalized.contains("Guru: Siapkan alat bantu nilai tempat"));
        assert!(normalized.contains("LMS Akselerasi Edu"));
        assert!(normalized.contains("5. ASESMEN Formatif: 4.899 ... 4.989 dan 1.000 ... 2.000"));
        assert!(normalized.contains("📚 **Sumber:** Akselerasi Edu"));
        assert!(!normalized.contains("SchoolOS"));
        assert!(!normalized.contains("\\dots"));
    }

    #[test]
    fn normalizes_rpp_v2_typos_and_duplicate_sumber_headers() {
        let input = "✅ CAPAian PEMBELAJARAN (CP)\n\
            💡 PENDEKARAN PEMAHAMAN BERMAKNA\n\
            Stimulus Peminat: Pak Budi merapikan buku di rak rakannya dengan penyajian visual atau verba.\n\
            Majoritas siswa pakai batu tangan atau tali keriting.\n\
            Teknik: Tes/Tes Akhir Modul. Tindak lanjut: remedial pengayaan.\n\
            Alasan: tidak memerlukan pinjaman melintang.\n\n\
            ### 📚 Sumber:\n\n\
            📚 **Sumber:** Kurikulum Merdeka BSKAP";
        let normalized = normalize_ai_indonesian_typos(input);
        assert!(normalized.contains("CAPAIAN PEMBELAJARAN (CP)"));
        assert!(normalized.contains("💡 PEMAHAMAN BERMAKNA"));
        assert!(normalized.contains("Stimulus Pembelajaran:"));
        assert!(normalized.contains("rak bukunya"));
        assert!(normalized.contains("visual atau verbal."));
        assert!(normalized.contains("Mayoritas siswa pakai blok nilai tempat atau kartu bilangan."));
        assert!(normalized.contains("Teknik: Tes Tertulis Akhir Modul."));
        assert!(!normalized.contains("remedial pengayaan"));
        assert!(!normalized.contains("pinjaman melintang"));
        assert_eq!(normalized.matches("Sumber:").count(), 1);
    }

    #[test]
    fn cleans_polluted_topic_detects_meta_hallucinations_and_recovers_truncated_json() {
        let dirty = "Materi: Rangkuman Bahasa Indonesia Kelas 5 Bab 1: Aku yang Unik. — Sumatif Akhir Semester (SAS/PAS) cakupan 6 Bulan Terakhir (25 Mei 2026 - 25 Nov 2026) (Bagian 2/4) | Cakupan: SAS / PAS (6 Bulan)";
        let (clean, scope) = extract_clean_assessment_topic(dirty);
        assert_eq!(clean, "Rangkuman Bahasa Indonesia Kelas 5 Bab 1: Aku yang Unik");
        assert!(scope.as_deref().unwrap_or("").contains("SAS / PAS"));
        assert!(!clean.contains("Bagian 2/4"));
        assert!(!clean.contains("Cakupan:"));

        assert!(is_hallucinated_meta_question(
            "Konsep fundamental yang menjadi inti bahasan materi 'Bab 1' adalah...",
            &[]
        ));
        assert!(is_hallucinated_meta_question(
            "Ciri utama yang menandai penguasaan kompetensi tingkat Mudah pada materi 'Bab 1'...",
            &[]
        ));
        assert!(!is_hallucinated_meta_question(
            "Sinonim kata 'unik' dalam kalimat 'Rani memiliki hobi yang unik' adalah...",
            &[]
        ));

        let truncated = r#"{"title":"Ujian Bab 1","questions":[{"id":"q1","question_text":"Apa arti imbuhan pe- pada kata penyabar?","question_type":"MULTIPLE_CHOICE"},{"id":"q2","question_text":"Terpotong"#;
        let recovered = recover_questions_array_objects(truncated);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].get("id").and_then(|v| v.as_str()), Some("q1"));
        assert_eq!(
            recover_json_string_field(truncated, "title").as_deref(),
            Some("Ujian Bab 1")
        );
    }

    #[test]
    fn enforces_per_subject_isolation_rules_and_strict_mcq_normalization() {
        let ipas_rules = build_subject_pedagogical_instructions(
            "Ilmu Pengetahuan Alam dan Sosial (IPAS)",
            "Paket A Kelas 4",
        );
        assert!(ipas_rules.contains("IPAS"));
        assert!(ipas_rules.contains("ISOLASI MATA PELAJARAN KETAT"));
        assert!(!ipas_rules.contains("ATURAN WAJIB MAPEL (INFORMATIKA"));

        let math_rules = build_subject_pedagogical_instructions("Matematika (Umum)", "Paket A Kelas 4");
        assert!(math_rules.contains("MATEMATIKA"));
        assert!(!math_rules.contains("INFORMATIKA"));

        let ppkn_rules = build_subject_pedagogical_instructions("Pendidikan Pancasila", "Paket A Kelas 4");
        assert!(ppkn_rules.contains("PENDIDIKAN PANCASILA / PPKN"));
        assert!(ppkn_rules.contains("KUALITAS SOAL KASUS SIKAP"));

        let eng_rules = build_subject_pedagogical_instructions("Bahasa Inggris", "Paket B (Setara SMP)");
        assert!(eng_rules.contains("100% IN NATURAL ENGLISH"));
        assert!(eng_rules.contains("STRICT SUBJECT ISOLATION"));

        // CamelCase isCorrect must NOT silently fall back to index 0 (choice A)
        let camel_q = serde_json::json!({
            "choices": [
                { "text": "A. 10", "isCorrect": false },
                { "text": "B. 25", "isCorrect": false },
                { "text": "C. 42", "isCorrect": true },
                { "text": "D. 50", "isCorrect": false }
            ]
        });
        let norm_camel = extract_and_normalize_assignment_choices(&camel_q);
        assert_eq!(norm_camel.len(), 4);
        assert_eq!(norm_camel[2].choice_text, "42");
        assert!(norm_camel[2].is_correct);
        assert_eq!(norm_camel.iter().filter(|c| c.is_correct).count(), 1);

        // correct_key fallback + deduplication + clamping multiple is_correct to 1
        let keyed_q = serde_json::json!({
            "correct_key": "B",
            "choices": [
                { "choice_text": "A. Alpha" },
                { "choice_text": "B. Beta" },
                { "choice_text": "C. beta" },
                { "choice_text": "D. Gamma" }
            ]
        });
        let norm_keyed = extract_and_normalize_assignment_choices(&keyed_q);
        assert_eq!(norm_keyed.len(), 3);
        assert_eq!(norm_keyed[1].choice_text, "Beta");
        assert!(norm_keyed[1].is_correct);
        assert_eq!(norm_keyed.iter().filter(|c| c.is_correct).count(), 1);

        assert!(is_suspicious_section_header_title("A. Pilihan Ganda (Nomor 1–30)"));
        assert!(!is_suspicious_section_header_title("SAS / PAS (6 Bulan) • Bahasa Indonesia"));
    }
}
