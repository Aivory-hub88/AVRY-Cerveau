#![allow(
    clippy::to_string_in_format_args,
    clippy::useless_format,
    clippy::manual_inspect
)]
// ADR-009 Phase 1: `cron::scheduler::run_agent_job` now wraps its
// `agent::run` call in an extra `TENANT_CONTEXT.scope(...)` (the same
// task-local nesting shape `zeroclaw-gateway`'s webhook/approval-resume
// paths already use around `process_message`), which pushes the
// Send-auto-trait recursion needed to type-check the resulting deeply
// nested `TaskLocalFuture<..., Instrumented<...>>` chain past the default
// limit (`overflow evaluating the requirement ...: Send`, exactly the
// error rustc suggests this fix for) — not a real cycle, just more nested
// generic layers than the default budget expects.
#![recursion_limit = "256"]
//! Agent runtime — orchestration, security, observability, cron, SOP, skills, hardware, and more.

pub use zeroclaw_i18n as i18n;
pub use zeroclaw_infra::cli_input;

pub mod identity;
pub mod live_config_authority;
pub use zeroclaw_infra::util;

pub mod agent;
pub mod agent_lifecycle;
// Re-export approval and security from zeroclaw-security crate.
// The `approval` and `security` modules now live in `crates/zeroclaw-security`;
// re-exports here preserve existing `crate::approval::*` / `crate::security::*`
// paths so internal code and open PRs don't churn on move days.
pub use zeroclaw_config::browse;
pub mod approval {
    pub use zeroclaw_security::approval::*;

    use std::sync::Arc;
    use zeroclaw_config::schema::{ToolRiskTier, ToolRiskTiersConfig};

    fn tenant_custom_mcp_risk_tier(tool_name: &str) -> Option<ToolRiskTier> {
        let tenant = crate::agent::tenant::current_tenant()?;
        let tier = tenant.custom_mcp_server_risk_tier(tool_name)?;
        Some(match tier {
            "safe" => ToolRiskTier::Safe,
            "reversible" => ToolRiskTier::Reversible,
            _ => ToolRiskTier::Irreversible,
        })
    }

    fn is_unscoped_tenant_custom_mcp(tool_name: &str) -> bool {
        crate::agent::tenant::current_tenant().is_none()
            && tool_name.starts_with(crate::agent::tenant::TENANT_CUSTOM_MCP_NAME_PREFIX)
    }

    pub fn install_tenant_approval_hooks() {
        zeroclaw_security::approval::register_tenant_approval_hooks(
            tenant_custom_mcp_risk_tier,
            is_unscoped_tenant_custom_mcp,
        );
    }

    pub trait ApprovalManagerCerveauExt {
        #[must_use]
        fn with_risk_taxonomy(
            self,
            tiers: ToolRiskTiersConfig,
            ledger: Option<Arc<crate::control_plane::tool_idem::ToolIdemLedger>>,
            pending_store: Option<
                Arc<crate::control_plane::pending_approvals::PendingApprovalsStore>,
            >,
        ) -> Self;
        fn idem_ledger(&self) -> Option<Arc<crate::control_plane::tool_idem::ToolIdemLedger>>;
        fn pending_store(
            &self,
        ) -> Option<Arc<crate::control_plane::pending_approvals::PendingApprovalsStore>>;
    }

    impl ApprovalManagerCerveauExt for ApprovalManager {
        fn with_risk_taxonomy(
            self,
            tiers: ToolRiskTiersConfig,
            ledger: Option<Arc<crate::control_plane::tool_idem::ToolIdemLedger>>,
            pending_store: Option<
                Arc<crate::control_plane::pending_approvals::PendingApprovalsStore>,
            >,
        ) -> Self {
            install_tenant_approval_hooks();
            self.with_risk_taxonomy_raw(
                tiers,
                ledger.map(|l| l as Arc<dyn std::any::Any + Send + Sync>),
                pending_store.map(|s| s as Arc<dyn std::any::Any + Send + Sync>),
            )
        }

        fn idem_ledger(&self) -> Option<Arc<crate::control_plane::tool_idem::ToolIdemLedger>> {
            self.idem_ledger_any()?
                .clone()
                .downcast::<crate::control_plane::tool_idem::ToolIdemLedger>()
                .ok()
        }

        fn pending_store(
            &self,
        ) -> Option<Arc<crate::control_plane::pending_approvals::PendingApprovalsStore>> {
            self.pending_store_any()?
                .clone()
                .downcast::<crate::control_plane::pending_approvals::PendingApprovalsStore>()
                .ok()
        }
    }

    #[cfg(test)]
    mod cerveau_tests {
        use super::*;
        use crate::agent::tenant::{TENANT_CONTEXT, TenantContext, TenantCustomMcpServer};
        use crate::security::AutonomyLevel;
        use zeroclaw_config::schema::RiskProfileConfig;

        fn supervised_config() -> RiskProfileConfig {
            RiskProfileConfig {
                level: AutonomyLevel::Supervised,
                auto_approve: Vec::new(),
                always_ask: Vec::new(),
                ..Default::default()
            }
        }

        fn tenant_ctx_with_custom_server_tier(tier: &str) -> Arc<TenantContext> {
            Arc::new(TenantContext {
                tenant_id: "u1:cs".to_string(),
                platform_user_id: "u1".to_string(),
                agent_type: "customer_service".to_string(),
                persona: None,
                connected_toolkits: Vec::new(),
                disabled_toolkits: Vec::new(),
                active_agents: None,
                space_id: None,
                tenant_custom_mcp_servers: vec![TenantCustomMcpServer {
                    name: "orders".to_string(),
                    url: "https://tenant.example/mcp".to_string(),
                    transport: "streamable-http".to_string(),
                    auth_header_name: None,
                    auth_header_value: None,
                    risk_tier: tier.to_string(),
                    disabled_tools: Vec::new(),
                    unavailable_reason: None,
                }],
                provider_key: None,
                document_pass: None,
            })
        }

        #[tokio::test]
        async fn tenant_custom_mcp_tool_honors_backend_risk_tier() {
            install_tenant_approval_hooks();
            let mgr = ApprovalManager::for_non_interactive(&supervised_config());
            for (tier, expected) in [
                ("safe", ToolRiskTier::Safe),
                ("reversible", ToolRiskTier::Reversible),
                ("irreversible", ToolRiskTier::Irreversible),
                ("bogus-value", ToolRiskTier::Irreversible),
            ] {
                let ctx = tenant_ctx_with_custom_server_tier(tier);
                TENANT_CONTEXT
                    .scope(Some(ctx), async {
                        assert_eq!(
                            mgr.risk_tier("tenant_orders__refund"),
                            expected,
                            "backend tier {tier:?} must map to {expected:?}"
                        );
                        assert_eq!(mgr.risk_tier("some_other_tool"), ToolRiskTier::Reversible);
                    })
                    .await;
            }
        }

        #[tokio::test]
        async fn safe_custom_mcp_tool_needs_no_approval_end_to_end() {
            let mgr = ApprovalManager::for_non_interactive(&supervised_config())
                .with_risk_taxonomy(ToolRiskTiersConfig::default(), None, None);
            let ctx = tenant_ctx_with_custom_server_tier("safe");
            TENANT_CONTEXT
                .scope(Some(ctx), async {
                    assert_eq!(
                        mgr.approval_requirement("tenant_orders__refund"),
                        ApprovalRequirement::NotRequired
                    );
                })
                .await;
        }
    }
}

pub mod calendar;
pub mod composition;
pub mod control_plane;
// Re-export observability from zeroclaw-observability crate.
// The `observability`, `process_stats`, and `cost` modules now live in
// `crates/zeroclaw-observability`; re-exports here preserve the existing
// `crate::observability::*` / `crate::process_stats::*` / `crate::cost::*`
// paths so internal code and open PRs don't churn on move days.
pub use zeroclaw_observability::cost;
pub use zeroclaw_observability::observability;
pub use zeroclaw_observability::process_stats;
pub mod cron;
pub mod daemon;
pub mod doctor;
pub mod enroll;
pub use zeroclaw_infra::health;
pub mod heartbeat;
pub mod hooks;
pub use zeroclaw_providers::integrations;
pub mod peers;
pub mod platform;
pub mod plugin_runtime;
#[cfg(feature = "plugins-wasm")]
pub(crate) mod plugin_state;
pub mod quickstart;
pub use zeroclaw_memory::rag;
pub mod relay;
pub mod relay_dashboard;
pub use zeroclaw_infra::restart;
pub mod rpc;
pub mod security {
    pub use zeroclaw_security::security::*;

    pub fn install_mcp_sandbox_hook() {
        crate::approval::install_tenant_approval_hooks();
        zeroclaw_tools::mcp_transport::register_sandbox_wrapper(
            zeroclaw_security::security::wrap_mcp_stdio_command,
        );
    }
}
pub use zeroclaw_service as service;
pub mod skills;
pub mod sop;
pub mod subagent;
pub mod tools;
pub use zeroclaw_tools::verifiable_intent;
pub use zeroclaw_tunnel as tunnel;

pub use live_config_authority::{AgentExecutionCapability, LiveConfigAuthority};

pub mod config_application;
