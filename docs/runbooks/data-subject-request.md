# Runbook: Data subject request (access, export, erasure, rectification)

Severity: legal deadline. A GDPR request must be answered within one month (`data_requests.due_at` defaults to 30 days after receipt). Shopify sends `shop/redact` 48 hours after an uninstall, and the shop's data should be deleted promptly after that webhook arrives.

We are a processor for each shop (AGENTS.md §4). The shop is the controller and answers its shoppers. Our part is to find, export or delete the data we hold for that shop, and to record that we did.

## 1. Alert / Symptom

- A new row in `data_requests` with `status = 'open'`, created by a Shopify privacy webhook (`crates/api/src/routes/webhooks.rs`, `crates/shopify/src/privacy.rs`) or by a request forwarded from a shop or its legal contact.
- A shop reports a request to erase or export a shopper's data.
- A `shop/redact` webhook arrived: the shop uninstalled and asks for its data to be erased. This also raises the kill switch and wipes the token.

## 2. Immediate Containment

1. Record the request as received, before anything else. Confirm the due date:

   ```sql
   SELECT id, tenant_id, shop_id, request_type, status, due_at, created_at
   FROM data_requests
   WHERE status IN ('open', 'in_progress')
   ORDER BY due_at;
   ```

   Run it on the primary as the `postgres` OS user (operator use; bypasses RLS). Record the query and its output in the request file.

2. Stop further collection for the requester's shop only if the request is an erasure and the shop asks for it. Set the shop kill switch so no new events are served for that shop while you work (see `bad-sdk-release.md`, step 1). Do not stop collection for every shop.

3. Do not change or delete anything yet. Scope the request first (section 3), because the data we hold is pseudonymous and the identifiers depend on the request.

4. For `shop/redact`, the uninstall path has already wiped the token and raised `shops.kill_switch` (`wipe_token_and_raise_kill_switch`). Confirm this happened (`connector_installs.encrypted_token` is null, `shops.kill_switch` is true) before continuing.

## 3. Diagnosis: what data we hold

We do not hold names, email addresses, or payment details of shoppers. We do not store IP addresses, and we never use third-party cookies or cross-shop IDs (AGENTS.md §4). The personal-data surface is:

- **Events (ClickHouse `events`):** pseudonymous `visitor_id` and `session_id` (first-party, generated or accepted only with consent), page path, country, device class, consent state, and the decision and creative fields. Rows are kept for 60 days (`0002_raw_events_60d_ttl.sql`).
- **Confirmed clicks and attributed orders (ClickHouse):** `confirmed_clicks` and `attributed_orders`, keyed by `impression_id` and `order_id`, with `revenue_minor` and `currency`.
- **Orders (Postgres `orders`):** `external_id` (the shop's own order id), `revenue_minor`, `currency`, timestamps. No shopper name or contact.
- **Owner and user accounts (Postgres `users`):** the merchant's own staff login email. This is not a shopper record. It is handled through the account lifecycle, not through a shopper request.

A shopper request therefore only touches events and clicks, and it can only be located with an identifier the shop provides, usually the `visitor_id` from the shopper's first-party cookie on the shop's domain. If the shop cannot provide one, say so in the response: we cannot identify a shopper from an email address.

Find the shopper's rows, for one shop, without changing anything:

```sql
SELECT count() AS events, min(event_time) AS first_seen, max(event_time) AS last_seen
FROM events
WHERE tenant_id = <tenant_id>
  AND shop_id = <shop_id>
  AND visitor_id = toUUID('<visitor-uuid>');
```

The `tenant_id` and `shop_id` predicates are mandatory (two-layer isolation, AGENTS.md §4). Never run a visitor query across shops.

## 4. Recovery & Verification

### Access or export (`access`, `export`)

1. Export the matched events for the shop as a file, with the fields the shopper is entitled to see:

   ```sql
   SELECT event_time, event_type, page_path, country, device_class, consent_state, cmp_id, personal_data_allowed
   FROM events
   WHERE tenant_id = <tenant_id> AND shop_id = <shop_id> AND visitor_id = toUUID('<visitor-uuid>')
   ORDER BY event_time
   FORMAT CSVWithNames;
   ```

   Do not include the `visitor_id` of other visitors, internal IDs that identify other tenants, or the model scores (`propensity`) unless the shop's agreement requires them. Keep the file out of Git and out of chat. Hand it to the shop through the agreed channel.

2. Mark the request `completed` only after the shop confirms delivery:

   ```sql
   UPDATE data_requests SET status = 'completed'
   WHERE id = <request_id> AND tenant_id = <tenant_id>;
   ```

### Erasure (`erasure`, and `customers/redact` from Shopify)

1. Count what will be deleted (section 3). Keep the count in the request file.

2. Delete the events for that visitor in that shop. ClickHouse deletes are asynchronous mutations:

   ```sql
   ALTER TABLE events DELETE
   WHERE tenant_id = <tenant_id> AND shop_id = <shop_id> AND visitor_id = toUUID('<visitor-uuid>');
   ```

3. Delete the dependent click and order rows the same way, using the impression ids of the deleted events. Test this sequence on staging first, because a subquery in a mutation must be checked against the live table layout:

   ```sql
   ALTER TABLE confirmed_clicks DELETE
   WHERE tenant_id = <tenant_id> AND shop_id = <shop_id>
     AND impression_id IN (
       SELECT impression_id FROM events
       WHERE tenant_id = <tenant_id> AND shop_id = <shop_id> AND visitor_id = toUUID('<visitor-uuid>')
     );
   ```

   Run the same pattern on `attributed_orders` only if the shop asks for the order-level rows to be removed. Orders are the shop's business records and are normally kept for accounting.

4. Wait for the mutations to finish, then check that none failed:

   ```sql
   SELECT table, mutation_id, is_done, latest_fail_reason
   FROM system.mutations
   WHERE database = 'merchant' AND is_done = 0
   ORDER BY create_time DESC;
   ```

   A mutation with a non-empty `latest_fail_reason` has not run. Fix it and re-run before you mark the request done.

5. Confirm the erasure:

   ```sql
   SELECT count() FROM events
   WHERE tenant_id = <tenant_id> AND shop_id = <shop_id> AND visitor_id = toUUID('<visitor-uuid>');
   ```

   The result must be `0`.

6. Note the erasure in the audit log and mark the request complete:

   ```sql
   INSERT INTO audit_log (tenant_id, shop_id, actor, action, detail)
   VALUES (<tenant_id>, <shop_id>, '<operator>', 'data_request.erasure', '{"request_id": <request_id>}');

   UPDATE data_requests SET status = 'completed'
   WHERE id = <request_id> AND tenant_id = <tenant_id>;
   ```

   Keep the audit record. It is evidence of the erasure, and it contains no shopper identifier.

### Shopify `shop/redact`

1. The uninstall webhook has already wiped the token and raised the kill switch. Confirm (section 2, step 4).

2. Delete the shop's analytics rows (events, clicks, SIVT labels) for that shop only. Use the same mutation pattern with `shop_id = <shop_id>` and no `visitor_id` predicate. Shop-level deletion removes the shop's whole history, so confirm the shop id against `shops.external_id` before running it.

3. Mark the request complete after the mutations finish (section 4, erasure step 4), and do it promptly after the webhook arrives rather than waiting for the monthly deadline.

### Rectification (`rectification`)

We do not hold shopper profile data to correct. If the request concerns a merchant account detail, correct it in the account, record it in `audit_log`, and mark the request complete.

## 5. Post-Incident Follow-Up

- Record the request id, type, the shop, the due date, the date completed, and the counts (events, clicks, orders) processed. Do not record the visitor identifier in the ticket, only its hash or the request id.
- If a request was late, record why and inform the shop's legal contact.
- Add the automated erasure job as a follow-up. Today this runbook is a manual procedure, because there is no automated erasure worker on main. Track it in the privacy work, and remove the manual steps once it lands.
- Check that the 60-day event TTL and the `ReplacingMergeTree` dedup do not bring deleted rows back: after a mutation, re-check the count after the next merge.
- If the request revealed a data field we should not hold, remove it through a migration and record the change in `docs/PLAN.md`.
