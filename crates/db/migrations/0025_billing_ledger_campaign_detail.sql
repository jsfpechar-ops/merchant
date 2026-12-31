-- Brief 13b2: tie append-only billing_ledger charges/credits and invoice_lines back to the
-- campaign and frozen billing day. Columns remain nullable so legacy sponsor-only rows stay valid
-- and render as sponsor-level invoice lines.
ALTER TABLE billing_ledger
    ADD COLUMN IF NOT EXISTS campaign_id BIGINT REFERENCES campaigns(id) ON DELETE RESTRICT,
    ADD COLUMN IF NOT EXISTS billing_day DATE;

CREATE INDEX IF NOT EXISTS billing_ledger_sponsor_day
    ON billing_ledger (tenant_id, shop_id, sponsor_id, billing_day);

CREATE INDEX IF NOT EXISTS billing_ledger_campaign_day
    ON billing_ledger (tenant_id, shop_id, campaign_id, billing_day);

CREATE UNIQUE INDEX IF NOT EXISTS billing_ledger_charge_reference_once
    ON billing_ledger (tenant_id, reference_id)
    WHERE entry_type = 'charge';

ALTER TABLE invoice_lines
    ADD COLUMN IF NOT EXISTS campaign_id BIGINT REFERENCES campaigns(id) ON DELETE RESTRICT,
    ADD COLUMN IF NOT EXISTS billing_day DATE;
