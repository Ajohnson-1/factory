//! The `self` deploy driver (port of scripts/deploy-factory.js at
//! 4c75b7bc:, docs/factory-migration.md §4.5, D6/D7).
//!
//! Deploying the FACTORY repo = fast-forward the runtime clone to
//! origin/<base_branch> and restart the daemon that runs from it — there is
//! no build: pushing to master IS the artifact. Every command still goes
//! through the [`Runner`] seam: the wiring passes a local shell runner (the
//! in-place case) or an [`crate::ssh::SshRunner`] (self-over-ssh), and unit
//! tests fake it in-process.
//!
//! WHY THE RESTART IS DETACHED: this deploy runs as a child of the daemon
//! being restarted — an inline restart SIGTERMs the daemon, whose shutdown
//! handler forwards to the active run, possibly killing THIS process. So
//! `systemd-run --on-active=2s` arms the restart in a detached transient
//! unit and self_deploy returns immediately: restart = ARMED; prove-it is
//! the verify gate. If the SIGTERM cascade kills this run anyway, crash
//! recovery re-runs deploy and the idempotence guard makes the re-entry a
//! no-op (arming another restart only kills the caller's own run a second
//! time).
//!
//! The daemon runs as the host `factory` user, which provision grants the
//! `docker` group + a linger-enabled user bus — `systemctl --user` is
//! reachable in place on that host.

use serde::Serialize;

use crate::config::{resolve_actor, DeploySpec};
use crate::driver::{
    history_entry_json, now_ts, parse_history, preflight, run_checked, DeployError, HistoryEntry,
    HISTORY_FILE,
};
use crate::ssh::{detail, quote, Runner, ARM_TIMEOUT_MS, DEFAULT_TIMEOUT_MS, SELF_GIT_TIMEOUT_MS};

/// The systemd user unit owning the daemon (name frozen by the old
/// deploy-factory.js UNIT + verify-factory.js unitActiveLinux). THE single
/// source for the name — `verify::SELF_UNIT` aliases this constant, so the
/// gate that arms, the idempotence guard, and verify can never drift to
/// two spellings again (M5 review round-1 finding 3).
pub const UNIT: &str = "factory-daemon.service";
/// Head start before the armed restart fires (old RESTART_DELAY_MS = 2000).
pub const RESTART_ARM_SECONDS: u64 = 2;
/// History `image` value for self deploys (there is no image; the daemon
/// itself is the artifact — keeps the shared entry format intact).
pub const SELF_IMAGE: &str = "daemon";

/// The detached restart arm command (exact; unit-tested).
pub fn arm_command() -> String {
    format!("systemd-run --user --on-active={RESTART_ARM_SECONDS}s systemctl --user restart {UNIT}")
}

/// `FACTORY_DEPLOY_FORCE` bypasses the idempotence guard (real config
/// change landing on an unchanged sha). Present and not `"0"` ⇒ on.
pub fn deploy_force_flag() -> bool {
    match std::env::var("FACTORY_DEPLOY_FORCE") {
        Ok(v) => !v.trim().is_empty() && v.trim() != "0",
        Err(_) => false,
    }
}

/// Result of a self deploy: the sha the daemon now runs (+skipped/armed
/// truth — a skip neither restarts nor appends).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfOutputs {
    pub sha: String,
    pub short: String,
    /// Always [`SELF_IMAGE`] — the shared history format's image slot.
    pub image: String,
    /// True when the idempotence guard skipped restart AND history append.
    pub skipped: bool,
    pub restart_armed: bool,
    pub via: String,
}

/// `deploy` for the factory repo itself: dirty runtime clone → exit 2
/// fail-closed; fetch + attach branch if detached (rollback leaves a
/// detached HEAD) + `merge --ff-only origin/<branch>` (non-ff = divergence
/// → exit 1, human reconcile); idempotence guard (last history entry sha ==
/// HEAD && unit active → skip restart AND history append, unless
/// [`deploy_force_flag`]); else arm the detached restart and append the
/// `{ts,sha,short,image:"daemon",actor,action:"deploy"}` history entry.
pub fn self_deploy(
    runner: &dyn Runner,
    spec: &DeploySpec,
    out: &mut dyn FnMut(&str),
) -> Result<SelfOutputs, DeployError> {
    let dir = &spec.dir;
    let branch = &spec.base_branch;
    let force = deploy_force_flag();

    // Preflight: the runtime clone must exist.
    let r = runner.run(&format!("test -d {dir}/.git"), None, SELF_GIT_TIMEOUT_MS);
    if r.code != Some(0) {
        return Err(preflight(format!(
            "runtime clone {dir} is not a git checkout — clone it first (git clone origin {dir})"
        )));
    }
    // Fail-closed: deploy never clobbers local work.
    let r = run_checked(
        runner,
        "git status",
        &format!("git -C {dir} status --porcelain"),
        SELF_GIT_TIMEOUT_MS,
    )?;
    if !r.stdout.trim().is_empty() {
        return Err(preflight(format!(
            "runtime clone {dir} has uncommitted changes — commit/stash first (fail-closed: deploy never clobbers local work)"
        )));
    }
    run_checked(
        runner,
        "git fetch origin",
        &format!("git -C {dir} fetch origin"),
        SELF_GIT_TIMEOUT_MS,
    )?;
    // Rollback leaves a detached HEAD; get back onto the branch before ff-ing.
    let attached = runner.run(
        &format!("git -C {dir} symbolic-ref -q HEAD"),
        None,
        SELF_GIT_TIMEOUT_MS,
    );
    if attached.code != Some(0) {
        run_checked(
            runner,
            &format!("checkout {branch}"),
            &format!("git -C {dir} checkout {branch}"),
            SELF_GIT_TIMEOUT_MS,
        )?;
    }
    let merged = runner.run(
        &format!("git -C {dir} merge --ff-only origin/{branch}"),
        None,
        SELF_GIT_TIMEOUT_MS,
    );
    if merged.code != Some(0) {
        return Err(DeployError::Remote {
            step: format!("merge --ff-only origin/{branch}"),
            code: merged.code,
            detail: format!(
                "the runtime clone diverged from origin/{branch}; reconcile by hand ({})",
                detail(&merged)
            ),
        });
    }
    let r = run_checked(
        runner,
        "rev-parse HEAD",
        &format!("git -C {dir} rev-parse HEAD"),
        SELF_GIT_TIMEOUT_MS,
    )?;
    let sha = r.stdout.trim().to_string();
    if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(DeployError::Remote {
            step: "rev-parse HEAD".into(),
            code: r.code,
            detail: format!("stdout is not a 40-hex sha: {sha:?}"),
        });
    }
    let r = run_checked(
        runner,
        "rev-parse --short=7",
        &format!("git -C {dir} rev-parse --short=7 {}", quote(&sha)),
        SELF_GIT_TIMEOUT_MS,
    )?;
    let short = r.stdout.trim().to_string();
    if short.len() != 7 || !short.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(DeployError::Remote {
            step: "rev-parse --short=7".into(),
            code: r.code,
            detail: format!("not a 7-hex abbreviation: {short:?}"),
        });
    }

    // Idempotent redeploy (FM-4): the unit is ALREADY ACTIVE on the target
    // sha (last history entry = this sha) → arming another restart only
    // kills the caller's own run a second time; crash-resume would re-run
    // deploy, self-kill again, and bounce into the crash cap. No-op exit 0,
    // NO history append — the verify gate checks the ORIGINAL restart's
    // markers against its ts. Unit INACTIVE → arm anyway (the bootstrap
    // revives a dead unit). FACTORY_DEPLOY_FORCE bypasses the guard.
    // History parse tolerates a truncated last line (append-only truth).
    let hist = runner.run(
        &format!("cat {dir}/{HISTORY_FILE}"),
        None,
        SELF_GIT_TIMEOUT_MS,
    );
    let entries = parse_history(&hist.stdout);
    let last = entries
        .iter()
        .rfind(|e| e.action == "deploy" || e.action == "rollback");
    if let Some(last) = last {
        if last.sha == sha && !force {
            let active = runner.run(
                &format!("systemctl --user is-active {UNIT}"),
                None,
                DEFAULT_TIMEOUT_MS,
            );
            if active.code == Some(0) {
                out(&format!(
                    "DEPLOYED {short} sha={sha} clone={dir} restart skipped — unit already active on this sha since {}",
                    last.ts
                ));
                return Ok(SelfOutputs {
                    sha,
                    short,
                    image: SELF_IMAGE.to_string(),
                    skipped: true,
                    restart_armed: false,
                    via: "restart skipped (unit active on this sha)".into(),
                });
            }
        }
    }

    // The ledger ts is captured BEFORE the arm (round-2 minor): the
    // restart-landed floor is the unit's ActiveEnterTimestamp ≥ the last
    // history ts, and the armed restart fires ~2 s after this call — a ts
    // stamped after the arm round-trip could POSTDATE the actual restart
    // and make the honest check fail its own deploy. Pre-arm, the bound
    // is strictly older than the restart that lands.
    let entry_ts = now_ts();
    // Arm the detached restart; return IMMEDIATELY — completion is the
    // verify gate's proof (unit active + a board poll after the restart).
    let arm = runner.run(&arm_command(), None, ARM_TIMEOUT_MS);
    if arm.code != Some(0) {
        return Err(DeployError::Remote {
            step: "systemd-run restart arm".into(),
            code: arm.code,
            detail: detail(&arm),
        });
    }
    let via = format!("systemd-run {UNIT} in {RESTART_ARM_SECONDS}s");
    let entry = HistoryEntry {
        ts: entry_ts,
        sha: sha.clone(),
        short: short.clone(),
        image: SELF_IMAGE.to_string(),
        actor: resolve_actor(spec),
        action: "deploy".to_string(),
    };
    run_checked(
        runner,
        "append .deploy-history",
        &format!(
            "printf '%s\\n' {} >> {dir}/{HISTORY_FILE}",
            quote(&history_entry_json(&entry))
        ),
        SELF_GIT_TIMEOUT_MS,
    )?;
    out(&format!(
        "DEPLOYED {short} sha={sha} clone={dir} restart armed via {via}"
    ));
    Ok(SelfOutputs {
        sha,
        short,
        image: entry.image,
        skipped: false,
        restart_armed: true,
        via,
    })
}

/// `rollback` for the factory repo itself (old deploy-factory.js self
/// rollback; M5 review round-1 finding 5 — the plan's P6 said the SELF
/// driver's logic gets re-implemented too, and the remnants were already
/// here: `self_deploy` attaches the branch a rollback leaves detached,
/// the idempotence guard reads `action:"rollback"` entries, and
/// `parse_history` tolerates the truncated last line a killed rollback
/// append produces. Only the function was missing.): bounce to the
/// second-to-last deployable history entry (`deploy` or `rollback` —
/// repeated rollbacks therefore toggle between the two most recent
/// states, the docker-ssh rollback's own semantics), checkout it out
/// DETACHED (the posture `self_deploy` knows how to attach back), arm the
/// same restart, append the `action:"rollback"` entry. No `fetch`: a
/// rollback must not advance local refs by accident, and the target sha
/// is by construction already local (it ran here before).
pub fn self_rollback(
    runner: &dyn Runner,
    spec: &DeploySpec,
    out: &mut dyn FnMut(&str),
) -> Result<SelfOutputs, DeployError> {
    let dir = &spec.dir;
    let r = runner.run(&format!("test -d {dir}/.git"), None, SELF_GIT_TIMEOUT_MS);
    if r.code != Some(0) {
        return Err(preflight(format!(
            "runtime clone {dir} is not a git checkout — clone it first (git clone origin {dir})"
        )));
    }
    let r = run_checked(
        runner,
        "git status",
        &format!("git -C {dir} status --porcelain"),
        SELF_GIT_TIMEOUT_MS,
    )?;
    if !r.stdout.trim().is_empty() {
        return Err(preflight(format!(
            "runtime clone {dir} has uncommitted changes — commit/stash first (fail-closed: deploy never clobbers local work)"
        )));
    }
    let hist = runner.run(
        &format!("cat {dir}/{HISTORY_FILE}"),
        None,
        SELF_GIT_TIMEOUT_MS,
    );
    let entries = parse_history(&hist.stdout);
    let states: Vec<&HistoryEntry> = entries
        .iter()
        .filter(|e| e.action == "deploy" || e.action == "rollback")
        .collect();
    if states.len() < 2 {
        return Err(preflight(format!(
            "history under {dir} has {} deployable entr(y|ies) — nothing to roll back to (rollback bounces to the second-to-last entry)",
            states.len()
        )));
    }
    let target = states[states.len() - 2];
    let last = states[states.len() - 1];
    if !is_hex40(&target.sha) {
        return Err(preflight(format!(
            "history target sha {:?} is not a full hex revision",
            target.sha
        )));
    }
    // Idempotent re-entry (crash after the arm, before the append would
    // mean the append DID happen; this guards the completed case): the
    // rollback already recorded as the last state targets the same sha
    // and the unit is active ⇒ no second self-kill, no second append.
    if last.action == "rollback" && last.sha == target.sha && !deploy_force_flag() {
        let active = runner.run(
            &format!("systemctl --user is-active {UNIT}"),
            None,
            DEFAULT_TIMEOUT_MS,
        );
        if active.code == Some(0) {
            out(&format!(
                "ROLLED-BACK {} sha={} clone={dir} restart skipped — rollback to this sha already recorded and unit active since {}",
                target.short, target.sha, last.ts
            ));
            return Ok(SelfOutputs {
                sha: target.sha.clone(),
                short: target.short.clone(),
                image: SELF_IMAGE.to_string(),
                skipped: true,
                restart_armed: false,
                via: "restart skipped (rollback already active on this sha)".into(),
            });
        }
    }
    run_checked(
        runner,
        &format!("checkout --detach {}", target.sha),
        &format!("git -C {dir} checkout --detach {}", quote(&target.sha)),
        SELF_GIT_TIMEOUT_MS,
    )?;
    let r = run_checked(
        runner,
        "rev-parse HEAD",
        &format!("git -C {dir} rev-parse HEAD"),
        SELF_GIT_TIMEOUT_MS,
    )?;
    let sha = r.stdout.trim().to_string();
    if sha != target.sha {
        return Err(DeployError::Remote {
            step: "rev-parse HEAD".into(),
            code: r.code,
            detail: format!(
                "checkout landed on {sha:?}, not the history target {:?}",
                target.sha
            ),
        });
    }
    // Pre-arm ts capture, same bound reasoning as `self_deploy`
    // (round-2 minor): the ledger ts must never postdate the restart it
    // documents.
    let entry_ts = now_ts();
    let arm = runner.run(&arm_command(), None, ARM_TIMEOUT_MS);
    if arm.code != Some(0) {
        return Err(DeployError::Remote {
            step: "systemd-run restart arm".into(),
            code: arm.code,
            detail: detail(&arm),
        });
    }
    let via = format!("systemd-run {UNIT} in {RESTART_ARM_SECONDS}s");
    let entry = HistoryEntry {
        ts: entry_ts,
        sha: sha.clone(),
        short: target.short.clone(),
        image: SELF_IMAGE.to_string(),
        actor: resolve_actor(spec),
        action: "rollback".to_string(),
    };
    run_checked(
        runner,
        "append .deploy-history",
        &format!(
            "printf '%s\\n' {} >> {dir}/{HISTORY_FILE}",
            quote(&history_entry_json(&entry))
        ),
        SELF_GIT_TIMEOUT_MS,
    )?;
    out(&format!(
        "ROLLED-BACK {} sha={sha} clone={dir} restart armed via {via}",
        target.short
    ));
    Ok(SelfOutputs {
        sha,
        short: target.short.clone(),
        image: entry.image,
        skipped: false,
        restart_armed: true,
        via,
    })
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Unique suffix for per-call temp files (shared with the ssh seam).
pub(crate) fn thread_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Driver;
    use crate::ssh::fake::FakeRunner;
    use crate::ssh::{Run, Runner};

    fn spec() -> DeploySpec {
        DeploySpec {
            driver: Driver::SelfDriver,
            host: None, // self driver runs in place
            user: "factory".into(),
            key_path: "/home/factory/.ssh/factory_deploy_ed25519".into(),
            dir: "/home/factory/factory".into(),
            repo_url: "git@github.com:Ajohnson-1/factory.git".into(),
            image_repo: "unused-for-self".into(),
            base_branch: "master".into(),
            deploy_actor: Some("tester".into()),
        }
    }

    const HEAD: &str = "cafe1234cafe1234cafe1234cafe1234cafe1234";

    /// Lock the env, then clear the force flag (test threads share process env).
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        let g = crate::ssh::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("FACTORY_DEPLOY_FORCE");
        g
    }

    /// Script the clean-ff path up to rev-parse --short=7.
    fn script_ff(f: &FakeRunner, head: &str) {
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(""); // status --porcelain clean
        f.enqueue_ok(""); // fetch origin
        f.enqueue_ok("refs/heads/master\n"); // symbolic-ref → attached
        f.enqueue_ok(""); // merge --ff-only
        f.enqueue_ok(format!("{head}\n")); // rev-parse HEAD
        f.enqueue_ok("cafe123\n"); // --short=7
    }

    #[test]
    fn self_deploy_happy_arms_detached_restart_and_appends_history() {
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff(&f, HEAD);
        f.enqueue_fail("cat: no such file or directory"); // no history yet
        f.enqueue_ok("Running in transient scope\n"); // systemd-run arm
        f.enqueue_ok(""); // history append
        let mut lines: Vec<String> = Vec::new();
        let o = self_deploy(&f, &spec(), &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(o.sha, HEAD);
        assert_eq!(o.short, "cafe123");
        assert_eq!(o.image, "daemon");
        assert!(!o.skipped && o.restart_armed);
        assert!(lines[0].starts_with(&format!("DEPLOYED cafe123 sha={HEAD} clone=/home/factory/factory restart armed via systemd-run factory-daemon.service in 2s")));
        let cmds = f.cmds();
        assert_eq!(cmds[0], "test -d /home/factory/factory/.git");
        assert_eq!(cmds[1], "git -C /home/factory/factory status --porcelain");
        assert_eq!(cmds[2], "git -C /home/factory/factory fetch origin");
        assert_eq!(cmds[3], "git -C /home/factory/factory symbolic-ref -q HEAD");
        assert_eq!(
            cmds[4],
            "git -C /home/factory/factory merge --ff-only origin/master"
        );
        assert_eq!(cmds[8], arm_command());
        assert_eq!(
            arm_command(),
            "systemd-run --user --on-active=2s systemctl --user restart factory-daemon.service"
        );
        let calls = f.calls();
        assert_eq!(calls[2].2, 120_000); // fetch 120 s
        assert_eq!(calls[8].2, 15_000); // arm 15 s
        let append = cmds.last().unwrap();
        assert!(append.ends_with(">> /home/factory/factory/.deploy-history"));
        let json = append
            .strip_prefix("printf '%s\\n' '")
            .unwrap()
            .split("' >> ")
            .next()
            .unwrap();
        let e: HistoryEntry = serde_json::from_str(json).unwrap();
        assert_eq!(e.sha, HEAD);
        assert_eq!(e.image, "daemon"); // the shared entry format's image slot
        assert_eq!(e.actor, "tester");
        assert_eq!(e.action, "deploy");
    }

    #[test]
    fn self_deploy_dirty_clone_exits_2_before_fetch() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(" M crates/factory-cli/src/main.rs\n"); // status not clean
        let mut sink = |_l: &str| {};
        let e = self_deploy(&f, &spec(), &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("uncommitted changes"));
        assert_eq!(f.cmds().len(), 2); // fail-closed BEFORE any fetch/merge
    }

    #[test]
    fn self_deploy_not_a_checkout_exits_2() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_fail(""); // test -d .git
        let mut sink = |_l: &str| {};
        let e = self_deploy(&f, &spec(), &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("is not a git checkout"));
        assert_eq!(f.cmds().len(), 1);
    }

    #[test]
    fn self_deploy_diverged_clone_exits_1_human_reconcile() {
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff_up_to_merge(&f);
        f.enqueue(crate::ssh::Run {
            code: Some(1),
            stdout: String::new(),
            stderr: "hint: Not possible to fast-forward, aborting.".into(),
        });
        let mut sink = |_l: &str| {};
        let e = self_deploy(&f, &spec(), &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 1); // divergence is a remote failure, not config
        match &e {
            DeployError::Remote { step, detail, .. } => {
                assert_eq!(step, "merge --ff-only origin/master");
                assert!(detail.contains("diverged from origin/master; reconcile by hand"));
            }
            other => panic!("expected Remote, got {other:?}"),
        }
        assert_eq!(f.cmds().len(), 5); // nothing after the failed merge
    }

    fn script_ff_up_to_merge(f: &FakeRunner) {
        f.enqueue_ok("");
        f.enqueue_ok("");
        f.enqueue_ok("");
        f.enqueue_ok("refs/heads/master");
    }

    #[test]
    fn self_deploy_detached_head_attaches_branch_first() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(""); // status clean
        f.enqueue_ok(""); // fetch
        f.enqueue_fail("fatal: ref HEAD is not a symbolic ref"); // detached
        f.enqueue_ok(""); // checkout master (attach)
        f.enqueue_ok(""); // merge --ff-only
        f.enqueue_ok(format!("{HEAD}\n"));
        f.enqueue_ok("cafe123\n");
        f.enqueue_fail(""); // cat history missing
        f.enqueue_ok(""); // arm
        f.enqueue_ok(""); // append
        let mut sink = |_l: &str| {};
        let o = self_deploy(&f, &spec(), &mut sink).unwrap();
        assert!(o.restart_armed);
        let cmds = f.cmds();
        assert_eq!(cmds[4], "git -C /home/factory/factory checkout master");
        assert_eq!(
            cmds[5],
            "git -C /home/factory/factory merge --ff-only origin/master"
        );
    }

    #[test]
    fn self_idempotent_skip_issues_no_restart_and_no_history_append() {
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff(&f, HEAD);
        let e = HistoryEntry {
            ts: "2026-12-01T09:00:00.000Z".into(),
            sha: HEAD.into(),
            short: "cafe123".into(),
            image: "daemon".into(),
            actor: "tester".into(),
            action: "deploy".into(),
        };
        f.enqueue_ok(format!("{}\n", serde_json::to_string(&e).unwrap())); // last = this sha
        f.enqueue_ok("active\n"); // is-active ⇒ the restart already happened
        let mut lines: Vec<String> = Vec::new();
        let o = self_deploy(&f, &spec(), &mut |l| lines.push(l.to_string())).unwrap();
        assert!(o.skipped && !o.restart_armed);
        assert_eq!(o.via, "restart skipped (unit active on this sha)");
        assert!(lines[0].contains(
            "restart skipped — unit already active on this sha since 2026-12-01T09:00:00.000Z"
        ));
        let cmds = f.cmds();
        assert_eq!(cmds.len(), 9); // ff path + cat + is-active, then STOP
        assert!(!cmds.iter().any(|c| c.contains("systemd-run")));
        assert!(!cmds
            .iter()
            .any(|c| c.contains(".deploy-history >") || c.contains("printf")));
    }

    #[test]
    fn self_unit_inactive_arms_anyway() {
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff(&f, HEAD);
        let e = HistoryEntry {
            ts: "t".into(),
            sha: HEAD.into(),
            short: "cafe123".into(),
            image: "daemon".into(),
            actor: "a".into(),
            action: "deploy".into(),
        };
        f.enqueue_ok(format!("{}\n", serde_json::to_string(&e).unwrap()));
        f.enqueue_fail("inactive\n"); // dead unit → bootstrap revives it
        f.enqueue_ok(""); // arm
        f.enqueue_ok(""); // append
        let mut sink = |_l: &str| {};
        let o = self_deploy(&f, &spec(), &mut sink).unwrap();
        assert!(!o.skipped && o.restart_armed);
    }

    #[test]
    fn self_force_env_bypasses_idempotent_skip() {
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff(&f, HEAD);
        let e = HistoryEntry {
            ts: "t".into(),
            sha: HEAD.into(),
            short: "cafe123".into(),
            image: "daemon".into(),
            actor: "a".into(),
            action: "deploy".into(),
        };
        f.enqueue_ok(format!("{}\n", serde_json::to_string(&e).unwrap()));
        // NO is-active / arm / append scripted yet below until force is set
        std::env::set_var("FACTORY_DEPLOY_FORCE", "1");
        assert!(deploy_force_flag());
        f.enqueue_ok(""); // arm (guard bypassed → no is-active probe)
        f.enqueue_ok(""); // append
        let mut sink = |_l: &str| {};
        let o = self_deploy(&f, &spec(), &mut sink).unwrap();
        std::env::remove_var("FACTORY_DEPLOY_FORCE");
        assert!(o.restart_armed && !o.skipped);
        let cmds = f.cmds();
        assert!(!cmds.iter().any(|c| c.contains("is-active"))); // bypassed probe
        assert!(cmds.last().unwrap().contains(".deploy-history")); // force still records truth
    }

    #[test]
    fn self_history_truncated_tail_is_tolerated_by_the_guard() {
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff(&f, HEAD);
        let e = HistoryEntry {
            ts: "2026-12-01T09:00:00.000Z".into(),
            sha: HEAD.into(),
            short: "cafe123".into(),
            image: "daemon".into(),
            actor: "tester".into(),
            action: "deploy".into(),
        };
        // killed mid-append: last line is truncated garbage
        f.enqueue_ok(format!(
            "{}\n{{\"ts\":\"2026",
            serde_json::to_string(&e).unwrap()
        ));
        f.enqueue_ok("active\n"); // guard still sees last VALID entry = this sha
        let mut lines: Vec<String> = Vec::new();
        let o = self_deploy(&f, &spec(), &mut |l| lines.push(l.to_string())).unwrap();
        assert!(o.skipped); // truncated line dropped, not crashed on
    }

    #[test]
    fn self_restart_arm_timeout_is_remote_failure_exit_1() {
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff(&f, HEAD);
        f.enqueue_fail(""); // cat history missing
        f.enqueue_timeout(); // systemd-run killed ⇒ code None
        let mut sink = |_l: &str| {};
        let e = self_deploy(&f, &spec(), &mut sink).unwrap_err();
        match &e {
            DeployError::Remote { step, code, .. } => {
                assert_eq!(step, "systemd-run restart arm");
                assert_eq!(*code, None); // timeout ⇒ code None ⇒ remote failure
            }
            other => panic!("expected Remote, got {other:?}"),
        }
        assert_eq!(e.exit_code(), 1);
        // nothing appended after the failed arm
        assert_eq!(f.cmds().len(), 9);
    }

    #[test]
    fn thread_seq_increments() {
        assert!(thread_seq() < thread_seq());
    }

    fn hist_entry(ts: &str, sha: &str, short: &str, action: &str) -> String {
        format!(
            "{{\"ts\":\"{ts}\",\"sha\":\"{sha}\",\"short\":\"{short}\",\"image\":\"daemon\",\"actor\":\"tester\",\"action\":\"{action}\"}}"
        )
    }

    const PREV: &str = "abcd1234abcd1234abcd1234abcd1234abcd1234";

    #[test]
    fn self_rollback_checks_out_target_arms_and_appends_rollback() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(""); // status --porcelain clean
        f.enqueue_ok(format!(
            "{}\n{}\n",
            hist_entry("2026-12-02T01:00:00.000Z", PREV, "abcd123", "deploy"),
            hist_entry("2026-12-03T01:00:00.000Z", HEAD, "cafe123", "deploy"),
        )); // history: target = PREV (second-to-last)
        f.enqueue_ok(""); // checkout --detach PREV
        f.enqueue_ok(format!("{PREV}\n")); // rev-parse HEAD == target
        f.enqueue_ok("Running in transient scope\n"); // systemd-run arm
        f.enqueue_ok(""); // history append
        let mut lines: Vec<String> = Vec::new();
        let o = self_rollback(&f, &spec(), &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(o.sha, PREV);
        assert_eq!(o.short, "abcd123");
        assert!(!o.skipped && o.restart_armed);
        assert!(lines[0].starts_with(&format!(
            "ROLLED-BACK abcd123 sha={PREV} clone=/home/factory/factory restart armed via systemd-run factory-daemon.service in 2s"
        )));
        let cmds = f.cmds();
        assert_eq!(cmds[2], "cat /home/factory/factory/.deploy-history");
        assert_eq!(
            cmds[3],
            format!("git -C /home/factory/factory checkout --detach '{PREV}'"),
            "rollback checks the target out DETACHED (self_deploy re-attaches)"
        );
        assert!(
            cmds.iter().all(|c| !c.contains("fetch")),
            "a rollback must not advance refs by a fetch: {cmds:?}"
        );
        let append = cmds.last().expect("append");
        assert!(append.contains(&format!("\"sha\":\"{PREV}\"")));
        assert!(append.contains("\"action\":\"rollback\""), "{append}");
        assert!(append.contains(">> /home/factory/factory/.deploy-history"));
    }

    #[test]
    fn self_rollback_without_two_states_is_preflight_exit_2() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(""); // clean
        f.enqueue_ok(hist_entry(
            "2026-12-03T01:00:00.000Z",
            HEAD,
            "cafe123",
            "deploy",
        )); // one entry ⇒ nothing to bounce to
        let mut sink = |_l: &str| {};
        let e = self_rollback(&f, &spec(), &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(format!("{e:?}").contains("nothing to roll back to"));
        // decided from the history alone: no checkout, no arm, no append
        assert_eq!(f.cmds().len(), 3);
    }

    #[test]
    fn self_rollback_active_guard_skips_second_arm() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(""); // clean
        f.enqueue_ok(format!(
            "{}\n{}\n",
            hist_entry("2026-12-02T01:00:00.000Z", PREV, "abcd123", "deploy"),
            hist_entry("2026-12-03T01:00:00.000Z", PREV, "abcd123", "rollback"),
        )); // target == last (same sha) and the last is the rollback
        f.enqueue_ok("active\n"); // is-active ⇒ guard fires
        let mut lines: Vec<String> = Vec::new();
        let o = self_rollback(&f, &spec(), &mut |l| lines.push(l.to_string())).unwrap();
        assert!(o.skipped && !o.restart_armed);
        assert!(lines[0].contains("restart skipped — rollback to this sha already recorded"));
        let cmds = f.cmds();
        assert!(
            cmds.iter()
                .all(|c| !c.contains("systemd-run") && !c.contains(">>")),
            "skip means no arm and no append: {cmds:?}"
        );
    }

    #[test]
    fn self_rollback_truncated_history_tail_still_targets_the_last_complete_pair() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(""); // clean
                          // a killed append left a torn last line: dropped, the pair below
                          // (deploy PREV, deploy HEAD) is the bounce source.
        f.enqueue_ok(format!(
            "{}\n{}\n{{\"ts\":\"2026-12-04T0",
            hist_entry("2026-12-02T01:00:00.000Z", PREV, "abcd123", "deploy"),
            hist_entry("2026-12-03T01:00:00.000Z", HEAD, "cafe123", "deploy"),
        ));
        f.enqueue_ok(""); // checkout --detach PREV
        f.enqueue_ok(format!("{PREV}\n")); // rev-parse HEAD
        f.enqueue_ok("Running in transient scope\n"); // arm
        f.enqueue_ok(""); // append
        let mut sink = |_l: &str| {};
        let o = self_rollback(&f, &spec(), &mut sink).unwrap();
        assert_eq!(o.sha, PREV);
        assert!(o.restart_armed);
    }

    /// Runner wrapper that STAMPS the wall clock around the `systemd-run`
    /// arm and delays it 40 ms — the in-process fake completes a command
    /// in microseconds, so without the delay "captured before the arm"
    /// and "captured after" land in the same millisecond and the ordering
    /// is unobservable.
    struct ArmStamped<'a> {
        inner: &'a FakeRunner,
        arm_before_ms: std::sync::Mutex<u64>,
    }
    fn now_ms() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis() as u64
    }
    impl Runner for ArmStamped<'_> {
        fn run(&self, cmd: &str, stdin: Option<&str>, timeout_ms: u64) -> Run {
            let arm = cmd.contains("systemd-run");
            if arm {
                *self.arm_before_ms.lock().unwrap() = now_ms();
            }
            let r = self.inner.run(cmd, stdin, timeout_ms);
            if arm {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            r
        }
    }
    fn entry_ts_from_append(cmd: &str) -> u64 {
        // `printf '%s\n' '<json>' >> dir/.deploy-history` — take the
        // brace-balanced span between the first `{` and the last `}`.
        let open = cmd.find('{').expect("append carries the entry json");
        let close = cmd.rfind('}').expect("entry json closes");
        let v: serde_json::Value =
            serde_json::from_str(&cmd[open..=close]).expect("entry json parses");
        chrono::DateTime::parse_from_rfc3339(v["ts"].as_str().expect("ts"))
            .expect("ts parses as RFC3339")
            .timestamp_millis() as u64
    }

    #[test]
    fn ledger_ts_is_captured_before_the_restart_arm() {
        // Round-2 minor R2-3: with `ts: now_ts()` AFTER the arm, the
        // ledger entry can postdate the actual restart (the unit enters
        // active ~arm+2 s, the append rides ssh/runner latency) and the
        // restart-landed gate FALSE-FAILs a deploy that landed. The floor
        // must predate the arm: entry ts ≤ arm start. Pre-fix the 40 ms
        // delay puts every captured ts at arm_before+40ms, failing here.
        let _env = env_guard();
        let f = FakeRunner::new();
        script_ff(&f, HEAD);
        // previous entry is a DIFFERENT sha ⇒ idempotence guard proceeds
        f.enqueue_ok(hist_entry(
            "2026-12-01T09:00:00.000Z",
            PREV,
            "abcd123",
            "deploy",
        ));
        f.enqueue_ok("Running in transient scope\n"); // arm
        f.enqueue_ok(""); // append
        let w = ArmStamped {
            inner: &f,
            arm_before_ms: std::sync::Mutex::new(0),
        };
        let mut sink = |_l: &str| {};
        self_deploy(&w, &spec(), &mut sink).expect("deploy");
        let arm_before = *w.arm_before_ms.lock().unwrap();
        assert_ne!(arm_before, 0, "the arm really ran through the stamp");
        let entry_ms = entry_ts_from_append(f.cmds().last().expect("append"));
        assert!(
            entry_ms <= arm_before + 1,
            "ledger ts {entry_ms} postdates the arm start {arm_before} — the entry would bound restart-landed above the real restart"
        );
    }

    #[test]
    fn rollback_ledger_ts_is_captured_before_the_restart_arm() {
        let _env = env_guard();
        let f = FakeRunner::new();
        f.enqueue_ok(""); // test -d .git
        f.enqueue_ok(""); // clean
        f.enqueue_ok(format!(
            "{}\n{}",
            hist_entry("2026-12-02T01:00:00.000Z", PREV, "abcd123", "deploy"),
            hist_entry("2026-12-03T01:00:00.000Z", HEAD, "cafe123", "deploy"),
        )); // bounce target = PREV
        f.enqueue_ok(""); // checkout --detach PREV
        f.enqueue_ok(format!("{PREV}\n")); // rev-parse HEAD
        f.enqueue_ok("Running in transient scope\n"); // arm
        f.enqueue_ok(""); // append
        let w = ArmStamped {
            inner: &f,
            arm_before_ms: std::sync::Mutex::new(0),
        };
        let mut sink = |_l: &str| {};
        self_rollback(&w, &spec(), &mut sink).expect("rollback");
        let arm_before = *w.arm_before_ms.lock().unwrap();
        assert_ne!(arm_before, 0, "the arm really ran through the stamp");
        let entry_ms = entry_ts_from_append(f.cmds().last().expect("append"));
        assert!(
            entry_ms <= arm_before + 1,
            "rollback ledger ts {entry_ms} postdates the arm start {arm_before}"
        );
    }
}
