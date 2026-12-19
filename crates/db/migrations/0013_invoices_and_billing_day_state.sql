-- Step 5d: immutable sponsor invoices and append-only billing-day lifecycle tracking.
-- `usage_snapshots` and `billing_ledger` remain strictly immutable / append-only.
CREATE TABLE invoices (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id         BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id      BIGINT NOT NULL REFERENCES sponsors(id) ON DELETE RESTRICT,
    invoice_number  TEXT NOT NULL,
    period_start    DATE NOT NULL,
    period_end      DATE NOT NULL,
    subtotal_minor  BIGINT NOT NULL CHECK (subtotal_minor >= 0),
    credits_minor   BIGINT NOT NULL DEFAULT 0 CHECK (credits_minor >= 0),
    total_minor     BIGINT NOT NULL CHECK (total_minor >= 0),
    currency        CHAR(3) NOT NULL,
    issued_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, sponsor_id, period_start, period_end),
    UNIQUE (tenant_id, invoice_number),
    CHECK (period_end >= period_start)
);

CREATE TABLE invoice_lines (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    invoice_id      BIGINT NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
    line_kind       TEXT NOT NULL CHECK (line_kind IN ('usage_charge', 'credit', 'adjustment')),
    reference_id    TEXT NOT NULL,
    description     TEXT NOT NULL,
    amount_minor    BIGINT NOT NULL,
    currency        CHAR(3) NOT NULL
);

-- Append-only status log of the `BillingDayState` machine. A row is never updated or deleted, so
-- the path a shop-day took to `frozen` (and to `credited`) is always reconstructible.
CREATE TABLE billing_day_closures (
    id             BIGSERIAL PRIMARY KEY,
    tenant_id      BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id        BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id     BIGINT NOT NULL REFERENCES sponsors(id) ON DELETE RESTRICT,
    billing_day    DATE NOT NULL,
    from_state     TEXT NOT NULL,
    to_state       TEXT NOT NULL,
    event          TEXT NOT NULL,
    recorded_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX billing_day_closures_lookup
    ON billing_day_closures (tenant_id, shop_id, sponsor_id, billing_day, recorded_at);

-- One `credit` per deterministic reference: a re-run of the late-IVT credit job can never
-- double-credit a sponsor, even if two workers race.
CREATE UNIQUE INDEX billing_ledger_credit_reference_once
    ON billing_ledger (tenant_id, reference_id)
    WHERE entry_type = 'credit';

CREATE UNIQUE INDEX invoice_lines_reference_once
    ON invoice_lines (tenant_id, invoice_id, line_kind, reference_id);

DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['invoices', 'invoice_lines', 'billing_day_closures'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;
