-- Step 3 (Dashboard + Analytics v1): persist the delivery goal a campaign is paced against.
-- The guardrails in `sc_core::ad_rules` already reject a paced daily-only goal, and the
-- 1-minute pacing loop reads `overall_goal` to compute its probability. Additive only
-- (expand -> migrate -> contract), so older workers keep running against this schema.

ALTER TABLE campaigns
    ADD COLUMN IF NOT EXISTS overall_goal BIGINT,
    ADD COLUMN IF NOT EXISTS daily_goal   BIGINT,
    ADD COLUMN IF NOT EXISTS paced        BOOLEAN NOT NULL DEFAULT FALSE;

ALTER TABLE campaigns
    ADD CONSTRAINT campaigns_goal_non_negative
    CHECK (
        (overall_goal IS NULL OR overall_goal >= 0)
        AND (daily_goal IS NULL OR daily_goal >= 0)
    );

ALTER TABLE campaigns
    ADD CONSTRAINT campaigns_daily_only_goal_cannot_pace
    CHECK (NOT (paced AND overall_goal IS NULL AND daily_goal IS NOT NULL));
