# DiscordMod — Milestone-0 onboarding preflight

Source repo: `/home/factory/DiscordMod` (inspected read-only, 2026-11-30). Every claim is
sourced (`file:line` from that checkout, or a command/API output recorded below) or marked
`[INFERENCE]` / `needs-human-check`. The factory never modifies this checkout outside a
task worktree.

## 1. Repo facts

| Fact | Value | Source |
|---|---|---|
| Remote (fetch+push) | `git@github.com-discordmod:Ajohnson-1/DiscordMod.git` | `git remote -v` |
| SSH alias | `Host github.com-discordmod` → `github.com`, `IdentityFile ~/.ssh/factory_github_deploy_discordmod_ed25519`, `IdentitiesOnly yes` | `~/.ssh/config` |
| Deploy key | `~/.ssh/factory_github_deploy_discordmod_ed25519` (+ `.pub`), both present | `ls -la ~/.ssh/` (contents never printed) |
| GitHub repo | `Ajohnson-1/DiscordMod` (private — CI comment at `.github/workflows/ci.yml:51` notes images never render off a private repo) | MCP `list_branches` succeeded |
| Current checked-out branch | `docs/step-07-operational-plan` @ `f70813a` (exists on remote at the same sha) | `git branch --show-current`; MCP `list_branches` |
| Working tree | Clean: `git status --porcelain` → 0 lines | command output |
| Base branch | `master` (`origin/HEAD -> origin/master`) | `git branch -a` |
| `origin/master` | `6af9b26` ("floorplan: refresh the map to shipped reality + §10 rule + CI gate (#14)") | `git rev-parse origin/master`; matches MCP `list_branches` sha |
| Local `master` | `15975b6` — **stale**, behind `origin/master`; the factory MUST branch from `origin/master` after fetch, never from local `master` | `git rev-parse master` (`6af9b26` vs `15975b6`) |
| Linked worktrees | `/tmp/pr13-v2` (detached `7914464`), `/tmp/wt-policy-crud` (`[admin-policy-crud]`) — leftovers outside the checkout | `git worktree list` |
| Merge style on master | commit subjects end `(#12)`, `(#13)`, `(#14)` — squash-merged PRs `[INFERENCE: pattern match on git log]` | `git log --oneline -5` |
| Stale ref | `remotes/bot/master` exists but remote `bot` is no longer configured (`git remote` lists only `origin`) | command output |

## 2. Language and build tooling

**One language: Rust** (edition 2024); the Python sidecar was retired 2026-12-08. **No Node/JS frontend.**

- Workspace (`Cargo.toml:5-10`): members `./backend`, `./frontend`, `./shared`.
  - `backend` — axum 0.8 HTTP API + admin web UI (askama compile-time templates),
    sqlx/sqlite, twilight Discord gateway+http behind the `discord` feature
    (`backend/Cargo.toml` `[features]`: `default = ["sqlite", "discord"]`). Migrations in
    `backend/migrations/0001..0008`.
  - `frontend` — a **ratatui/crossterm terminal TUI** (`frontend/Cargo.toml` deps: ratatui
    0.30.2, crossterm 0.29.0), NOT a web bundle. `backend`/`tokio`/`axum` are dev-only,
    enforced by an invariant-34 `cargo tree -p frontend -e normal` gate
    (`frontend/Cargo.toml` `[dev-dependencies]` comments).
  - `shared` — wire types shared by both crates (`shared/Cargo.toml`).
- Root `src/main.rs` exists but is not a workspace member (`Cargo.toml` members exclude `.`).
- (Retired 2026-12-08) `providers/laya-sidecar/` — the Python FastAPI sidecar that backed
  moderation model calls is gone; the decision-model adapter now lives in Rust
  (`backend/src/providers/systemone.rs`, omlx `/v1/systemone`).
- `deploy/docker-compose.yml` — host deploy: builds `/home/factory/DiscordMod`, publishes
  `127.0.0.1:3400:3000`, `./data:/data` volume, `env_file: .env` (required: false).
- `Dockerfile` — two-stage `rust:1-slim-bookworm` → `debian:bookworm-slim`, builds
  `cargo build --release -p backend --features discord`, runs as uid 10001, `/dev/tcp`
  healthcheck (`Dockerfile:11-38`).
- `floorplan/` — `floorplan.html`, `architecture.json`, `README.md`: a repo map that CI
  validates against the code (see §3). `scripts/check_floorplan.py` is the checker;
  `scripts/floorplan_embed.py` also present. `AGENT.MD` is the repo's rulebook (§5/§9/§10
  are referenced by CI).

**Commands the factory runs inside the runner container.** CI runs bare cargo on
GitHub runners; locally/in a runner container the Makefile is canonical, and the factory
MUST replicate these exactly (`Makefile:1-23`):

```
# Makefile vars (note: SRC is a hardcoded host path — the checkout MUST be bind-mounted
# at /home/factory/DiscordMod inside the runner, or mount it at /src directly):
SRC := /home/factory/DiscordMod; VOL := discordmod-test-target;
RUST := rust:1-slim-bookworm; ENV := -e CARGO_TARGET_DIR=/target;
MOUNTS := -v $(SRC):/src -v $(VOL):/target -w /src

make test-discord  # Makefile:24 → docker run --rm $(MOUNTS) $(ENV) $(RUST) \
                   #     cargo test -p backend --features discord
make test-web      # Makefile:27 → docker run ... cargo test -p backend --lib web::tests
make smoke         # Makefile:17-21 → docker run ... --network host -e OPENJEV_BASE_URL=... \
                   #     cargo test -p backend --test systemone_smoke -- --nocapture
```

CI's full gate (what "green" means, `ci.yml` steps): `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace
--all-targets`, `python3 scripts/check_floorplan.py`.

## 3. CI (`.github/workflows/ci.yml`)

Triggers: `pull_request` (all) and `push` to `master` (`ci.yml:12-15`). Concurrency group
per ref, cancel-in-progress (`ci.yml:20-22`). Remote copy at `origin/master` matches the
working tree byte-for-byte (MCP `get_file_contents`, blob sha `4989474…`).

Three jobs; **the `name:` fields are the required-check names** GitHub reports:

| Job id | Check name (`name:`) | Does |
|---|---|---|
| `floorplan` | `floorplan matches the code (AGENT.MD §10)` | `python3 scripts/check_floorplan.py` — map in `floorplan/floorplan.html` must match routers/handlers/files/plan text |
| `pr-images` | `PR details embed images (AGENT.MD §9)` | PR-only: body must contain an inline `![...]()` image; a `raw.githubusercontent.com` image is a hard fail (private repo → proxy fetches without auth) |
| `gate` | `fmt + clippy + test` | `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace --all-targets` (rust-cache action, stable toolchain + rustfmt/clippy) |

The factory MUST produce PR bodies satisfying §9 (a committed PNG under
`pr-assets/<concern>/`, wrapped as data-URI SVG, hosted as a secret gist, embedded via the
gist raw URL) or the `pr-images` check goes red — this is a *content* gate the agent
controls, not just code.

## 4. Protected paths (repo-policy candidates)

- `.github/workflows/**` — the only server-side enforcement: all three gates above live
  here; an agent editing CI can silently ungate its own merge (`ci.yml:3` header comment:
  "a red run here means the PR does not merge").
- `Dockerfile` — the shipped-binary contract: `discord` feature baked in, non-root uid
  10001, `/data` volume, dependency-free healthcheck; an edit changes what deploys, not
  just what builds (`Dockerfile:11-38`).
- `Makefile` — the canonical in-container test loop quoted in §2; changing it changes the
  definition of "green" the factory asserts against (`Makefile:1-23`).
- `deploy/**` — host topology and secret-loading contract: loopback-only port publish and
  the `/opt/discordmod/.env` env_file contract (`deploy/docker-compose.yml:2-3,18-20`);
  a careless edit can expose the admin UI beyond loopback (`docker-compose.yml:12`).
- (Removed 2026-12-08) `providers/**` — the Python laya sidecar is retired; the
  decision-model adapter lives in `backend/src/providers/systemone.rs` (ordinary Rust,
  ordinary review flow; its contract smoke test is `backend/tests/systemone_smoke.rs`).
- (Additional, recommended) `AGENT.MD` + `scripts/check_floorplan.py` — the rulebook the
  CI gates quote, and the checker itself; editing either redefines §9/§10. `floorplan/**`
  is agent-editable by design (the floorplan job *expects* map updates with code changes),
  so it is NOT a protect candidate.

## 5. Secret surface (names only; no values anywhere in this doc)

- **No `.env` file exists in the checkout** (`find . -name "*.env*"` → empty). `.gitignore`
  does NOT list `.env` (only `*/target`, `/target`, `*/*/.venv/`, `pelicanOnABike.svg`) —
  if a task ever creates a repo-local `.env` it is committable-by-accident.
- **Where secrets live:** the deploy host's `/opt/discordmod/.env` —
  `deploy/docker-compose.yml:2-3` names `PROVIDER_OPENAI_API_KEY`, `PROVIDER_OPENJEV_API_KEY`
  as its contents; loaded via `env_file` (required: false, `docker-compose.yml:18-20`).
- **How loaded:** the backend reads everything from process env via `std::env::var`
  (`backend/src/config.rs:265-303`); a module-doc table documents each var
  (`backend/src/config.rs:24-33`). No dotenv, no secret files in-repo.
- **Secret-valued names** (never log/echo values): `DISCORD_BOT_TOKEN` (config.rs:124),
  `DISCORD_LOGIN_CLIENT_SECRET` (config.rs:199), `PROVIDER_OPENAI_API_KEY` (config.rs:371),
  `PROVIDER_OPENJEV_API_KEY` (config.rs:374), `PROVIDER_SUSHI_API_KEY` (config.rs:378),
  `ADMIN_SEED_TOKEN` (`backend/src/main.rs:229`).
- **Non-secret config names** (config.rs:124-204, 345-384): `DISCORD_ALLOWED_GUILDS`,
  `DISCORD_COMMAND_PREFIX`, `DISCORD_LOGIN_CLIENT_ID`, `DISCORD_LOGIN_REDIRECT_URI`,
  `DISCORD_LOGIN_BASE_URL`, `REPOSITORY`, `BIND_ADDR`, `DATABASE_PATH`,
  `RETENTION_RAW_DAYS`, `RETENTION_METADATA_DAYS`, `RETENTION_SWEEP_SECS`,
  `PROVIDER_TIMEOUT_MS`, `PROVIDER_MAX_RETRIES`, `PROVIDER_BACKOFF_MS`,
  `PROVIDER_OPENAI_BASE_URL`, `PROVIDER_OPENJEV_BASE_URL`, `PROVIDER_SUSHI_BASE_URL`,
  `LOG_LEVEL`, `ADMIN_COOKIE_SECURE`; seed labels `ADMIN_SEED_LABEL`,
  `ADMIN_SEED_ACCOUNT_ID` (`main.rs:228,230`).
- **Test/live-only names:** `OPENJEV_BASE_URL`/`OPENJEV_API_KEY` (`Makefile:18-20`,
  `backend/tests/systemone_smoke.rs`); live Discord smoke reads `DISCORD_BOT_TOKEN`,
  `DISCORD_TEST_GUILD_ID`, `DISCORD_TEST_CHANNEL_ID`, `DISCORD_TEST_MEMBER_ID` and
  self-skips without them (`backend/tests/discord_live_smoke.rs:89-92`).
- **CI secret:** built-in `secrets.GITHUB_TOKEN` for the pr-images gist/body check
  (`ci.yml` pr-images `env:`).
- `Dockerfile` sets non-secret runtime defaults `BIND_ADDR`, `DATABASE_PATH`,
  `REPOSITORY` (`Dockerfile:31-33`).

## 6. GitHub permissions (live API results, 2026-11-30)

- MCP API access **works** (authenticated as the factory's GitHub account).
- `list_branches` (Ajohnson-1/DiscordMod): 4 remote branches —
  `master` (`6af9b26`), `docs/step-07-operational-plan` (`f70813a`),
  `plan/admin-policy-crud` (`c017cfb`), `web/admin-auth` (`4dfe052`) — **all report
  `protected: false`**, including `master`.
- Therefore: **no branch-protection rule exists on master, and no required status checks
  are configured server-side.** CI's comment claims "a red run here means the PR does not
  merge" (`ci.yml:3`), but that is convention only — nothing on GitHub enforces it today.
  RESOLVED 2026-11-30 (owner): the account is GitHub Free, so branch protection AND
  rulesets are unavailable on this private repo (rulesets API answers 403 on Free private
  repos). Server-side gating would require a Pro upgrade; until then "a red run means the
  PR does not merge" is enforced only by factory discipline: never push `master` directly,
  merge only via PR after all three §3 checks are green on the head sha.
- `get_file_contents` confirmed remote `ci.yml` == local (blob sha `4989474a…`) — remote
  CI is not drifted from the checkout.
- `[needs-human-check]` deploy-key write access: `~/.ssh/factory_github_deploy_discordmod_ed25519`
  authenticates for fetch (branches fetched), but read-only vs read-write deploy-key scope
  cannot be determined statically; verify with the first push of a throwaway ref (or GitHub
  UI → deploy keys) at first task.
- `[INFERENCE]` repo is private (from `ci.yml:51` comment); gist-hosting for PR images
  (§9) implies the acting GitHub user needs gist scope — same key/token question.

## 7. Onboarding gaps — ask or preflight at first task

1. ~~Enable branch protection?~~ RESOLVED: impossible on Free for a private repo
   (protection and rulesets both paywalled, §6). Self-enforce instead: PR-only merges to
   `master`, and the factory verifies all three §3 check names report success on the head
   commit via the checks API before calling merge.
2. **Deploy-key write scope** — first push will reveal it (§6).
3. **Running deployment drift:** live containers exist (`docker ps`):
   `discordmod-backend-1` (`discordmod-backend:local`, healthy, published
   **0.0.0.0**:3400). The repo compose pins `127.0.0.1:3400`
   (`docker-compose.yml:12`) — so the deployed `/opt/discordmod/docker-compose.yml`
   differs from the repo copy; `[needs-human-check]` read the live compose file before
   touching deploy/**, and confirm whether 0.0.0.0 publish is intended. The retired
   laya container (`discordmod-laya-1`) was removed 2026-12-08 with the sidecar cutover.
4. ~~Ad-hoc runner containers leak~~ CLEANED 2026-12-10: the two stale
   `discordmod-rust-gate:latest` containers (`hopeful_bhaskara`, `gifted_joliot`;
   ports 18085/3807, up 10-11 days) were `docker rm -f`'d along with the
   `discordmod-test-target` volume (~6.8 GB). Root cause stands: someone's gate
   runs with `--rm`-less `docker run`; the factory MUST name its containers and
   clean up (`docker ps` output).
5. **Stale local state:** local `master` behind origin (§1); two leftover worktrees in
   `/tmp` (§1). Ask whether to prune them; always `git fetch` before branching.
6. **Discord OAuth portal state:** `DISCORD_LOGIN_REDIRECT_URI` "must match the Discord dev
   portal registration **exactly**" (`config.rs:31`); portal config is invisible statically
   — a task touching login needs the portal (or a human) to confirm.
7. **Live-credential tests:** the `DISCORD_TEST_*` guild/channel/member ids and a working
   OpenJev endpoint (`OPENJEV_BASE_URL` + `OPENJEV_API_KEY`) are host facts, not repo
   facts; preflight whether to run `make smoke`/`discord_live_smoke` against the live
   model server (the bearer key lives in `/opt/discordmod/.env` at deploy time only).
8. **Merge mechanics:** squash-vs-merge not provable (§1 INFERENCE); confirm with owner
   before first merge, and whether the factory merges at all or stops at green PR.

**Judge rides the same endpoint (M5):** the factory's operator-side dataset judge
(`scripts/judge_openjev.py`, run via `make judge`) posts task-record digests to the
live OpenJev decision model over omlx `/v1/systemone` (LAN host 192.168.0.126:8088 —
a host fact like the notes above, §5/§7 item 7), so the judge takes `--base-url`
instead of hardcoding topology, and its one-shot container runs with `--network=host`.
The scores it writes (`eval/judge-report-*.tsv`) are operator-side and informational
only: they never gate a factory run. The laya-era judge (`scripts/judge_laya.py`,
fallback risk×10 mapping) was retired 2026-12-08; typed score/choice questions
replaced it. Every report pins the instrument — `model`,
`instructions_sha` (sha256 of the rubric text + questions), and
`rubric_version` columns — so scores are never compared across silent
instrument changes; comparisons across different pins are invalid (gap G6).
