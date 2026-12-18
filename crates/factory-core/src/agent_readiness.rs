//! The agent-readiness score (gap P2.8): a deterministic 4-axis count
//! computed from facts the factory already has — the registry entry
//! (`checks`, `required_checks`), the runner image's reproducibility (a
//! Dockerfile under `images/`), and the onboarding doc's presence
//! (`docs/onboarding/<repo>.md`). Pure like the rest of this crate: the
//! IO-sourced facts arrive as [`ReadinessFacts`], gathered by the caller
//! (the CLI); the scorer never touches the filesystem.
//!
//! Named `agent_readiness`, not `readiness`: `factory_verify::readiness`
//! is the merge-readiness predicate the orchestrator gates on, and
//! `factory-cli` imports that name — the two must never collide.
//!
//! No serde here on purpose: the pinned baseline (`eval/readiness.json`)
//! is assembled CLI-side with `serde_json::Value`, so this crate gains
//! no wire-format dependency and `Cargo.lock` stays untouched.

use crate::repo::RepoConfig;

/// The four readiness axes, in declaration order (the order the CLI
/// table, the baseline JSON, and the lost/gained lists all print in).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadinessAxes {
    /// The registry declares local `checks` (the gates the task
    /// containers must pass pre-PR).
    pub checks: bool,
    /// The registry declares merge-gating `required_checks` (the GitHub
    /// check names a merge blocks on, 8A §3).
    pub required_checks: bool,
    /// The declared `runner_image` is reproducible from the repo itself:
    /// `images/<rest>/Dockerfile` exists (the fact is gathered
    /// caller-side; host image PRESENCE stays the eval env scan's
    /// separate `runner-image` probe — this axis is repo reproducibility).
    pub runner: bool,
    /// `docs/onboarding/<repo.name>.md` exists — the human preflight
    /// artifact the onboarding process produces.
    pub docs: bool,
}

impl ReadinessAxes {
    /// The operator-vocabulary names of the axes `self` carries but
    /// `other` does not — the "axes lost" list a DEGRADED line names
    /// (call it on the PINNED axes against the current ones) and the
    /// "axes gained" list an IMPROVED line names (the reverse). Stable
    /// order: the declaration order above.
    pub fn lost_vs(&self, other: &ReadinessAxes) -> Vec<&'static str> {
        [
            ("checks", self.checks, other.checks),
            (
                "required_checks",
                self.required_checks,
                other.required_checks,
            ),
            ("runner", self.runner, other.runner),
            ("docs", self.docs, other.docs),
        ]
        .iter()
        .filter(|(_, had, has)| *had && !*has)
        .map(|(name, _, _)| *name)
        .collect()
    }
}

/// The score: `points` is the count of true axes (0..=4) — the
/// denominator IS the axis count, so a future axis addition is a
/// deliberate re-pin (the baseline records axes + `pinned_at`, never a
/// silent rescale).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentReadiness {
    pub points: u8,
    pub axes: ReadinessAxes,
}

/// The IO-sourced facts of one repo at the fact root, gathered by the
/// caller (this crate stays IO-free per its lib.rs contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadinessFacts {
    /// `<root>/images/<rest>/Dockerfile` exists for the repo's declared
    /// runner image (unmapped image names map to no path: false).
    pub runner_dockerfile: bool,
    /// `<root>/docs/onboarding/<repo.name>.md` exists.
    pub onboarding_doc: bool,
}

/// The one scorer every surface calls (the single-scorer rule, same
/// culture as [`RepoConfig::drift_warns`]): `factory readiness` pins
/// with it, `factory readiness --check` gates with it, `factory status`
/// displays with it — and the eval env scan reaches it through the
/// factory binary, never a Python reimplementation.
pub fn score(cfg: &RepoConfig, facts: &ReadinessFacts) -> AgentReadiness {
    let axes = ReadinessAxes {
        checks: !cfg.checks.is_empty(),
        required_checks: !cfg.required_checks.is_empty(),
        runner: facts.runner_dockerfile,
        docs: facts.onboarding_doc,
    };
    let points = [axes.checks, axes.required_checks, axes.runner, axes.docs]
        .into_iter()
        .filter(|b| *b)
        .count() as u8;
    AgentReadiness { points, axes }
}

/// The repo-relative path of the Dockerfile that reproduces a runner
/// image: strip the tag (and any registry prefix — a `/` makes the name
/// unmapped) and a leading `factory-`, yield `images/<rest>/Dockerfile`.
/// `factory-runner-rust:local` -> `images/runner-rust/Dockerfile`;
/// `factory-runner-node:local` -> `images/runner-node/Dockerfile` (both
/// exist in this repo); names outside the `factory-` convention, or
/// empty after stripping, map to `None` — an unmapped image has no
/// Dockerfile to find, which is a false axis, never a panic.
pub fn runner_dockerfile_rel(runner_image: &str) -> Option<String> {
    let name = runner_image
        .split([':', '/'])
        .next()
        .filter(|s| !s.is_empty())?;
    let rest = name.strip_prefix("factory-")?;
    (!rest.is_empty()).then(|| format!("images/{rest}/Dockerfile"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registry entry with both check lists populated — the shape the
    /// live registry carries (config/repos.toml). Parsed through the
    /// strict `deny_unknown_fields` path so the fixture proves the wire
    /// shape, not just a hand-built struct.
    const FULL_REPO_TOML: &str = r#"
[[repos]]
name = "fullrepo"
github = { owner = "tester", repo = "FullRepo" }
checkout = "/src/FullRepo"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = ["fmt + clippy + test"]
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
"#;

    /// The same entry with both check lists EMPTY — the registry that
    /// declares nothing: its two registry-sourced axes must score false
    /// on their own, facts notwithstanding.
    const BARE_REPO_TOML: &str = r#"
[[repos]]
name = "barepo"
github = { owner = "tester", repo = "Barepo" }
checkout = "/src/Barepo"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = []
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = []
registries = []
egress_allow = []
secrets = []
"#;

    fn parsed(toml: &str, name: &str) -> RepoConfig {
        crate::repo::find(
            &crate::repo::parse_registry(toml).expect("registry parses"),
            name,
        )
        .expect("repo entry")
        .clone()
    }

    fn all_facts() -> ReadinessFacts {
        ReadinessFacts {
            runner_dockerfile: true,
            onboarding_doc: true,
        }
    }

    #[test]
    fn runner_dockerfile_rel_maps_the_factory_runner_names() {
        assert_eq!(
            runner_dockerfile_rel("factory-runner-rust:local").as_deref(),
            Some("images/runner-rust/Dockerfile")
        );
        assert_eq!(
            runner_dockerfile_rel("factory-runner-node:local").as_deref(),
            Some("images/runner-node/Dockerfile")
        );
        // Tagless still maps: the tag is never part of the path.
        assert_eq!(
            runner_dockerfile_rel("factory-runner-rust").as_deref(),
            Some("images/runner-rust/Dockerfile")
        );
    }

    #[test]
    fn runner_dockerfile_rel_refuses_unmapped_names() {
        // Outside the `factory-` convention: no Dockerfile is implied.
        assert_eq!(runner_dockerfile_rel("rust:1-slim-bookworm"), None);
        assert_eq!(runner_dockerfile_rel("node:22"), None);
        // A registry prefix makes the bare name unmapped (the path would
        // not live under this repo's images/).
        assert_eq!(
            runner_dockerfile_rel("ghcr.io/factory/factory-runner-rust:local"),
            None
        );
        // Degenerate names: empty, or empty after the prefix strip.
        assert_eq!(runner_dockerfile_rel(""), None);
        assert_eq!(runner_dockerfile_rel("factory-"), None);
    }

    #[test]
    fn score_is_four_of_four_when_every_axis_holds() {
        let cfg = parsed(FULL_REPO_TOML, "fullrepo");
        let s = score(&cfg, &all_facts());
        assert_eq!(s.points, 4);
        assert_eq!(
            s.axes,
            ReadinessAxes {
                checks: true,
                required_checks: true,
                runner: true,
                docs: true,
            }
        );
    }

    #[test]
    fn each_axis_flips_the_points_independently() {
        // Drop each axis in turn: 4 -> 3, exactly that axis false. The
        // two registry-sourced axes are flipped through the parsed
        // entry's own fields, so the strict-parse path is exercised.
        let base = ReadinessAxes {
            checks: true,
            required_checks: true,
            runner: true,
            docs: true,
        };
        // (clear registry `checks`, clear registry `required_checks`,
        //  facts, expected axes)
        let cases = [
            (
                true,
                false,
                all_facts(),
                ReadinessAxes {
                    checks: false,
                    ..base
                },
            ),
            (
                false,
                true,
                all_facts(),
                ReadinessAxes {
                    required_checks: false,
                    ..base
                },
            ),
            (
                false,
                false,
                ReadinessFacts {
                    runner_dockerfile: false,
                    onboarding_doc: true,
                },
                ReadinessAxes {
                    runner: false,
                    ..base
                },
            ),
            (
                false,
                false,
                ReadinessFacts {
                    runner_dockerfile: true,
                    onboarding_doc: false,
                },
                ReadinessAxes {
                    docs: false,
                    ..base
                },
            ),
        ];
        for (i, (clear_checks, clear_required, facts, expect_axes)) in cases.into_iter().enumerate()
        {
            let mut cfg = parsed(FULL_REPO_TOML, "fullrepo");
            if clear_checks {
                cfg.checks.clear();
            }
            if clear_required {
                cfg.required_checks.clear();
            }
            let s = score(&cfg, &facts);
            assert_eq!(s.points, 3, "case {i} drops exactly one axis");
            assert_eq!(s.axes, expect_axes, "case {i} axis shape");
        }
    }

    #[test]
    fn empty_registry_check_lists_score_their_axes_false() {
        // The strict parse succeeds; the axes still read false because
        // the lists are empty — absence of declared gates is not a pass.
        let cfg = parsed(BARE_REPO_TOML, "barepo");
        let s = score(&cfg, &all_facts());
        assert!(!s.axes.checks, "empty `checks` scores the axis false");
        assert!(
            !s.axes.required_checks,
            "empty `required_checks` scores the axis false"
        );
        assert_eq!(s.points, 2, "only the two fact axes hold");
    }

    #[test]
    fn points_are_the_axis_sum() {
        let cfg = parsed(FULL_REPO_TOML, "fullrepo");
        for checks in [true, false] {
            for required in [true, false] {
                for runner in [true, false] {
                    for docs in [true, false] {
                        let mut c = cfg.clone();
                        c.checks = if checks { vec!["gate".into()] } else { vec![] };
                        c.required_checks = if required {
                            vec!["gate".into()]
                        } else {
                            vec![]
                        };
                        let s = score(
                            &c,
                            &ReadinessFacts {
                                runner_dockerfile: runner,
                                onboarding_doc: docs,
                            },
                        );
                        let sum = [
                            s.axes.checks,
                            s.axes.required_checks,
                            s.axes.runner,
                            s.axes.docs,
                        ]
                        .into_iter()
                        .filter(|b| *b)
                        .count();
                        assert_eq!(
                            s.points as usize, sum,
                            "points = axis sum at {checks},{required},{runner},{docs}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn lost_vs_names_the_axes_in_declaration_order() {
        let pinned = ReadinessAxes {
            checks: true,
            required_checks: true,
            runner: true,
            docs: true,
        };
        let current = ReadinessAxes {
            checks: false,
            required_checks: true,
            runner: false,
            docs: true,
        };
        // pinned carries checks+runner that current dropped -> "lost".
        assert_eq!(pinned.lost_vs(&current), vec!["checks", "runner"]);
        // The reverse direction names what current GAINED over pinned:
        // axes current has that pinned lacks. Here current has none
        // (pinned is all-true), so the gained list is empty.
        assert!(current.lost_vs(&pinned).is_empty());
        // A real gain: current holds runner that a runner-less pinned lacked.
        let pinned_no_runner = ReadinessAxes {
            checks: true,
            required_checks: true,
            runner: false,
            docs: true,
        };
        let current_with_runner = ReadinessAxes {
            checks: true,
            required_checks: true,
            runner: true,
            docs: true,
        };
        assert_eq!(
            current_with_runner.lost_vs(&pinned_no_runner),
            vec!["runner"]
        );
        // Nothing lost, nothing gained.
        assert!(pinned.lost_vs(&pinned).is_empty());
    }
}
