-- P1-04 (docs/audit/REMEDIATION.md): durable Shoptet snapshot jobs.
--
-- A `job:finished` webhook used to be acknowledged before any durable handoff, so a
-- restart between the HTTP 200 and the detached download lost the finished snapshot
-- permanently (Shoptet has no reason to redeliver). The webhook now persists one
-- deduplicated row per (tenant, shop, provider job id) *before* acknowledging, and
-- sc-workers claims queued rows through the SECURITY DEFINER helper below.
--
-- The table keeps FORCE ROW LEVEL SECURITY like every other tenant-scoped table.
-- The claim helper is the only cross-tenant read path: it resets jobs a crashed
-- worker left in `processing` back to `queued` (bounded by `max_attempts`) and
-- claims the oldest queued rows with SKIP LOCKED so concurrent workers never
-- double-process a job.

CREATE TABLE IF NOT EXISTS shoptet_snapshot_jobs (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    job_id      TEXT NOT NULL,
    status      TEXT NOT NULL DEFAULT 'queued'
                CHECK (status IN ('queued', 'processing', 'done', 'failed')),
    attempts    INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 5,
    last_error  TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    started_at  TIMESTAMPTZ,
    finished_at TIMESTAMPTZ,
    UNIQUE (tenant_id, shop_id, job_id)
);

CREATE INDEX IF NOT EXISTS shoptet_snapshot_jobs_queue_idx
    ON shoptet_snapshot_jobs (status, created_at)
    WHERE status IN ('queued', 'processing');

ALTER TABLE shoptet_snapshot_jobs ENABLE ROW LEVEL SECURITY;
ALTER TABLE shoptet_snapshot_jobs FORCE ROW LEVEL SECURITY;
CREATE POLICY shoptet_snapshot_jobs_tenant_isolation ON shoptet_snapshot_jobs
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

-- Claims up to p_limit queued snapshot jobs for processing. Jobs a crashed worker
-- left in `processing` for longer than p_stale_after are returned to `queued` first
-- (unless they already exhausted max_attempts, which marks them `failed`), so a
-- restart never strands a finished snapshot. The UPDATE ... WHERE id IN (SELECT
-- ... FOR UPDATE SKIP LOCKED) shape lets concurrent workers claim disjoint sets.
CREATE OR REPLACE FUNCTION sc_claim_shoptet_snapshot_jobs(
    p_limit INTEGER,
    p_stale_after INTERVAL
)
RETURNS TABLE (
    id BIGINT,
    tenant_id BIGINT,
    shop_id BIGINT,
    job_id TEXT,
    attempts INTEGER
)
LANGUAGE sql
VOLATILE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    WITH stale AS (
        UPDATE shoptet_snapshot_jobs j
        SET status = CASE WHEN j.attempts >= j.max_attempts THEN 'failed' ELSE 'queued' END,
            last_error = CASE WHEN j.attempts >= j.max_attempts
                              THEN COALESCE(j.last_error, 'exhausted attempts after a worker crash')
                              ELSE j.last_error END,
            finished_at = CASE WHEN j.attempts >= j.max_attempts THEN NOW() ELSE NULL END,
            updated_at = NOW()
        WHERE j.status = 'processing'
          AND j.started_at < NOW() - p_stale_after
        RETURNING j.id
    ),
    claimed AS (
        SELECT j.id
        FROM shoptet_snapshot_jobs j
        WHERE j.status = 'queued'
          AND j.attempts < j.max_attempts
        ORDER BY j.created_at ASC
        LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 50), 1)
        FOR UPDATE SKIP LOCKED
    )
    UPDATE shoptet_snapshot_jobs j
    SET status = 'processing',
        attempts = j.attempts + 1,
        started_at = NOW(),
        updated_at = NOW()
    WHERE j.id IN (SELECT id FROM claimed)
    RETURNING j.id, j.tenant_id, j.shop_id, j.job_id, j.attempts;
$$;

REVOKE ALL ON FUNCTION sc_claim_shoptet_snapshot_jobs(INTEGER, INTERVAL) FROM PUBLIC;

-- Runtime-role EXECUTE, conditional on the role existing so local dev (single
-- superuser) and CI both apply the full sequence (same pattern as 0020).
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT EXECUTE ON FUNCTION sc_claim_shoptet_snapshot_jobs(INTEGER, INTERVAL) TO sc_app;
    END IF;
END
$$;
