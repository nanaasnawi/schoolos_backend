-- 20261207000000_close_kbm_semester_1_asas_down.sql
-- Rollback penutupan jadwal KBM Semester 1 (ASAS)

UPDATE learning_sessions
SET
    status = 'scheduled',
    notes = NULL,
    updated_at = NOW()
WHERE deleted_at IS NULL
  AND status = 'cancelled'
  AND notes = 'Ditutup otomatis: Jadwal KBM Semester 1 ditutup (Ujian ASAS)'
  AND session_date >= DATE '2026-12-07'
  AND started_at IS NULL;

ALTER TABLE academic_years
    DROP COLUMN IF EXISTS kbm_closed_by,
    DROP COLUMN IF EXISTS kbm_closed_at,
    DROP COLUMN IF EXISTS kbm_closed_reason,
    DROP COLUMN IF EXISTS kbm_closed_semester,
    DROP COLUMN IF EXISTS kbm_is_closed;
