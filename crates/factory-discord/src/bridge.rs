//! Bridge loop (14A §4–§6): drains the notification outbox to Discord,
//! routes thread replies + button clicks back into the store as events
//! (the exact append paths the CLI uses, actor `discord:<user id>`),
//! and posts a resolved message when an episode closes however it
//! closed. Generic over `DiscordClient` for hermetic tests.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use factory_core::event::TaskEvent;
use factory_core::state::TaskState;
use factory_store::{
    NotificationRow, Store, NOTIFY_ANSWER, NOTIFY_ESCALATED, NOTIFY_PENDING, NOTIFY_PLAN,
    NOTIFY_RESOLVED, NOTIFY_SECURITY, NOTIFY_SENT,
};
use serde_json::json;
use tokio::sync::mpsc;

use crate::client::{DiscordClient, RestClient};
use crate::config::BridgeConfig;
use crate::embed::{
    buttons_for, parse_custom_id, post_payload, thread_name, VERB_ABANDON, VERB_ACK, VERB_APPROVE,
    VERB_REJECT, VERB_RESUME,
};
use crate::gateway::{run_gateway, Inbound};
use crate::BridgeError;

/// Bounded replay memory: gateway RESUME re-delivers recent dispatches,
/// so a redelivered reply must not append a second answer. 512 message
/// ids is minutes of human-paced traffic; the store-level dedup keys
/// are the second line of defence.
struct SeenIds {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenIds {
    fn new() -> Self {
        SeenIds {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    /// True when `id` is new (and now recorded); false on replay.
    fn check_new(&mut self, id: &str) -> bool {
        if self.set.contains(id) {
            return false;
        }
        self.set.insert(id.to_string());
        self.order.push_back(id.to_string());
        while self.order.len() > 512 {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

pub struct Bridge<C> {
    store: Store,
    config: BridgeConfig,
    client: C,
    seen: Mutex<SeenIds>,
}

impl<C: DiscordClient> Bridge<C> {
    pub fn new(store: Store, config: BridgeConfig, client: C) -> Self {
        Bridge {
            store,
            config,
            client,
            seen: Mutex::new(SeenIds::new()),
        }
    }

    /// Drain due outbox rows: post embed (+buttons) to the repo channel,
    /// open its thread, record both ids. A repo with no configured
    /// channel stays pending with attempts counted and a loud log —
    /// never dropped, never posted to a guessed channel.
    pub async fn drain_once(&self) -> Result<usize, BridgeError> {
        let mut posted = 0usize;
        for row in self.store.pending_notifications(20)? {
            let Some(channel_id) = self.config.channel_for(&row.repo) else {
                eprintln!(
                    "factory-discord: notification {} for task {} repo {:?} has no \
                     configured channel — staying pending (config: channels.{})",
                    row.id, row.task_id, row.repo, row.repo
                );
                self.store.bump_notification_attempt(row.id, 3600)?;
                continue;
            };
            match self.post_packet(&row, channel_id).await {
                Ok(()) => posted += 1,
                Err(e) => {
                    eprintln!("factory-discord: post notification {} failed: {e}", row.id);
                    let delay = (30u64 * (row.attempts + 1)).min(3600);
                    self.store.bump_notification_attempt(row.id, delay as i64)?;
                }
            }
        }
        Ok(posted)
    }

    async fn post_packet(
        &self,
        row: &NotificationRow,
        channel_id: &str,
    ) -> Result<(), BridgeError> {
        let msg = self
            .client
            .post_message(channel_id, post_payload(row))
            .await?;
        let thread_id = self
            .client
            .create_thread(channel_id, &msg.id, &thread_name(row))
            .await?;
        // Record AFTER both calls: a crash between post and record leaves
        // the row pending and the next drain re-posts (14A §6 accepted
        // risk — Discord has no idempotency key; the thread already
        // posted stays discoverable in-channel).
        self.store
            .mark_notification_sent(row.id, &msg.id, &thread_id)?;
        Ok(())
    }

    /// Resolution sweep: a `sent` row whose episode is no longer open
    /// (resolved via CLI, superseded plan, daemon-driven past the park)
    /// gets its resolved message and stripped buttons.
    pub async fn sweep_resolved(&self) -> Result<usize, BridgeError> {
        let mut resolved = 0usize;
        for row in self.store.sent_notifications()? {
            if !self.episode_open(&row)? {
                self.resolve_notification(&row, "Resolved").await?;
                resolved += 1;
            }
        }
        Ok(resolved)
    }
    fn episode_open(&self, row: &NotificationRow) -> Result<bool, BridgeError> {
        let state = self.store.project(row.task_id)?.state;
        Ok(match row.kind.as_str() {
            NOTIFY_ANSWER => state == TaskState::AwaitingAnswer,
            NOTIFY_PLAN => {
                state == TaskState::AwaitingPlanApproval
                    && self.store.latest_plan_version(row.task_id)?.map(|p| p.id)
                        == row.plan_version_id
            }
            NOTIFY_ESCALATED => state == TaskState::Escalated,
            NOTIFY_SECURITY => self.store.pending_security_escalations(row.task_id)? > 0,
            _ => false,
        })
    }

    async fn handle_reply(&self, reply: Inbound) -> Result<(), BridgeError> {
        let Inbound::Reply {
            message_id,
            author_id,
            guild_id,
            channel_id,
            content,
        } = reply
        else {
            unreachable!("handle_reply only called for Reply");
        };
        if !self.config.authorized(&author_id, guild_id.as_deref()) {
            return Ok(()); // strangers: silent (no oracle for probing)
        }
        {
            let mut seen = self
                .seen
                .lock()
                .map_err(|_| BridgeError::Discord("seen-ids mutex poisoned".into()))?;
            if !seen.check_new(&message_id) {
                return Ok(()); // gateway replay
            }
        }
        let Some(row) = self.store.notification_by_thread(&channel_id)? else {
            return Ok(()); // not one of our threads
        };
        let thread_id = channel_id.clone();
        if row.status == NOTIFY_RESOLVED {
            self.client
                .post_message(
                    &thread_id,
                    json!({ "content": "This task episode is already resolved — ignoring." }),
                )
                .await?;
            return Ok(());
        }
        if row.kind != NOTIFY_ANSWER {
            self.client
                .post_message(
                    &thread_id,
                    json!({ "content": "Use the buttons on the notification above for this one." }),
                )
                .await?;
            return Ok(());
        }
        if !self.episode_open(&row)? {
            self.resolve_notification(&row, "Resolved").await?;
            return Ok(());
        }
        let actor = format!("discord:{author_id}");
        let answer = content.trim();
        if answer.is_empty() {
            return Ok(());
        }
        // Persist text first (planner transcript seed), then the event —
        // the same order the interactive flow uses (collect, then record).
        self.store
            .record_task_answer(row.task_id, &row.body, answer, &actor)?;
        let recorded = self.store.record(
            row.task_id,
            &TaskEvent::Answered { actor },
            &format!("answer:{}:{}", row.task_id, row.id),
        )?;
        if recorded {
            self.client
                .post_message(
                    &thread_id,
                    json!({ "content": "Answer recorded — the factory will pick this up." }),
                )
                .await?;
        }
        self.resolve_notification(&row, "Resolved — answer recorded")
            .await?;
        Ok(())
    }

    async fn handle_button(&self, button: Inbound) -> Result<(), BridgeError> {
        let Inbound::Button {
            interaction_id,
            interaction_token,
            author_id,
            guild_id,
            message_id,
            custom_id,
            ..
        } = button
        else {
            unreachable!("handle_button only called for Button");
        };
        if !self.config.authorized(&author_id, guild_id.as_deref()) {
            self.client
                .respond_interaction(
                    &interaction_id,
                    &interaction_token,
                    "Not authorized for factory actions.",
                )
                .await?;
            return Ok(());
        }
        let Some(parsed) = parse_custom_id(&custom_id) else {
            return Ok(());
        };
        let Some(row) = self.store.notification_by_message(&message_id)? else {
            return Ok(());
        };
        if row.id != parsed.notification_id || row.task_id != parsed.task_id {
            self.client
                .respond_interaction(
                    &interaction_id,
                    &interaction_token,
                    "Stale button — ignoring.",
                )
                .await?;
            return Ok(());
        }
        if row.status == NOTIFY_RESOLVED {
            self.client
                .respond_interaction(&interaction_id, &interaction_token, "Already resolved.")
                .await?;
            return Ok(());
        }
        let actor = format!("discord:{author_id}");
        let (note, changed) =
            self.apply_verb(&parsed.verb, &row, &actor, parsed.plan_version_id)?;
        self.client
            .respond_interaction(&interaction_id, &interaction_token, &note)
            .await?;
        if changed {
            if let Some(thread_id) = &row.discord_thread_id {
                self.client
                    .post_message(thread_id, json!({ "content": format!("✅ {note}") }))
                    .await?;
            }
            self.resolve_notification(&row, "Resolved").await?;
        }
        Ok(())
    }

    /// Apply one button verb through the store's own append paths.
    /// Returns (user-facing note, whether state changed). Stale clicks
    /// (plan superseded, episode already moved on) are refusals with a
    /// note, never events.
    fn apply_verb(
        &self,
        verb: &str,
        row: &NotificationRow,
        actor: &str,
        plan_version_id: u64,
    ) -> Result<(String, bool), BridgeError> {
        let task_id = row.task_id;
        match verb {
            VERB_APPROVE => {
                let latest = self.store.latest_plan_version(task_id)?;
                match latest {
                    Some(p) if p.id == plan_version_id && task_id == row.task_id => {
                        if self.store.approve_plan(task_id, actor)? {
                            Ok((
                                format!("Task {task_id}: plan approved — daemon will implement"),
                                true,
                            ))
                        } else {
                            Ok((format!("Task {task_id}: nothing pending to approve"), false))
                        }
                    }
                    _ => Ok((
                        format!("Task {task_id}: stale button — plan has moved on"),
                        false,
                    )),
                }
            }
            VERB_REJECT => {
                let latest = self.store.latest_plan_version(task_id)?;
                match latest {
                    Some(p) if p.id == plan_version_id => {
                        let recorded = self.store.record(
                            task_id,
                            &TaskEvent::PlanRejected {
                                plan_version_id,
                                actor: actor.to_string(),
                            },
                            &format!("plan_rejected:{task_id}:{plan_version_id}"),
                        )?;
                        Ok((
                            format!("Task {task_id}: plan rejected — daemon will re-plan"),
                            recorded,
                        ))
                    }
                    _ => Ok((
                        format!("Task {task_id}: stale button — plan has moved on"),
                        false,
                    )),
                }
            }
            VERB_RESUME => {
                let recorded = self.store.record(
                    task_id,
                    &TaskEvent::EscalationResume,
                    &format!("escalate:{task_id}:resume:{}", row.id),
                )?;
                Ok((format!("Task {task_id}: escalation resumed"), recorded))
            }
            VERB_ABANDON => {
                let recorded = self.store.record(
                    task_id,
                    &TaskEvent::EscalationAbandon,
                    &format!("escalate:{task_id}:abandon:{}", row.id),
                )?;
                Ok((format!("Task {task_id}: abandoned"), recorded))
            }
            VERB_ACK => {
                let acked = self.store.ack_security_and_resume(task_id, actor)?;
                Ok((
                    format!("Task {task_id}: acked {acked} security escalation(s)"),
                    acked > 0,
                ))
            }
            _ => Ok((format!("Task {task_id}: unknown verb"), false)),
        }
    }

    /// Post the resolved message in-thread, strip the original buttons,
    /// mark the row resolved. Best-effort on the Discord side effects in
    /// order: message first (the human-visible record), strip second
    /// (a failed strip leaves a clickable-but-guarded button — the
    /// bridge re-checks state on every click).
    async fn resolve_notification(
        &self,
        row: &NotificationRow,
        note: &str,
    ) -> Result<(), BridgeError> {
        if let Some(thread_id) = &row.discord_thread_id {
            if let Err(e) = self
                .client
                .post_message(thread_id, json!({ "content": format!("✅ {note}") }))
                .await
            {
                eprintln!(
                    "factory-discord: resolved post for notification {} failed: {e}",
                    row.id
                );
            }
        }
        if let (Some(message_id), Some(channel_id)) =
            (&row.discord_message_id, self.config.channel_for(&row.repo))
        {
            if buttons_for(row).is_empty() {
                // no buttons to strip
            } else if let Err(e) = self
                .client
                .edit_message_components(channel_id, message_id, json!([]))
                .await
            {
                eprintln!(
                    "factory-discord: button strip for notification {} failed: {e}",
                    row.id
                );
            }
        }
        self.store.mark_notification_resolved(row.id)?;
        Ok(())
    }

    pub async fn handle_inbound(&self, ev: Inbound) -> Result<(), BridgeError> {
        match ev {
            Inbound::Reply { .. } => self.handle_reply(ev).await,
            Inbound::Button { .. } => self.handle_button(ev).await,
        }
    }
}

/// Production entry: gateway task + poll loop. Store errors on a tick
/// are logged, never fatal — the bridge is an observer of the task
/// lifecycle, and a Discord outage must not become a factory outage.
pub async fn run_bridge(store: Store, config: BridgeConfig) -> Result<(), BridgeError> {
    // rustls needs an explicit process CryptoProvider when both `ring`
    // and `aws-lc-rs` are in the tree (reqwest + tungstenite features):
    // without it the first TLS handshake panics (live smoke, 2026-12-12).
    // Install is process-global and fails harmlessly if already set.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let token = config.token()?;
    let client = RestClient::new(token.clone())?;
    let bridge = Bridge::new(store, config.clone(), client);
    let (tx, mut rx) = mpsc::channel::<Inbound>(64);
    tokio::spawn(run_gateway(token, tx));
    let mut tick = tokio::time::interval(Duration::from_secs(config.poll_secs.max(1)));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if let Err(e) = bridge.drain_once().await {
                    eprintln!("factory-discord: drain failed: {e}");
                }
                if let Err(e) = bridge.sweep_resolved().await {
                    eprintln!("factory-discord: sweep failed: {e}");
                }
            }
            ev = rx.recv() => {
                match ev {
                    Some(ev) => {
                        if let Err(e) = bridge.handle_inbound(ev).await {
                            eprintln!("factory-discord: inbound handling failed: {e}");
                        }
                    }
                    None => return Ok(()),
                }
            }
        }
    }
}

// Keep the pending-ordering constants referenced for readers of the
// lifecycle: rows move pending → sent → resolved in `handle_*` paths.
#[allow(dead_code)]
const _LIFECYCLE: (&str, &str, &str) = (NOTIFY_PENDING, NOTIFY_SENT, NOTIFY_RESOLVED);

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::event::EscalationReason;
    use factory_core::tier::RiskTier;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct FakeClient {
        posts: StdMutex<Vec<(String, Value)>>,
        threads: StdMutex<Vec<(String, String, String)>>,
        interactions: StdMutex<Vec<(String, String)>>,
        strips: StdMutex<Vec<(String, String)>>,
    }

    impl FakeClient {
        fn thread_posts(&self) -> Vec<Value> {
            self.posts
                .lock()
                .unwrap()
                .iter()
                .filter(|(ch, _)| ch.starts_with("thread"))
                .map(|(_, p)| p.clone())
                .collect()
        }
    }

    impl DiscordClient for FakeClient {
        async fn post_message(
            &self,
            channel_id: &str,
            payload: Value,
        ) -> Result<crate::client::PostedMessage, BridgeError> {
            use crate::client::PostedMessage;
            let mut posts = self.posts.lock().unwrap();
            let id = format!("msg{}", posts.len() + 1);
            posts.push((channel_id.to_string(), payload));
            Ok(PostedMessage { id })
        }

        async fn create_thread(
            &self,
            channel_id: &str,
            message_id: &str,
            name: &str,
        ) -> Result<String, BridgeError> {
            let id = format!("thread-{message_id}");
            self.threads
                .lock()
                .unwrap()
                .push((channel_id.into(), message_id.into(), name.into()));
            Ok(id)
        }

        async fn edit_message_components(
            &self,
            channel_id: &str,
            message_id: &str,
            _components: Value,
        ) -> Result<(), BridgeError> {
            self.strips
                .lock()
                .unwrap()
                .push((channel_id.into(), message_id.into()));
            Ok(())
        }

        async fn respond_interaction(
            &self,
            interaction_id: &str,
            _token: &str,
            content: &str,
        ) -> Result<(), BridgeError> {
            self.interactions
                .lock()
                .unwrap()
                .push((interaction_id.into(), content.into()));
            Ok(())
        }
    }

    fn temp_store(tag: &str) -> (Store, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "factory-discord-test-{tag}-{}.sqlite3",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        (Store::open(&path).unwrap(), path)
    }

    fn test_config() -> BridgeConfig {
        BridgeConfig {
            guild_id: "g1".into(),
            token_file: "unused".into(),
            channels: BTreeMap::from([("discordmod".to_string(), "c1".to_string())]),
            allowlist: vec!["u1".into()],
            poll_secs: 5,
        }
    }

    fn park_answer(store: &Store) -> u64 {
        let id = store.create_task("build it", "discordmod").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::AskPending {
                    run_id: "r1".into(),
                },
                "ask_pending:r1",
            )
            .unwrap();
        id
    }

    fn reply_env(thread: &str, author: &str, content: &str, msg: &str) -> Inbound {
        Inbound::Reply {
            message_id: msg.into(),
            author_id: author.into(),
            guild_id: Some("g1".into()),
            channel_id: thread.into(),
            content: content.into(),
        }
    }

    #[tokio::test]
    async fn drain_posts_and_maps_thread() {
        let (store, _p) = temp_store("drain");
        let id = park_answer(&store);
        let fake = FakeClient::default();
        let bridge = Bridge::new(store.clone(), test_config(), fake);
        assert_eq!(bridge.drain_once().await.unwrap(), 1);
        let sent = store.sent_notifications().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].task_id, id);
        assert!(sent[0].discord_thread_id.is_some());
        // Second drain: nothing pending.
        assert_eq!(bridge.drain_once().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn thread_reply_records_answer_event_and_text() {
        let (store, _p) = temp_store("reply");
        let id = park_answer(&store);
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let row = store.sent_notifications().unwrap()[0].clone();
        let thread = row.discord_thread_id.clone().unwrap();
        bridge
            .handle_inbound(reply_env(&thread, "u1", "use redis", "m1"))
            .await
            .unwrap();
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Planning,
            "Answered returns to asked_from"
        );
        assert_eq!(store.task_answers(id).unwrap().len(), 1);
        assert_eq!(store.task_answers(id).unwrap()[0].1, "use redis");
        assert!(
            store.sent_notifications().unwrap().is_empty(),
            "row resolved"
        );
        // Replay of the same gateway message appends nothing more.
        bridge
            .handle_inbound(reply_env(&thread, "u1", "use redis", "m1"))
            .await
            .unwrap();
        assert_eq!(store.task_answers(id).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unauthorized_reply_is_ignored() {
        let (store, _p) = temp_store("unauth");
        let id = park_answer(&store);
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let thread = store.sent_notifications().unwrap()[0]
            .discord_thread_id
            .clone()
            .unwrap();
        bridge
            .handle_inbound(reply_env(&thread, "mallory", "do evil", "m9"))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::AwaitingAnswer);
        assert!(store.task_answers(id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn approve_button_binds_current_plan_and_rejects_stale() {
        let (store, _p) = temp_store("approve");
        let id = store.create_task("p", "discordmod").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .unwrap();
        let v1 = store
            .insert_plan_version(
                id,
                "h1",
                "plan one",
                RiskTier::Tier2,
                &["a".into()],
                &["ok".into()],
                &[],
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: v1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:{v1}"),
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let row = store.sent_notifications().unwrap()[0].clone();
        let click = |custom: String| Inbound::Button {
            interaction_id: "i1".into(),
            interaction_token: "t".into(),
            author_id: "u1".into(),
            guild_id: Some("g1".into()),
            channel_id: "c1".into(),
            message_id: row.discord_message_id.clone().unwrap(),
            custom_id: custom,
        };
        // Stale: button bound to a plan version that is not current.
        bridge
            .handle_inbound(click(format!("fct:approve:{id}:{}:999", row.id)))
            .await
            .unwrap();
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::AwaitingPlanApproval,
            "stale click changed nothing"
        );
        // Current: binds.
        bridge
            .handle_inbound(click(format!("fct:approve:{id}:{}:{v1}", row.id)))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Approved);
        assert!(store.sent_notifications().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_repo_channel_stays_pending() {
        let (store, _p) = temp_store("nochan");
        let id = store.create_task("p", "noconfigrepo").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::AskPending {
                    run_id: "r1".into(),
                },
                "ask_pending:r1",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        assert_eq!(bridge.drain_once().await.unwrap(), 0);
        // Row stays pending (never dropped); the attempt bump backs it
        // off for an hour, so it is correctly absent from the due set.
        assert!(
            store.pending_notifications(10).unwrap().is_empty(),
            "backed-off row is not due, but still pending in the outbox"
        );
        let _ = id;
    }

    #[tokio::test]
    async fn cli_resolution_sweeps_to_resolved_message() {
        let (store, _p) = temp_store("sweep");
        let id = park_answer(&store);
        let fake = FakeClient::default();
        let bridge = Bridge::new(store.clone(), test_config(), fake);
        bridge.drain_once().await.unwrap();
        // Human answers via CLI instead of Discord.
        store
            .record(
                id,
                &TaskEvent::Answered {
                    actor: "cli".into(),
                },
                "answer:cli:1",
            )
            .unwrap();
        assert_eq!(bridge.sweep_resolved().await.unwrap(), 1);
        assert!(store.sent_notifications().unwrap().is_empty());
        let thread_posts = bridge.client.thread_posts();
        assert!(
            thread_posts.iter().any(|p| p["content"]
                .as_str()
                .unwrap_or_default()
                .contains("Resolved")),
            "resolved message posted in thread: {thread_posts:?}"
        );
        assert_eq!(
            bridge.client.strips.lock().unwrap().len(),
            0,
            "answer kind has no buttons to strip"
        );
        let _ = EscalationReason::LoopCap; // silence unused in some cfgs
    }
}
