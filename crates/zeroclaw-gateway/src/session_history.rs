//! Cerveau: conversation history for tenant `/webhook` turns.
//!
//! A webhook turn used to reach the model as system prompt + the new message
//! only, so an agent could not see its own previous question. This keeps the
//! last turns of each (tenant, agent, session) and replays them.
//!
//! The store is its own SQLite file under `<data_dir>/tenant-history/`, never
//! the gateway's `sessions.db`: session tools read that one without a tenant
//! filter.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use zeroclaw_infra::session_backend::{SessionBackend, TimestampedMessage};
use zeroclaw_infra::session_sqlite::SqliteSessionBackend;
use zeroclaw_providers::ChatMessage;

/// Newest messages replayed into a turn.
const MAX_MESSAGES: usize = 20;
const MAX_MESSAGE_CHARS: usize = 6_000;
const MAX_TOTAL_CHARS: usize = 24_000;
/// Matches `[memory].conversation_retention_days` on the Aivory install.
const MAX_AGE_HOURS: u32 = 30 * 24;

static STORES: LazyLock<Mutex<HashMap<PathBuf, Arc<SqliteSessionBackend>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One conversation's history.
pub(crate) struct Thread {
    store: Arc<SqliteSessionBackend>,
    key: String,
}

/// Whether a turn is part of a plain back-and-forth worth remembering.
///
/// Excluded: turns nobody is waiting on, Team Space rooms and the Console room
/// (both send their own transcript inside the message), and WhatsApp CRM reply
/// drafts (the prompt carries the customer transcript, and a draft is not
/// something that was said).
pub(crate) fn is_conversation_turn(
    session_id: &str,
    message: &str,
    room_turn: bool,
    unattended: bool,
) -> bool {
    !room_turn
        && !unattended
        && !message.trim_start().starts_with("<room_context>")
        && !session_id.contains("_wa_")
}

/// Open the history of one tenant conversation. `None` (the turn then runs
/// without history) when the store cannot be opened.
pub(crate) fn open(data_dir: &Path, tenant_id: &str, session_id: &str) -> Option<Thread> {
    let dir = data_dir.join("tenant-history");
    let mut stores = STORES.lock();
    let store = match stores.get(&dir) {
        Some(store) => Arc::clone(store),
        None => match SqliteSessionBackend::new(&dir) {
            Ok(store) => {
                // Best effort: a failed sweep only leaves old rows on disk.
                let _ = store.cleanup_stale(MAX_AGE_HOURS);
                let store = Arc::new(store);
                stores.insert(dir, Arc::clone(&store));
                store
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "tenant session history unavailable"
                );
                return None;
            }
        },
    };
    Some(Thread {
        store,
        // `/` cannot appear in either part, so two pairs never share a key.
        key: format!("{tenant_id}/{session_id}"),
    })
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_MESSAGE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

fn window(rows: Vec<TimestampedMessage>) -> Vec<ChatMessage> {
    let mut total = 0;
    let mut kept = Vec::new();
    for row in rows.into_iter().rev().take(MAX_MESSAGES) {
        let ChatMessage { role, content } = row.message;
        // Same `[time] text` shape the current message gets.
        let content = match row.created_at {
            Some(at) if role == "user" => format!(
                "[{}] {content}",
                at.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S %Z")
            ),
            _ => content,
        };
        total += content.chars().count();
        if total > MAX_TOTAL_CHARS {
            break;
        }
        kept.push(ChatMessage { role, content });
    }
    kept.reverse();
    // Never open on a reply whose question was cut off.
    let first_user = kept.iter().position(|m| m.role == "user");
    first_user.map_or_else(Vec::new, |i| kept.split_off(i))
}

impl Thread {
    pub(crate) fn load(&self) -> Vec<ChatMessage> {
        window(self.store.load_with_timestamps(&self.key))
    }

    /// Record a finished exchange. Failed turns are not recorded.
    pub(crate) fn record(&self, user: &str, assistant: &str) {
        if user.trim().is_empty() || assistant.trim().is_empty() {
            return;
        }
        for message in [
            ChatMessage::user(clip(user)),
            ChatMessage::assistant(clip(assistant)),
        ] {
            if let Err(e) = self.store.append(&self.key, &message) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "tenant session history append failed"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_turn_sees_the_previous_exchange() {
        let dir = tempfile::tempdir().unwrap();
        let thread = open(dir.path(), "u1.leads", "bot_42").unwrap();
        assert!(thread.load().is_empty());
        thread.record("write a hero", "Want three variants?");

        let history = open(dir.path(), "u1.leads", "bot_42").unwrap().load();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, "user");
        assert!(history[0].content.ends_with("] write a hero"));
        assert_eq!(history[1].role, "assistant");
        assert_eq!(history[1].content, "Want three variants?");
    }

    #[test]
    fn tenants_agents_and_sessions_never_share_history() {
        let dir = tempfile::tempdir().unwrap();
        open(dir.path(), "u1.leads", "s1")
            .unwrap()
            .record("secret", "ok");
        for (tenant, session) in [("u2.leads", "s1"), ("u1.finance", "s1"), ("u1.leads", "s2")] {
            assert!(open(dir.path(), tenant, session).unwrap().load().is_empty());
        }
    }

    #[test]
    fn history_stays_out_of_the_gateway_session_store() {
        let dir = tempfile::tempdir().unwrap();
        open(dir.path(), "u1.leads", "s1").unwrap().record("a", "b");
        assert!(!SqliteSessionBackend::db_path(dir.path()).exists());
    }

    #[test]
    fn replay_is_bounded_and_starts_with_a_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let thread = open(dir.path(), "u1.leads", "s1").unwrap();
        for i in 0..30 {
            thread.record(&format!("q{i}"), &format!("a{i}"));
        }
        let history = thread.load();
        assert_eq!(history.len(), MAX_MESSAGES);
        assert_eq!(history[0].role, "user");
        assert_eq!(history.last().unwrap().content, "a29");

        for _ in 0..4 {
            thread.record("big", &"é".repeat(MAX_MESSAGE_CHARS + 10));
        }
        let history = thread.load();
        assert!(
            history
                .iter()
                .map(|m| m.content.chars().count())
                .sum::<usize>()
                <= MAX_TOTAL_CHARS
        );
        assert_eq!(history[0].role, "user");
    }

    #[test]
    fn rooms_drafts_and_unattended_turns_are_not_conversations() {
        assert!(is_conversation_turn("console_u1_abc", "halo", false, false));
        assert!(is_conversation_turn("bot_42", "Ya", false, false));
        assert!(!is_conversation_turn("bot_42", "Ya", true, false));
        assert!(!is_conversation_turn("bot_42", "Ya", false, true));
        assert!(!is_conversation_turn(
            "console_u1_abc",
            "<room_context>\nx",
            false,
            false
        ));
        assert!(!is_conversation_turn(
            "console_u1_wa_9",
            "draft",
            false,
            false
        ));
    }
}
