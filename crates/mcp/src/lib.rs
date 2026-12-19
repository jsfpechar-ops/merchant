//! The MCP server: `rmcp` Streamable HTTP, MCP `2026-07-28` with `2025-11-25` fallback, OAuth 2.1
//! scopes, RFC 9207 issuer validation, and **read-only** tools for Phase A
//! (`docs/AGENTIC.md` §6).
//!
//! Write tools (`08b`) route through [`sc_actions::ActionLayer`]: `low`-risk drafts apply through
//! the policy engine, `medium` changes need a single-use `confirmation_token` bound to the exact
//! diff, and `high`-risk actions only ever become an owner approval.

pub mod auth;
pub mod http;
pub mod server;
pub mod tools;
pub mod writes;

pub use auth::{
    required_scope_for_tool, AccessTokenVerifier, AuthError, AuthorizedCall, McpAuthorizer,
    McpRejection, RpcEnvelope, Scope, ScopeSet, StaticTokenVerifier, TokenClaims,
};
pub use http::{router, streamable_service, McpHttpState, MAX_MCP_BODY_BYTES};
pub use server::{ScMcpServer, INSTRUCTIONS};
pub use tools::{call_read_tool, error_payload, read_tools, ToolCallError};
pub use writes::{
    write_tools, ConfirmationRecord, ConfirmationRequest, ConfirmationStore, McpWriteService,
    MemoryConfirmationStore, PostgresConfirmationStore, WriteError, TOKEN_TTL_SECONDS,
};
