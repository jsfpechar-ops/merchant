# sc-mcp

The read-only MCP server (`docs/AGENTIC.md` §6), built on the official `rmcp` SDK.

- **Transport:** Streamable HTTP at `POST /api/v1/mcp`. MCP `2026-07-28` is served statelessly
  (`server/discover`, per-request `_meta`); `2025-11-25` clients are accepted during the transition.
- **Auth:** OAuth 2.1 bearer tokens, RFC 9207 `iss` validation, per-tool scopes
  (`reports:read`, `catalog:read`, `campaigns:read`, …). Missing or invalid tokens are `401`,
  missing scopes are `403`, and neither response contains shop data.
- **Tools:** generated from `sc_actions::ActionRegistry` in deterministic alphabetical order, with
  `readOnlyHint`, `destructiveHint` and `idempotentHint` annotations. Phase A exposes read tools
  only; write tools arrive in `08b` and always route through `PolicyEngine`.
- **Resources:** metric catalogue, placement format specs, brand kit, agentic docs.
- **Prompts:** weekly review, plan a seasonal campaign, diagnose a drop, prepare a sponsor report.
- **Audit:** every call logs client, tenant, method, tool, scope and the `traceparent` header.

```sh
cargo test -p sc-mcp
```

The tests drive the real `rmcp` service through `tools/list`, `tools/call` and `server/discover`,
and assert the `401`/`403` gate — no network, no database.
