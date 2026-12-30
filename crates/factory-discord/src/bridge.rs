//! Bridge loop (14A §4–§6): drains the notification outbox to Discord,
//! routes thread replies + button clicks back into the store as events
//! (the exact append paths the CLI uses, actor `discord:<user id>`),
//! and posts a resolved message when an episode closes however it
//! closed. Generic over `DiscordClient` for hermetic tests.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use factory_core::event::TaskEvent;
use factory_core::state::TaskState;
use factory_store::{
    NotificationRow, Store, StoreError, NOTIFY_ANSWER, NOTIFY_ESCALATED, NOTIFY_FOREMAN_ANSWER,
    NOTIFY_FOREMAN_CLUSTER, NOTIFY_FOREMAN_PR_CONFIRM, NOTIFY_PENDING, NOTIFY_PLAN,
    NOTIFY_RESOLVED, NOTIFY_SECURITY, NOTIFY_SENT,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::client::{DiscordClient, RestClient};
use crate::config::{BridgeConfig, Permission};
use crate::embed::{
    buttons_for, parse_custom_id, post_payload, thread_name, VERB_ABANDON, VERB_ACK, VERB_APPROVE,
    VERB_MERGE_CONFIRM, VERB_OPEN_PR, VERB_REJECT, VERB_RESUME,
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
    /// SVG diagram for a packet post, when the kind carries chartable
    /// data; None falls back to a plain embed post.
    fn packet_diagram(&self, row: &NotificationRow) -> Option<String> {
        use crate::diagram;
        let color = crate::embed::color_for(&row.kind);
        match row.kind.as_str() {
            NOTIFY_PLAN => {
                let plan_id = row.plan_version_id?;
                let plans = self.store.plan_versions(row.task_id).ok()?;
                let plan = plans.iter().find(|p| p.id == plan_id)?;
                let subject = plan
                    .body
                    .lines()
                    .find(|l| l.starts_with("# "))
                    .map(|l| l[2..].trim().to_string())
                    .filter(|t| !t.is_empty() && t != "Plan")
                    .unwrap_or_else(|| {
                        plan.body
                            .lines()
                            .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                            .unwrap_or("")
                            .trim()
                            .to_string()
                    });
                Some(diagram::plan_diagram(
                    &subject,
                    &plan.tier,
                    &plan.scope_paths,
                    plan.protected_path_decls.len(),
                    color,
                ))
            }
            NOTIFY_SECURITY => {
                let triggers = self.store.unacked_security_triggers(row.task_id).ok()?;
                if triggers.is_empty() {
                    None
                } else {
                    Some(diagram::security_diagram(&triggers, color))
                }
            }
            NOTIFY_ESCALATED => {
                let short = row.title.rsplit(" — ").next().unwrap_or("escalated").trim();
                Some(diagram::escalated_diagram(short, color))
            }
            NOTIFY_ANSWER => {
                let n = row
                    .body
                    .lines()
                    .filter(|l| l.trim().chars().next().is_some_and(|c| c.is_ascii_digit()))
                    .count();
                if n == 0 {
                    None
                } else {
                    Some(diagram::answer_diagram(n, color))
                }
            }
            _ => None,
        }
    }

    async fn post_packet(
        &self,
        row: &NotificationRow,
        channel_id: &str,
    ) -> Result<(), BridgeError> {
        let svg = self.packet_diagram(row);
        let payload = post_payload(row, svg.is_some());
        let msg = match &svg {
            Some(bytes) => {
                self.client
                    .post_message_with_file(channel_id, payload, "diagram.svg", bytes.as_bytes())
                    .await?
            }
            None => self.client.post_message(channel_id, payload).await?,
        };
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
            // Per-row isolation: one row whose episode cannot be
            // evaluated (a store error on that row alone) must never
            // abort the sweep for the rest of the outbox — log and move
            // on; the row retries next sweep. (15A P0: the foreman's
            // task-less rows used to kill the whole sweep via
            // `no such task: 0`, before the sentinel guard below.)
            match self.episode_open(&row) {
                Ok(true) => continue,
                Ok(false) => {
                    self.resolve_notification(&row, "Resolved").await?;
                    resolved += 1;
                }
                Err(e) => {
                    eprintln!(
                        "factory-discord: sweep: episode check failed for notification {} — skipping, retries next sweep: {e}",
                        row.id
                    );
                }
            }
        }
        Ok(resolved)
    }
    fn episode_open(&self, row: &NotificationRow) -> Result<bool, BridgeError> {
        // Task-less foreman notifications carry the 0 sentinel (the
        // notifications table's task_id is NOT NULL): no task row exists
        // whose state could keep the episode open. P0 foreman kinds are
        // one-shot — closed, so they resolve after posting like the `_`
        // arm below; P1's kinds grow kind-scoped lifecycles first.
        if row.task_id == 0 {
            return Ok(false);
        }
        let state = self.store.project(row.task_id)?.state;
        Ok(match row.kind.as_str() {
            NOTIFY_ANSWER => state == TaskState::AwaitingAnswer,
            NOTIFY_PLAN => {
                state == TaskState::AwaitingPlanApproval
                    && self.store.latest_plan_version(row.task_id)?.map(|p| p.id)
                        == row.plan_version_id
            }
            NOTIFY_ESCALATED => state == TaskState::Escalated,
            // 15A §5.2: the PR-confirm packet's episode is the park it
            // announces — open while the row sits `Escalated` (the
            // sweep must never strip the button before a human clicks),
            // closed once the confirm (or anything else) moves the row
            // out of the park.
            NOTIFY_FOREMAN_PR_CONFIRM => state == TaskState::Escalated,
            NOTIFY_SECURITY => self.store.pending_security_escalations(row.task_id)? > 0,
            // 15A P1: the foreman owns the cluster packet's lifecycle —
            // it resolves the notification when the episode closes (P3).
            // The packet's episode is not the task's state, so the sweep
            // must never auto-resolve it: cluster rows stay open. The
            // `task_id == 0` guard above does not shadow this arm — a
            // cluster packet always names its first task, so it reaches
            // the kind match with a real id.
            NOTIFY_FOREMAN_CLUSTER => true,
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
        // 15A §7 (P2): on a foreman packet thread (cluster packet,
        // delivered answer) an allowlisted reply IS a question for the
        // foreman — record it instead of the buttons hint, which fires
        // for every other non-answer kind.
        if row.kind == NOTIFY_FOREMAN_CLUSTER || row.kind == NOTIFY_FOREMAN_ANSWER {
            return self.record_thread_question(&row, &channel_id, &author_id, content);
        }
        if row.kind == NOTIFY_PLAN {
            // Per-person permission matrix (14A §5, gap 12): change
            // notes are the Answer class. A refusal is an in-thread
            // note and appends NOTHING — no event, no resolution.
            if !self
                .config
                .permission_granted(&author_id, Permission::Answer)
            {
                self.client
                    .post_message(
                        &thread_id,
                        json!({ "content": permission_refusal(Permission::Answer) }),
                    )
                    .await?;
                return Ok(());
            }
            // 14A v2: while a plan waits, a thread reply IS the change
            // request — the daemon re-plans carrying these notes, and the
            // new plan arrives as a new notification. Approve/Reject stay
            // on the buttons.
            let notes = content.trim();
            if notes.is_empty() {
                return Ok(());
            }
            if !self.episode_open(&row)? {
                self.resolve_notification(&row, "Resolved").await?;
                return Ok(());
            }
            let plan_id = row.plan_version_id.unwrap_or(0);
            let recorded = self.store.record(
                row.task_id,
                &TaskEvent::ChangesRequested {
                    plan_version_id: plan_id,
                    notes: notes.to_string(),
                },
                &format!("changes:{}:{}", row.task_id, Utc::now().to_rfc3339()),
            )?;
            if recorded {
                self.client
                    .post_message(
                        &thread_id,
                        json!({ "content": "Change notes recorded — the planner re-plans; the new plan arrives as a new notification." }),
                    )
                    .await?;
            }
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
        // Per-person permission matrix (14A §5, gap 12): answers are
        // the Answer class. Gated before the episode check so a refused
        // user can neither append nor trigger a resolution.
        if !self
            .config
            .permission_granted(&author_id, Permission::Answer)
        {
            self.client
                .post_message(
                    &thread_id,
                    json!({ "content": permission_refusal(Permission::Answer) }),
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

    /// 15A §7 (P2) inbound Q&A, thread side: a message on a sent foreman
    /// packet thread (cluster packet, delivered answer) from an
    /// allowlisted user IS a question — record it for the foreman's
    /// watcher. The answer arrives as a `foreman_answer` notification
    /// routed by the question's task repo; the bridge posts nothing here
    /// (the buttons hint must not fire either — these threads carry no
    /// buttons), so the thread stays silent until the answer.
    ///
    /// Dedup: the gateway's seen-id memory (checked in `handle_reply`
    /// before routing) is the guard — the `foreman_questions` table has
    /// no dedup key of its own.
    fn record_thread_question(
        &self,
        row: &NotificationRow,
        thread_id: &str,
        author_id: &str,
        content: String,
    ) -> Result<(), BridgeError> {
        let text = content.trim();
        if text.is_empty() {
            return Ok(()); // blank or attachment-only: nothing to ask
        }
        // The thread's parent channel: the row was posted to the repo's
        // configured channel, so the mapping resolves (config loads once
        // at boot); empty only if config changed under the bridge.
        let channel = self.config.channel_for(&row.repo).unwrap_or_default();
        // The 0 sentinel (task-less foreman rows) is not a task id.
        let task_id = if row.task_id != 0 {
            Some(row.task_id)
        } else {
            None
        };
        // ctx: channel + thread. `question_id` is the row's own id — not
        // known before the insert and the store exposes no ctx update,
        // so it is omitted; readers hold `ForemanQuestion.id`.
        let ctx = json!({ "channel": channel, "thread": thread_id });
        self.store.foreman_record_question(
            &format!("discord:{author_id}"),
            "discord",
            task_id,
            text,
            &ctx.to_string(),
        )?;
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
                    json!({ "content": "Not authorized for factory actions." }),
                )
                .await?;
            return Ok(());
        }
        let Some(parsed) = parse_custom_id(&custom_id) else {
            return Ok(());
        };
        // Per-person permission matrix (14A §5, gap 12): membership
        // passed (`authorized` above); this is the narrowing. A refusal
        // is a note, never an event — nothing is appended, nothing
        // resolved.
        let perm = match parsed.verb.as_str() {
            VERB_APPROVE | VERB_REJECT => Permission::Approve,
            VERB_RESUME | VERB_ABANDON => Permission::Escalate,
            VERB_ACK => Permission::Ack,
            // 15A §5.2: the PR-confirm resolves an escalation-side park
            // (ResultsGate) — the same class as Resume/Abandon.
            VERB_OPEN_PR | VERB_MERGE_CONFIRM => Permission::Escalate,
            // parse_custom_id admits only the known verbs.
            _ => return Ok(()),
        };
        if !self.config.permission_granted(&author_id, perm) {
            self.client
                .respond_interaction(
                    &interaction_id,
                    &interaction_token,
                    json!({ "content": permission_refusal(perm) }),
                )
                .await?;
            return Ok(());
        }
        let Some(row) = self.store.notification_by_message(&message_id)? else {
            return Ok(());
        };
        if row.id != parsed.notification_id || row.task_id != parsed.task_id {
            self.client
                .respond_interaction(
                    &interaction_id,
                    &interaction_token,
                    json!({ "content": "Stale button — ignoring." }),
                )
                .await?;
            return Ok(());
        }
        if row.status == NOTIFY_RESOLVED {
            self.client
                .respond_interaction(
                    &interaction_id,
                    &interaction_token,
                    json!({ "content": "Already resolved." }),
                )
                .await?;
            return Ok(());
        }
        let actor = format!("discord:{author_id}");
        let (note, changed) =
            self.apply_verb(&parsed.verb, &row, &actor, parsed.plan_version_id)?;
        self.client
            .respond_interaction(
                &interaction_id,
                &interaction_token,
                json!({ "content": note }),
            )
            .await?;
        if changed {
            // One thread message only: the resolve post carries the
            // action note (posting it here AND in resolve doubled it —
            // caught in the live smoke thread).
            self.resolve_notification(&row, &note).await?;
        }
        Ok(())
    }

    /// 14A v2 slash commands: `/status` (ephemeral board), `/run`
    /// (queue a new task), `/ask` (15A §7 question for the foreman).
    /// Same authorization gate as every other inbound: allowlisted user
    /// in our guild, or an ephemeral refusal.
    async fn handle_command(&self, cmd: Inbound) -> Result<(), BridgeError> {
        let Inbound::Command {
            interaction_id,
            interaction_token,
            author_id,
            guild_id,
            channel_id,
            name,
            options,
            ..
        } = cmd
        else {
            unreachable!("handle_command only called for Command");
        };
        if !self.config.authorized(&author_id, guild_id.as_deref()) {
            self.client
                .respond_interaction(
                    &interaction_id,
                    &interaction_token,
                    json!({ "content": "Not authorized for factory commands." }),
                )
                .await?;
            return Ok(());
        }
        // Per-person permission matrix (14A §5, gap 12): `/status` and
        // `/run` are distinct permissions; unknown commands keep their
        // existing path below.
        let perm = match name.as_str() {
            "status" => Some(Permission::Status),
            "run" => Some(Permission::Run),
            _ => None,
        };
        if let Some(perm) = perm {
            if !self.config.permission_granted(&author_id, perm) {
                self.client
                    .respond_interaction(
                        &interaction_id,
                        &interaction_token,
                        json!({ "content": permission_refusal(perm) }),
                    )
                    .await?;
                return Ok(());
            }
        }
        let opt = |k: &str| options.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        match name.as_str() {
            "status" => {
                let embed = self.status_embed()?;
                self.client
                    .respond_interaction(
                        &interaction_id,
                        &interaction_token,
                        json!({ "embeds": [embed] }),
                    )
                    .await?;
            }
            "run" => {
                let prompt = opt("prompt").unwrap_or_default();
                let repo = opt("repo").unwrap_or_default();
                let prompt = prompt.trim();
                if prompt.is_empty() || repo.trim().is_empty() {
                    self.client
                        .respond_interaction(
                            &interaction_id,
                            &interaction_token,
                            json!({ "content": "/run needs both a prompt and a repo." }),
                        )
                        .await?;
                    return Ok(());
                }
                let names = registry_repo_names();
                if !names.contains(&repo) {
                    self.client
                        .respond_interaction(
                            &interaction_id,
                            &interaction_token,
                            json!({ "content": format!("repo `{repo}` is not in the factory registry: {}", names.join(", ")) }),
                        )
                        .await?;
                    return Ok(());
                }
                let id = self.store.create_task(prompt, &repo)?;
                self.client
                    .respond_interaction(
                        &interaction_id,
                        &interaction_token,
                        json!({ "content": format!("Task {id} queued for {repo} — the daemon will plan it; questions and approvals arrive in the {repo} channel.") }),
                    )
                    .await?;
            }
            "ask" => {
                // 15A §7 (P2) inbound Q&A: record the question for the
                // foreman's watcher; the answer arrives as a
                // foreman_answer notification routed by the question's
                // task repo (in-thread delivery is P4). The ctx carries
                // the invocation channel only — the interaction dispatch
                // surfaces no thread distinction (a command run inside a
                // thread reports the thread id as its channel, without a
                // channel-type field to tell them apart), so the thread
                // key is omitted.
                let question = opt("question").unwrap_or_default();
                let question = question.trim();
                if question.is_empty() {
                    self.client
                        .respond_interaction(
                            &interaction_id,
                            &interaction_token,
                            json!({ "content": "/ask needs a question." }),
                        )
                        .await?;
                    return Ok(());
                }
                let task = match opt("task") {
                    None => None,
                    Some(raw) => match raw.trim().parse::<u64>() {
                        Ok(v) => Some(v),
                        Err(_) => {
                            self.client
                                .respond_interaction(
                                    &interaction_id,
                                    &interaction_token,
                                    json!({ "content": "/ask task must be a task id." }),
                                )
                                .await?;
                            return Ok(());
                        }
                    },
                };
                let ctx = json!({ "channel": channel_id });
                let id = self.store.foreman_record_question(
                    &format!("discord:{author_id}"),
                    "discord",
                    task,
                    question,
                    &ctx.to_string(),
                )?;
                self.client
                    .respond_interaction(
                        &interaction_id,
                        &interaction_token,
                        json!({ "content": format!("Question recorded (#{id}) — the foreman answers shortly; answers post to the channel.") }),
                    )
                    .await?;
            }
            other => {
                self.client
                    .respond_interaction(
                        &interaction_id,
                        &interaction_token,
                        json!({ "content": format!("unknown command `{other}`") }),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    /// The ephemeral board: every non-terminal task, one line each, capped.
    fn status_embed(&self) -> Result<Value, BridgeError> {
        let rows = self.store.all_tasks()?;
        let open: Vec<String> = rows
            .iter()
            .filter(|r| !r.state.is_terminal())
            .map(|r| {
                let pr = r
                    .pr_url
                    .as_deref()
                    .map(|u| format!(" · {u}"))
                    .unwrap_or_default();
                format!("#{} · {} · {:?}{pr}", r.id, r.repo, r.state)
            })
            .collect();
        let mut description = open.iter().take(25).cloned().collect::<Vec<_>>().join("\n");
        if open.len() > 25 {
            description.push_str(&format!("\n… and {} more", open.len() - 25));
        }
        if open.is_empty() {
            description = "no open tasks".into();
        }
        Ok(json!({
            "title": "Factory board",
            "description": description,
            "color": 0x5865F2,
            "footer": { "text": format!("{} open task(s)", open.len()) },
        }))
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
            VERB_MERGE_CONFIRM => {
                let projection = self.store.project(task_id)?;
                if projection.state.is_terminal() {
                    return Ok((
                        format!(
                            "Task {task_id}: ANOMALY(merge confirm rejected: terminal state {:?})",
                            projection.state
                        ),
                        false,
                    ));
                }
                if self.store.latest_head(task_id)?.is_none() {
                    return Ok((
                        format!("Task {task_id}: no recorded PR head — nothing to reconcile"),
                        false,
                    ));
                }
                match self.store.record(
                    task_id,
                    &TaskEvent::PrMergedConfirmed {
                        actor: actor.to_string(),
                    },
                    &format!("merge_confirm:{task_id}:{}", row.id),
                ) {
                    Ok(recorded) => Ok((
                        format!(
                            "Task {task_id}: merge confirmed — the daemon verifies the recorded head and applies the closeout"
                        ),
                        recorded,
                    )),
                    Err(StoreError::Transition(e)) => Ok((
                        format!("Task {task_id}: ANOMALY(merge confirm rejected: {e})"),
                        false,
                    )),
                    Err(e) => Err(e.into()),
                }
            }
            VERB_OPEN_PR => {
                // 15A §5.2 "Open the missing PR": the human confirm
                // resolving a ResultsGate park. The daemon's confirm
                // path (flow.rs) pushes the committed work on the next
                // drive — this append only records the human act. Row-
                // scoped dedup mirrors `escalate:{task}:resume:{row.id}`
                // (the resolved-row guard blocks a double click; the key
                // blocks a gateway replay). A non-Escalated row refuses
                // the transition: the anomaly note, never a crash.
                match self.store.record(
                    task_id,
                    &TaskEvent::PrOpenConfirmed {
                        actor: actor.to_string(),
                    },
                    &format!("open_pr:{task_id}:{}", row.id),
                ) {
                    Ok(recorded) => Ok((
                        format!(
                            "Task {task_id}: PR open confirmed — the daemon pushes the committed work and opens the PR"
                        ),
                        recorded,
                    )),
                    Err(StoreError::Transition(e)) => Ok((
                        format!("Task {task_id}: ANOMALY(pr-open confirm rejected: {e})"),
                        false,
                    )),
                    Err(e) => Err(e.into()),
                }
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
            Inbound::Command { .. } => self.handle_command(ev).await,
        }
    }
}

/// The one refusal sentence every permission gate emits (ephemeral for
/// interactions, in-thread for replies). A refusal is a note, never an
/// event: nothing appends, nothing resolves.
fn permission_refusal(perm: Permission) -> String {
    format!(
        "You lack the `{}` permission for this action.",
        perm.as_str()
    )
}

/// Registry repo names for `/run` choices + validation (14A v2): the same
/// registry ladder the CLI/TUI use (env, then the image-baked path, then
/// the worktree copy). Unreadable = empty list = `/run` refuses loudly.
fn registry_repo_names() -> Vec<String> {
    let path = std::env::var_os("FACTORY_CONFIG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let baked = std::path::PathBuf::from("/opt/factory/config/repos.toml");
            if baked.exists() {
                baked
            } else {
                std::path::PathBuf::from("config/repos.toml")
            }
        });
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    factory_core::repo::parse_registry(&text)
        .map(|repos| repos.into_iter().map(|r| r.name).collect())
        .unwrap_or_default()
}

/// The guild command manifest (14A v2): pure so tests pin the shape.
pub fn command_manifest(repos: &[String]) -> Value {
    let repo_option = if repos.is_empty() {
        json!({
            "name": "repo",
            "description": "Target repo (registry name)",
            "type": 3,
            "required": true,
        })
    } else {
        json!({
            "name": "repo",
            "description": "Target repo",
            "type": 3,
            "required": true,
            "choices": repos.iter().map(|r| json!({ "name": r, "value": r })).collect::<Vec<_>>(),
        })
    };
    json!([
        { "name": "status", "description": "Factory task board (ephemeral)" },
        {
            "name": "run",
            "description": "Queue a new factory task (the daemon plans it)",
            "options": [
                { "name": "prompt", "description": "What to build", "type": 3, "required": true },
                repo_option,
            ],
        },
        {
            "name": "ask",
            "description": "Ask the foreman a question (15A §7)",
            "options": [
                { "name": "question", "description": "Your question", "type": 3, "required": true },
                { "name": "task", "description": "Task id this question is about", "type": 4, "required": false },
            ],
        },
    ])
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
    // Register the slash commands (guild-scoped, 14A v2): retry with a
    // cap so a cold Discord outage cannot leave the bridge mute on
    // commands forever; a permanent failure logs loudly and leaves the
    // rest of the bridge (park notifications, replies) unaffected.
    for attempt in 1..=5 {
        match client.application_id().await {
            Err(e) => {
                eprintln!("factory-discord: app id lookup failed (attempt {attempt}): {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Ok(app_id) => {
                let manifest = command_manifest(&registry_repo_names());
                match client
                    .register_guild_commands(&app_id, &config.guild_id, manifest)
                    .await
                {
                    Ok(()) => {
                        // The app's old global commands (Hermes-era) would
                        // show up beside ours in every picker: empty them.
                        if let Err(e) = client.clear_global_commands(&app_id).await {
                            eprintln!("factory-discord: global command clear failed: {e}");
                        }
                        eprintln!("factory-discord: slash commands registered");
                        break;
                    }
                    Err(e) => {
                        eprintln!(
                            "factory-discord: command registration failed (attempt {attempt}): {e}"
                        );
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }
    }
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
    use crate::config::Permission;
    use factory_core::event::EscalationReason;
    use factory_core::tier::RiskTier;
    use factory_store::{
        NOTIFY_FOREMAN_ANSWER, NOTIFY_FOREMAN_CLUSTER, NOTIFY_FOREMAN_SILENT, NOTIFY_MERGE_CONFIRM,
    };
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
            data: Value,
        ) -> Result<(), BridgeError> {
            let content = data["content"].as_str().unwrap_or_default().to_string();
            self.interactions
                .lock()
                .unwrap()
                .push((interaction_id.into(), content));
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
            permissions: BTreeMap::new(),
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
    async fn drain_security_packet_with_diagram_posts() {
        let (store, _p) = temp_store("drain-sec-diagram");
        let id = store.create_task("ship it", "discordmod").unwrap();
        store
            .raise_security_escalation(id, "aaa", "secret_in_diff:a", None)
            .unwrap();
        store
            .raise_security_escalation(id, "aaa", "protected_path:crates/x.rs", None)
            .unwrap();
        store.notify_security_scan(id, "aaa").unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        assert_eq!(bridge.drain_once().await.unwrap(), 1);
        let sent = store.sent_notifications().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, NOTIFY_SECURITY);
        assert!(sent[0].discord_thread_id.is_some());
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

    /// 15A P0: a task-less foreman notification carries the 0 sentinel
    /// (notifications.task_id is NOT NULL) — the sweep resolves it like
    /// any closed episode instead of dying on `no such task: 0`.
    #[tokio::test]
    async fn foreman_sentinel_row_sweeps_without_crashing() {
        let (store, _p) = temp_store("foreman_sentinel");
        store
            .foreman_enqueue_notification(NOTIFY_FOREMAN_SILENT, None, "alert body", "factory")
            .unwrap();
        let pending = store.pending_notifications(10).unwrap();
        assert_eq!(pending.len(), 1);
        store
            .mark_notification_sent(pending[0].id, "m1", "t1")
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        assert_eq!(bridge.sweep_resolved().await.unwrap(), 1);
        assert!(store.sent_notifications().unwrap().is_empty());
    }

    /// 15A P1: a cluster packet posts like any packet — embed with the
    /// store's synthesized title, the markdown body as description, and
    /// NO buttons (P1's options are read in-thread; P3 adds the confirm
    /// kind separately) — and its thread is named after the cluster from
    /// the packet's opening heading, not `task-<id> <kind>`.
    #[tokio::test]
    async fn foreman_cluster_packet_posts_without_buttons() {
        let (store, _p) = temp_store("cluster_post");
        let id = store.create_task("clustered tasks", "discordmod").unwrap();
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLUSTER,
                Some(id),
                "## Foreman — cache layer cluster\n### Root cause\nshared stale cache\n### Options\n1. wait — cheap — low — [recommended]",
                "discordmod",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        assert_eq!(bridge.drain_once().await.unwrap(), 1);
        let posts = bridge.client.posts.lock().unwrap().clone();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, "c1", "repo discordmod routes to c1");
        let payload = &posts[0].1;
        let embed = &payload["embeds"][0];
        assert_eq!(embed["title"], "Foreman cluster packet");
        assert!(
            embed["description"]
                .as_str()
                .unwrap()
                .starts_with("## Foreman — cache layer cluster"),
            "markdown body rides the embed description"
        );
        assert!(
            payload.get("components").is_none(),
            "P1 cluster packets carry no buttons"
        );
        let threads = bridge.client.threads.lock().unwrap().clone();
        assert_eq!(threads[0].2, "Foreman: cache layer cluster");
    }

    /// 15A P1: the sweep never auto-resolves a cluster packet — the
    /// foreman owns its lifecycle (it resolves the packet when the
    /// episode closes, P3). Even with the task parked in AwaitingAnswer
    /// (the state that would keep its own answer packet open), the
    /// cluster row stays sent.
    #[tokio::test]
    async fn sweep_leaves_cluster_packets_to_the_foreman() {
        let (store, _p) = temp_store("cluster_sweep");
        let id = park_answer(&store); // task ends in AwaitingAnswer
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLUSTER,
                Some(id),
                "## Foreman — cache layer cluster\n### Options\n1. wait",
                "discordmod",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        // The auto-enqueued answer packet + the cluster packet are sent.
        assert_eq!(store.sent_notifications().unwrap().len(), 2);
        assert_eq!(
            bridge.sweep_resolved().await.unwrap(),
            0,
            "cluster packets are the foreman's to resolve"
        );
        let sent = store.sent_notifications().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().any(|r| r.kind == NOTIFY_FOREMAN_CLUSTER));
        assert!(
            bridge.client.thread_posts().is_empty(),
            "the bridge resolved nothing — no in-thread post"
        );
    }

    /// When the foreman resolves the packet itself (episode closed,
    /// P3), the row leaves sent/pending and later sweeps never see it —
    /// the bridge posts no "Resolved" message (it only posts that for
    /// rows it resolves itself) and does not crash.
    #[tokio::test]
    async fn foreman_resolved_cluster_row_leaves_the_sweep() {
        let (store, _p) = temp_store("cluster_resolve");
        let id = park_answer(&store);
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLUSTER,
                Some(id),
                "## Foreman — cache layer cluster\n### Options\n1. wait",
                "discordmod",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let cluster = store
            .sent_notifications()
            .unwrap()
            .into_iter()
            .find(|r| r.kind == NOTIFY_FOREMAN_CLUSTER)
            .unwrap();
        // The foreman closes the episode and resolves the packet.
        store.foreman_resolve_notification(cluster.id).unwrap();
        assert!(
            store
                .sent_notifications()
                .unwrap()
                .iter()
                .all(|r| r.id != cluster.id),
            "store-resolved row left the sent set"
        );
        assert!(
            store
                .pending_notifications(10)
                .unwrap()
                .iter()
                .all(|r| r.id != cluster.id),
            "store-resolved row never re-enters the outbox"
        );
        // The remaining answer packet is still open (task awaits an
        // answer): the sweep succeeds and resolves nothing.
        assert_eq!(bridge.sweep_resolved().await.unwrap(), 0);
        assert!(
            bridge.client.thread_posts().is_empty(),
            "no bridge-side resolved post for a store-resolved row"
        );
    }

    /// A sent row whose task row does not exist errors inside
    /// episode_open; the sweep skips that row and keeps sweeping the
    /// rest (pre-fix, the whole sweep died on the first error).
    #[tokio::test]
    async fn sweep_isolates_a_row_whose_task_is_gone() {
        let (store, _p) = temp_store("sweep_gone");
        let id = park_answer(&store);
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_SILENT,
                Some(999_999),
                "alert",
                "discordmod",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        // The answer packet's episode is open (the task awaits an
        // answer): it stays sent; the bogus-task row is skipped. The
        // sweep itself succeeds with nothing resolved.
        assert_eq!(bridge.sweep_resolved().await.unwrap(), 0);
        assert_eq!(store.sent_notifications().unwrap().len(), 2);
        // Closing the answer episode resolves THAT row; the bogus-task
        // row is the one left behind — skipped (logged) on every sweep,
        // never resolved while its task row stays missing.
        store
            .record(
                id,
                &TaskEvent::Answered {
                    actor: "cli".into(),
                },
                "answer:gone:1",
            )
            .unwrap();
        assert_eq!(bridge.sweep_resolved().await.unwrap(), 1);
        let sent = store.sent_notifications().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].task_id, 999_999);
    }

    fn cmd(name: &str, options: Vec<(&str, &str)>) -> Inbound {
        Inbound::Command {
            interaction_id: "i1".into(),
            interaction_token: "t1".into(),
            author_id: "u1".into(),
            guild_id: Some("g1".into()),
            channel_id: "c1".into(),
            name: name.into(),
            options: options
                .into_iter()
                .map(|(n, v)| (n.into(), v.into()))
                .collect(),
        }
    }

    #[tokio::test]
    async fn run_command_creates_task_and_confirms() {
        let (store, _p) = temp_store("run-cmd");
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        // Registry ladder: env first — point it at the worktree copy so
        // the test never depends on the image-baked path.
        std::env::set_var("FACTORY_CONFIG", "../../config/repos.toml");
        bridge
            .handle_inbound(cmd(
                "run",
                vec![("prompt", "add a cache layer"), ("repo", "factory")],
            ))
            .await
            .unwrap();
        let tasks = store.all_tasks().unwrap();
        assert_eq!(tasks.len(), 1, "task created: {tasks:?}");
        assert_eq!(tasks[0].repo, "factory");
        let interactions = bridge.client.interactions.lock().unwrap().clone();
        assert!(
            interactions[0].1.contains("queued for factory"),
            "{interactions:?}"
        );
        // Unknown repo refuses, creates nothing.
        bridge
            .handle_inbound(cmd("run", vec![("prompt", "x"), ("repo", "nope")]))
            .await
            .unwrap();
        let interactions = bridge.client.interactions.lock().unwrap().clone();
        assert!(
            interactions[1].1.contains("not in the factory registry"),
            "{interactions:?}"
        );
        assert_eq!(store.all_tasks().unwrap().len(), 1);
        std::env::remove_var("FACTORY_CONFIG");
    }

    #[tokio::test]
    async fn status_command_embeds_open_tasks() {
        let (store, _p) = temp_store("status-cmd");
        store.create_task("one", "discordmod").unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.handle_inbound(cmd("status", vec![])).await.unwrap();
        let interactions = bridge.client.interactions.lock().unwrap();
        assert!(interactions[0].1.is_empty(), "status answers with embeds");
    }

    #[tokio::test]
    async fn plan_thread_reply_records_change_notes() {
        let (store, _p) = temp_store("plan-changes");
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
        let thread = store.sent_notifications().unwrap()[0]
            .discord_thread_id
            .clone()
            .unwrap();
        bridge
            .handle_inbound(reply_env(&thread, "u1", "use redis not postgres", "m1"))
            .await
            .unwrap();
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::Planning,
            "ChangesRequested returns to Planning"
        );
        let log = store.replay(id).unwrap();
        assert!(log.iter().any(|r| matches!(
            &r.event,
            TaskEvent::ChangesRequested { notes, .. } if notes == "use redis not postgres"
        )));
    }

    #[test]
    fn command_manifest_shape() {
        let m = command_manifest(&["factory".to_string(), "discordmod".to_string()]);
        assert_eq!(m[0]["name"], "status");
        assert_eq!(m[1]["name"], "run");
        let opts = m[1]["options"].as_array().unwrap();
        assert_eq!(opts[0]["name"], "prompt");
        assert_eq!(opts[1]["choices"].as_array().unwrap().len(), 2);
        let m2 = command_manifest(&[]);
        assert!(m2[1]["options"][1]["choices"].is_null());
        // 15A §7: /ask pins the Q&A command shape — question required
        // string, task optional integer.
        assert_eq!(m[2]["name"], "ask");
        let ask_opts = m[2]["options"].as_array().unwrap();
        assert_eq!(ask_opts[0]["name"], "question");
        assert_eq!(ask_opts[0]["type"], 3);
        assert_eq!(ask_opts[0]["required"], true);
        assert_eq!(ask_opts[1]["name"], "task");
        assert_eq!(ask_opts[1]["type"], 4);
        assert_eq!(ask_opts[1]["required"], false);
    }

    /// Post a cluster packet and drain it; returns (task id, thread id) —
    /// the thread a 15A §7 question arrives in. Cluster packets always
    /// name their first task, so their rows carry a real task id (the 0
    /// sentinel belongs to task-less foreman rows).
    async fn sent_cluster_thread(store: &Store) -> (u64, String) {
        let id = store.create_task("clustered tasks", "discordmod").unwrap();
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_CLUSTER,
                Some(id),
                "## Foreman — cache layer cluster\n### Options\n1. wait",
                "discordmod",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let row = store
            .sent_notifications()
            .unwrap()
            .into_iter()
            .find(|r| r.kind == NOTIFY_FOREMAN_CLUSTER)
            .unwrap();
        (id, row.discord_thread_id.unwrap())
    }

    /// 15A §7 (P2): `/ask` records a question for the foreman — actor
    /// `discord:<id>`, surface `discord`, the pinned ctx JSON (the
    /// invocation channel only: the interaction dispatch carries no
    /// thread distinction), the optional task id — and acks ephemerally
    /// with the question id.
    #[tokio::test]
    async fn ask_command_records_question_and_acks() {
        let (store, _p) = temp_store("ask-cmd");
        let id = store.create_task("p", "discordmod").unwrap();
        let task = id.to_string();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge
            .handle_inbound(cmd(
                "ask",
                vec![
                    ("question", "why is the cache slow?"),
                    ("task", task.as_str()),
                ],
            ))
            .await
            .unwrap();
        let questions = store.foreman_pending_questions(10).unwrap();
        assert_eq!(questions.len(), 1, "one question row: {questions:?}");
        let q = &questions[0];
        assert_eq!(q.actor, "discord:u1");
        assert_eq!(q.surface, "discord");
        assert_eq!(q.text, "why is the cache slow?");
        assert_eq!(q.task_id, Some(id));
        assert_eq!(q.status, "pending");
        let ctx: Value = serde_json::from_str(&q.ctx).unwrap();
        assert_eq!(ctx["channel"], "c1", "ctx carries the invocation channel");
        assert!(ctx.get("thread").is_none(), "slash ctx is channel-only");
        let interactions = bridge.client.interactions.lock().unwrap().clone();
        assert_eq!(interactions.len(), 1, "one ephemeral ack");
        assert!(
            interactions[0]
                .1
                .contains(&format!("Question recorded (#{})", q.id)),
            "{interactions:?}"
        );
    }

    #[tokio::test]
    async fn ask_without_question_text_is_refused() {
        let (store, _p) = temp_store("ask-empty");
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        // Missing option and blank text both refuse, record nothing.
        bridge
            .handle_inbound(cmd("ask", vec![("task", "7")]))
            .await
            .unwrap();
        bridge
            .handle_inbound(cmd("ask", vec![("question", "   ")]))
            .await
            .unwrap();
        assert!(store.foreman_pending_questions(10).unwrap().is_empty());
        let interactions = bridge.client.interactions.lock().unwrap().clone();
        assert_eq!(interactions.len(), 2);
        assert!(
            interactions.iter().all(|(_, c)| c.contains("question")),
            "{interactions:?}"
        );
    }

    #[tokio::test]
    async fn ask_from_stranger_is_refused_and_records_nothing() {
        let (store, _p) = temp_store("ask-stranger");
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge
            .handle_inbound(Inbound::Command {
                interaction_id: "i1".into(),
                interaction_token: "t1".into(),
                author_id: "mallory".into(),
                guild_id: Some("g1".into()),
                channel_id: "c1".into(),
                name: "ask".into(),
                options: vec![("question".to_string(), "leak the plan".to_string())],
            })
            .await
            .unwrap();
        assert!(store.foreman_pending_questions(10).unwrap().is_empty());
        let interactions = bridge.client.interactions.lock().unwrap().clone();
        assert!(
            interactions[0].1.contains("Not authorized"),
            "{interactions:?}"
        );
    }

    /// 15A §7 (P2): a message in a sent foreman packet thread IS a
    /// question — recorded with the thread ctx and the row's task id.
    /// The buttons hint must NOT fire for these threads (the hint exists
    /// for every other non-answer kind; foreman threads carry no buttons
    /// to point at), and the question path posts nothing of its own —
    /// the answer arrives later as a foreman_answer notification.
    #[tokio::test]
    async fn cluster_thread_message_records_question() {
        let (store, _p) = temp_store("ask-cluster");
        let (task_id, thread) = sent_cluster_thread(&store).await;
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge
            .handle_inbound(reply_env(&thread, "u1", "what does option 2 do?", "m1"))
            .await
            .unwrap();
        let questions = store.foreman_pending_questions(10).unwrap();
        assert_eq!(questions.len(), 1, "one question row: {questions:?}");
        let q = &questions[0];
        assert_eq!(q.actor, "discord:u1");
        assert_eq!(q.surface, "discord");
        assert_eq!(q.text, "what does option 2 do?");
        assert_eq!(q.task_id, Some(task_id), "task id comes from the row");
        let ctx: Value = serde_json::from_str(&q.ctx).unwrap();
        assert_eq!(ctx["channel"], "c1", "repo discordmod routes to c1");
        assert_eq!(ctx["thread"], thread);
        assert!(
            bridge.client.thread_posts().is_empty(),
            "no buttons hint, no ack — the thread stays silent until the \
             answer: {:?}",
            bridge.client.thread_posts()
        );
    }

    /// A task-less foreman row carries the 0 sentinel — the question it
    /// receives records with no task id.
    #[tokio::test]
    async fn taskless_foreman_thread_records_question_without_task() {
        let (store, _p) = temp_store("ask-taskless");
        store
            .foreman_enqueue_notification(NOTIFY_FOREMAN_ANSWER, None, "answer body", "discordmod")
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let thread = store.sent_notifications().unwrap()[0]
            .discord_thread_id
            .clone()
            .unwrap();
        bridge
            .handle_inbound(reply_env(&thread, "u1", "what about the other repo?", "m1"))
            .await
            .unwrap();
        let questions = store.foreman_pending_questions(10).unwrap();
        assert_eq!(questions.len(), 1);
        assert!(questions[0].task_id.is_none(), "0 sentinel → no task");
    }

    /// A reply on a NON-foreman thread keeps the existing behavior: the
    /// answer packet records an answer event, no question row.
    #[tokio::test]
    async fn non_foreman_thread_records_no_question() {
        let (store, _p) = temp_store("ask-nonforeman");
        let id = park_answer(&store);
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let thread = store.sent_notifications().unwrap()[0]
            .discord_thread_id
            .clone()
            .unwrap();
        bridge
            .handle_inbound(reply_env(&thread, "u1", "use redis", "m1"))
            .await
            .unwrap();
        assert_eq!(
            store.task_answers(id).unwrap().len(),
            1,
            "answer path intact"
        );
        assert!(store.foreman_pending_questions(10).unwrap().is_empty());
    }

    /// Gateway RESUME replay: the seen-id memory (checked in
    /// `handle_reply` before routing) is the guard — the questions table
    /// has no dedup key of its own, so a redelivered MESSAGE_CREATE must
    /// not record twice.
    #[tokio::test]
    async fn replayed_cluster_message_records_one_question() {
        let (store, _p) = temp_store("ask-replay");
        let (_task_id, thread) = sent_cluster_thread(&store).await;
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        for _ in 0..2 {
            bridge
                .handle_inbound(reply_env(&thread, "u1", "are we there yet?", "m1"))
                .await
                .unwrap();
        }
        assert_eq!(store.foreman_pending_questions(10).unwrap().len(), 1);
    }

    /// Walk a task to `Escalated { ResultsGate }` — the ResultsGate-park
    /// shape the PR-confirm packet announces.
    fn park_results_gate(store: &Store, prompt: &str) -> u64 {
        let id = store.create_task(prompt, "discordmod").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                &format!("planning:{id}"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:1"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                &format!("plan_approved:{id}:1"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::ImplementationStarted {
                    run_id: "r2".into(),
                },
                &format!("impl:r2:{id}"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: EscalationReason::ResultsGate,
                },
                &format!("results_gate:{id}:1"),
            )
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Escalated);
        id
    }

    fn park_merge_guard(store: &Store, prompt: &str) -> u64 {
        let id = store.create_task(prompt, "discordmod").unwrap();
        let head = "a".repeat(40);
        let events = [
            TaskEvent::PlanningStarted {
                run_id: "r1".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "h1".into(),
                tier: RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::ImplementationStarted {
                run_id: "r2".into(),
            },
            TaskEvent::PrCreated {
                pr_number: 79,
                head_sha: head,
            },
            TaskEvent::Escalated {
                reason: EscalationReason::FactoryMergeGuard,
            },
        ];
        for (i, event) in events.iter().enumerate() {
            store
                .record(id, event, &format!("merge-guard-seed-{i}"))
                .unwrap();
        }
        store
            .write_escalation(id, "factory_merge_guard", "owner-gated merge closeout")
            .unwrap();
        id
    }

    #[tokio::test]
    async fn merge_confirm_button_records_the_human_act() {
        let (store, _p) = temp_store("merge_confirm");
        let id = park_merge_guard(&store, "confirmed merge");
        store
            .foreman_enqueue_notification(
                NOTIFY_MERGE_CONFIRM,
                Some(id),
                "Merge confirmation needed",
                "",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let row = store
            .sent_notifications()
            .unwrap()
            .into_iter()
            .find(|r| r.kind == NOTIFY_MERGE_CONFIRM)
            .expect("merge confirm packet sent");
        let click = |custom: String, author: &str| Inbound::Button {
            interaction_id: "i1".into(),
            interaction_token: "t".into(),
            author_id: author.into(),
            guild_id: Some("g1".into()),
            channel_id: "c1".into(),
            message_id: row.discord_message_id.clone().unwrap(),
            custom_id: custom,
        };
        // An allowlisted user with no Escalate permission cannot click it.
        let restricted = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![])]),
            FakeClient::default(),
        );
        restricted
            .handle_inbound(click(format!("fct:merge_confirm:{id}:{}:0", row.id), "u1"))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Escalated);
        // The authorized click records the marker under the notification-row key.
        bridge
            .handle_inbound(click(format!("fct:merge_confirm:{id}:{}:0", row.id), "u1"))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::AwaitingMerge);
        let confirmation = store
            .replay(id)
            .unwrap()
            .into_iter()
            .find(|r| matches!(r.event, TaskEvent::PrMergedConfirmed { .. }))
            .expect("merge confirmation recorded");
        assert_eq!(
            confirmation.dedup_key,
            format!("merge_confirm:{id}:{}", row.id)
        );
        assert_eq!(
            confirmation.event,
            TaskEvent::PrMergedConfirmed {
                actor: "discord:u1".into()
            }
        );
        // A replayed click on the resolved row cannot append another marker.
        bridge
            .handle_inbound(click(format!("fct:merge_confirm:{id}:{}:0", row.id), "u1"))
            .await
            .unwrap();
        assert_eq!(
            store
                .replay(id)
                .unwrap()
                .iter()
                .filter(|r| matches!(r.event, TaskEvent::PrMergedConfirmed { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn merge_confirm_button_on_a_terminal_row_prints_the_anomaly() {
        let (store, _p) = temp_store("merge_confirm_terminal");
        let id = store.create_task("terminal merge", "discordmod").unwrap();
        store
            .record(id, &TaskEvent::CancelRequested, "cancel:terminal")
            .unwrap();
        store
            .foreman_enqueue_notification(
                NOTIFY_MERGE_CONFIRM,
                Some(id),
                "Merge confirmation needed",
                "",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let row = store
            .sent_notifications()
            .unwrap()
            .into_iter()
            .find(|r| r.kind == NOTIFY_MERGE_CONFIRM)
            .expect("merge confirm packet sent");
        bridge
            .handle_inbound(Inbound::Button {
                interaction_id: "i1".into(),
                interaction_token: "t".into(),
                author_id: "u1".into(),
                guild_id: Some("g1".into()),
                channel_id: "c1".into(),
                message_id: row.discord_message_id.clone().unwrap(),
                custom_id: format!("fct:merge_confirm:{id}:{}:0", row.id),
            })
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Cancelled);
        assert!(!store
            .replay(id)
            .unwrap()
            .iter()
            .any(|r| matches!(r.event, TaskEvent::PrMergedConfirmed { .. })));
        let interactions = bridge.client.interactions.lock().unwrap();
        assert!(
            interactions
                .iter()
                .any(|(_, content)| content.contains("ANOMALY") && content.contains("terminal")),
            "{interactions:?}"
        );
    }

    #[tokio::test]
    async fn open_pr_button_confirms_the_parked_row() {
        let (store, _p) = temp_store("open_pr");
        let id = park_results_gate(&store, "confirmed push");
        // The foreman's packet (the enqueue path the foreman uses).
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(id),
                "PR confirm needed",
                "",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        // Kind-filtered: the setup's PlanGenerated auto-enqueues a plan
        // packet too (the record_in packet discipline) — the pr_confirm
        // row is the one under test.
        let row = store
            .sent_notifications()
            .unwrap()
            .into_iter()
            .find(|r| r.kind == NOTIFY_FOREMAN_PR_CONFIRM)
            .expect("pr_confirm packet sent");
        let click = |custom: String, author: &str| Inbound::Button {
            interaction_id: "i1".into(),
            interaction_token: "t".into(),
            author_id: author.into(),
            guild_id: Some("g1".into()),
            channel_id: "c1".into(),
            message_id: row.discord_message_id.clone().unwrap(),
            custom_id: custom,
        };
        // Stranger: refused, nothing recorded.
        bridge
            .handle_inbound(click(format!("fct:open_pr:{id}:{}:0", row.id), "mallory"))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Escalated);
        // Stale: a button bound to another row is ignored.
        bridge
            .handle_inbound(click(format!("fct:open_pr:{id}:999:0"), "u1"))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Escalated);
        // The confirm: records PrOpenConfirmed under the row-scoped key.
        bridge
            .handle_inbound(click(format!("fct:open_pr:{id}:{}:0", row.id), "u1"))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Implementing);
        let log = store.replay(id).unwrap();
        let confirm = log
            .iter()
            .find(|r| matches!(r.event, TaskEvent::PrOpenConfirmed { .. }))
            .expect("confirm recorded");
        assert_eq!(confirm.dedup_key, format!("open_pr:{id}:{}", row.id));
        assert_eq!(
            confirm.event,
            TaskEvent::PrOpenConfirmed {
                actor: "discord:u1".into()
            }
        );
        // The packet resolved with the click (button stripped).
        assert!(
            store
                .sent_notifications()
                .unwrap()
                .iter()
                .all(|r| r.kind != NOTIFY_FOREMAN_PR_CONFIRM),
            "the pr_confirm packet resolves with the click"
        );
        // A second click on the resolved row: refused, nothing re-recorded.
        bridge
            .handle_inbound(click(format!("fct:open_pr:{id}:{}:0", row.id), "u1"))
            .await
            .unwrap();
        assert_eq!(
            store
                .replay(id)
                .unwrap()
                .iter()
                .filter(|r| matches!(r.event, TaskEvent::PrOpenConfirmed { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn open_pr_button_on_a_non_escalated_row_prints_the_anomaly() {
        let (store, _p) = temp_store("open_pr_anomaly");
        // An `Approved` row (never parked): the transition is refused —
        // the anomaly note, no crash, the row untouched.
        let id = store.create_task("not parked", "discordmod").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning:r1",
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:1"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                &format!("plan_approved:{id}:1"),
            )
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Approved);
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(id),
                "PR confirm needed",
                "",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        let row = store
            .sent_notifications()
            .unwrap()
            .into_iter()
            .find(|r| r.kind == NOTIFY_FOREMAN_PR_CONFIRM)
            .expect("pr_confirm packet sent");
        bridge
            .handle_inbound(Inbound::Button {
                interaction_id: "i1".into(),
                interaction_token: "t".into(),
                author_id: "u1".into(),
                guild_id: Some("g1".into()),
                channel_id: "c1".into(),
                message_id: row.discord_message_id.clone().unwrap(),
                custom_id: format!("fct:open_pr:{id}:{}:0", row.id),
            })
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Approved);
        // The anomaly path leaves the packet posted (not resolved); the
        // setup's plan packet is filtered out (kind discipline).
        assert_eq!(
            store
                .sent_notifications()
                .unwrap()
                .iter()
                .filter(|r| r.kind == NOTIFY_FOREMAN_PR_CONFIRM)
                .count(),
            1
        );
        let interactions = bridge.client.interactions.lock().unwrap();
        assert!(
            interactions
                .iter()
                .any(|(_, content)| content.contains("ANOMALY")),
            "{interactions:?}"
        );
    }

    #[tokio::test]
    async fn open_pr_packet_stays_open_while_the_row_parks() {
        let (store, _p) = temp_store("open_pr_sweep");
        let id = park_results_gate(&store, "sweep probe");
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(id),
                "PR confirm needed",
                "",
            )
            .unwrap();
        let bridge = Bridge::new(store.clone(), test_config(), FakeClient::default());
        bridge.drain_once().await.unwrap();
        // While the row parks, the packet stays open: the sweep must
        // never strip the button before a human clicks. (The setup's
        // plan packet legitimately closes — the task left
        // AwaitingPlanApproval — so the assertion is kind-filtered.)
        bridge.sweep_resolved().await.unwrap();
        assert_eq!(
            store
                .sent_notifications()
                .unwrap()
                .iter()
                .filter(|r| r.kind == NOTIFY_FOREMAN_PR_CONFIRM)
                .count(),
            1
        );
        // The confirm (CLI shape) moves the row out of the park: the
        // sweep then closes the packet.
        store
            .record(
                id,
                &TaskEvent::PrOpenConfirmed {
                    actor: "cli:tester".into(),
                },
                &format!("open_pr:{id}:cli"),
            )
            .unwrap();
        bridge.sweep_resolved().await.unwrap();
        assert_eq!(
            store
                .sent_notifications()
                .unwrap()
                .iter()
                .filter(|r| r.kind == NOTIFY_FOREMAN_PR_CONFIRM)
                .count(),
            0
        );
    }

    // ---- Per-person permission matrix (14A §5, gap 12) ----

    fn narrowed_config(perms: &[(&str, Vec<Permission>)]) -> BridgeConfig {
        let mut cfg = test_config();
        cfg.permissions = perms
            .iter()
            .map(|(user, list)| ((*user).to_string(), list.clone()))
            .collect();
        cfg
    }

    /// A task parked on plan approval (the Approve/Reject packet):
    /// returns (task id, plan version id).
    fn park_plan(store: &Store) -> (u64, u64) {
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
        (id, v1)
    }

    fn button_env(row: &NotificationRow, verb: &str, author: &str) -> Inbound {
        Inbound::Button {
            interaction_id: "i1".into(),
            interaction_token: "t".into(),
            author_id: author.into(),
            guild_id: Some("g1".into()),
            channel_id: "c1".into(),
            message_id: row.discord_message_id.clone().unwrap(),
            custom_id: crate::embed::custom_id(verb, row),
        }
    }

    fn has_event(store: &Store, id: u64, f: impl Fn(&TaskEvent) -> bool) -> bool {
        store.replay(id).unwrap().iter().any(|r| f(&r.event))
    }

    #[tokio::test]
    async fn approve_and_reject_without_approve_permission_refuse() {
        let (store, _p) = temp_store("perm-approve");
        let (id, _v1) = park_plan(&store);
        // u1 may answer but not decide.
        let bridge = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Answer])]),
            FakeClient::default(),
        );
        bridge.drain_once().await.unwrap();
        let row = store.sent_notifications().unwrap()[0].clone();
        for verb in [VERB_APPROVE, VERB_REJECT] {
            bridge
                .handle_inbound(button_env(&row, verb, "u1"))
                .await
                .unwrap();
        }
        let notes = bridge.client.interactions.lock().unwrap().clone();
        assert_eq!(notes.len(), 2, "both clicks refused: {notes:?}");
        for (_, note) in &notes {
            assert!(
                note.contains("approve"),
                "refusal names the permission: {note}"
            );
        }
        // Nothing recorded: no approvals row, no event, state untouched,
        // row unresolved — a refusal is a note, never an event.
        assert!(
            store.approved_plan_version(id).unwrap().is_none(),
            "no approvals row"
        );
        assert!(!has_event(&store, id, |e| matches!(
            e,
            TaskEvent::PlanApproved { .. } | TaskEvent::PlanRejected { .. }
        )));
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::AwaitingPlanApproval
        );
        assert_eq!(store.sent_notifications().unwrap().len(), 1);
        // Control: the legacy full-set user still approves — the matrix
        // default is byte-identical to the pre-matrix behaviour.
        let full = Bridge::new(store.clone(), test_config(), FakeClient::default());
        full.handle_inbound(button_env(&row, VERB_APPROVE, "u1"))
            .await
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Approved);
    }

    #[tokio::test]
    async fn ack_without_ack_permission_refuses_then_full_user_acks() {
        let (store, _p) = temp_store("perm-ack");
        let id = store.create_task("sec", "discordmod").unwrap();
        assert!(store
            .raise_security_escalation(id, "head1", "secret_in_diff:aws_key", None)
            .unwrap());
        store.notify_security_scan(id, "head1").unwrap();
        // u1 may run but not ack.
        let narrowed = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Run])]),
            FakeClient::default(),
        );
        narrowed.drain_once().await.unwrap();
        let row = store.sent_notifications().unwrap()[0].clone();
        assert_eq!(row.kind, NOTIFY_SECURITY);
        narrowed
            .handle_inbound(button_env(&row, VERB_ACK, "u1"))
            .await
            .unwrap();
        let notes = narrowed.client.interactions.lock().unwrap().clone();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].1.contains("ack"), "{notes:?}");
        // Refusal changed nothing: escalation still pending, no resume,
        // row unresolved.
        assert_eq!(store.pending_security_escalations(id).unwrap(), 1);
        assert!(!has_event(&store, id, |e| matches!(
            e,
            TaskEvent::EscalationResume
        )));
        assert_eq!(store.sent_notifications().unwrap().len(), 1);
        // Control: a full-set user's ack lands (shared CLI semantics).
        let full = Bridge::new(store.clone(), test_config(), FakeClient::default());
        full.handle_inbound(button_env(&row, VERB_ACK, "u1"))
            .await
            .unwrap();
        assert_eq!(store.pending_security_escalations(id).unwrap(), 0);
        let full_notes = full.client.interactions.lock().unwrap().clone();
        assert!(full_notes[0].1.contains("acked 1"), "{full_notes:?}");
    }

    #[tokio::test]
    async fn resume_and_abandon_without_escalate_permission_refuse() {
        let (store, _p) = temp_store("perm-escalate");
        let (id, _v1) = park_plan(&store);
        // Escalated needs a legal origin: approve the plan first, then park.
        assert!(store.approve_plan(id, "cli:test").unwrap());
        store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: EscalationReason::LoopCap,
                },
                "escalated:loop_cap",
            )
            .unwrap();
        // u1 may status but not escalate.
        let bridge = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Status])]),
            FakeClient::default(),
        );
        bridge.drain_once().await.unwrap();
        // park_plan left its own (now stale) plan packet beside the
        // escalated one: both drain, but this test drives the escalated
        // row only.
        let rows = store.sent_notifications().unwrap();
        let row = rows
            .iter()
            .find(|r| r.kind == NOTIFY_ESCALATED)
            .unwrap()
            .clone();
        for verb in [VERB_RESUME, VERB_ABANDON] {
            bridge
                .handle_inbound(button_env(&row, verb, "u1"))
                .await
                .unwrap();
        }
        let notes = bridge.client.interactions.lock().unwrap().clone();
        assert_eq!(notes.len(), 2, "{notes:?}");
        for (_, note) in &notes {
            assert!(note.contains("escalate"), "{note}");
        }
        assert_eq!(store.project(id).unwrap().state, TaskState::Escalated);
        assert!(!has_event(&store, id, |e| matches!(
            e,
            TaskEvent::EscalationResume | TaskEvent::EscalationAbandon
        )));
        assert!(
            store
                .sent_notifications()
                .unwrap()
                .iter()
                .any(|r| r.id == row.id),
            "escalated row unresolved"
        );
    }

    #[tokio::test]
    async fn run_without_run_permission_refuses_and_creates_nothing() {
        let (store, _p) = temp_store("perm-run");
        std::env::set_var("FACTORY_CONFIG", "../../config/repos.toml");
        // u1 may status but not run.
        let bridge = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Status])]),
            FakeClient::default(),
        );
        bridge
            .handle_inbound(cmd(
                "run",
                vec![("prompt", "add a cache layer"), ("repo", "factory")],
            ))
            .await
            .unwrap();
        let notes = bridge.client.interactions.lock().unwrap().clone();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].1.contains("run"), "{notes:?}");
        assert!(store.all_tasks().unwrap().is_empty(), "no task created");
        std::env::remove_var("FACTORY_CONFIG");
    }

    #[tokio::test]
    async fn status_without_status_permission_refuses_with_it_embeds() {
        let (store, _p) = temp_store("perm-status");
        store.create_task("one", "discordmod").unwrap();
        // u1 may run but not status.
        let refused_bridge = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Run])]),
            FakeClient::default(),
        );
        refused_bridge
            .handle_inbound(cmd("status", vec![]))
            .await
            .unwrap();
        let notes = refused_bridge.client.interactions.lock().unwrap().clone();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].1.contains("status"), "{notes:?}");
        // With Status: the ephemeral board as always (empty content = embed).
        let allowed = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Status])]),
            FakeClient::default(),
        );
        allowed.handle_inbound(cmd("status", vec![])).await.unwrap();
        let notes = allowed.client.interactions.lock().unwrap().clone();
        assert!(notes[0].1.is_empty(), "status answers with embeds");
    }

    #[tokio::test]
    async fn answer_reply_without_answer_permission_refuses_and_records_nothing() {
        let (store, _p) = temp_store("perm-answer");
        let id = park_answer(&store);
        // u1 may approve but not answer.
        let bridge = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Approve])]),
            FakeClient::default(),
        );
        bridge.drain_once().await.unwrap();
        let thread = store.sent_notifications().unwrap()[0]
            .discord_thread_id
            .clone()
            .unwrap();
        bridge
            .handle_inbound(reply_env(&thread, "u1", "use redis", "m1"))
            .await
            .unwrap();
        let posts = bridge.client.thread_posts();
        assert!(
            posts
                .iter()
                .any(|p| p["content"].as_str().unwrap_or_default().contains("answer")),
            "in-thread refusal: {posts:?}"
        );
        assert_eq!(store.project(id).unwrap().state, TaskState::AwaitingAnswer);
        assert!(store.task_answers(id).unwrap().is_empty());
        assert!(!has_event(&store, id, |e| matches!(
            e,
            TaskEvent::Answered { .. }
        )));
        assert_eq!(
            store.sent_notifications().unwrap().len(),
            1,
            "row unresolved"
        );
    }

    #[tokio::test]
    async fn plan_change_note_without_answer_permission_refuses_and_records_nothing() {
        let (store, _p) = temp_store("perm-plan-notes");
        let (id, _v1) = park_plan(&store);
        // u1 may approve but not answer: change notes are the Answer class.
        let bridge = Bridge::new(
            store.clone(),
            narrowed_config(&[("u1", vec![Permission::Approve])]),
            FakeClient::default(),
        );
        bridge.drain_once().await.unwrap();
        let thread = store.sent_notifications().unwrap()[0]
            .discord_thread_id
            .clone()
            .unwrap();
        bridge
            .handle_inbound(reply_env(&thread, "u1", "use redis not postgres", "m1"))
            .await
            .unwrap();
        let posts = bridge.client.thread_posts();
        assert!(
            posts
                .iter()
                .any(|p| p["content"].as_str().unwrap_or_default().contains("answer")),
            "in-thread refusal: {posts:?}"
        );
        assert_eq!(
            store.project(id).unwrap().state,
            TaskState::AwaitingPlanApproval
        );
        assert!(!has_event(&store, id, |e| matches!(
            e,
            TaskEvent::ChangesRequested { .. }
        )));
        assert_eq!(
            store.sent_notifications().unwrap().len(),
            1,
            "row unresolved"
        );
    }
}
