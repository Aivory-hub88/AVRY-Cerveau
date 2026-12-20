//! Aivory Cerveau: WhatsApp tools for messaging the owner's contacts
//! (`whatsapp_list_contacts`, `whatsapp_send_to_contact`,
//! `whatsapp_propose_contact`). Design: `docs/whatsapp-outbound-contacts-design.md`
//! in avry-user-dashboard, phase 3.
//!
//! The rules these tools keep, each with a test:
//! - **The model never supplies a raw number, a tenant or an agent type.**
//!   `tenant_user_id` and `agent_type` come from the turn context, resolved by
//!   the caller (`zeroclaw-tools` cannot read `zeroclaw-runtime`'s task-locals,
//!   same reason as `task_ledger.rs`) and handed to `new()`. The schema is
//!   closed, and any argument outside it is refused rather than ignored.
//! - **Nothing is ever sent from here.** `whatsapp_send_to_contact` only asks
//!   avry-backend for an approval card. The owner decides; the backend sends.
//!   The result says "waiting for approval", never "sent".
//! - **Fail closed.** No backend URL or token, a bad `contact_id`, an empty
//!   message, an unreachable backend, a non-2xx or unreadable reply, an unknown
//!   `status`: all are tool failures with a plain reason, never a success.
//! - **No numbers, no message bodies in logs or errors.** Contacts come back as
//!   id, name and window state only; log lines carry status codes, not text.
//! - **The Kapso key is not here.** Only avry-backend holds it.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};

/// Longest message the backend accepts (`ApprovalRequest.text`).
const MAX_TEXT_CHARS: usize = 12_000;
const MAX_TEMPLATE_PARAMS: usize = 10;

/// Everything a call needs, resolved once by the wiring caller from the
/// authenticated turn (never from model arguments).
#[derive(Clone)]
pub struct WhatsappContactsContext {
    base_url: String,
    token: String,
    tenant_user_id: String,
    agent_type: String,
}

impl WhatsappContactsContext {
    /// `None` when any part is blank: the tools are then not built at all.
    pub fn new(
        base_url: &str,
        token: &str,
        tenant_user_id: &str,
        agent_type: &str,
    ) -> Option<Self> {
        let clean = |s: &str| {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        };
        Some(Self {
            base_url: clean(base_url)?.trim_end_matches('/').to_string(),
            token: clean(token)?,
            tenant_user_id: clean(tenant_user_id)?,
            agent_type: clean(agent_type)?,
        })
    }
}

/// Deployment switch, default OFF. `allowlist` is the raw value of
/// `AVRY_WHATSAPP_CONTACT_TOOLS_AGENT_TYPES`: a comma-separated list of agent
/// types that get these tools at all. Unset, blank or no match = off. (The
/// owner's own per-agent switch and the add-on are enforced again by
/// avry-backend on every call; this only decides whether the tools exist.)
pub fn agent_type_enabled(allowlist: Option<&str>, agent_type: &str) -> bool {
    let agent_type = agent_type.trim();
    !agent_type.is_empty()
        && allowlist.is_some_and(|list| list.split(',').any(|a| a.trim() == agent_type))
}

fn client() -> reqwest::Client {
    zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
        "tool.whatsapp_contacts",
        20,
        5,
    )
}

fn fail(msg: impl Into<String>) -> ToolResult {
    ToolResult {
        success: false,
        output: ToolOutput::default(),
        error: Some(msg.into()),
    }
}

fn ok(msg: impl Into<String>) -> ToolResult {
    ToolResult {
        success: true,
        output: ToolOutput::text(msg),
        error: None,
    }
}

/// Refuse any argument the schema does not name. A model that passes
/// `number`, `tenant_user_id` or `agent_type` is told no, not silently ignored.
fn unknown_args(args: &Value, allowed: &[&str]) -> Option<String> {
    let obj = args.as_object()?;
    let mut extra: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if extra.is_empty() {
        return None;
    }
    extra.sort_unstable();
    Some(format!(
        "Not accepted: {}. Contacts are addressed only by contact_id; the account and agent are fixed by the system.",
        extra.join(", ")
    ))
}

/// Contact ids are 32 lowercase hex characters (backend `uuid4().hex`).
fn valid_contact_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A backend reply: `status` plus whatever else it carries.
async fn read_reply(resp: reqwest::Response) -> Result<Value, String> {
    let status = resp.status();
    if !status.is_success() {
        // Not the body: it is not meant for the model and may echo input.
        return Err(format!(
            "The WhatsApp service answered HTTP {}. Nothing was done.",
            status.as_u16()
        ));
    }
    resp.json::<Value>().await.map_err(|_| {
        "The WhatsApp service gave an unreadable answer. Nothing was done.".to_string()
    })
}

fn transport_error(e: &reqwest::Error) -> String {
    // `e` can carry the URL but not the body; keep it generic anyway.
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail).with_attrs(
            ::serde_json::json!({ "timeout": e.is_timeout(), "connect": e.is_connect() })
        ),
        "whatsapp contacts: avry-backend unreachable"
    );
    "Could not reach the WhatsApp service. Nothing was done.".to_string()
}

fn rejected(reply: &Value) -> ToolResult {
    let code = reply
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("rejected");
    let detail = reply.get("detail").and_then(Value::as_str).unwrap_or("");
    fail(format!("Refused ({code}): {detail} Nothing was sent."))
}

// ---------------------------------------------------------------- list

#[derive(Debug, Deserialize)]
struct ContactRow {
    contact_id: String,
    name: Option<String>,
    #[serde(default)]
    window_open: bool,
    #[serde(default)]
    opted_out: bool,
}

/// `whatsapp_list_contacts()`: who this agent can message, never their number.
pub struct WhatsappListContactsTool {
    ctx: WhatsappContactsContext,
}

impl WhatsappListContactsTool {
    pub fn new(ctx: WhatsappContactsContext) -> Self {
        Self { ctx }
    }
}

#[async_trait]
impl Tool for WhatsappListContactsTool {
    fn name(&self) -> &str {
        "whatsapp_list_contacts"
    }

    fn description(&self) -> &str {
        "List the WhatsApp contacts the owner added for you to message: name, contact_id, and whether \
         the 24-hour reply window is open. Phone numbers are never shown. Use the contact_id with \
         whatsapp_send_to_contact."
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    async fn execute(&self, args: Value) -> anyhow::Result<ToolResult> {
        if let Some(msg) = unknown_args(&args, &[]) {
            return Ok(fail(msg));
        }
        let resp = client()
            .get(format!(
                "{}/api/v1/whatsapp/internal/contacts",
                self.ctx.base_url
            ))
            .header("X-Agent-Turn-Token", &self.ctx.token)
            .query(&[
                ("tenant_user_id", self.ctx.tenant_user_id.as_str()),
                ("agent_type", self.ctx.agent_type.as_str()),
            ])
            .send()
            .await;
        let reply = match resp {
            Ok(r) => match read_reply(r).await {
                Ok(v) => v,
                Err(e) => return Ok(fail(e)),
            },
            Err(e) => return Ok(fail(transport_error(&e))),
        };
        match reply.get("status").and_then(Value::as_str) {
            Some("ok") => {}
            Some("rejected") => return Ok(rejected(&reply)),
            _ => return Ok(fail("The WhatsApp service gave an unexpected answer.")),
        }
        let rows: Vec<ContactRow> = match reply.get("contacts").cloned().map(serde_json::from_value)
        {
            Some(Ok(rows)) => rows,
            _ => return Ok(fail("The WhatsApp service gave an unexpected answer.")),
        };
        if rows.is_empty() {
            return Ok(ok(
                "No contacts yet. The owner adds contacts in the dashboard (WhatsApp card); you cannot add one from here.",
            ));
        }
        // Rebuilt from the typed fields: nothing else the backend might add
        // (a number, say) can reach the model through this path.
        let list: Vec<Value> = rows
            .into_iter()
            .map(|c| {
                json!({
                    "contact_id": c.contact_id,
                    "name": c.name.unwrap_or_default(),
                    "window_open": c.window_open,
                    "opted_out": c.opted_out,
                })
            })
            .collect();
        Ok(ok(
            serde_json::to_string(&json!({ "contacts": list })).unwrap_or_default()
        ))
    }
}

// ---------------------------------------------------------------- send

/// `whatsapp_send_to_contact(contact_id, message)`: asks for approval, sends nothing.
pub struct WhatsappSendToContactTool {
    ctx: WhatsappContactsContext,
}

impl WhatsappSendToContactTool {
    pub fn new(ctx: WhatsappContactsContext) -> Self {
        Self { ctx }
    }

    /// Validate model arguments into the backend `text` / `template` fields.
    fn parse_args(args: &Value) -> Result<(String, Option<String>, Option<Value>), String> {
        if let Some(msg) = unknown_args(args, &["contact_id", "message", "template"]) {
            return Err(msg);
        }
        let contact_id = args
            .get("contact_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !valid_contact_id(&contact_id) {
            return Err(
                "'contact_id' must be an id from whatsapp_list_contacts (never a phone number). Call that first."
                    .to_string(),
            );
        }
        let message = args
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        if let Some(m) = &message
            && m.chars().count() > MAX_TEXT_CHARS
        {
            return Err(format!(
                "'message' can be at most {MAX_TEXT_CHARS} characters."
            ));
        }
        let template = match args.get("template") {
            None | Some(Value::Null) => None,
            Some(t) => Some(Self::parse_template(t)?),
        };
        if message.is_none() && template.is_none() {
            return Err("'message' must be non-empty.".to_string());
        }
        Ok((contact_id, message, template))
    }

    fn parse_template(t: &Value) -> Result<Value, String> {
        let obj = t
            .as_object()
            .ok_or("'template' must be an object {name, language, params}.")?;
        if let Some(extra) = obj
            .keys()
            .find(|k| !["name", "language", "params"].contains(&k.as_str()))
        {
            return Err(format!("'template' does not accept '{extra}'."));
        }
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("").trim();
        let language = obj
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if name.is_empty() || language.is_empty() {
            return Err("'template' needs a name and a language.".to_string());
        }
        let params = match obj.get("params") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) if a.len() <= MAX_TEMPLATE_PARAMS => a
                .iter()
                .map(|p| p.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or("'template.params' must be strings.")?,
            Some(_) => {
                return Err(format!(
                    "'template.params' must be a list of at most {MAX_TEMPLATE_PARAMS} strings."
                ));
            }
        };
        Ok(json!({"name": name, "language": language, "params": params}))
    }
}

#[async_trait]
impl Tool for WhatsappSendToContactTool {
    fn name(&self) -> &str {
        "whatsapp_send_to_contact"
    }

    fn description(&self) -> &str {
        "Ask the owner to approve a WhatsApp message to one of their contacts. This does NOT send it: \
         the owner sees the contact name, the exact text and a cost estimate, and decides. Only \
         contacts from whatsapp_list_contacts can be used (by contact_id). Tell the owner the message \
         is waiting for their approval; never say it was sent. Outside the contact's 24-hour window \
         only an approved template can go out; if you have none, expect a refusal."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "contact_id": {"type": "string", "description": "contact_id from whatsapp_list_contacts."},
                "message": {"type": "string", "description": "The exact text to send."},
                "template": {
                    "type": "object",
                    "description": "Optional approved template, used only when the contact's window is closed.",
                    "properties": {
                        "name": {"type": "string"},
                        "language": {"type": "string"},
                        "params": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["name", "language"],
                    "additionalProperties": false
                }
            },
            "required": ["contact_id", "message"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value) -> anyhow::Result<ToolResult> {
        let (contact_id, message, template) = match Self::parse_args(&args) {
            Ok(v) => v,
            Err(msg) => return Ok(fail(msg)),
        };
        // Identity is fixed here, from the turn: nothing from `args` reaches
        // these two fields.
        let mut body = json!({
            "tenant_user_id": self.ctx.tenant_user_id,
            "agent_type": self.ctx.agent_type,
            "contact_id": contact_id,
        });
        if let Some(m) = message {
            body["text"] = Value::String(m);
        }
        if let Some(t) = template {
            body["template"] = t;
        }
        let resp = client()
            .post(format!(
                "{}/api/v1/whatsapp/internal/outbound/approvals",
                self.ctx.base_url
            ))
            .header("X-Agent-Turn-Token", &self.ctx.token)
            .json(&body)
            .send()
            .await;
        let reply = match resp {
            Ok(r) => match read_reply(r).await {
                Ok(v) => v,
                Err(e) => return Ok(fail(e)),
            },
            Err(e) => return Ok(fail(transport_error(&e))),
        };
        match reply.get("status").and_then(Value::as_str) {
            Some("pending") => Ok(ok(
                "WAITING FOR THE OWNER'S APPROVAL. The message has NOT been sent. The owner has an \
                 approval card (and can answer Ya/Batal in WhatsApp). Tell them it is waiting; do not \
                 say it was sent. You will not be told the outcome in this turn.",
            )),
            Some("rejected") => Ok(rejected(&reply)),
            _ => Ok(fail(
                "The WhatsApp service gave an unexpected answer. Nothing was sent.",
            )),
        }
    }
}

// ---------------------------------------------------------------- propose

/// `whatsapp_propose_contact(name, number)`: fail-closed until avry-backend has
/// an approval-to-add-contact endpoint. Deliberately makes no request: Cerveau
/// does not invent a backend API, and a raw number from chat must never
/// reach a contact table without the owner's approval.
pub struct WhatsappProposeContactTool;

#[async_trait]
impl Tool for WhatsappProposeContactTool {
    fn name(&self) -> &str {
        "whatsapp_propose_contact"
    }

    fn description(&self) -> &str {
        "Propose adding a new WhatsApp contact (name and number) for the owner to approve. NOT AVAILABLE \
         YET: it always refuses. If the owner gives you a number, tell them to add the contact in the \
         dashboard (WhatsApp card); do not offer to message it."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "number": {"type": "string"}
            },
            "required": ["name", "number"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, _args: Value) -> anyhow::Result<ToolResult> {
        Ok(fail(
            "Not available yet: adding a contact from chat is not enabled. Nothing was added and the \
             number was not stored. Ask the owner to add the contact in the dashboard (WhatsApp card), \
             then use whatsapp_list_contacts.",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CID: &str = "0123456789abcdef0123456789abcdef";
    const TOKEN: &str = "tok-secret";

    fn ctx(server: &MockServer) -> WhatsappContactsContext {
        WhatsappContactsContext::new(&server.uri(), TOKEN, "user_1", "leads_qualifier").unwrap()
    }

    fn err(r: &ToolResult) -> String {
        r.error.clone().unwrap_or_default()
    }

    async fn requests(server: &MockServer) -> Vec<wiremock::Request> {
        server.received_requests().await.unwrap_or_default()
    }

    #[test]
    fn tools_are_off_unless_the_agent_type_is_listed() {
        assert!(!agent_type_enabled(None, "leads_qualifier"));
        assert!(!agent_type_enabled(Some(""), "leads_qualifier"));
        assert!(!agent_type_enabled(Some(" , "), ""));
        assert!(!agent_type_enabled(
            Some("customer_service"),
            "leads_qualifier"
        ));
        assert!(!agent_type_enabled(Some("leads"), "leads_qualifier"));
        assert!(agent_type_enabled(
            Some("customer_service, leads_qualifier"),
            "leads_qualifier"
        ));
    }

    #[test]
    fn context_needs_every_part() {
        assert!(WhatsappContactsContext::new("", TOKEN, "u", "a").is_none());
        assert!(WhatsappContactsContext::new("http://x", " ", "u", "a").is_none());
        assert!(WhatsappContactsContext::new("http://x", TOKEN, "", "a").is_none());
        assert!(WhatsappContactsContext::new("http://x", TOKEN, "u", "").is_none());
        assert!(WhatsappContactsContext::new("http://x/", TOKEN, "u", "a").is_some());
    }

    #[tokio::test]
    async fn send_without_a_valid_contact_id_never_calls_the_backend() {
        let server = MockServer::start().await;
        let tool = WhatsappSendToContactTool::new(ctx(&server));
        for bad in [
            json!({"message": "hi"}),
            json!({"contact_id": "", "message": "hi"}),
            json!({"contact_id": "+62 812-3456-7890", "message": "hi"}),
            json!({"contact_id": "6281234567890", "message": "hi"}),
            json!({"contact_id": "Samuel", "message": "hi"}),
            json!({"contact_id": CID.to_uppercase(), "message": "hi"}),
            json!({"contact_id": format!("{CID}0"), "message": "hi"}),
        ] {
            let r = tool.execute(bad.clone()).await.unwrap();
            assert!(!r.success, "{bad}");
            assert!(err(&r).contains("contact_id"), "{bad}");
        }
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn send_refuses_empty_and_oversized_messages() {
        let server = MockServer::start().await;
        let tool = WhatsappSendToContactTool::new(ctx(&server));
        for bad in [
            json!({"contact_id": CID, "message": "   "}),
            json!({"contact_id": CID}),
            json!({"contact_id": CID, "message": "x".repeat(MAX_TEXT_CHARS + 1)}),
        ] {
            assert!(!tool.execute(bad).await.unwrap().success);
        }
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn model_cannot_override_tenant_agent_or_pass_a_number() {
        let server = MockServer::start().await;
        let tool = WhatsappSendToContactTool::new(ctx(&server));
        for extra in [
            "tenant_user_id",
            "agent_type",
            "number",
            "to",
            "wa_id",
            "approval_id",
            "approved_by",
        ] {
            let mut args = json!({"contact_id": CID, "message": "hi"});
            args[extra] = json!("user_2");
            let r = tool.execute(args).await.unwrap();
            assert!(!r.success, "{extra}");
            assert!(err(&r).contains(extra), "{extra}");
        }
        // Nested template cannot smuggle one in either.
        let r = tool
            .execute(json!({"contact_id": CID, "message": "hi",
                "template": {"name": "t", "language": "id", "to": "628"}}))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(requests(&server).await.is_empty());

        let list = WhatsappListContactsTool::new(ctx(&server));
        let r = list
            .execute(json!({"tenant_user_id": "user_2"}))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn send_uses_the_turn_identity_and_the_token_and_reports_waiting_not_sent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/whatsapp/internal/outbound/approvals"))
            .and(header("X-Agent-Turn-Token", TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"status": "pending", "approval_id": "a1", "owner_prompt": "Kirim ke Samuel?"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let tool = WhatsappSendToContactTool::new(ctx(&server));
        let r = tool
            .execute(json!({"contact_id": CID, "message": "  Halo Samuel  "}))
            .await
            .unwrap();
        assert!(r.success);
        let out = r.output.to_string().to_lowercase();
        assert!(out.contains("waiting for the owner's approval"));
        assert!(out.contains("not been sent"));
        let body: Value = serde_json::from_slice(&requests(&server).await[0].body).unwrap();
        assert_eq!(
            body,
            json!({"tenant_user_id": "user_1", "agent_type": "leads_qualifier",
                   "contact_id": CID, "text": "Halo Samuel"})
        );
    }

    #[tokio::test]
    async fn send_forwards_a_template_object() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "pending"})))
            .mount(&server)
            .await;
        let tool = WhatsappSendToContactTool::new(ctx(&server));
        let r = tool
            .execute(json!({"contact_id": CID, "message": "Halo",
                "template": {"name": "followup_utility", "language": "id", "params": ["Samuel", "Jumat"]}}))
            .await
            .unwrap();
        assert!(r.success);
        let body: Value = serde_json::from_slice(&requests(&server).await[0].body).unwrap();
        assert_eq!(
            body["template"],
            json!({"name": "followup_utility", "language": "id", "params": ["Samuel", "Jumat"]})
        );
    }

    #[tokio::test]
    async fn backend_rejection_is_a_failure_with_the_reason() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "rejected", "code": "agent_not_enabled",
                "detail": "Sending to contacts is switched off for this agent."})))
            .mount(&server)
            .await;
        let tool = WhatsappSendToContactTool::new(ctx(&server));
        let r = tool
            .execute(json!({"contact_id": CID, "message": "hi"}))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(err(&r).contains("agent_not_enabled"));
        assert!(err(&r).contains("Nothing was sent"));
    }

    #[tokio::test]
    async fn backend_errors_are_failures_never_success() {
        for response in [
            ResponseTemplate::new(500).set_body_string("secret internal trace Halo Samuel"),
            ResponseTemplate::new(403),
            ResponseTemplate::new(503),
            ResponseTemplate::new(200).set_body_string("not json"),
            ResponseTemplate::new(200).set_body_json(json!({"status": "sent"})),
            ResponseTemplate::new(200).set_body_json(json!({})),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(response)
                .mount(&server)
                .await;
            let tool = WhatsappSendToContactTool::new(ctx(&server));
            let r = tool
                .execute(json!({"contact_id": CID, "message": "Halo Samuel"}))
                .await
                .unwrap();
            assert!(!r.success);
            assert!(!err(&r).contains("Halo Samuel"), "no body echo");
            assert!(!err(&r).contains("secret internal trace"));
        }
    }

    #[tokio::test]
    async fn unreachable_backend_is_a_failure() {
        let dead = {
            let s = MockServer::start().await;
            s.uri()
        };
        let ctx = WhatsappContactsContext::new(&dead, TOKEN, "user_1", "leads_qualifier").unwrap();
        let r = WhatsappSendToContactTool::new(ctx.clone())
            .execute(json!({"contact_id": CID, "message": "hi"}))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(err(&r).contains("Nothing was"));
        let r = WhatsappListContactsTool::new(ctx)
            .execute(json!({}))
            .await
            .unwrap();
        assert!(!r.success);
    }

    #[tokio::test]
    async fn list_returns_id_name_window_and_drops_any_number() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/whatsapp/internal/contacts"))
            .and(query_param("tenant_user_id", "user_1"))
            .and(query_param("agent_type", "leads_qualifier"))
            .and(header("X-Agent-Turn-Token", TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "ok",
                "contacts": [{"contact_id": CID, "name": "Samuel", "window_open": true,
                              "opted_out": false, "wa_id": "6281234567890",
                              "masked_number": "+62••••7890"}]})))
            .expect(1)
            .mount(&server)
            .await;
        let r = WhatsappListContactsTool::new(ctx(&server))
            .execute(json!({}))
            .await
            .unwrap();
        assert!(r.success);
        let out = r.output.to_string();
        assert!(
            out.contains(CID) && out.contains("Samuel") && out.contains("\"window_open\":true")
        );
        assert!(!out.contains("6281234567890"));
        assert!(!out.contains("7890"));
        assert!(!out.contains("wa_id"));
    }

    #[tokio::test]
    async fn list_refusal_and_garbage_are_failures() {
        for (resp, expect) in [
            (
                json!({"status": "rejected", "code": "addon_inactive", "detail": "off."}),
                "addon_inactive",
            ),
            (json!({"status": "ok"}), "unexpected"),
            (json!({"status": "ok", "contacts": "x"}), "unexpected"),
            (json!({"contacts": []}), "unexpected"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(resp))
                .mount(&server)
                .await;
            let r = WhatsappListContactsTool::new(ctx(&server))
                .execute(json!({}))
                .await
                .unwrap();
            assert!(!r.success);
            assert!(err(&r).contains(expect));
        }
    }

    #[tokio::test]
    async fn propose_contact_is_unavailable_and_makes_no_request() {
        let r = WhatsappProposeContactTool
            .execute(json!({"name": "Samuel", "number": "+62 812-3456-7890"}))
            .await
            .unwrap();
        assert!(!r.success);
        assert!(err(&r).contains("Not available yet"));
        assert!(!err(&r).contains("812"));
    }
}
