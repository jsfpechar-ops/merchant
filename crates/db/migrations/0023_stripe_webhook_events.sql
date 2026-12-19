ALTER TABLE merchant_subscriptions
    ADD COLUMN stripe_last_event_id TEXT,
    ADD COLUMN stripe_last_event_created TIMESTAMPTZ;

ALTER TABLE merchant_subscriptions
    ADD CONSTRAINT merchant_subscriptions_stripe_event_cursor_check CHECK (
        (stripe_last_event_id IS NULL AND stripe_last_event_created IS NULL)
        OR
        (stripe_last_event_id IS NOT NULL AND stripe_last_event_created IS NOT NULL)
    );

CREATE TABLE stripe_webhook_events (
    event_id           TEXT PRIMARY KEY,
    tenant_id          BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    event_type         TEXT NOT NULL,
    event_created      TIMESTAMPTZ NOT NULL,
    processed_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    applied            BOOLEAN NOT NULL,
    reconciled_status  TEXT NOT NULL CHECK (
        reconciled_status IN ('trialing', 'active', 'past_due', 'canceled')
    )
);

CREATE INDEX stripe_webhook_events_tenant_created
    ON stripe_webhook_events (tenant_id, event_created DESC);

ALTER TABLE stripe_webhook_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE stripe_webhook_events FORCE ROW LEVEL SECURITY;
CREATE POLICY stripe_webhook_events_tenant_isolation ON stripe_webhook_events
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT SELECT, INSERT, UPDATE ON stripe_webhook_events TO sc_app;
    END IF;
END
$$;
