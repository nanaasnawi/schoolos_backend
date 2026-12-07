-- 20261207000000_close_kbm_semester_1_asas.sql
-- Tutup jadwal KBM reguler untuk Semester 1 (ASAS 2026/2027) secara terstruktur
-- tanpa menghapus template class_schedules maupun data pembelajaran/penilaian.

ALTER TABLE academic_years
    ADD COLUMN IF NOT EXISTS kbm_is_closed BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS kbm_closed_semester SMALLINT,
    ADD COLUMN IF NOT EXISTS kbm_closed_reason TEXT,
    ADD COLUMN IF NOT EXISTS kbm_closed_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS kbm_closed_by UUID;

-- Tandai Tahun Ajaran aktif yang sedang berjalan pada Semester 1 sebagai KBM ditutup (masa ASAS)
UPDATE academic_years
SET
    kbm_is_closed = TRUE,
    kbm_closed_semester = current_semester,
    kbm_closed_reason = COALESCE(
        NULLIF(TRIM(kbm_closed_reason), ''),
        'Ujian ASAS Semester 1 (2026/2027) — Jadwal KBM Semester 1 ditutup'
    ),
    kbm_closed_at = COALESCE(kbm_closed_at, NOW()),
    updated_at = NOW()
WHERE deleted_at IS NULL
  AND is_active = TRUE
  AND current_semester = 1
  AND kbm_is_closed = FALSE;

-- Batalkan sesi KBM terjadwal otomatis mulai tanggal ASAS (2026-12-07) ke depan
-- yang belum dimulai guru dan belum memiliki presensi siswa agar tidak memicu auto-Alpa/overdue.
UPDATE learning_sessions ls
SET
    status = 'cancelled',
    notes = COALESCE(
        NULLIF(TRIM(ls.notes), ''),
        'Ditutup otomatis: Jadwal KBM Semester 1 ditutup (Ujian ASAS)'
    ),
    updated_at = NOW()
WHERE ls.deleted_at IS NULL
  AND COALESCE(ls.session_type, 'scheduled') = 'scheduled'
  AND ls.session_date >= DATE '2026-12-07'
  AND ls.started_at IS NULL
  AND COALESCE(NULLIF(TRIM(ls.topic), ''), '') = ''
  AND ls.status IN ('scheduled', 'active', 'completed')
  AND EXISTS (
      SELECT 1
      FROM academic_years ay
      WHERE ay.tenant_id = ls.tenant_id
        AND ay.deleted_at IS NULL
        AND ay.is_active = TRUE
        AND ay.current_semester = 1
        AND ay.kbm_is_closed = TRUE
  )
  AND NOT EXISTS (
      SELECT 1
      FROM session_attendances sa
      WHERE sa.session_id = ls.id
  );
