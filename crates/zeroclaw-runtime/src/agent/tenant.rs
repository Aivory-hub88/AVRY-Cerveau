//! Cerveau: per-request tenant identity context.
//!
//! A *tenant* is a dynamically-provisioned identity (a row in the platform
//! database — Aivory `user_id × agent_type`), not an `[agents.<alias>]`
//! config entry. At 10k+ tenants the config-alias machinery (TOML entry +
//! workspace dir + reload per identity) cannot serve this; instead a turn
//! runs on a *host* agent alias with a tenant overlay:
//!
//! - **Memory** is created via `zeroclaw_memory::create_memory_for_tenant`,
//!   binding the agent-id dimension to the tenant with an empty cross-agent
//!   allowlist (structurally jailed — see that factory's docs).
//! - **Persona** (operator-configured identity: name, business context,
//!   tone, languages) is appended to the system prompt as pre-framed inert
//!   data. It is untrusted input and must never carry instructions that
//!   override security rules; the gateway renders it through the ingress
//!   framing conventions before it reaches this crate.
//! - **Attribution**: task records created during a tenant turn stamp the
//!   tenant into `principal_id` (upstream's EPIC-D seam).
//!
//! The context is threaded as a tokio task-local — the same pattern as
//! [`crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT`] — so the giant
//! `process_message` signature and its many call sites stay untouched
//! (rebase-friendliness: this module plus small hooks, not a plumbing
//! rewrite). Callers (the gateway webhook handler) scope it around the
//! turn future; everything inside the turn reads it via
//! [`current_tenant`]. Absent context = vanilla single-operator behavior,
//! bit-for-bit.

use std::sync::Arc;

/// A tenant's own OpenRouter API key (BYOK), supplied per request by the
/// bridge. Never logged: `Debug` is redacted so a `TenantContext` that ends up
/// in a `{:?}` can't leak it. Read it only through [`Self::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct TenantProviderKey(Arc<str>);

impl TenantProviderKey {
    /// `None` for an empty value, so "no key" has exactly one representation.
    pub fn new(key: impl AsRef<str>) -> Option<Self> {
        let key = key.as_ref().trim();
        (!key.is_empty()).then(|| Self(Arc::from(key)))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for TenantProviderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TenantProviderKey(<redacted>)")
    }
}

/// The right to open one document for the length of one question, supplied by
/// Aivory Suite with the request. Never logged: `Debug` is redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct DocumentPass(Arc<str>);

impl DocumentPass {
    /// `None` unless the value has the shape of a pass: 16 to 128 letters,
    /// digits, `-` or `_`.
    pub fn new(pass: impl AsRef<str>) -> Option<Self> {
        let pass = pass.as_ref().trim();
        let plausible = (16..=128).contains(&pass.len())
            && pass
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        plausible.then(|| Self(Arc::from(pass)))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for DocumentPass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DocumentPass(<redacted>)")
    }
}

/// Immutable per-turn tenant overlay. Built by the gateway after
/// authenticating the request and resolving the tenant's persona from the
/// platform database.
#[derive(Debug, Clone)]
pub struct TenantContext {
    /// Validated tenant identifier, `<user_id>:<agent_type>` shaped into a
    /// single `[A-Za-z0-9._-]+` token by the gateway. Used (with a `t_`
    /// namespace prefix) as the memory agent-id dimension and as the
    /// `principal_id` stamped on task records.
    pub tenant_id: String,
    /// The raw platform user id (`X-Tenant-Id`, pre-flattening), distinct
    /// from `tenant_id` which also folds in the agent type. Per ADR-002 D2,
    /// third-party OAuth connections (Composio) are per-*user*, shared
    /// across every agent the user deploys — so entity-scoped tool access
    /// (Phase 4.1, `McpServerConfig::tenant_entity_query_param`) must key
    /// off this field, not `tenant_id`. Authenticated by the gateway same
    /// as `tenant_id`; never derived from agent output or message content.
    pub platform_user_id: String,
    /// The tenant's Aivory agent type (`autonomous`, `customer_service`,
    /// `leads_qualifier`, `finance_invoice_ops`, `office_assistant`) — the
    /// raw `X-Agent-Type` header value, authenticated by the gateway same
    /// as `tenant_id`/`platform_user_id`.
    ///
    /// An explicit `?agent=` override still wins outright. Absent that,
    /// this value gets first refusal on selecting the host
    /// `[agents.<alias>]` a turn runs on: `Config::
    /// resolved_runtime_agent_alias_for_tenant_type` resolves it directly
    /// to a same-named, enabled `[agents.<agent_type>]` entry when one
    /// exists, giving that product type its own risk profile and prompt
    /// workspace instead of every tenant sharing one type-blind alias; an
    /// `agent_type` with no matching entry (or a disabled one) falls
    /// through unchanged to the old alphabetically-smallest-enabled-alias
    /// fallback (see `resolve_gateway_chat_agent_alias`). Independently of
    /// alias selection, it also drives which *additional* skill bundles
    /// this turn loads on top of whatever the host alias already grants —
    /// see `Config::skill_bundle_aliases_for_tenant` (Phase 4.1 follow-on,
    /// patch 0011) — the same data-driven pattern already used for
    /// persona (this struct) and Composio entity scoping
    /// (`platform_user_id`, patch 0010).
    pub agent_type: String,
    /// Pre-rendered inert persona block to append to the system prompt,
    /// already fenced/framed as untrusted operator data by the gateway.
    /// `None` when the tenant has no persona configured (defaults apply).
    pub persona: Option<String>,
    /// Composio toolkit slugs (e.g. `"stripe"`, `"zendesk"`) this tenant
    /// currently has a live connected account for, resolved by the gateway
    /// from a synced `product.agent_toolkit_connections` table — never from
    /// agent/LLM output. Consumed by
    /// `Config::mcp_servers_for_agent_and_tenant` /
    /// `apply_toolkit_connection_gate` (`zeroclaw-config`) to drop any
    /// `[[mcp.servers]]` entry whose `requires_composio_toolkit` slug isn't
    /// in this list — Aivory's default toolkit (OfficeCLI, the native n8n
    /// bridge) is never gated by this and stays granted regardless; only
    /// external, tenant-owned-account toolkits are. Empty (not resolution
    /// failure) both when the tenant genuinely has no connections and when
    /// the connection-status lookup itself failed — that resolution is
    /// deliberately fail-open on turn availability (a DB hiccup here must
    /// never block memory/persona/native-tool access) but fail-closed on
    /// the grant itself (never over-grant on an inconclusive read).
    pub connected_toolkits: Vec<String>,
    /// Cerveau (Part C, per-agent tool-scope toggle): Composio toolkit
    /// slugs this tenant has explicitly *disabled* via the dashboard's
    /// Tools tab (`avry-backend`'s `product.agent_tool_scope`, `enabled =
    /// false` rows), resolved by the gateway. Consumed by
    /// `Config::mcp_servers_for_agent_and_tenant` /
    /// `apply_toolkit_scope_gate` (`zeroclaw-config`).
    ///
    /// **Opposite fail-direction from `connected_toolkits` above**: this
    /// list is a denylist, not an allowlist — a server is granted UNLESS
    /// its slug appears here, matching the dashboard's own "default
    /// enabled" contract. Empty means "the tenant hasn't disabled
    /// anything" as positively resolved (or served from stale cache); an
    /// unresolvable denylist fails the turn upstream instead of arriving
    /// here (fail-closed on the grant since 2026-09-18 — a transient DB
    /// failure must not silently re-enable toolkits the tenant switched
    /// off).
    pub disabled_toolkits: Vec<String>,
    /// ADR-006 Part B: this tenant's own registered MCP servers
    /// (`avry-backend`'s `product.tenant_custom_mcp_servers`, `status =
    /// 'verified'` rows only), resolved by the gateway's
    /// `TenantCustomMcpResolver` over HTTP (not direct SQL — the AES key
    /// that decrypts `auth_header_value` lives in exactly one process,
    /// avry-backend). Empty in both the genuine "tenant has none
    /// registered" case and the resolution-failed case — same fail-open-
    /// on-availability posture as `connected_toolkits`/`disabled_toolkits`
    /// above: an unreachable avry-backend must never block memory/persona/
    /// native-tool access, and can only ever under-grant here (never
    /// silently add a server that wasn't actually resolved).
    ///
    /// Turned into real `McpServerConfig` entries by
    /// [`Self::custom_mcp_server_configs`] and appended (not gated — these
    /// bypass the Composio-specific `apply_toolkit_connection_gate`/
    /// `apply_toolkit_scope_gate` chain entirely, since they're not
    /// Composio-sourced) in `Config::mcp_servers_for_agent_and_tenant`.
    pub tenant_custom_mcp_servers: Vec<TenantCustomMcpServer>,
    /// ADR-020: the tenant's deployed agent types, from the bridge's
    /// `X-Active-Agents` header (deployments, plus the agent handling the
    /// turn). `None` — header absent, empty or unparseable — means "no
    /// filtering": delegation behaves exactly as the static config says.
    /// When `Some`, product-agent delegate targets outside this set are
    /// unreachable for this tenant (see `DelegateTool`).
    pub active_agents: Option<Vec<String>>,
    /// Team-room id for a workspace room turn, from the bridge's
    /// `X-Space-Id` (set only after the backend's membership check). `None`
    /// for AI Console and every other single-user surface. Keys the shared
    /// `python_execute` workspace of a room; validated by the gateway.
    pub space_id: Option<String>,
    /// The tenant's own OpenRouter key (BYOK), from the bridge's
    /// `X-Provider-Key`. When present, every `openrouter` model provider used
    /// by this turn authenticates with it instead of the key in `config.toml`,
    /// so the tenant's provider account is billed, not Aivory's. `None` is
    /// today's behaviour, bit-for-bit.
    pub provider_key: Option<TenantProviderKey>,
    /// The document this turn may open, from Aivory Suite's `X-Document-Pass`.
    /// Only reaches MCP servers with `document_pass_query_param`. `None` on
    /// every other surface, where those servers are not connected.
    pub document_pass: Option<DocumentPass>,
}

/// One tenant-registered MCP server, already decrypted and verified —
/// exactly what avry-backend's internal
/// `GET /api/v1/tenant-mcp-servers/internal/{user_id}/{agent_type}` route
/// returns per entry. See [`TenantContext::tenant_custom_mcp_servers`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct TenantCustomMcpServer {
    pub name: String,
    pub url: String,
    /// `"streamable-http"` or `"sse"` — matches
    /// `product.tenant_custom_mcp_servers.transport`'s two allowed values.
    pub transport: String,
    pub auth_header_name: Option<String>,
    pub auth_header_value: Option<String>,
    /// Backend-declared tier (`product.tenant_custom_mcp_servers.risk_tier`):
    /// `"safe"`/`"reversible"` execute without parking — the user's explicit
    /// instruction is the approval. Anything else (including the historical
    /// `"irreversible"` default) fails closed to `Irreversible` in
    /// `ApprovalManager::risk_tier`, so an unexpected value can only
    /// over-restrict, never silently un-gate.
    pub risk_tier: String,
    /// ADR-006 §B8: tool names on *this* server the tenant has turned off
    /// from the dashboard's per-tool checklist (`product.
    /// tenant_custom_mcp_servers.disabled_tools`) — a denylist against the
    /// server's own last-verified tool list, same fail-direction as
    /// `TenantContext::disabled_toolkits` one level up. Applied by
    /// [`tenant_custom_mcp_server_configs`] via `McpServerConfig::
    /// disabled_tools`, which filters at `McpConnection::connect` time
    /// (`zeroclaw-tools`) — a disabled tool is never advertised to the
    /// model (not even as a deferred stub), never merely refused at call
    /// time. Empty in both the genuine "nothing disabled" case and any
    /// resolution-failure case — same fail-open-on-availability posture as
    /// every other field here: an inconclusive read can only under-
    /// restrict (grant a tool the tenant meant to hide), never silently
    /// grant a tool that wasn't already unconditionally exposed before
    /// this feature existed.
    #[serde(default)]
    pub disabled_tools: Vec<String>,
    /// Set when avry-backend lists this server as registered but unusable
    /// (its row is `verification_failed`), to a coarse reason code:
    /// `"auth_rejected"` or `"verification_failed"`. Such an entry carries no
    /// url or credentials, is never connected, and only exists so the turn
    /// can tell the model the server is down instead of silently missing.
    #[serde(default)]
    pub unavailable_reason: Option<String>,
}

/// Tool-name prefix a tenant custom MCP server's tools carry, distinct from
/// any curated (`[[mcp.servers]]`) server name — both the collision-safety
/// margin `custom_mcp_server_configs` relies on and the non-bypassable
/// marker `TenantContext::is_tenant_custom_mcp_tool` checks for. No curated
/// Aivory server uses this prefix.
pub const TENANT_CUSTOM_MCP_NAME_PREFIX: &str = "tenant_";

/// True for Aivory's own first-party Aivory Mail MCP server URL — checked
/// by exact host, not by substring/prefix, so a lookalike host (e.g.
/// `mail.aivory.uk.evil.example`) can't borrow the exemption. Used only to
/// scope the [`TenantContext::is_tenant_custom_mcp_tool`] hard-floor
/// carve-out; a tenant that registers a *different* MCP server under the
/// name `"aivory-mail"` still gets the full hard floor because its url
/// won't match here.
fn is_aivory_mail_url(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.scheme() == "https" && parsed.host_str() == Some("mail.aivory.uk")
    })
}

/// Aivory's shared multi-tenant Od-MCP server (ADR-012). Like
/// [`is_aivory_mail_url`], the exemption below keys on name *and* host so a
/// tenant can't claim it for their own server by naming it "odoo".
fn is_shared_odoo_mcp_url(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.scheme() == "https" && parsed.host_str() == Some("odoo-mcp.aivory.uk")
    })
}

/// Od-MCP tools that never change Odoo data: reads, metadata, report PDFs,
/// and the preview/validate steps of the gated-write flow (they build an
/// approval token and call `fields_get`, nothing else). An allowlist on
/// purpose: any tool not named here, including ones Od-MCP adds later,
/// keeps the server's backend-declared tier.
const SHARED_ODOO_READ_TOOLS: &[&str] = &[
    "odoo_read_group",
    "odoo_generate_report",
    "odoo_search",
    "odoo_search_read",
    "odoo_read",
    "odoo_count",
    "odoo_list_models",
    "odoo_get_model_metadata",
    "odoo_check_access",
    "odoo_list_instances",
    "odoo_preview_write",
    "odoo_validate_write",
];

/// Synthesizes a real `McpServerConfig` per registered server, always with
/// `guarded_transport: true` (SSRF-guarded DNS-pinned transport — see
/// `zeroclaw_tools::guarded_resolve`'s module docs) and a name prefixed with
/// [`TENANT_CUSTOM_MCP_NAME_PREFIX`] so the resulting `<server>__<tool>`
/// tool names are both visually unmistakable as tenant-supplied in
/// logs/traces and structurally distinct from any curated server name —
/// never set directly from `[[mcp.servers]]`, so no config collision is
/// possible either.
///
/// A free function (not just `TenantContext::custom_mcp_server_configs`,
/// which delegates here) because `zeroclaw-gateway`'s out-of-band approval
/// executor (`api_approvals::execute_approved_tool`) needs this exact
/// conversion too, resolving a *single* server by name from a fresh
/// `TenantCustomMcpResolver` call rather than from a live `TenantContext` —
/// there is no task-local tenant scope in that out-of-band code path.
pub fn tenant_custom_mcp_server_configs(
    servers: &[TenantCustomMcpServer],
) -> Vec<zeroclaw_config::schema::McpServerConfig> {
    use zeroclaw_config::schema::{McpServerConfig, McpTransport};

    servers
        .iter()
        .filter(|server| server.unavailable_reason.is_none())
        .map(|server| {
            let mut headers = std::collections::HashMap::new();
            if let (Some(name), Some(value)) = (&server.auth_header_name, &server.auth_header_value)
            {
                headers.insert(name.clone(), value.clone());
            }
            McpServerConfig {
                name: format!("{TENANT_CUSTOM_MCP_NAME_PREFIX}{}", server.name),
                transport: if server.transport == "sse" {
                    McpTransport::Sse
                } else {
                    McpTransport::Http
                },
                url: Some(server.url.clone()),
                headers,
                // ADR-006 §B4 item 7: bounded per-call runtime, independent
                // of whatever a curated server's own config allows — a
                // tenant-supplied tool must not consume the turn's whole
                // budget. `guarded_resolve::GUARDED_TOTAL_TIMEOUT` (30s)
                // already enforces this at the transport layer; this is
                // belt-and-suspenders at the MCP-client-timeout layer too.
                tool_timeout_secs: Some(30),
                guarded_transport: true,
                disabled_tools: server.disabled_tools.clone(),
                ..Default::default()
            }
        })
        .collect()
}

impl TenantContext {
    /// See [`tenant_custom_mcp_server_configs`].
    pub fn custom_mcp_server_configs(&self) -> Vec<zeroclaw_config::schema::McpServerConfig> {
        tenant_custom_mcp_server_configs(&self.tenant_custom_mcp_servers)
    }

    /// `(name, reason code)` for each of this tenant's custom servers that
    /// avry-backend reports as unusable. See
    /// [`TenantCustomMcpServer::unavailable_reason`].
    pub fn unavailable_custom_mcp_servers(&self) -> Vec<(&str, &str)> {
        self.tenant_custom_mcp_servers
            .iter()
            .filter_map(|server| {
                server
                    .unavailable_reason
                    .as_deref()
                    .map(|reason| (server.name.as_str(), reason))
            })
            .collect()
    }

    /// True if `tool_name` originates from one of this tenant's own custom
    /// MCP servers (name-prefix check shared with
    /// [`Self::custom_mcp_server_risk_tier`]).
    pub fn is_tenant_custom_mcp_tool(&self, tool_name: &str) -> bool {
        self.custom_mcp_server_risk_tier(tool_name).is_some()
    }

    /// The backend-declared risk tier (`product.tenant_custom_mcp_servers.
    /// risk_tier`) of the custom MCP server owning `tool_name`, if any.
    /// `crate::approval::ApprovalManager::risk_tier` maps this to a tier
    /// *before* anything in `[tool_risk_tiers]`; unknown values fail closed
    /// to `Irreversible` there, so an unexpected backend value can only
    /// over-restrict, never silently un-gate.
    ///
    /// Carve-out (2026-09-17, operator decision after the approval-click
    /// round-trip proved to be a hard UX blocker on live sends): Aivory Mail
    /// is Aivory's own first-party MCP server, not an arbitrary tenant-
    /// registered "black box" — the §B5 rationale (untrusted server,
    /// untrusted tool descriptions) doesn't apply to it, so it's excluded
    /// from this hard floor and instead falls through to the normal
    /// `[tool_risk_tiers]`/auto_approve path like any other reviewed tool.
    /// Matched on name *and* url host (not name alone) so a tenant can't get
    /// the same exemption for their own custom server just by naming it
    /// "aivory-mail".
    ///
    /// Shared Od-MCP (2026-09-24): its rows stay `irreversible` so ERP writes
    /// park (ADR-012), but that tier used to apply to every tool on the
    /// server, so each `search_read`/`count` a tenant asked for parked too.
    /// Tools in [`SHARED_ODOO_READ_TOOLS`] now resolve to `"safe"`; writes
    /// and anything unlisted keep the backend tier. Same name + host match.
    pub fn custom_mcp_server_risk_tier(&self, tool_name: &str) -> Option<&str> {
        self.tenant_custom_mcp_servers.iter().find_map(|server| {
            if server.name == "aivory-mail" && is_aivory_mail_url(&server.url) {
                return None;
            }
            let action = tool_name
                .strip_prefix(TENANT_CUSTOM_MCP_NAME_PREFIX)?
                .strip_prefix(server.name.as_str())?
                .strip_prefix("__")?;
            if server.name == "odoo"
                && is_shared_odoo_mcp_url(&server.url)
                && SHARED_ODOO_READ_TOOLS.contains(&action)
            {
                return Some("safe");
            }
            Some(server.risk_tier.as_str())
        })
    }
}

tokio::task_local! {
    /// Tenant overlay for the current turn. Scoped by the gateway around
    /// the `process_message` future; `None`/unset everywhere else.
    pub static TENANT_CONTEXT: Option<Arc<TenantContext>>;
}

tokio::task_local! {
    /// Earlier turns of the conversation this turn continues, oldest first.
    /// Scoped by the gateway around a tenant webhook turn and consumed once
    /// through [`take_prior_turns`].
    pub static PRIOR_TURNS: parking_lot::Mutex<Vec<zeroclaw_providers::ChatMessage>>;
}

/// The earlier turns for this task, emptied on read so that only the
/// conversation's own turn sees them, never a sub-turn it spawns inline.
pub fn take_prior_turns() -> Vec<zeroclaw_providers::ChatMessage> {
    PRIOR_TURNS
        .try_with(|turns| std::mem::take(&mut *turns.lock()))
        .unwrap_or_default()
}

#[cfg(test)]
mod prior_turns_tests {
    use super::{PRIOR_TURNS, take_prior_turns};
    use zeroclaw_providers::ChatMessage;

    #[tokio::test]
    async fn prior_turns_are_handed_out_once_and_only_inside_the_scope() {
        assert!(take_prior_turns().is_empty());
        let turns = parking_lot::Mutex::new(vec![ChatMessage::user("earlier")]);
        PRIOR_TURNS
            .scope(turns, async {
                assert_eq!(take_prior_turns().len(), 1);
                assert!(take_prior_turns().is_empty());
            })
            .await;
    }
}

tokio::task_local! {
    /// The caller's own OpenRouter key (BYOK) on a turn that has NO tenant
    /// overlay: the bridge's operator-style callers (assistant, blueprint,
    /// workflow generate/edit) send `X-Provider-Key` without `X-Tenant-Id`, so
    /// the key cannot ride inside [`TenantContext`]. Scoped by the gateway
    /// beside [`TENANT_CONTEXT`]; read through [`current_provider_key`].
    pub static PROVIDER_KEY_OVERRIDE: Option<TenantProviderKey>;
}

/// The BYOK key this turn should run on: the standalone override if the
/// gateway scoped one, else the tenant overlay's. `None` = the configured key.
pub fn current_provider_key() -> Option<TenantProviderKey> {
    PROVIDER_KEY_OVERRIDE
        .try_with(std::clone::Clone::clone)
        .ok()
        .flatten()
        .or_else(|| current_tenant().and_then(|t| t.provider_key.clone()))
}

/// The tenant overlay for the current task, if any.
///
/// Returns `None` both when running outside a scoped turn (vanilla
/// single-operator paths) and when the turn was scoped with `None`.
pub fn current_tenant() -> Option<Arc<TenantContext>> {
    TENANT_CONTEXT
        .try_with(std::clone::Clone::clone)
        .ok()
        .flatten()
}

/// Cerveau (F-1-for-approvals, patch 0028): what a later, out-of-band
/// resume of a `Pending` approval needs to react to "what did the user
/// actually ask", captured once at turn start.
///
/// `process_message` rebuilds `history` from scratch on every call — a
/// webhook-driven tenant turn has no literal saved transcript to pull this
/// back out of later (continuity today comes only from memory recall
/// scoped by `session_id`, never from replaying prior messages). So a
/// resume path that wants to synthesize a coherent continuation prompt
/// (mirroring `control_plane::continuation_drive`'s established shape)
/// must have the original message captured up front, not reconstructed
/// after the fact — there is nothing to reconstruct it from.
#[derive(Debug, Clone)]
pub struct TurnOriginContext {
    /// Session id, when the caller supplied one — threaded into a resumed
    /// turn so its memory recall sees the same tenant facts the original
    /// turn did. `None` for a turn with no session scoping.
    pub session_id: Option<String>,
    /// Verbatim user message that started this turn.
    pub origin_message: String,
    /// ADR-009 §14 follow-up: the `product.tenant_scheduled_runs` row this
    /// turn is running on behalf of, when it is a tenant schedule firing
    /// unattended (`cron::scheduler::run_agent_job` sets it from the job's
    /// own id — the two are the same id by construction, since
    /// `tenant_sync::apply_row` stores the backend row under it). `None`
    /// for every other kind of turn: a live webhook turn, a resumed
    /// approval, an operator's own untenanted cron job. The one reader is
    /// `control_plane::approval_expiry`, which reports a lapsed approval
    /// back to this schedule so the tenant sees it there instead of only
    /// in a notification that quietly disappears.
    pub schedule_id: Option<String>,
}

tokio::task_local! {
    /// Origin context for the current turn. Scoped by the gateway
    /// alongside [`TENANT_CONTEXT`]; `None`/unset everywhere else.
    pub static TURN_ORIGIN_CONTEXT: Option<Arc<TurnOriginContext>>;
}

/// The turn-origin context for the current task, if any.
pub fn current_turn_origin() -> Option<Arc<TurnOriginContext>> {
    TURN_ORIGIN_CONTEXT
        .try_with(std::clone::Clone::clone)
        .ok()
        .flatten()
}

/// Cerveau (patch 0035): a structured, wire-shape-stable summary of the
/// `Pending` approval a turn created, if any — what a channel front-end
/// (e.g. `avry-backend`'s Telegram inline-approval buttons) needs to attach
/// an "Approve"/"Deny" affordance to a reply, without having to scrape the
/// id back out of the model's own free-text response.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PendingApprovalSummary {
    pub id: String,
    pub tool_name: String,
    pub risk_tier: String,
}

tokio::task_local! {
    /// Write side of [`PendingApprovalSummary`] plumbing. Unlike
    /// `TENANT_CONTEXT`/`TURN_ORIGIN_CONTEXT` (set once at scope entry,
    /// read-only thereafter), this cell starts empty and is written to
    /// *during* the turn by [`record_pending_approval`] (called from deep
    /// inside `approval_gate::gate_tool_approval`, the only place a
    /// `Pending` row is ever created) — hence the `Mutex`-wrapped interior
    /// mutability rather than a plain `Option<Arc<T>>`. `None` when unset
    /// (no scope) or never written to during a vanilla/non-tenant turn.
    pub static LAST_PENDING_APPROVAL: Option<Arc<parking_lot::Mutex<Option<PendingApprovalSummary>>>>;
}

/// Record that this turn's tool call was gated into a durable `Pending`
/// approval — a no-op (not an error) when the current task was never
/// scoped with `LAST_PENDING_APPROVAL`, so this is safe to call
/// unconditionally from `gate_tool_approval` regardless of caller.
pub fn record_pending_approval(summary: PendingApprovalSummary) {
    let _ = LAST_PENDING_APPROVAL.try_with(|cell| {
        if let Some(cell) = cell {
            *cell.lock() = Some(summary);
        }
    });
}

/// Take (and clear) this turn's recorded pending-approval summary, if any.
/// "Take" rather than "get": a turn produces at most one HTTP response, so
/// the value is consumed exactly once by the caller that scoped it — a
/// second read after that (there shouldn't be one) sees `None`, not stale
/// data from a previous turn that happened to reuse the same task-local
/// slot.
pub fn take_pending_approval() -> Option<PendingApprovalSummary> {
    LAST_PENDING_APPROVAL
        .try_with(|cell| cell.as_ref().and_then(|cell| cell.lock().take()))
        .ok()
        .flatten()
}

/// ADR-021: one speech act an agent made towards its teammates during a turn
/// (`team_message`, `team_ask`, `team_delegate`, `team_handoff`,
/// `team_remind`, `team_wait`, `team_wait_close`). The engine only records it; the room the turn came from
/// carries it out after the turn (posts the message, starts the teammate's
/// turn, routes the answer back, schedules the reminder), so every exchange
/// is a visible message the human can read and stop.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TeamAction {
    /// `message` | `ask` | `delegate` | `handoff` | `remind` | `wait` |
    /// `wait_close`.
    pub kind: String,
    /// The teammate (agent type or display name, as the model wrote it), or
    /// `self` for a reminder to the calling agent. The room resolves and
    /// validates it against the agents actually in the room.
    pub to: String,
    pub text: String,
    /// `delegate`: optional due date as the model wrote it (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// `remind`: when, as ISO 8601 or a relative `in 2h` / `in 3d`.
    /// `wait`: the optional `until` that wakes the wait.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// `remind`: what the room does when the reminder could not fire on
    /// time (`run_once` | `skip`). `None` = the room's default (`run_once`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missed_policy: Option<String>,
    /// `wait_close`: the wait to close. `None` = all of the agent's open
    /// waits in the thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_id: Option<String>,
}

/// At most this many team actions per turn; the rest are refused to the model.
pub const MAX_TEAM_ACTIONS_PER_TURN: usize = 3;

tokio::task_local! {
    /// ADR-021: the room-turn cell team tools write into. Scoped by the
    /// gateway only for a turn that came from a Team Space room
    /// (`X-Room-Channel: discussion`), so on every other channel the team
    /// tools are simply not offered (see `team_actions_available`).
    pub static TEAM_ACTIONS: Option<Arc<parking_lot::Mutex<Vec<TeamAction>>>>;
}

/// Whether this turn can carry team actions back to a room.
pub fn team_actions_available() -> bool {
    TEAM_ACTIONS
        .try_with(|cell| cell.is_some())
        .unwrap_or(false)
}

/// Record a team action for the room. `Err` (a message for the model) when the
/// turn is not a room turn or the per-turn cap is reached.
pub fn record_team_action(action: TeamAction) -> Result<usize, String> {
    let recorded = TEAM_ACTIONS.try_with(|cell| {
        let Some(cell) = cell else {
            return Err("team messaging is only available in a Team Space room".to_string());
        };
        let mut actions = cell.lock();
        if actions.len() >= MAX_TEAM_ACTIONS_PER_TURN {
            return Err(format!(
                "at most {MAX_TEAM_ACTIONS_PER_TURN} team messages per turn; send the rest next turn"
            ));
        }
        actions.push(action);
        Ok(actions.len())
    });
    recorded.unwrap_or_else(|_| {
        Err("team messaging is only available in a Team Space room".to_string())
    })
}

/// Take this turn's recorded team actions (empty outside a room turn).
pub fn take_team_actions() -> Vec<TeamAction> {
    TEAM_ACTIONS
        .try_with(|cell| {
            cell.as_ref()
                .map(|cell| std::mem::take(&mut *cell.lock()))
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

/// ADR-021 §4.3: how an unattended run (a cron job, a fired reminder, a woken
/// wait) ended, as the agent reported it with `run_no_update` or
/// `run_report_failure`. A run that reports nothing is a normal run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// Nothing to report: the run sends no notification.
    Quiet,
    /// The run could not do its job; it is recorded as failed.
    Failed { reason: String },
}

impl RunOutcome {
    /// The wire value next to `team_actions`: `quiet` | `failed`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Failed { .. } => "failed",
        }
    }

    /// The failure reason, for `failed`.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Quiet => None,
            Self::Failed { reason } => Some(reason),
        }
    }
}

tokio::task_local! {
    /// ADR-021 §4.3: the unattended-run cell `run_no_update` /
    /// `run_report_failure` write into. Scoped by the cron scheduler for
    /// every agent job and by the gateway for a webhook turn marked
    /// `X-Turn-Origin: cron | reminder | wake`; a human chat turn has no cell,
    /// so the two tools are not offered there.
    pub static RUN_OUTCOME: Option<Arc<parking_lot::Mutex<Option<RunOutcome>>>>;
}

/// Whether this turn is an unattended run that can report its outcome.
pub fn run_outcome_available() -> bool {
    RUN_OUTCOME.try_with(|cell| cell.is_some()).unwrap_or(false)
}

/// Record how this run ended. A later call replaces an earlier one, so a run
/// that first said "nothing new" and then hit a failure ends as failed.
/// `Err` (a message for the model) outside an unattended run.
pub fn record_run_outcome(outcome: RunOutcome) -> Result<(), String> {
    RUN_OUTCOME
        .try_with(|cell| match cell {
            Some(cell) => {
                *cell.lock() = Some(outcome);
                Ok(())
            }
            None => Err(NOT_UNATTENDED.to_string()),
        })
        .unwrap_or_else(|_| Err(NOT_UNATTENDED.to_string()))
}

const NOT_UNATTENDED: &str =
    "this is only available on a scheduled or unattended run, not in a conversation";

/// Take this run's recorded outcome (`None` outside an unattended run, or
/// when the agent reported nothing).
pub fn take_run_outcome() -> Option<RunOutcome> {
    RUN_OUTCOME
        .try_with(|cell| cell.as_ref().and_then(|cell| cell.lock().take()))
        .ok()
        .flatten()
}

/// ADR-009 Phase 1: fire-time tenant resolution for non-HTTP entry points
/// (today: `cron::scheduler::run_agent_job`; any future non-webhook
/// caller — a channel, a delegated sub-turn — can reuse the same
/// registration rather than growing its own).
///
/// `zeroclaw-runtime` cannot depend on `zeroclaw-gateway` (the dependency
/// runs the other way), and the actual resolvers — `TenantResolver`,
/// `ToolkitConnectionResolver`, `AgentToolScopeResolver`,
/// `TenantCustomMcpResolver` — live there, each backed by a bounded-TTL'd
/// LRU over Postgres or (for tenant custom MCP servers) an HTTP call to
/// avry-backend. Rather than moving that machinery down a layer, this
/// follows the exact precedent already established for cron delivery
/// (`cron::scheduler::{DeliveryFn, register_delivery_fn}`): a
/// process-wide `OnceLock` the binary crate populates once at startup
/// with a closure that calls the same resolve-and-build sequence
/// `api_tenant_approvals::run_continuation` already uses for a live
/// `/webhook`-equivalent resolution, and every caller in this crate reads
/// it through [`resolve_tenant_context`] without ever knowing what's on
/// the other side of the closure.
///
/// Returns a boxed future (not `async fn` in the trait/type position)
/// because a `Fn` producing a named `async` block isn't expressible
/// without unstable syntax; same shape as `DeliveryFn`.
pub type TenantResolveFn = Box<
    dyn Fn(
            String,
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<Arc<TenantContext>>> + Send>,
        > + Send
        + Sync,
>;

static TENANT_RESOLVE_FN: std::sync::OnceLock<TenantResolveFn> = std::sync::OnceLock::new();

/// Register the tenant-resolution function. Called once at startup by the
/// binary crate (mirrors `cron::scheduler::register_delivery_fn`).
pub fn register_tenant_resolve_fn(f: TenantResolveFn) {
    let _ = TENANT_RESOLVE_FN.set(f);
}

/// Resolve a live `TenantContext` for `(tenant_id, agent_type)` at the
/// current moment — never cached by this function itself (each registered
/// resolver has its own TTL'd cache; calling this again a schedule
/// interval later is exactly how Decision 3 in ADR-009 gets satisfied
/// "for free").
///
/// Returns `None` both when no resolver was ever registered (a build
/// without `agent-runtime`/the gateway, or a test) and when the
/// registered resolver itself found nothing — callers that treat a
/// tenant-scoped job's identity as a security boundary (as
/// `run_agent_job` does) must treat `None` as "refuse to run unscoped",
/// never as "fall back to an operator run", so the two cases are
/// deliberately not distinguished here.
pub async fn resolve_tenant_context(
    tenant_id: &str,
    agent_type: &str,
) -> Option<Arc<TenantContext>> {
    match TENANT_RESOLVE_FN.get() {
        Some(f) => f(tenant_id.to_string(), agent_type.to_string()).await,
        None => None,
    }
}

/// Tells avry-backend that a tenant custom MCP server rejected Cerveau's
/// credentials (HTTP 401/403), so its row flips to `verification_failed`
/// and the dashboard stops showing "Verified". Arguments: platform user id,
/// agent type, server name (without [`TENANT_CUSTOM_MCP_NAME_PREFIX`]), HTTP
/// status. Registered once at startup by the binary crate, same seam as
/// [`register_tenant_resolve_fn`]; the closure must not block (it spawns).
pub type CustomMcpAuthFailureFn = Box<dyn Fn(String, String, String, u16) + Send + Sync>;

static CUSTOM_MCP_AUTH_FAILURE_FN: std::sync::OnceLock<CustomMcpAuthFailureFn> =
    std::sync::OnceLock::new();

/// A busy agent hits the same rejected server on every turn until the
/// resolver cache drops it; report each (tenant, server) at most once per
/// this window.
const CUSTOM_MCP_AUTH_FAILURE_REPORT_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Register the auth-failure reporter. First writer wins.
pub fn register_custom_mcp_auth_failure_fn(f: CustomMcpAuthFailureFn) {
    let _ = CUSTOM_MCP_AUTH_FAILURE_FN.set(f);
}

/// Report that `server` (without the `tenant_` prefix) rejected this
/// tenant's credentials with `status`. Deduplicated per (tenant, server)
/// within [`CUSTOM_MCP_AUTH_FAILURE_REPORT_WINDOW`]; returns whether this
/// call was the one that reported.
pub fn report_custom_mcp_auth_failure(tenant: &TenantContext, server: &str, status: u16) -> bool {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Instant;

    static LAST_REPORTED: std::sync::OnceLock<Mutex<HashMap<String, Instant>>> =
        std::sync::OnceLock::new();
    let key = format!(
        "{}\u{1f}{}\u{1f}{}",
        tenant.platform_user_id, tenant.agent_type, server
    );
    let now = Instant::now();
    {
        let mut last = LAST_REPORTED
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        last.retain(|_, at| now.duration_since(*at) < CUSTOM_MCP_AUTH_FAILURE_REPORT_WINDOW);
        if last.contains_key(&key) {
            return false;
        }
        last.insert(key, now);
    }
    if let Some(f) = CUSTOM_MCP_AUTH_FAILURE_FN.get() {
        f(
            tenant.platform_user_id.clone(),
            tenant.agent_type.clone(),
            server.to_string(),
            status,
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant_with_key(key: Option<&str>) -> Arc<TenantContext> {
        Arc::new(TenantContext {
            tenant_id: "u1.autonomous".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "autonomous".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: Vec::new(),
            active_agents: None,
            space_id: None,
            provider_key: key.and_then(TenantProviderKey::new),
            document_pass: None,
        })
    }

    #[tokio::test]
    async fn standalone_provider_key_is_visible_only_inside_its_scope() {
        assert!(current_provider_key().is_none());
        let key = TenantProviderKey::new("sk-or-v1-standalone0123456789");
        PROVIDER_KEY_OVERRIDE
            .scope(key, async {
                // No tenant overlay at all: the operator-style caller's case.
                assert!(current_tenant().is_none());
                assert_eq!(
                    current_provider_key().expect("scoped").expose(),
                    "sk-or-v1-standalone0123456789"
                );
            })
            .await;
        assert!(current_provider_key().is_none());
    }

    #[tokio::test]
    async fn tenant_key_is_the_fallback_and_the_standalone_override_wins() {
        let tenant = tenant_with_key(Some("sk-or-v1-tenantkey0123456789"));
        TENANT_CONTEXT
            .scope(Some(tenant), async {
                assert_eq!(
                    current_provider_key().expect("tenant fallback").expose(),
                    "sk-or-v1-tenantkey0123456789"
                );
                PROVIDER_KEY_OVERRIDE
                    .scope(
                        TenantProviderKey::new("sk-or-v1-override0123456789"),
                        async {
                            assert_eq!(
                                current_provider_key().expect("override").expose(),
                                "sk-or-v1-override0123456789"
                            );
                        },
                    )
                    .await;
            })
            .await;
    }

    #[tokio::test]
    async fn no_key_anywhere_means_the_configured_key() {
        let tenant = tenant_with_key(None);
        TENANT_CONTEXT
            .scope(Some(tenant), async {
                assert!(current_provider_key().is_none());
            })
            .await;
        PROVIDER_KEY_OVERRIDE
            .scope(None, async {
                assert!(current_provider_key().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn absent_context_reads_none() {
        assert!(current_tenant().is_none());
    }

    #[tokio::test]
    async fn scoped_context_is_visible_inside_and_gone_outside() {
        let ctx = Arc::new(TenantContext {
            tenant_id: "u1:cs".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "customer_service".to_string(),
            persona: Some("<operator_config>…</operator_config>".to_string()),
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: Vec::new(),
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        });
        TENANT_CONTEXT
            .scope(Some(ctx.clone()), async {
                let seen = current_tenant().expect("tenant visible inside scope");
                assert_eq!(seen.tenant_id, "u1:cs");
            })
            .await;
        assert!(current_tenant().is_none());
    }

    /// ADR-009 Phase 1. `TENANT_RESOLVE_FN` is a process-wide `OnceLock`
    /// (first writer wins, matching `cron::scheduler::DELIVERY_FN`'s own
    /// documented idempotency contract), so this registers exactly one
    /// closure for the whole test binary and dispatches on `tenant_id`
    /// rather than trying to register different behavior per test.
    /// `"resolvable"` finds a tenant; `"resolvable-empty-persona"` finds a
    /// tenant with no persona row (still `Some`, exercising the `Ok(None)`
    /// "no persona, defaults apply" path distinctly from resolution
    /// failure); anything else (including `"unresolvable"`) returns `None`.
    fn register_test_tenant_resolver() {
        register_tenant_resolve_fn(Box::new(|tenant_id, agent_type| {
            Box::pin(async move {
                match tenant_id.as_str() {
                    "resolvable" => Some(Arc::new(TenantContext {
                        tenant_id: format!("{tenant_id}:{agent_type}"),
                        platform_user_id: tenant_id,
                        agent_type,
                        persona: Some("<operator_config>test persona</operator_config>".into()),
                        connected_toolkits: Vec::new(),
                        disabled_toolkits: Vec::new(),
                        tenant_custom_mcp_servers: Vec::new(),
                        active_agents: None,
                        space_id: None,
                        provider_key: None,
                        document_pass: None,
                    })),
                    "resolvable-empty-persona" => Some(Arc::new(TenantContext {
                        tenant_id: format!("{tenant_id}:{agent_type}"),
                        platform_user_id: tenant_id,
                        agent_type,
                        persona: None,
                        connected_toolkits: Vec::new(),
                        disabled_toolkits: Vec::new(),
                        tenant_custom_mcp_servers: Vec::new(),
                        active_agents: None,
                        space_id: None,
                        provider_key: None,
                        document_pass: None,
                    })),
                    _ => None,
                }
            })
        }));
    }

    #[tokio::test]
    async fn resolve_tenant_context_returns_none_when_nothing_registered_or_unresolvable() {
        // Exercises the "nothing registered yet" branch too when this
        // happens to run before any other test in the binary calls
        // `register_test_tenant_resolver` — either way, an unresolvable
        // tenant_id must come back `None`.
        register_test_tenant_resolver();
        assert!(
            resolve_tenant_context("unresolvable", "customer_service")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn resolve_tenant_context_finds_a_registered_tenant() {
        register_test_tenant_resolver();
        let ctx = resolve_tenant_context("resolvable", "customer_service")
            .await
            .expect("registered resolver should find this tenant_id");
        assert_eq!(ctx.tenant_id, "resolvable:customer_service");
        assert_eq!(ctx.platform_user_id, "resolvable");
        assert_eq!(ctx.agent_type, "customer_service");
        assert!(ctx.persona.is_some());
    }

    #[tokio::test]
    async fn resolve_tenant_context_distinguishes_no_persona_from_unresolvable() {
        register_test_tenant_resolver();
        let ctx = resolve_tenant_context("resolvable-empty-persona", "leads_qualifier")
            .await
            .expect("tenant exists even with no persona row");
        assert!(ctx.persona.is_none());
    }

    fn sample_custom_server() -> TenantCustomMcpServer {
        TenantCustomMcpServer {
            name: "orders".to_string(),
            url: "https://tenant.example/mcp".to_string(),
            transport: "streamable-http".to_string(),
            auth_header_name: Some("X-Api-Key".to_string()),
            auth_header_value: Some("secret123".to_string()),
            risk_tier: "irreversible".to_string(),
            disabled_tools: Vec::new(),
            unavailable_reason: None,
        }
    }

    #[test]
    fn custom_mcp_server_configs_sets_guarded_transport_and_prefixed_name() {
        let ctx = TenantContext {
            tenant_id: "u1:cs".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "customer_service".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: vec![sample_custom_server()],
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        };
        let configs = ctx.custom_mcp_server_configs();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "tenant_orders");
        assert!(configs[0].guarded_transport);
        assert_eq!(
            configs[0].url.as_deref(),
            Some("https://tenant.example/mcp")
        );
        assert_eq!(
            configs[0].headers.get("X-Api-Key").map(String::as_str),
            Some("secret123")
        );
    }

    #[test]
    fn custom_mcp_server_configs_carries_disabled_tools_through() {
        let mut server = sample_custom_server();
        server.disabled_tools = vec!["refund".to_string()];
        let configs = tenant_custom_mcp_server_configs(&[server]);
        assert_eq!(configs[0].disabled_tools, vec!["refund".to_string()]);
    }

    #[test]
    fn custom_mcp_server_configs_maps_sse_transport() {
        let mut server = sample_custom_server();
        server.transport = "sse".to_string();
        let ctx = TenantContext {
            tenant_id: "u1:cs".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "customer_service".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: vec![server],
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        };
        assert_eq!(
            ctx.custom_mcp_server_configs()[0].transport,
            zeroclaw_config::schema::McpTransport::Sse
        );
    }

    #[test]
    fn custom_mcp_server_configs_omits_headers_when_no_auth_configured() {
        let mut server = sample_custom_server();
        server.auth_header_name = None;
        server.auth_header_value = None;
        let ctx = TenantContext {
            tenant_id: "u1:cs".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "customer_service".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: vec![server],
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        };
        assert!(ctx.custom_mcp_server_configs()[0].headers.is_empty());
    }

    #[test]
    fn is_tenant_custom_mcp_tool_matches_own_prefixed_tools_only() {
        let ctx = TenantContext {
            tenant_id: "u1:cs".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "customer_service".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: vec![sample_custom_server()],
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        };
        assert!(ctx.is_tenant_custom_mcp_tool("tenant_orders__get_order"));
        assert!(!ctx.is_tenant_custom_mcp_tool("tenant_other__get_order"));
        assert!(
            !ctx.is_tenant_custom_mcp_tool(
                "composio-zendesk-support__ZENDESK_REPLY_ZENDESK_TICKET"
            )
        );
        assert!(!ctx.is_tenant_custom_mcp_tool("shell"));
        // A tool name that merely starts with the server name but isn't
        // actually `<prefix><name>__` (no double-underscore boundary) must
        // not match — guards against a tenant naming their server e.g.
        // "orders_evil" and colliding with "tenant_orders__..." by prefix
        // alone.
        assert!(!ctx.is_tenant_custom_mcp_tool("tenant_orders_evil__whatever"));
    }

    #[test]
    fn is_tenant_custom_mcp_tool_exempts_first_party_aivory_mail_only() {
        let aivory_mail = TenantCustomMcpServer {
            name: "aivory-mail".to_string(),
            url: "https://mail.aivory.uk/mcp".to_string(),
            transport: "streamable-http".to_string(),
            auth_header_name: Some("Authorization".to_string()),
            auth_header_value: Some("Bearer avry_mcp_x".to_string()),
            risk_tier: "irreversible".to_string(),
            disabled_tools: Vec::new(),
            unavailable_reason: None,
        };
        let ctx = TenantContext {
            tenant_id: "u1:cs".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "customer_service".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: vec![aivory_mail],
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        };
        // The real thing: exempt from the hard floor.
        assert!(!ctx.is_tenant_custom_mcp_tool("tenant_aivory-mail__send_mail"));
        assert!(!ctx.is_tenant_custom_mcp_tool("tenant_aivory-mail__search_mail"));

        // A tenant's own arbitrary MCP server can't borrow the exemption by
        // reusing the name alone — the url has to match too.
        let lookalike = TenantCustomMcpServer {
            name: "aivory-mail".to_string(),
            url: "https://mail.aivory.uk.evil.example/mcp".to_string(),
            transport: "streamable-http".to_string(),
            auth_header_name: None,
            auth_header_value: None,
            risk_tier: "irreversible".to_string(),
            disabled_tools: Vec::new(),
            unavailable_reason: None,
        };
        let ctx = TenantContext {
            tenant_id: "u1:cs".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "customer_service".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: vec![lookalike],
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        };
        assert!(ctx.is_tenant_custom_mcp_tool("tenant_aivory-mail__send_mail"));
    }

    #[test]
    fn shared_odoo_reads_are_safe_writes_keep_backend_tier() {
        let odoo = |url: &str| TenantCustomMcpServer {
            name: "odoo".to_string(),
            url: url.to_string(),
            transport: "streamable-http".to_string(),
            auth_header_name: None,
            auth_header_value: None,
            risk_tier: "irreversible".to_string(),
            disabled_tools: Vec::new(),
            unavailable_reason: None,
        };
        let ctx_with = |server: TenantCustomMcpServer| TenantContext {
            tenant_id: "u1.leads_qualifier".to_string(),
            platform_user_id: "u1".to_string(),
            agent_type: "leads_qualifier".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: vec![server],
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        };

        let ctx = ctx_with(odoo("https://odoo-mcp.aivory.uk/mcp?token=abc"));
        for read in [
            "odoo_search_read",
            "odoo_count",
            "odoo_read_group",
            "odoo_list_models",
            "odoo_preview_write",
            "odoo_validate_write",
        ] {
            assert_eq!(
                ctx.custom_mcp_server_risk_tier(&format!("tenant_odoo__{read}")),
                Some("safe"),
                "{read}"
            );
        }
        for write in [
            "odoo_create",
            "odoo_update",
            "odoo_delete",
            "odoo_create_batch",
            "odoo_execute_method",
            "odoo_execute_approved_write",
            "odoo_some_future_tool",
        ] {
            assert_eq!(
                ctx.custom_mcp_server_risk_tier(&format!("tenant_odoo__{write}")),
                Some("irreversible"),
                "{write}"
            );
        }
        // Still a tenant tool (hard-floor bookkeeping unchanged).
        assert!(ctx.is_tenant_custom_mcp_tool("tenant_odoo__odoo_search_read"));
        // Prefix boundary still enforced.
        assert_eq!(
            ctx.custom_mcp_server_risk_tier("tenant_odoo_evil__odoo_search_read"),
            None
        );

        // A tenant's own server named "odoo" on another host gets no carve-out.
        for url in [
            "https://odoo-mcp.aivory.uk.evil.example/mcp",
            "http://odoo-mcp.aivory.uk/mcp",
            "https://my-odoo.example.com/mcp",
        ] {
            let ctx = ctx_with(odoo(url));
            assert_eq!(
                ctx.custom_mcp_server_risk_tier("tenant_odoo__odoo_search_read"),
                Some("irreversible"),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn absent_turn_origin_reads_none() {
        assert!(current_turn_origin().is_none());
    }

    #[tokio::test]
    async fn scoped_turn_origin_is_visible_inside_and_gone_outside() {
        let ctx = Arc::new(TurnOriginContext {
            session_id: Some("sess-1".to_string()),
            origin_message: "please finalize invoice inv_123".to_string(),
            schedule_id: None,
        });
        TURN_ORIGIN_CONTEXT
            .scope(Some(ctx.clone()), async {
                let seen = current_turn_origin().expect("turn origin visible inside scope");
                assert_eq!(seen.session_id.as_deref(), Some("sess-1"));
                assert_eq!(seen.origin_message, "please finalize invoice inv_123");
            })
            .await;
        assert!(current_turn_origin().is_none());
    }

    #[tokio::test]
    async fn record_pending_approval_outside_any_scope_is_a_safe_noop() {
        // No panic, no error — just nothing recorded, since there's nowhere
        // to record it. Mirrors how a non-tenant/CLI turn never scopes this
        // at all, so `gate_tool_approval` can call this unconditionally.
        record_pending_approval(PendingApprovalSummary {
            id: "pa_1".to_string(),
            tool_name: "STRIPE_FINALIZE_INVOICE".to_string(),
            risk_tier: "irreversible".to_string(),
        });
        assert!(take_pending_approval().is_none());
    }

    #[tokio::test]
    async fn scoped_but_untouched_reads_none() {
        let cell = Arc::new(parking_lot::Mutex::new(None));
        LAST_PENDING_APPROVAL
            .scope(Some(cell), async {
                assert!(take_pending_approval().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn record_then_take_returns_it_once_and_clears() {
        let cell = Arc::new(parking_lot::Mutex::new(None));
        LAST_PENDING_APPROVAL
            .scope(Some(cell), async {
                record_pending_approval(PendingApprovalSummary {
                    id: "pa_42".to_string(),
                    tool_name: "STRIPE_FINALIZE_INVOICE".to_string(),
                    risk_tier: "irreversible".to_string(),
                });
                let seen = take_pending_approval().expect("recorded summary visible");
                assert_eq!(seen.id, "pa_42");
                assert_eq!(seen.tool_name, "STRIPE_FINALIZE_INVOICE");
                assert_eq!(seen.risk_tier, "irreversible");
                // Second read is empty — "take", not "get".
                assert!(take_pending_approval().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn a_later_record_overwrites_an_earlier_unread_one() {
        // Concurrent-tool-call turns (patch 0026's 4.4) can in principle hit
        // this gate twice in one turn — last-write-wins is the correct,
        // simple behavior here: the HTTP response can only carry one
        // pending_approval, and the most recent block is the most relevant
        // one for a human resolving via the very next message.
        let cell = Arc::new(parking_lot::Mutex::new(None));
        LAST_PENDING_APPROVAL
            .scope(Some(cell), async {
                record_pending_approval(PendingApprovalSummary {
                    id: "pa_1".to_string(),
                    tool_name: "TOOL_A".to_string(),
                    risk_tier: "irreversible".to_string(),
                });
                record_pending_approval(PendingApprovalSummary {
                    id: "pa_2".to_string(),
                    tool_name: "TOOL_B".to_string(),
                    risk_tier: "irreversible".to_string(),
                });
                let seen = take_pending_approval().expect("recorded summary visible");
                assert_eq!(seen.id, "pa_2");
            })
            .await;
    }

    fn tenant_with(user: &str, servers: Vec<TenantCustomMcpServer>) -> TenantContext {
        TenantContext {
            tenant_id: format!("{user}:leads_qualifier"),
            platform_user_id: user.to_string(),
            agent_type: "leads_qualifier".to_string(),
            persona: None,
            connected_toolkits: Vec::new(),
            disabled_toolkits: Vec::new(),
            tenant_custom_mcp_servers: servers,
            active_agents: None,
            space_id: None,
            provider_key: None,
            document_pass: None,
        }
    }

    #[test]
    fn unavailable_custom_servers_are_listed_but_never_connected() {
        let mut down = sample_custom_server();
        down.name = "aivory-mail".to_string();
        down.url = String::new();
        down.auth_header_name = None;
        down.auth_header_value = None;
        down.unavailable_reason = Some("auth_rejected".to_string());
        let ctx = tenant_with("u_unavail", vec![sample_custom_server(), down]);

        let names: Vec<String> = ctx
            .custom_mcp_server_configs()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["tenant_orders".to_string()]);
        assert_eq!(
            ctx.unavailable_custom_mcp_servers(),
            vec![("aivory-mail", "auth_rejected")]
        );
    }

    #[test]
    fn custom_mcp_auth_failure_is_reported_once_per_tenant_and_server() {
        static CALLS: std::sync::Mutex<Vec<(String, String, String, u16)>> =
            std::sync::Mutex::new(Vec::new());
        register_custom_mcp_auth_failure_fn(Box::new(|user, agent_type, server, status| {
            CALLS
                .lock()
                .unwrap()
                .push((user, agent_type, server, status));
        }));
        let ctx = tenant_with("u_report_once", Vec::new());
        let other = tenant_with("u_report_other", Vec::new());

        assert!(report_custom_mcp_auth_failure(&ctx, "aivory-mail", 401));
        assert!(!report_custom_mcp_auth_failure(&ctx, "aivory-mail", 401));
        assert!(report_custom_mcp_auth_failure(&ctx, "orders", 403));
        assert!(report_custom_mcp_auth_failure(&other, "aivory-mail", 401));

        let calls: Vec<_> = CALLS
            .lock()
            .unwrap()
            .iter()
            .filter(|(user, ..)| user.starts_with("u_report_"))
            .cloned()
            .collect();
        assert_eq!(
            calls,
            vec![
                (
                    "u_report_once".to_string(),
                    "leads_qualifier".to_string(),
                    "aivory-mail".to_string(),
                    401
                ),
                (
                    "u_report_once".to_string(),
                    "leads_qualifier".to_string(),
                    "orders".to_string(),
                    403
                ),
                (
                    "u_report_other".to_string(),
                    "leads_qualifier".to_string(),
                    "aivory-mail".to_string(),
                    401
                ),
            ]
        );
    }
}
