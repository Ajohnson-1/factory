//! The repo registry: per-repo facts the orchestrator needs to launch a task
//! (checkout, base branch, runner image, deterministic checks, protected
//! paths, env allowlist). `config/repos.toml` is the machine-readable twin of
//! `docs/onboarding/`. Parsing is strict — `deny_unknown_fields` turns a
//! typo'd key into a hard startup failure, never a silently defaulted knob
//! (security is mechanical: a misspelled `protected_paths` must not mean
//! "none").
//!
//! The registry file must be valid TOML 1.0: write `github` as an inline
//! table (`github = { owner = ..., repo = ... }`), not as a one-line header
//! with trailing key-values.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// GitHub coordinates. `ssh_url` is the push transport: the daemon pushes
/// with the deploy key, never a token URL, and never from task containers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRepo {
    pub owner: String,
    pub repo: String,
}

impl GitHubRepo {
    pub fn ssh_url(&self) -> String {
        format!(
            "ssh://git@github.com/{}/{repo}.git",
            self.owner,
            repo = self.repo
        )
    }
}

/// GitHub Actions reproduction command for a check the local `checks`
/// cannot run (the CI-fix packet tells the implementer how to reproduce
/// the red check without leaving the container, 8A §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRepro {
    pub name: String,
    pub command: String,
}

/// Everything the factory knows about one repo. Field names are the TOML
/// wire format of `config/repos.toml`; renaming one is a config migration.
/// `Eq` is intentionally NOT derived: the A8
/// `verification_overhead_ratio_max` ratio is an `f64` (no reflexive
/// equality across NaN), and nothing hashes or sorts configs by identity —
/// `PartialEq` is the only equality ever consulted (assertions, roundtrip).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    /// CLI handle (`--repo discordmod`); unique within a registry.
    pub name: String,
    pub github: GitHubRepo,
    /// Repo checkout as seen inside the daemon container.
    pub checkout: PathBuf,
    pub base_branch: String,
    /// Image task containers run in; carries the full toolchain.
    pub runner_image: String,
    /// Inject the cargo build environment for this repo's task containers:
    /// `CARGO_TARGET_DIR=/tmp/omp-target` (keeps `target/` out of the
    /// worktree so `commit_all` never stages build artifacts) plus the
    /// cargo registry/target cache volumes. Defaults to `true` — the
    /// factory's repos are predominantly rust-toolchain — so a non-cargo
    /// repo (e.g. node) MUST set `cargo = false`: injecting
    /// `CARGO_TARGET_DIR` into a container whose env allowlist correctly
    /// omits it fails spec validation (the discord-bot drive-error loop).
    #[serde(default = "default_cargo")]
    pub cargo: bool,
    /// Shell commands run in the worktree container; ALL must pass pre-PR.
    pub checks: Vec<String>,
    /// Globs a PR may not touch without explicit plan declaration (8A).
    pub protected_paths: Vec<String>,
    /// The only env names that may reach a task container (11A).
    pub env_allowlist: Vec<String>,
    /// Parent dir for per-task git worktrees.
    pub worktrees_root: PathBuf,
    /// GitHub check-run names that must be green for the head (8A §3).
    pub required_checks: Vec<String>,
    /// GitHub Actions reproduction commands for checks the local `checks`
    /// cannot run (CI-fix packet content). Empty vec allowed:
    /// `#[serde(default)]` IS permitted here because absence removes
    /// capability, not enforcement.
    #[serde(default)]
    pub ci_repro: Vec<CheckRepro>,
    /// Required reviewer roles, in tier priority order: names
    /// "correctness" | "security" | "maintainability" | "user-testing".
    /// Tier 1 runs only the first; tier 2/3 run all (8A §6 gates).
    /// `user-testing` is the black-box validator (P1.3 slice): registry
    /// opt-in per entry, discordmod first.
    pub reviewers: Vec<String>,
    /// Declared build registries, `host[:port]`: the egress firewall opens
    /// exactly these for cargo fetches under a networked policy (11A §2
    /// Network row — "the repo's declared registries", M4). NO
    /// `#[serde(default)]`: a registry that builds must carry the field
    /// explicitly (its entries are pinned in the registry file); absence is
    /// a startup failure, never a silent empty allowlist that quietly
    /// changes which fetches succeed.
    pub registries: Vec<String>,
    /// Registry-declared extra egress destinations for the `Allowlisted`
    /// policy (11A §2: adding one is a `config/repos.toml` policy change,
    /// never an agent decision). Explicit like `registries`: an empty list
    /// is a declaration, a missing key is a typo.
    pub egress_allow: Vec<String>,
    /// Secret NAMES whose values redaction strips from traces (11A §6):
    /// names live in the registry (public), values are resolved from the
    /// daemon env at launch. Explicit like the other two — the inventory
    /// is enforced per repo, not defaulted.
    pub secrets: Vec<String>,
    /// The ssh deploy key this repo's fetches/pushes authenticate with,
    /// as seen INSIDE the daemon container (M4-review defect 9: the key
    /// was a daemon-global `/run/secrets/discordmod_deploy_key`, so adding
    /// a second repo meant its pushes carried the wrong key). Path-identical
    /// convention like `checkout`: the host file is bind-mounted to the
    /// same path. Absence = the daemon's default key (the key
    /// `Worker::new` is constructed with); existing registries stay
    /// byte-compatible.
    #[serde(default)]
    pub deploy_key: Option<PathBuf>,
    /// Marks the factory repo's own registry entry: tasks against it are
    /// self-modification and run only while the global
    /// [`Settings::self_modification`] gate is raised (11A §2: the factory
    /// is "a registry entry like any other", with a mechanical exception).
    /// `#[serde(default)]` IS permitted: absence removes the marker (this
    /// is not the factory), never enforcement.
    #[serde(default)]
    pub is_factory: bool,
    /// Post-merge outcome-watch window in days (M5 P2, docs/specs/12A):
    /// within N days of `Merged` the outcome observer watches the base
    /// branch for reverts / follow-up fixes / CI regressions on the PR's
    /// touched files
    /// and records `OutcomeRegression { observed_sha, summary, kind }`.
    /// `#[serde(default)]` IS permitted: absence removes nothing — the
    /// getter answers with [`DEFAULT_OUTCOME_WATCH_DAYS`], so the watch
    /// stays enabled and pre-M5 registry files stay byte-compatible.
    #[serde(default)]
    pub outcome_watch_days: Option<u32>,
    /// Verification-overhead ratio ceiling per tier (A8):
    /// `verification_tokens / implementation_tokens` above this value makes
    /// `factory status` print an `OVERHEAD-ALERT` line — regulation must
    /// stay affordable BY DESIGN (M3 burned 2.5M tokens on one Tier 2
    /// before the budget gate caught it; this knob is the standing gate
    /// the budget gate should have been).
    /// `#[serde(default)]` IS permitted: absence removes nothing — the
    /// getter answers with [`DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX`], so
    /// every tier carries a threshold and pre-M5 registry files stay
    /// byte-compatible.
    #[serde(default)]
    pub verification_overhead_ratio_max: Option<f64>,
    /// Scope-drift warning threshold as a ratio of drifted tasks to this
    /// repo's tasks (M6 P2, cybernetic A2): at or above it, `factory approve`
    /// prints the repo's drift rate beside the plan hash at the human's
    /// decision point, and the implementer prompt gains the scope-discipline
    /// sentence. Informational only — the sensor NEVER gates (S3*, same rule
    /// as the reviewer miss-rates): a drifted task already parks itself for a
    /// human, and warning about a task that re-parks on its own buys nothing.
    /// Default 0.4 is deliberate (round-1 finding 7): today's DiscordMod rate
    /// (4/9 = 44%) warns on the day this ships, so the 30% exit target is the
    /// measured human response downstream of the warning — the chain is
    /// warning → tighter scope at approve → less drift next round, stated not
    /// assumed. `#[serde(default)]` IS permitted: absence removes nothing —
    /// the getter answers with [`DEFAULT_DRIFT_WARN_THRESHOLD`].
    #[serde(default)]
    pub drift_warn_threshold: Option<f64>,
    /// Spot-audit cadence (A4): every N-th newly-observed `Merged` task
    /// across this daemon gets a fresh, unpredictable out-of-round spot
    /// audit of the merged sha. `#[serde(default)]` IS permitted: absence
    /// removes nothing — the getter answers with
    /// [`DEFAULT_SPOT_AUDIT_EVERY`], so every repo keeps an audit rhythm
    /// and pre-M5 registry files stay byte-compatible.
    #[serde(default)]
    pub spot_audit_every: Option<u64>,
    /// M5 deploy ownership: this repo's deploy target, the optional
    /// `[repos.deploy]` sub-table. `None` = the repo has no factory-owned
    /// deploy path — `factory deploy` for it dies loudly (exit 2), it never
    /// guesses a target. `#[serde(default)]` keeps pre-M5 registry files
    /// byte-compatible.
    #[serde(default)]
    pub deploy: Option<DeployCfg>,
    /// Per-role model selection (gap P1.1): the optional
    /// `[repos.models]` sub-table. `None` = today's behavior — every
    /// role runs the host default with no `--model` flag. `#[serde(default)]`
    /// keeps pre-M6 registry files byte-compatible.
    #[serde(default)]
    pub models: Option<ModelCfg>,
    /// Behavioral-policy modulation (P1 of the modulation plan,
    /// `plans/pi-modulator-modulation-plan-2026-12-23.md`): the optional
    /// `[repos.modulation]` sub-table. `None` = today's behavior — no profile
    /// is resolved and launches are byte-identical. `#[serde(default)]` keeps
    /// pre-plan registry files byte-compatible.
    #[serde(default)]
    pub modulation: Option<ModulationCfg>,
}

fn default_cargo() -> bool {
    true
}

/// The `[repos.deploy]` sub-table: the registry-owned facts of a deploy
/// target (M5 deploy ownership). PLAIN STRINGS on purpose — factory-core
/// does not depend on factory-deploy, so the driver name is carried
/// verbatim and validated at the CLI seam (`factory_deploy::Driver` parse,
/// exit 2 on a typo); `host` and `deploy_actor` deliberately have NO keys
/// here: a machine address and an identity are env, not public policy.
/// Every key is optional so a sub-table can pin only what the repo deviates
/// from the crate defaults (unpinned keys fall through to env, then
/// defaults — the resolution chain lives in factory-cli). Strict like the
/// rest of the registry: an invented key is a parse failure, never a
/// silently ignored knob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployCfg {
    /// Driver name as spelled in the registry: "docker-ssh" | "self";
    /// parsed (and refused on typo) by the CLI.
    #[serde(default)]
    pub driver: Option<String>,
    /// Target directory on the deploy host (docker-ssh: compose dir;
    /// self: the runtime clone), as the deploy commands see it.
    #[serde(default)]
    pub dir: Option<String>,
    /// Upstream git remote the deploy fetches from.
    #[serde(default)]
    pub repo_url: Option<String>,
    /// Image repository the tag is built under (docker-ssh only).
    #[serde(default)]
    pub image_repo: Option<String>,
    /// The deploy's default ref (usually the repo's base branch).
    #[serde(default)]
    pub base_branch: Option<String>,
    /// ssh user on the target host.
    #[serde(default)]
    pub user: Option<String>,
    /// ssh identity file the deploy authenticates with (tilde allowed;
    /// expanded CLI-side).
    #[serde(default)]
    pub key_path: Option<String>,
}

/// The optional `[repos.models]` sub-table (gap P1.1): per-role model
/// selection, keyed by the `AgentRole::from_name` wire names
/// (`planner` / `implementer` / `correctness` / `security` /
/// `maintainability`) — factory-core carries the strings verbatim (it
/// never depends on factory-agent, the same rule as the deploy driver
/// name). Every key is optional: a table can pin one role and leave the
/// rest on the host default. `fallback` is the repo-wide ordered
/// provider-failover chain; it only ARMS for a role that pins an
/// explicit primary ([`RepoConfig::model_chain_for_role`]). No
/// parse-time validation of the model strings: the daemon never reads
/// `models.yml` (the container gets a staged copy), so a typo'd model
/// fails at RUNTIME with omp's `Model ... not found` (exit 1) — that is
/// the failover trigger, recorded in the per-attempt trace, not a parse
/// error. Strict like the rest of the registry: an invented key inside
/// the table is a parse failure, never a silently dropped pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCfg {
    #[serde(default)]
    pub planner: Option<String>,
    #[serde(default)]
    pub implementer: Option<String>,
    #[serde(default)]
    pub correctness: Option<String>,
    #[serde(default)]
    pub security: Option<String>,
    #[serde(default)]
    pub maintainability: Option<String>,
    /// Ordered provider-failover chain, repo-wide: appended after a
    /// role's explicit primary. Every value must be reachable through
    /// the repo's declared `registries`/`egress_allow` + the one model
    /// endpoint — the one-`RuntimeLlm`-egress rule (11A §2/§3) bounds
    /// failover to models served by the declared egress; documented in
    /// `config/repos.toml`, not mechanically enforced here.
    #[serde(default)]
    pub fallback: Vec<String>,
}

/// `shadow` defaults to true for [`ModulationCfg`]: the safe mode. A registry
/// that turns modulation on without saying otherwise gets record-only
/// resolution, never live injection.
fn default_modulation_shadow() -> bool {
    true
}

/// The optional `[repos.modulation]` sub-table (P1 of the modulation plan):
/// whether and how the orchestrator resolves behavioral-policy profiles for
/// this repo's roles. factory-core carries the knobs verbatim — the profile
/// tree itself is loaded, validated, and SHA-256 pin-checked by the
/// `factory-modulation` crate, which this crate does not depend on (the
/// dependency runs the other way, at the orchestrator seam). Strict like the
/// rest of the registry: an invented key is a parse failure, never a
/// silently dropped knob.
///
/// Ships dark: `None` (no table) or `enabled = false` means no profile
/// resolution, no evidence gates, and byte-identical launches.
/// `enabled = true` with `shadow` (the default) resolves the matched
/// profile and records it without injecting, and evaluates the P2
/// evidence gates recording their firings without refusing; `shadow =
/// false` is the owner's deliberate flip that makes gate refusals bind
/// (P1 profile injection stays inert until the P3/P4 evidence gate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModulationCfg {
    /// Master switch. The table's presence alone does not enable modulation;
    /// `enabled = true` is an explicit opt-in (the feature ships dark like
    /// the absence of `[repos.models]`). Default false.
    #[serde(default)]
    pub enabled: bool,
    /// Shadow mode (default true): with `enabled = true` but `shadow`, the
    /// orchestrator resolves the matched profile and records it (run row +
    /// trace annotation) and injects nothing. `shadow = false` is the
    /// deliberate flip to live behavior. P1 profile injection stays inert
    /// either way until the P3/P4 evidence gate; what the flip DOES turn
    /// on today is the P2 evidence gates (modulation plan §3): `shadow`
    /// records every gate firing (`VerdictGateRefused { refused: false }`)
    /// without refusing, `shadow = false` makes refusals bind (implementer
    /// re-dispatch + `Escalated { verdict_gate }` on a spent budget,
    /// reviewer non-binding + round re-run, complex-plan re-plan).
    #[serde(default = "default_modulation_shadow")]
    pub shadow: bool,
    /// The modulation tree directory (holding `lock.toml` + `profiles/`), as
    /// the daemon sees it. A relative path resolves against the repo's
    /// `checkout`; the orchestrator owns that resolution
    /// (`factory-modulation` takes the final path). Required: a modulation
    /// table without a tree to load is a typo, not a default.
    pub profile_dir: PathBuf,
}

/// The post-merge outcome-watch window when the registry omits
/// `outcome_watch_days` (M5 P2): one week of watching every merged PR.
pub const DEFAULT_OUTCOME_WATCH_DAYS: u32 = 7;

/// The verification-overhead ceiling when the registry omits
/// `verification_overhead_ratio_max` (A8): review + planner + CI-advisory
/// runs may cost at most 3x what the implementation runs cost — past that,
/// verification is a tax, not a guardrail.
pub const DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX: f64 = 3.0;

/// The scope-drift warning threshold when the registry omits
/// `drift_warn_threshold` (M6 P2): 40%, set above the exit target (30%) on
/// purpose — the warning is the human's lever at `approve`, and the target is
/// the response it produces (round-1 finding 7). Absence is a default
/// threshold, never a silently unmonitored repo.
pub const DEFAULT_DRIFT_WARN_THRESHOLD: f64 = 0.4;

/// The spot-audit cadence when the registry omits `spot_audit_every`
/// (A4): one out-of-round spot audit per ten merged tasks — enough that
/// S3* cannot predict which merge gets audited, few enough that the
/// audits stay cheap.
pub const DEFAULT_SPOT_AUDIT_EVERY: u64 = 10;

impl RepoConfig {
    /// The deploy key this repo's git-over-ssh traffic authenticates with:
    /// the registry's per-repo `deploy_key` when set, the daemon default
    /// otherwise (M4-review defect 9: one daemon-global key cannot serve
    /// two repos; `ssh -i` + `IdentitiesOnly=yes` picks the identity
    /// per fetch/push, so this is the only choice point).
    pub fn deploy_key_or<'a>(&'a self, default_key: &'a Path) -> &'a Path {
        self.deploy_key.as_deref().unwrap_or(default_key)
    }

    /// The post-merge outcome-watch window in days: the registry's
    /// `outcome_watch_days` when present, [`DEFAULT_OUTCOME_WATCH_DAYS`]
    /// when absent (M5 P2: absence is a default window, never a silent
    /// unwatched merge — the caller always gets a positive number of days).
    pub fn outcome_watch_days(&self) -> u32 {
        self.outcome_watch_days
            .unwrap_or(DEFAULT_OUTCOME_WATCH_DAYS)
    }

    /// The verification-overhead ratio ceiling: the registry's
    /// `verification_overhead_ratio_max` when present,
    /// [`DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX`] when absent (A8:
    /// absence is a default ceiling, never a silently unguarded tier).
    pub fn verification_overhead_ratio_max(&self) -> f64 {
        self.verification_overhead_ratio_max
            .unwrap_or(DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX)
    }

    /// The scope-drift warn decision (M6 P2, cybernetic A2): the one rule
    /// both surfaces call — `factory approve` prints what this answers, the
    /// implementer prompt prepends what this answers. `None` when the repo has
    /// no tasks (no denominator, so no rate to claim) or when its rate sits
    /// below its threshold; `Some((rate, threshold))` at or above it. The
    /// caller renders the sentence; this never prints and never gates.
    pub fn drift_warns(&self, drifted: usize, total: usize) -> Option<(f64, f64)> {
        if total == 0 {
            return None;
        }
        let threshold = self.drift_warn_threshold();
        let rate = drifted as f64 / total as f64;
        (rate >= threshold).then_some((rate, threshold))
    }

    /// The scope-drift warning threshold: the registry's
    /// `drift_warn_threshold` when present,
    /// [`DEFAULT_DRIFT_WARN_THRESHOLD`] when absent (M6 P2: absence is the
    /// shipped threshold, never a repo that drifts unremarked).
    pub fn drift_warn_threshold(&self) -> f64 {
        self.drift_warn_threshold
            .unwrap_or(DEFAULT_DRIFT_WARN_THRESHOLD)
    }

    /// Where the warn threshold came from, for the sentence that prints it
    /// (round-2 review on #18): a default is not a registry fact, so telling
    /// the reader it lives in `config/repos.toml` would send them editing a
    /// line that does not exist. Both surfaces print this phrase.
    pub fn drift_warn_threshold_source(&self) -> &'static str {
        if self.drift_warn_threshold.is_some() {
            "in `config/repos.toml`"
        } else {
            "the built-in default"
        }
    }

    /// The spot-audit cadence: the registry's `spot_audit_every` when
    /// present, [`DEFAULT_SPOT_AUDIT_EVERY`] when absent (A4: absence is a
    /// default rhythm, never a silently unaudited repo).
    pub fn spot_audit_every(&self) -> u64 {
        self.spot_audit_every.unwrap_or(DEFAULT_SPOT_AUDIT_EVERY)
    }

    /// The role's pinned primary model, by wire name (the five
    /// `AgentRole::from_name` names). Unknown name -> `None`; the
    /// registry loader already rejects invented keys via
    /// `deny_unknown_fields`, so this never sees a typo'd pin.
    pub fn model_for_role(&self, role: &str) -> Option<&str> {
        let models = self.models.as_ref()?;
        match role {
            "planner" => models.planner.as_deref(),
            "implementer" => models.implementer.as_deref(),
            "correctness" => models.correctness.as_deref(),
            "security" => models.security.as_deref(),
            "maintainability" => models.maintainability.as_deref(),
            _ => None,
        }
    }

    /// The failover chain for a role: `[primary] + fallback`, deduped,
    /// primary first — WHEN the role pins an explicit primary. NO
    /// primary -> EMPTY, even when `fallback` is set: failover is
    /// insurance for an explicit model commitment; a role without a pin
    /// runs the host default with no `--model` and no failover, exactly
    /// as today. Unknown role -> empty.
    pub fn model_chain_for_role(&self, role: &str) -> Vec<String> {
        let Some(models) = self.models.as_ref() else {
            return Vec::new();
        };
        let Some(primary) = self.model_for_role(role) else {
            return Vec::new();
        };
        let mut chain = vec![primary.to_string()];
        for model in &models.fallback {
            if !chain.contains(model) {
                chain.push(model.clone());
            }
        }
        chain
    }

    /// The PR-body pre-merge checklist (round-2 item 10): the repo's own
    /// gate names, never a hardcoded list from another repo. The
    /// `required_checks` display names are the gates GitHub actually
    /// blocks a merge on (8A §3); a repo that pins none falls back to its
    /// local `checks` command strings, which are the gates the daemon
    /// actually ran. DiscordMod's checklist was baked into `pr_body` as
    /// prose; on factory PRs it promised floorplan checks that do not
    /// exist here (factory AGENTS.md has no §9/§10).
    pub fn pr_checklist(&self) -> Vec<String> {
        if self.required_checks.is_empty() {
            self.checks.clone()
        } else {
            self.required_checks.clone()
        }
    }
}

/// Daemon-wide gates, the optional top-level `[settings]` table of
/// `config/repos.toml`. Strict like the repos: an invented key inside the
/// table is a parse failure; a typo'd or malformed gate reads as closed
/// ([`load_settings`]), never as an open one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The self-modification gate (11A §2 factory-is-a-repo row): with
    /// `false`, a task may not launch against the entry marked
    /// `is_factory`. `schedulable` refuses it mechanically; the flag is
    /// flipped to true only by the human-approved exit-run commit that
    /// proves the factory end-to-end, never by a task itself.
    pub self_modification: bool,
    /// The launch-claim cap per tick (C5 cybernetic float): a daemon makes
    /// at most N launch-capable claims (implementation drives and
    /// review-cycle watch) in one `tick` pass, deliberately BELOW host
    /// capacity, so a crashed or anomalous drive cannot serialize the
    /// whole queue behind one diagnosis — with a suspect row parked, the
    /// surviving idle slots stay for the next tick instead of burning
    /// leases on tasks that share its suspicion. Human-parked rows and the
    /// `AwaitingMerge` merge-poll are walked without spending credit (they
    /// launch nothing). Bump deliberately, in lockstep with real diagnostic
    /// bandwidth. `0` is a documented answer, not an accident: it parks
    /// task dispatch (every launch-capable row prints the cap line and
    /// stays open for a later tick) while the daemon keeps sweeping,
    /// observing, and walking human-parked rows — the pause-claiming knob,
    /// sibling of `outcome_watch_days = 0` as an explicit opt-out.
    /// `#[serde(default)]` IS permitted: absence removes nothing
    /// — the getter answers with [`DEFAULT_MAX_PARALLEL_TASKS`], keeping
    /// pre-C5 registries byte-compatible.
    #[serde(default)]
    pub max_parallel_tasks: Option<u64>,
    /// Per-repo open-PR ceiling (backpressure): once a repo's open-PR
    /// projection reaches this count, the daemon launches no NEW
    /// implementation work for that repo until the count drains below it.
    /// Review/merge/planning of existing rows run untouched, so the backlog
    /// keeps clearing. `#[serde(default)]`: absence answers with
    /// [`DEFAULT_PR_CAP`], keeping pre-cap registries byte-compatible.
    #[serde(default)]
    pub pr_cap: Option<u64>,
    /// YOLO plan auto-approval (owner directive 2026-12-16): when true,
    /// the daemon records plan approval itself (actor "yolo") for every
    /// task parked AwaitingPlanApproval, and the interactive CLI skips
    /// its approval prompt — no human per plan. Security escalations
    /// still require a human ack, and merges stay human (13A §5).
    /// `#[serde(default)]` IS permitted: absence removes nothing — off
    /// is the default, and a malformed table reads off (strict read).
    #[serde(default)]
    pub yolo_mode: bool,
}

/// The claim cap per tick when the registry omits `max_parallel_tasks`
/// (C5): one task per tick — the conservative floor. A daemon that wants
/// more throughput raises the knob; the default never oversubscribes.
pub const DEFAULT_MAX_PARALLEL_TASKS: u64 = 1;

/// The per-repo open-PR ceiling when the registry omits `pr_cap`: five
/// open PRs — enough parallel work in flight, few enough that the review
/// and merge backlog stays human-scale.
pub const DEFAULT_PR_CAP: u64 = 5;

impl Settings {
    /// The claim cap per tick: the registry's `max_parallel_tasks` when
    /// present, [`DEFAULT_MAX_PARALLEL_TASKS`] when absent (C5: absence
    /// is the conservative default cap, never an unbounded claim walk).
    pub fn max_parallel_tasks(&self) -> u64 {
        self.max_parallel_tasks
            .unwrap_or(DEFAULT_MAX_PARALLEL_TASKS)
    }

    /// The per-repo open-PR ceiling: the registry's `pr_cap` when present,
    /// [`DEFAULT_PR_CAP`] when absent.
    pub fn pr_cap(&self) -> u64 {
        self.pr_cap.unwrap_or(DEFAULT_PR_CAP)
    }
}

/// The document shape: `{ repos = [ ... ], settings = {...}? }`, written as
/// `[[repos]]` table arrays plus the optional top-level `[settings]` table
/// (M4). Strictness lives on `RepoConfig`/`Settings`; the wrapper is keys.
#[derive(Debug, Serialize, Deserialize)]
struct Registry {
    repos: Vec<RepoConfig>,
    /// Optional: a registry written before M4 carries no `[settings]`, and
    /// absence means every gate closed (see [`load_settings`]).
    #[serde(default)]
    settings: Option<Settings>,
}

/// The lenient read of [`load_settings`]: only `settings` is deserialized,
/// so the settings gate can be read from a document whose `repos` entries
/// are judged separately (and from text that has no `repos` at all). No
/// `deny_unknown_fields` here: the rest of the document is not this read's
/// business.
#[derive(Deserialize)]
struct SettingsDoc {
    #[serde(default)]
    settings: Option<Settings>,
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("invalid repo registry: {0}")]
    Parse(String),
}

/// Parses the whole registry; one bad entry fails the load (partial configs
/// mean half-enforced policy).
pub fn parse_registry(text: &str) -> Result<Vec<RepoConfig>, RegistryError> {
    toml::from_str::<Registry>(text)
        .map(|reg| reg.repos)
        .map_err(|e| RegistryError::Parse(e.to_string()))
}

/// Reads the daemon-wide [`Settings`] from the same registry text, with the
/// M4 gate semantics: a missing `[settings]` table — or a malformed one
/// (missing key, wrong type, invented key: the strict inner read fails) —
/// reads as EVERY GATE CLOSED (`self_modification: false`). Absence is
/// never permission (11A §2: the factory-as-repo exception must be raised
/// explicitly, by a human commit, never by omission).
pub fn load_settings(text: &str) -> Settings {
    toml::from_str::<SettingsDoc>(text)
        .ok()
        .and_then(|doc| doc.settings)
        .unwrap_or(Settings {
            self_modification: false,
            max_parallel_tasks: None,
            pr_cap: None,
            yolo_mode: false,
        })
}

/// The self-modification gate (11A §2 factory-is-a-repo row): a task may be
/// scheduled against `cfg` unless it targets the factory's own registry
/// entry while the [`Settings::self_modification`] flag is down. Err's
/// string is operator-facing (the worker/cli print it verbatim as the
/// refusal reason). Everything else is schedulable — this gate is the ONLY
/// thing this function judges.
pub fn schedulable(settings: &Settings, cfg: &RepoConfig) -> Result<(), String> {
    if cfg.is_factory && !settings.self_modification {
        return Err(format!(
            "self-modification gate: {} is the factory's own registry entry and [settings] self_modification = false; a task may not drive the factory against itself until a human raises the flag (11A §2)",
            cfg.name
        ));
    }
    Ok(())
}

/// Lookup by name. Linear: registries are a handful of repos, not an index
/// problem.
pub fn find<'a>(repos: &'a [RepoConfig], name: &str) -> Option<&'a RepoConfig> {
    repos.iter().find(|r| r.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact registry example from the contract (config/repos.toml), in
    /// TOML 1.0 form: the contract's one-line `[repos.github] owner = ...`
    /// shorthand is not valid TOML (headers take no inline key-values, and
    /// keys after a header bind to that sub-table), so `github` is written as
    /// the inline table the contract's `{ repos = [ {...} ] }` shape implies.
    /// Field names and the `[[repos]]` array shape are unchanged.
    const EXAMPLE: &str = r#"
[[repos]]
name = "discordmod"
github = { owner = "Ajohnson-1", repo = "DiscordMod" }
checkout = "/repos/DiscordMod"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo fmt --all -- --check", "cargo clippy --workspace --all-targets -- -D warnings", "cargo test --workspace --all-targets"]
protected_paths = [".github/workflows/**", "Dockerfile", "Makefile", "deploy/**", "providers/**", "AGENT.MD", "scripts/check_floorplan.py"]
env_allowlist = ["PATH", "HOME", "CARGO_TARGET_DIR", "GIT_TERMINAL_PROMPT"]
worktrees_root = "/worktrees"
required_checks = [
  "floorplan matches the code (AGENT.MD §10)",
  "PR details embed images (AGENT.MD §9)",
  "fmt + clippy + test",
]
ci_repro = [
  { name = "floorplan matches the code (AGENT.MD §10)", command = "python3 scripts/check_floorplan.py" },
]
reviewers = ["correctness", "security"]
registries = ["crates.io", "static.crates.io"]
egress_allow = []
secrets = ["DISCORD_BOT_TOKEN", "DISCORD_LOGIN_CLIENT_SECRET", "PROVIDER_OPENAI_API_KEY", "PROVIDER_LAYA_API_KEY", "PROVIDER_SUSHI_API_KEY", "ADMIN_SEED_TOKEN"]
"#;

    fn example() -> RepoConfig {
        RepoConfig {
            name: "discordmod".into(),
            github: GitHubRepo {
                owner: "Ajohnson-1".into(),
                repo: "DiscordMod".into(),
            },
            checkout: "/repos/DiscordMod".into(),
            base_branch: "master".into(),
            runner_image: "factory-runner-rust:local".into(),
            cargo: true,
            checks: [
                "cargo fmt --all -- --check",
                "cargo clippy --workspace --all-targets -- -D warnings",
                "cargo test --workspace --all-targets",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            protected_paths: [
                ".github/workflows/**",
                "Dockerfile",
                "Makefile",
                "deploy/**",
                "providers/**",
                "AGENT.MD",
                "scripts/check_floorplan.py",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            env_allowlist: ["PATH", "HOME", "CARGO_TARGET_DIR", "GIT_TERMINAL_PROMPT"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            worktrees_root: "/worktrees".into(),
            required_checks: [
                "floorplan matches the code (AGENT.MD §10)",
                "PR details embed images (AGENT.MD §9)",
                "fmt + clippy + test",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            ci_repro: vec![CheckRepro {
                name: "floorplan matches the code (AGENT.MD §10)".into(),
                command: "python3 scripts/check_floorplan.py".into(),
            }],
            reviewers: ["correctness".to_string(), "security".to_string()].to_vec(),
            registries: ["crates.io".to_string(), "static.crates.io".to_string()].to_vec(),
            egress_allow: vec![],
            secrets: [
                "DISCORD_BOT_TOKEN",
                "DISCORD_LOGIN_CLIENT_SECRET",
                "PROVIDER_OPENAI_API_KEY",
                "PROVIDER_LAYA_API_KEY",
                "PROVIDER_SUSHI_API_KEY",
                "ADMIN_SEED_TOKEN",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            deploy_key: None,
            is_factory: false,
            outcome_watch_days: None,
            verification_overhead_ratio_max: None,
            drift_warn_threshold: None,
            spot_audit_every: None,
            deploy: None,
            models: None,
            modulation: None,
        }
    }

    #[test]
    fn parses_the_onboarding_registry_example() {
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos, vec![example()]);
    }

    #[test]
    fn registry_roundtrips_through_toml() {
        let text = toml::to_string(&Registry {
            repos: vec![example()],
            settings: None,
        })
        .expect("registry serializes");
        assert_eq!(
            parse_registry(&text).expect("registry re-parses"),
            vec![example()]
        );
    }

    #[test]
    fn parses_the_shipped_registry_file() {
        // Round-1 finding 7: this test pinned a verbatim LITERAL of
        // config/repos.toml, and the literal had drifted (it still claimed
        // `outcome_watch_days` absent while the live file says 7, and it
        // modeled no `[repos.deploy]` sub-table at all). Read the RUNTIME
        // file exactly as the sibling bootstrap test does: if the daemon
        // cannot load its registry this test fails, and every knob the
        // file carries — deploy sub-tables included — is parsed by the
        // production parser.
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/repos.toml"
        ))
        .expect("the shipped registry file loads");
        let repos = parse_registry(&text).expect("shipped registry parses");
        let cfg = find(&repos, "discordmod").expect("discordmod is registered");
        assert_eq!(cfg.github.owner, "Ajohnson-1");
        assert_eq!(cfg.github.repo, "DiscordMod");
        assert_eq!(cfg.checks.len(), 3);
        assert_eq!(cfg.protected_paths.len(), 7);
        assert_eq!(cfg.required_checks.len(), 3);
        assert_eq!(
            cfg.ci_repro,
            vec![CheckRepro {
                name: "floorplan matches the code (AGENT.MD §10)".into(),
                command: "python3 scripts/check_floorplan.py".into(),
            }]
        );
        // M5: maintainability joined every repo's required set. P1.3:
        // discordmod opted IN to `user-testing` (listed LAST — Tier 1's
        // truncate keeps correctness-first); the other repos stay on the
        // three code-review domains until their app shape is
        // container-drivable.
        assert_eq!(
            cfg.reviewers,
            vec!["correctness", "security", "maintainability", "user-testing"]
        );
        for other in ["factory", "discord-bot"] {
            let cfg = find(&repos, other).expect("repo registered");
            assert_eq!(
                cfg.reviewers,
                vec!["correctness", "security", "maintainability"],
                "{other} did not opt into user-testing"
            );
        }
        assert_eq!(
            cfg.worktrees_root,
            PathBuf::from("/home/factory/factory-worktrees")
        );
        // M4 fields are pinned to the contract values: the cargo fetches
        // the firewall may open, the one extra Allowlisted destination
        // (Trilium, the memory/notes backend — human-approved
        // 2026-12-11, 11A §2), and the trace-redaction secret inventory
        // (11A §2/§6).
        assert_eq!(cfg.registries, vec!["crates.io", "static.crates.io"]);
        assert_eq!(cfg.egress_allow, vec!["192.168.0.172:8080"]);
        assert_eq!(
            cfg.secrets,
            vec![
                "DISCORD_BOT_TOKEN",
                "DISCORD_LOGIN_CLIENT_SECRET",
                "PROVIDER_OPENAI_API_KEY",
                "PROVIDER_LAYA_API_KEY",
                "PROVIDER_SUSHI_API_KEY",
                "ADMIN_SEED_TOKEN",
            ]
        );
        // discordmod is not the factory; the gate is RAISED: the M4 exit-run
        // commit flipped self_modification (11A §7 — only after the full
        // enforcement stack was proven live).
        assert!(!cfg.is_factory);
        assert!(load_settings(&text).self_modification);
        // M5 P2 + round-1 finding 7: the LIVE file spells the watch window
        // explicitly as 7 days on every entry — a key the drifted literal
        // claimed was absent.
        assert_eq!(cfg.outcome_watch_days, Some(7));
        assert_eq!(cfg.outcome_watch_days(), 7);
        // M5 deploy ownership: the `[repos.deploy]` sub-table parses from
        // the live file (the literal modeled none of it). Registry-owned
        // facts only — `host`/`deploy_actor` have no keys by design, the
        // env carries them (docs/deploy-host.md).
        let dm = cfg.deploy.as_ref().expect("discordmod has a deploy table");
        assert_eq!(dm.driver.as_deref(), Some("docker-ssh"));
        assert_eq!(dm.dir.as_deref(), Some("/opt/discord-bot"));
        assert_eq!(
            dm.repo_url.as_deref(),
            Some("git@github.com:Ajohnson-1/discord-bot.git")
        );
        assert_eq!(
            dm.image_repo.as_deref(),
            Some("ghcr.io/ajohnson-1/discord-bot")
        );
        assert_eq!(dm.base_branch.as_deref(), Some("master"));
        let fac = find(&repos, "factory").expect("factory is registered");
        let fd = fac
            .deploy
            .as_ref()
            .expect("the factory deploys itself (13A)");
        assert_eq!(fd.driver.as_deref(), Some("self"));
        assert_eq!(fd.dir.as_deref(), Some("/home/factory/factory"));
        assert_eq!(
            fd.repo_url.as_deref(),
            Some("git@github.com:Ajohnson-1/factory.git")
        );
        assert_eq!(fd.image_repo, None, "the self driver builds no image");
        assert_eq!(fac.outcome_watch_days, Some(7));
    }

    #[test]
    fn shipped_file_carries_the_factory_entry_bootstrap() {
        // M4-review defect 9 + 13A §3: the live config/repos.toml carries
        // the factory's own entry, and THE SAME FILE declares its
        // protection (the bootstrap is a human commit; protection exists
        // before any self-modification PR can). Read from disk so the
        // runtime file, not a fixture copy, is what the daemon loads.
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/repos.toml"
        ))
        .expect("the shipped registry file loads");
        let repos = parse_registry(&text).expect("live registry parses");
        let cfg = find(&repos, "factory").expect("factory is registered");
        assert!(cfg.is_factory, "the entry is marked as the factory");
        assert_eq!(cfg.github.owner, "Ajohnson-1");
        assert_eq!(cfg.github.repo, "factory");
        assert_eq!(cfg.base_branch, "master");
        assert_eq!(cfg.checks.len(), 3, "fmt + clippy + test");
        assert!(
            cfg.protected_paths
                .contains(&"config/repos.toml".to_string()),
            "the rule set protects the registry itself (13A §2)"
        );
        assert!(
            cfg.protected_paths
                .contains(&"crates/factory-core/**".to_string()),
            "the state machine is protected",
        );
        assert!(
            cfg.protected_paths
                .contains(&".github/workflows/**".to_string()),
            "the CI judge workflow is protected",
        );
        assert_eq!(cfg.required_checks, vec!["policy-recheck".to_string()]);
        // M5: the maintainability reviewer joined the required set; the
        // correctness-first order is load-bearing (Tier 1 truncates to the
        // first entry, 8A §6).
        assert_eq!(
            cfg.reviewers,
            vec!["correctness", "security", "maintainability"]
        );
        // Round-2 item 9: the factory protects the file that DEFINES the
        // gate commands and the image the sandbox is built from, and the
        // self-modification targets stay deliberately unprotected.
        assert!(
            cfg.protected_paths.contains(&"Makefile".to_string()),
            "the gate-commands file is protected (round-2 item 9)"
        );
        assert!(
            cfg.protected_paths.contains(&"Dockerfile".to_string()),
            "the sandbox-image file is protected (round-2 item 9)"
        );
        for self_edit in ["AGENTS.md", "review-guide"] {
            assert!(
                !cfg.protected_paths.iter().any(|p| p.contains(self_edit)),
                "{self_edit} is a self-modification target, left unprotected per 13A §6"
            );
        }
        assert_eq!(
            cfg.deploy_key,
            Some(PathBuf::from("/run/secrets/github_deploy_key_factory")),
            "the factory entry pins its own deploy key (defect 9)"
        );
        // Per-repo identity selection (RepoConfig::deploy_key_or): set wins,
        // absent falls back to the daemon default.
        assert_eq!(
            cfg.deploy_key_or(Path::new("/run/secrets/discordmod_deploy_key")),
            Path::new("/run/secrets/github_deploy_key_factory")
        );
        let dm = find(&repos, "discordmod").expect("discordmod is registered");
        assert_eq!(dm.deploy_key, None);
        assert_eq!(
            dm.deploy_key_or(Path::new("/run/secrets/discordmod_deploy_key")),
            Path::new("/run/secrets/discordmod_deploy_key"),
            "entries without the field keep the daemon default"
        );
        // M5 P2: outcome watching is on for both entries — explicit window
        // or default, `outcome_watch_days()` never answers zero, so a merge
        // is never silently unwatched whichever way the file spells it.
        assert!(cfg.outcome_watch_days() > 0, "factory merges are watched");
        assert!(dm.outcome_watch_days() > 0, "discordmod merges are watched");
        // The gate: schedulability follows [settings].
        let settings = load_settings(&text);
        assert!(settings.self_modification);
        assert!(schedulable(&settings, cfg).is_ok());
        let closed = Settings {
            self_modification: false,
            max_parallel_tasks: None,
            pr_cap: None,
            yolo_mode: false,
        };
        assert!(schedulable(&closed, cfg).is_err());
        assert!(schedulable(&closed, dm).is_ok());
        // Round-2 item 10: the PR pre-merge checklist is sourced from THIS
        // entry — required display names when pinned, local check commands
        // as the fallback — never a hardcoded list from another repo.
        assert_eq!(cfg.pr_checklist(), vec!["policy-recheck".to_string()]);
        let mut fallback = cfg.clone();
        fallback.required_checks.clear();
        assert_eq!(
            fallback.pr_checklist(),
            cfg.checks,
            "a repo pinning no required_checks lists the gates the daemon ran"
        );
    }

    #[test]
    fn unknown_fields_are_rejected_not_ignored() {
        // A typo'd policy key (or an invented one) must fail the load, not
        // silently drop enforcement.
        let text = EXAMPLE.replace(
            "worktrees_root = \"/worktrees\"",
            "worktreez_root = \"/worktrees\"",
        );
        let err = parse_registry(&text).expect_err("typo must fail");
        assert!(err.to_string().contains("worktreez_root"), "{err}");
    }

    #[test]
    fn missing_required_checks_or_reviewers_fails_parse() {
        // 8A §6: every repo must declare its CI gate and its reviewer set;
        // a registry that omits either is a hard startup failure, never a
        // silently empty list that would make every rollup trivially green.
        let no_checks = EXAMPLE.replace(
            "required_checks = [\n  \"floorplan matches the code (AGENT.MD §10)\",\n  \"PR details embed images (AGENT.MD §9)\",\n  \"fmt + clippy + test\",\n]\n",
            "",
        );
        assert_ne!(no_checks, EXAMPLE, "fixture replacement applied");
        let err = parse_registry(&no_checks).expect_err("missing required_checks must fail");
        assert!(err.to_string().contains("required_checks"), "{err}");
        let no_reviewers = EXAMPLE.replace("reviewers = [\"correctness\", \"security\"]\n", "");
        assert_ne!(no_reviewers, EXAMPLE, "fixture replacement applied");
        let err = parse_registry(&no_reviewers).expect_err("missing reviewers must fail");
        assert!(err.to_string().contains("reviewers"), "{err}");
    }

    #[test]
    fn ci_repro_may_be_omitted() {
        // Absence removes capability (CI-fix packet detail), not
        // enforcement: the field defaults to empty, the others do not.
        let text = EXAMPLE.replace(
            "ci_repro = [\n  { name = \"floorplan matches the code (AGENT.MD §10)\", command = \"python3 scripts/check_floorplan.py\" },\n]\n",
            "",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("omitted ci_repro parses");
        assert!(repos[0].ci_repro.is_empty());
    }

    #[test]
    fn m4_fields_must_be_carried_explicitly() {
        // registries/egress_allow/secrets have NO serde default: removing
        // any one is a hard parse failure, never a silently empty list
        // (the misspelled-key doctrine applied to whole fields — 11A §2).
        for key in ["registries", "egress_allow", "secrets"] {
            let needle = match key {
                "registries" => "registries = [\"crates.io\", \"static.crates.io\"]\n",
                "egress_allow" => "egress_allow = []\n",
                _ => "secrets = [\"DISCORD_BOT_TOKEN\", \"DISCORD_LOGIN_CLIENT_SECRET\", \"PROVIDER_OPENAI_API_KEY\", \"PROVIDER_LAYA_API_KEY\", \"PROVIDER_SUSHI_API_KEY\", \"ADMIN_SEED_TOKEN\"]\n",
            };
            let text = EXAMPLE.replace(needle, "");
            assert_ne!(text, EXAMPLE, "{key} fixture replacement applied");
            let err = parse_registry(&text).expect_err("missing field must fail");
            assert!(err.to_string().contains(key), "{key}: {err}");
        }
    }

    #[test]
    fn is_factory_defaults_absent_and_parses_explicit() {
        // Absence removes the marker, not enforcement (11A §2: the gate
        // still judges; the entry simply is not the factory).
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert!(!repos[0].is_factory);
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\nis_factory = true\n",
        );
        let repos = parse_registry(&text).expect("explicit is_factory parses");
        assert!(repos[0].is_factory);
    }

    #[test]
    fn outcome_watch_days_defaults_to_seven_and_parses_explicit() {
        // Absence is not a disabled watch (M5 P2): the getter answers the
        // default window; a present key is the window itself.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].outcome_watch_days, None);
        assert_eq!(repos[0].outcome_watch_days(), DEFAULT_OUTCOME_WATCH_DAYS);
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\noutcome_watch_days = 14\n",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("explicit outcome_watch_days parses");
        assert_eq!(repos[0].outcome_watch_days, Some(14));
        assert_eq!(repos[0].outcome_watch_days(), 14);
    }

    #[test]
    fn verification_overhead_ratio_max_defaults_to_three_and_parses_explicit() {
        // Absence is not an unguarded tier (A8): the getter answers the
        // default ceiling; a present key is the ceiling itself.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].verification_overhead_ratio_max, None);
        assert_eq!(
            repos[0].verification_overhead_ratio_max(),
            DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX
        );
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\nverification_overhead_ratio_max = 1.5\n",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("explicit verification_overhead_ratio_max parses");
        assert_eq!(repos[0].verification_overhead_ratio_max, Some(1.5));
        assert_eq!(repos[0].verification_overhead_ratio_max(), 1.5);
    }

    #[test]
    fn drift_warn_threshold_defaults_to_point_four_and_parses_explicit() {
        // Absence is not an unmonitored repo (M6 P2): the getter answers the
        // shipped threshold; a present key is the threshold itself. 0.4 sits
        // ABOVE the review's < 30% exit target on purpose — the warn marks
        // "act on it now", the target marks "the loop is healthy" — and it is
        // chosen so today's DiscordMod board (4 drifted of 9) warns on day one.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].drift_warn_threshold, None);
        assert_eq!(
            repos[0].drift_warn_threshold(),
            DEFAULT_DRIFT_WARN_THRESHOLD
        );
        assert_eq!(DEFAULT_DRIFT_WARN_THRESHOLD, 0.4);
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\ndrift_warn_threshold = 0.9\n",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("explicit drift_warn_threshold parses");
        assert_eq!(repos[0].drift_warn_threshold, Some(0.9));
        assert_eq!(repos[0].drift_warn_threshold(), 0.9);
        // The printed sentence must say where the number came from: the
        // default is not a registry fact, so naming the file for it would
        // send the reader to a line that does not exist.
        let absent = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(
            absent[0].drift_warn_threshold_source(),
            "the built-in default",
            "an absent knob names its real source"
        );
        assert_eq!(
            repos[0].drift_warn_threshold_source(),
            "in `config/repos.toml`",
            "a declared knob names the file that declares it"
        );
    }

    #[test]
    fn drift_warns_answers_at_the_threshold_and_never_without_a_denominator() {
        // One predicate behind both surfaces (approve voice + implementer
        // prompt), so its edges belong to the core that owns it: a repo with
        // no tasks has no rate to claim; a rate under its knob stays quiet;
        // at or above it the caller gets both numbers to print.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        let cfg = &repos[0];
        assert_eq!(cfg.drift_warns(0, 0), None, "no denominator, no claim");
        assert_eq!(cfg.drift_warns(3, 9), None, "0.33 under the 0.4 knob");
        assert_eq!(
            cfg.drift_warns(4, 9),
            Some((4.0 / 9.0, 0.4)),
            "today's DiscordMod board warns"
        );
        assert_eq!(
            cfg.drift_warns(2, 5),
            Some((0.4, 0.4)),
            "the boundary belongs to the warn"
        );
        // The registry-raised knob silences the same board.
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\ndrift_warn_threshold = 0.9\n",
        );
        let raised = parse_registry(&text).expect("raised knob parses");
        assert_eq!(raised[0].drift_warns(4, 9), None);
        assert_eq!(
            raised[0].drift_warns(9, 9),
            Some((1.0, 0.9)),
            "a fully drifted repo clears any knob"
        );
        // A knob of 0 warns on a clean board: the rate is 0.0 and the
        // threshold 0.0, and the caller prints the measurement either way.
        let always = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\ndrift_warn_threshold = 0.0\n",
        );
        let always = parse_registry(&always).expect("zero knob parses");
        assert_eq!(always[0].drift_warns(0, 5), Some((0.0, 0.0)));
    }

    #[test]
    fn spot_audit_every_defaults_to_ten_and_parses_explicit() {
        // Absence is not an unaudited repo (A4): the getter answers the
        // default cadence; a present key is the cadence itself.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].spot_audit_every, None);
        assert_eq!(repos[0].spot_audit_every(), DEFAULT_SPOT_AUDIT_EVERY);
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\nspot_audit_every = 4\n",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("explicit spot_audit_every parses");
        assert_eq!(repos[0].spot_audit_every, Some(4));
        assert_eq!(repos[0].spot_audit_every(), 4);
    }

    #[test]
    fn deploy_subtable_defaults_absent_and_parses_full() {
        // M5 deploy ownership: absence of `[repos.deploy]` means NO
        // factory-owned deploy path (the CLI dies exit 2 on it, never a
        // guessed target); a present sub-table pins what the repo deviates
        // from the crate defaults, and unpinned keys fall through to
        // env/defaults at the CLI seam.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].deploy, None);
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\ndeploy = { driver = \"docker-ssh\", dir = \"/opt/discord-bot\", repo_url = \"git@github.com:Ajohnson-1/discord-bot.git\", image_repo = \"ghcr.io/ajohnson-1/discord-bot\", base_branch = \"master\" }\n",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("[repos.deploy] sub-table parses");
        let d = repos[0].deploy.as_ref().expect("deploy sub-table present");
        assert_eq!(d.driver.as_deref(), Some("docker-ssh"));
        assert_eq!(d.dir.as_deref(), Some("/opt/discord-bot"));
        assert_eq!(
            d.repo_url.as_deref(),
            Some("git@github.com:Ajohnson-1/discord-bot.git")
        );
        assert_eq!(
            d.image_repo.as_deref(),
            Some("ghcr.io/ajohnson-1/discord-bot")
        );
        assert_eq!(d.base_branch.as_deref(), Some("master"));
        // Every key is optional: unpinned ones fall through, not empty.
        assert_eq!(d.user, None);
        assert_eq!(d.key_path, None);
        // The sub-table is strict like everything else: an invented key is
        // a hard parse failure, never a silently dropped knob.
        let bad = text.replace(
            "driver = \"docker-ssh\"",
            "driver = \"docker-ssh\", port = 22",
        );
        assert!(
            parse_registry(&bad).is_err(),
            "an invented deploy key must fail the load, not default away"
        );
        // A driver typo is CARRIED verbatim by core (no factory-deploy
        // dependency here); the CLI's parse is what refuses it.
        let typo = text.replace("docker-ssh", "kubernetes");
        let repos = parse_registry(&typo).expect("core carries the raw name");
        assert_eq!(
            repos[0].deploy.as_ref().unwrap().driver.as_deref(),
            Some("kubernetes")
        );
    }

    #[test]
    fn missing_settings_table_means_gate_closed() {
        // No [settings] at all, and a malformed one, both read as
        // self_modification = false: absence is never permission (11A §2).
        assert!(!load_settings(EXAMPLE).self_modification);
        assert!(
            !load_settings("[settings]\nself_modification = \"yes\"\n").self_modification,
            "wrong type must read closed"
        );
        assert!(
            !load_settings("[settings]\nself_modifcation = true\n").self_modification,
            "typo'd gate key must read closed, not open"
        );
        assert!(
            !load_settings("this is not toml ][[[ ").self_modification,
            "unparseable text must read closed"
        );
        // And the explicit true is the only thing that opens it.
        assert!(load_settings("[settings]\nself_modification = true\n").self_modification);
    }

    #[test]
    fn yolo_mode_defaults_off_parses_true_and_rejects_typos() {
        // YOLO plan auto-approval (owner directive): absence is OFF — the
        // same "absence is never permission" semantics as the
        // self-modification gate; only an explicit true turns it on, and a
        // wrong-typed or typo'd key reads off (the strict table fails the
        // whole read, and the read answers every gate closed).
        assert!(!load_settings("[settings]\nself_modification = true\n").yolo_mode);
        assert!(
            load_settings("[settings]\nself_modification = true\nyolo_mode = true\n").yolo_mode
        );
        assert!(
            !load_settings("[settings]\nself_modification = true\nyolo_mode = \"yes\"\n").yolo_mode,
            "wrong type reads off"
        );
        assert!(
            !load_settings("[settings]\nself_modification = true\nyolo = true\n").yolo_mode,
            "typo'd key reads off"
        );
    }

    #[test]
    fn max_parallel_tasks_defaults_to_one_and_parses_explicit() {
        // Absence is the conservative cap (C5): the getter answers 1; a
        // present key is the cap itself. A malformed `[settings]` still
        // reads every gate closed AND the cap at its default — a broken
        // table never opens throughput either.
        let s = load_settings("[settings]\nself_modification = true\n");
        assert_eq!(s.max_parallel_tasks, None);
        assert_eq!(s.max_parallel_tasks(), DEFAULT_MAX_PARALLEL_TASKS);
        let s = load_settings("[settings]\nself_modification = true\nmax_parallel_tasks = 4\n");
        assert_eq!(s.max_parallel_tasks, Some(4));
        assert_eq!(s.max_parallel_tasks(), 4);
        let s = load_settings("[settings]\nself_modification = \"yes\"\nmax_parallel_tasks = 4\n");
        assert!(!s.self_modification, "malformed gate still reads closed");
        assert_eq!(
            s.max_parallel_tasks(),
            DEFAULT_MAX_PARALLEL_TASKS,
            "malformed table falls back to the whole default shape"
        );
    }

    #[test]
    fn pr_cap_defaults_to_five_and_parses_explicit() {
        // Absence is the default ceiling (backpressure on by default):
        // the getter answers 5. A present key is the cap itself. A malformed
        // `[settings]` still reads every gate closed AND the cap at its
        // default — a broken table never disables the cap.
        let s = load_settings("[settings]\nself_modification = true\n");
        assert_eq!(s.pr_cap, None);
        assert_eq!(s.pr_cap(), DEFAULT_PR_CAP);
        assert_eq!(DEFAULT_PR_CAP, 5, "the operator-set ceiling is five");
        let s = load_settings("[settings]\nself_modification = true\npr_cap = 3\n");
        assert_eq!(s.pr_cap, Some(3));
        assert_eq!(s.pr_cap(), 3);
        let s = load_settings("[settings]\nself_modification = \"yes\"\npr_cap = 3\n");
        assert!(!s.self_modification, "malformed gate still reads closed");
        assert_eq!(s.pr_cap(), DEFAULT_PR_CAP);
    }

    #[test]
    fn schedulable_refuses_self_modification_while_flagged_off() {
        let closed = Settings {
            self_modification: false,
            max_parallel_tasks: None,
            pr_cap: None,
            yolo_mode: false,
        };
        let open = Settings {
            self_modification: true,
            max_parallel_tasks: None,
            pr_cap: None,
            yolo_mode: false,
        };
        let mut cfg = example();
        // Non-factory repos schedule regardless of the gate.
        assert_eq!(schedulable(&closed, &cfg), Ok(()));
        cfg.is_factory = true;
        // The factory entry with the gate down: refused, with the
        // operator-facing reason naming the gate and the repo.
        let err = schedulable(&closed, &cfg).expect_err("factory + closed gate refuses");
        assert!(err.starts_with("self-modification gate: "), "{err}");
        assert!(err.contains("discordmod"), "{err}");
        // The flag up, or the entry not the factory: allows.
        assert_eq!(schedulable(&open, &cfg), Ok(()));
        cfg.is_factory = false;
        assert_eq!(schedulable(&open, &cfg), Ok(()));
    }

    #[test]
    fn find_hits_by_name_and_misses_otherwise() {
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(find(&repos, "discordmod"), Some(&example()));
        assert_eq!(find(&repos, "nope"), None);
    }

    #[test]
    fn ssh_url_is_the_deploy_key_transport() {
        let repo = GitHubRepo {
            owner: "Ajohnson-1".into(),
            repo: "DiscordMod".into(),
        };
        assert_eq!(
            repo.ssh_url(),
            "ssh://git@github.com/Ajohnson-1/DiscordMod.git"
        );
    }

    #[test]
    fn models_subtable_absent_partial_and_full_parse() {
        // Gap P1.1: `[repos.models]` is OPTIONAL — absence is today's
        // behavior (no role pins a model), so a pre-M6 registry file
        // parses byte-identically.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].models, None);
        // Partial: a subset of the role keys + fallback (inline form,
        // the `[repos.deploy]` precedent).
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\nmodels = { planner = \"openai/gpt-5.2\", fallback = [\"sushi/backup-model\"] }\n",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("partial models table parses");
        let m = repos[0].models.as_ref().expect("models table present");
        assert_eq!(m.planner.as_deref(), Some("openai/gpt-5.2"));
        assert_eq!(m.implementer, None, "unpinned role keys fall through");
        assert_eq!(m.fallback, vec!["sushi/backup-model".to_string()]);
        // Full: the header form the registry file documents — all five
        // role keys + fallback, appended after the entry's last key.
        let text = format!(
            "{EXAMPLE}\n[repos.models]\nplanner = \"m-planner\"\nimplementer = \"m-impl\"\ncorrectness = \"m-corr\"\nsecurity = \"m-sec\"\nmaintainability = \"m-maint\"\nfallback = [\"m-fb1\", \"m-fb2\"]\n"
        );
        let repos = parse_registry(&text).expect("full models table parses");
        let m = repos[0].models.as_ref().expect("models table present");
        assert_eq!(m.planner.as_deref(), Some("m-planner"));
        assert_eq!(m.implementer.as_deref(), Some("m-impl"));
        assert_eq!(m.correctness.as_deref(), Some("m-corr"));
        assert_eq!(m.security.as_deref(), Some("m-sec"));
        assert_eq!(m.maintainability.as_deref(), Some("m-maint"));
        assert_eq!(m.fallback, vec!["m-fb1".to_string(), "m-fb2".to_string()]);
        // Every key is optional: an empty table is the all-default shape.
        let text = format!("{EXAMPLE}\n[repos.models]\n");
        let repos = parse_registry(&text).expect("empty models table parses");
        let m = repos[0].models.as_ref().expect("models table present");
        assert_eq!(m.planner, None);
        assert!(m.fallback.is_empty());
    }

    #[test]
    fn models_table_rejects_invented_keys() {
        // Strict like the rest of the registry: a typo'd role key (or an
        // invented one) fails the load, never a silently dropped pin.
        let text = format!("{EXAMPLE}\n[repos.models]\nplannerz = \"m\"\n");
        let err = parse_registry(&text).expect_err("invented models key must fail");
        assert!(err.to_string().contains("plannerz"), "{err}");
    }

    #[test]
    fn model_chain_for_role_matrix() {
        // The policy: primary present -> [primary, *fallback] deduped,
        // primary first; NO primary -> empty even when fallback is set
        // (failover is insurance for an explicit model commitment, never
        // a silent host-default retry); unknown role -> empty.
        let full = format!(
            "{EXAMPLE}\n[repos.models]\nplanner = \"m1\"\nfallback = [\"m2\", \"m1\", \"m3\"]\n"
        );
        let repos = parse_registry(&full).expect("registry parses");
        let cfg = &repos[0];
        assert_eq!(
            cfg.model_chain_for_role("planner"),
            vec!["m1".to_string(), "m2".to_string(), "m3".to_string()],
            "primary first, fallback deduped (the repeated m1 drops)"
        );
        // Fallback WITHOUT a primary never arms: the role runs the host
        // default with no `--model` and no chain — exactly today.
        let fb_only = format!("{EXAMPLE}\n[repos.models]\nfallback = [\"m2\"]\n");
        let repos = parse_registry(&fb_only).expect("registry parses");
        assert!(repos[0].model_chain_for_role("planner").is_empty());
        // A pinned role's chain is the chain; an UNPINNED role stays
        // empty even with fallback set (per-role lookup).
        assert!(cfg.model_chain_for_role("implementer").is_empty());
        // An unknown role name (not one of the five wire names) is empty
        // even against a table that pins others.
        assert!(cfg.model_chain_for_role("qa").is_empty());
        // No models table at all: every role is empty.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert!(repos[0].model_chain_for_role("planner").is_empty());
        // model_for_role: wire-name lookup, unknown -> None.
        assert_eq!(cfg.model_for_role("planner"), Some("m1"));
        assert_eq!(cfg.model_for_role("implementer"), None);
        assert_eq!(cfg.model_for_role("qa"), None);
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].model_for_role("planner"), None, "no table, no pin");
    }

    #[test]
    fn models_table_roundtrips_through_toml() {
        // A registry carrying the table serializes and re-parses to the
        // same config (the field joins every existing roundtrip contract).
        let text =
            format!("{EXAMPLE}\n[repos.models]\nsecurity = \"m-sec\"\nfallback = [\"m-fb\"]\n");
        let repos = parse_registry(&text).expect("registry parses");
        let out = toml::to_string(&Registry {
            repos: repos.clone(),
            settings: None,
        })
        .expect("registry serializes");
        assert_eq!(
            parse_registry(&out).expect("registry re-parses"),
            repos,
            "the models table survives the roundtrip"
        );
    }

    #[test]
    fn modulation_subtable_absent_partial_and_full_parse() {
        // P1: `[repos.modulation]` is OPTIONAL — absence is today's behavior
        // (no profile resolution, byte-identical launches), so a pre-plan
        // registry file parses byte-identically.
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos[0].modulation, None);
        // Full: the header form the registry file documents.
        let text = format!(
            "{EXAMPLE}\n[repos.modulation]\nenabled = true\nshadow = true\nprofile_dir = \"modulation\"\n"
        );
        let repos = parse_registry(&text).expect("full modulation table parses");
        let m = repos[0]
            .modulation
            .as_ref()
            .expect("modulation table present");
        assert!(m.enabled);
        assert!(m.shadow);
        assert_eq!(m.profile_dir, std::path::PathBuf::from("modulation"));
        // Defaults: `enabled` defaults false (ships dark), `shadow` defaults
        // true (the safe mode). Only `profile_dir` is required.
        let text = format!("{EXAMPLE}\n[repos.modulation]\nprofile_dir = \"modulation\"\n");
        let repos = parse_registry(&text).expect("minimal modulation table parses");
        let m = repos[0]
            .modulation
            .as_ref()
            .expect("modulation table present");
        assert!(
            !m.enabled,
            "enabled defaults false — the table alone is dark"
        );
        assert!(m.shadow, "shadow defaults true — the safe mode");
    }

    #[test]
    fn modulation_table_rejects_invented_keys() {
        // Strict like the rest of the registry: an invented key fails the
        // load, never a silently dropped knob.
        let text = format!(
            "{EXAMPLE}\n[repos.modulation]\nenabled = true\nprofile_dir = \"modulation\"\nshadoww = true\n"
        );
        let err = parse_registry(&text).expect_err("invented modulation key must fail");
        assert!(err.to_string().contains("shadoww"), "{err}");
    }

    #[test]
    fn modulation_table_requires_profile_dir() {
        // `profile_dir` is the one required key: a modulation table without a
        // tree to load is a typo, not a default.
        let text = format!("{EXAMPLE}\n[repos.modulation]\nenabled = true\n");
        assert!(
            parse_registry(&text).is_err(),
            "missing profile_dir must fail the load"
        );
    }

    #[test]
    fn modulation_table_roundtrips_through_toml() {
        let text = format!(
            "{EXAMPLE}\n[repos.modulation]\nenabled = true\nshadow = false\nprofile_dir = \"modulation\"\n"
        );
        let repos = parse_registry(&text).expect("registry parses");
        let out = toml::to_string(&Registry {
            repos: repos.clone(),
            settings: None,
        })
        .expect("registry serializes");
        assert_eq!(
            parse_registry(&out).expect("registry re-parses"),
            repos,
            "the modulation table survives the roundtrip"
        );
    }
}
