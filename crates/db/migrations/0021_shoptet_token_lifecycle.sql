-- Brief P0-04 (docs/audit/REMEDIATION.md): the durable add-on OAuth token kept in
-- `encrypted_token` is NOT the credential `api.myshoptet.com` accepts. The short-lived
-- (30-minute) API token minted by `GET https://<eshop>/action/OAuthServer/getAccessToken`
-- is cached separately, next to the OAuth server URL it was minted against, so every
-- connector process reuses it until near expiry instead of treating the durable add-on
-- token as an API credential.
--
-- Additive only (expand -> migrate -> contract): nullable columns with no default, so
-- existing installs keep working untouched. A missing `oauth_server_url` falls back to the
-- shop's stored domain and otherwise reports an explicit reconnect.
ALTER TABLE connector_installs ADD COLUMN IF NOT EXISTS oauth_server_url TEXT;

ALTER TABLE connector_installs ADD COLUMN IF NOT EXISTS encrypted_api_token BYTEA;

ALTER TABLE connector_installs ADD COLUMN IF NOT EXISTS api_token_expires_at TIMESTAMPTZ;
