//! factory-deploy — the M5 deploy driver (Rust port of the deleted Node
//! deploy daemon: scripts/deploy.js + scripts/deploy-factory.js at 4c75b7bc:).
//!
//! Two drivers behind one seam:
//! - [`driver`] — docker-ssh: build/deploy/rollback of a repo image on a
//!   remote host, every remote step one ssh string argument ([`ssh`]).
//! - [`selfdrv`] — self: fast-forward the factory's own runtime clone to
//!   origin/<base_branch> and arm a detached daemon restart in place.
//! - [`verify`] — the post-deploy gate (JSON verdict on stdout, human
//!   summary on stderr; [VERIFY:PASS]/[VERIFY:FAIL] grammar).
//!
//! Exit-code contract shared by every entry point: 0 ok; 1 a remote/local
//! command failed; 2 config or preflight (fail-closed, zero remote calls).

pub mod config;
pub mod driver;
pub mod selfdrv;
pub mod ssh;
pub mod verify;

pub use config::DeploySpec;
pub use driver::{build_ref, deploy_sha, rollback, DeployOutputs};
pub use selfdrv::{self_deploy, self_rollback, SelfOutputs};
pub use ssh::{ssh_argv, Run, Runner, SshRunner};
pub use verify::{verify_deploy, VerifyVerdict};
