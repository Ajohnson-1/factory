# M6 close-out plan (2026-12-05)

Where the roadmap stands: M0–M5 exit met (RewritePlan §6 status lines,
2026-11-30 → 2026-12-03). The M6 ops-maturity plan
(`plans/m6-plan-2026-12-03.md`) has all its code shipped — PRs #14 (restart
sentinel), #15 (suite flake fix), #16 (`merged 7d` instrument), #17 (known-off
deploy note), #18 (drift warn gate), #19 (worker env-guard) — through three
closed review rounds. What remains is closeout, then the last unbuilt
milestone.

## C1 — Fold-forward the daemon (owner-approved open ops item)

The live container (`factory-factory-1`, started 2026-12-04T05:14Z) predates
PR #14 (merged 2026-12-04T22:13Z): the restart sentinel, its round-3 latch
fix, and #19 are NOT running. This is the recorded open item in the m6-plan
decisions log.

- Gate: no live lease and no `factory-task*` container at fold time (the
  lease-idle discipline the sentinel itself uses; the running daemon is
  pre-sentinel, so the gate is manual until the new image lands).
- Act: `make daemon` (release-bin in-container → `docker build factory:local`
  → `docker compose up -d factory` recreates on the changed image).
- Verify: container image ID == `docker images factory:local` ID; boot voice
  renders; `factory status` prints the `merged 7d:` line (the #16 instrument
  proves the new binary is live); a factory-repo merge afterwards writes the
  sentinel (first live exercise of #14, recorded in this file).

## C2 — M6 exit measurement (instrument shipped, readings pending)

- `merged 7d: <n>` per repo is the criterion source (PR #16); "≥3 factory PRs
  per week" needs a week of readings before it can be declared. Record the
  first reading here and at each fold-forward.
- Drift: 4/10 (40%) in discordmod, above the 30% target. The P2 warning at
  `drift_warn_threshold` 0.4 feeds the human lever (tighten scope at approve);
  the target is human response quality downstream, per round-1 finding 7.
- Outcome regressions: 3/5 merged tasks carry labels, triaged benign
  file-overlap in the m6-plan decisions log (2026-12-03 entry); no actuator
  reopens a Merged row.

## C3 — Obsidian/Livesync vault: the last unbuilt milestone

RewritePlan §6 M6 exit criterion. No plan exists yet (m5-plan deferred it:
"M6's own plan"); no CouchDB container on the host. Shape from RewritePlan:

- Self-hosted obsidian-livesync: CouchDB container on this docker host, port
  5984 bound to the LAN.
- Vault content: the factory itself, every repo the factory runs (review-guide
  as editable notes), the general team knowledge base.
- Clients connect over the local network; credentials per user, no anonymous
  writes.
- Exit: a note created on one device appears on another within the sync
  window, with no conflict records in the `_localdocs` db.

Next step: write the milestone plan (this file's successor,
`plans/m6-obsidian-plan-*.md`), then execute.

## C4 — Waiting on external state (no action until it changes)

- Re-run `factory deploy discordmod verify` when the Mac embeddings gateway
  (192.168.0.159:8123) answers again — currently `EHOSTUNREACH` (whole host
  down, recorded in `docs/deploy-host.md` §5, PR #17); the verify FAIL is
  honest and no evidence about the code under review. Return procedure is
  recorded there (`local-embeddings.js status` + `once` probe for 200/dim
  1024, then re-run verify).
- P5 quarterly variety count: operator ritual in `docs/ops-quarterly.md` §2,
  quarter end, no code.

## Close-out log

- 2026-12-05: plan written. C1 gate checked before acting: no `factory-task*`
  containers running; task 11 (`Planning`) holds no lease.
- 2026-12-05 (C1 done): `make daemon` fold-forward executed at lease-idle
  (0 task containers, no live leases). Container recreated on image
  `sha256:51bfce50…` == `factory:local` tag — drift closed; boot voice clean
  (`daemon … 2 repo(s), poll 15 s, lease ttl 60 s`, `boot revoke: 0 stale
  task token(s)`); `factory status` prints the #16 `merged 7d:` line, proving
  the post-#14/#19 binary is live. First live exercise of the #14 sentinel:
  pending the next factory-repo merge.
- 2026-12-05 (C2 first reading): `merged 7d: 5 (discordmod 4, factory 1)` —
  above the M6 ≥3/7-days target; window start 2026-11-28. Drift 4/10
  discordmod stands above the 30% target (human lever per P2).
- 2026-12-05 (C3 in progress): milestone plan written at
  `plans/m6-obsidian-plan-2026-12-05.md`; its P1 (sync server) executed and
  verified the same day — `vault-couchdb` (couchdb:3) up on
  192.168.0.157:5984, `obsidiannotes` db provisioned via the pinned
  obsidian-livesync tooling in a deno:2.9.8 container, anon 401 / auth 200,
  restart-safe. P2/P3 need the owner (first device, E2EE + per-user account
  decisions, second-device exit drill).
- 2026-12-05 (C3 decisions + accounts): owner chose E2EE ON at rest
  (passphrase owner-side at first device, before first sync) and two
  accounts — owner = admin (`vault-admin`), factory = its own non-admin
  `factory` (created + verified: db read 200, admin op refused, anon 401;
  password in the stack `.env`). Nothing else open server-side; remaining
  C3 work is owner device work (P2 first device + vault content, P3
  second-device exit drill).
- 2026-12-06 (C3 factory-side vault seeded): the factory's vault content
  (37 files: factory docs/specs/plans, review-guide, knowledge seeds, repo
  facts) is now in the owner's CouchDB under the non-admin `factory` account,
  E2EE v2 at rest. Seeded with the official headless CLI
  (`livesync-cli:local`) via setup-URI + `mirror` + `sync` (NOT `rebuild`: it
  destroys the remote db first, which needs server admin — impossible for the
  factory account by design). Verified: 1457 remote docs, chunk bodies
  ciphertext-only, `cat` round-trip byte-identical, anon 401. Owner connect
  facts: server `http://192.168.0.157:5984`, db `obsidiannotes`, E2EE v2,
  passphrase at `/home/factory/vault-stack/e2ee-passphrase.txt`. Remaining C3
  work is owner device work: P2 first-device connect, P3 second-device exit
  drill. Details in `plans/m6-obsidian-plan-2026-12-05.md` decision log.

- 2026-12-06 (C3 TLS edge staged): HTTPS for the phone is built and verified
  at the proxy tier — Caddy 2 on LAN :443, SNI `couchdb.stirmmy.com`, proxy →
  401 unauthenticated, CORS preflight through the proxy → 204 with single
  allow-origin. Let's Encrypt via manual DNS-01 (owner-added TXT in Pangolin;
  internal-only stack: outbound-only issuance, no inbound exposure, no third
  party in the data path). First attempt reached LE; order pending until
  2026-12-13T04:24:21Z; TXT value handed to the owner. `cert.sh` now
  implements the two-phase manual flow (`issue` → owner adds TXT →
  `complete`), mechanics verified against acme.sh source. Remaining: owner
  adds TXT → completion run → verify real cert → Setup URI + device connect
  drill. Details in `plans/m6-obsidian-plan-2026-12-05.md` decision log.

- 2026-12-07 (phone credential ready; LAN DNS resolved): first-device Setup
  URI for the owner's iPhone generated + round-trip verified — files under
  `/home/factory/vault-stack/phone-setup/` (600 factory:docker), handover at
  cert completion; connect = plugin "Use a Setup URI" flow, never manual
  onboarding. Technitium split-horizon live on both LAN resolvers (`.150` /
  `.151`): `couchdb.stirmmy.com` → `192.168.0.157`; public A record
  superseded — do NOT publish one. Chain verified over normal DNS (anon 401
  through Caddy). Remaining: Pangolin TXT → `cert.sh complete` → real-cert
  verification (no `-k`) → device connect drill.
- 2026-12-10 (edge cutover supersedes the LE path; phone handover): the
  central caddy-edge (LXC 109, 192.168.0.240) now serves
  https://couchdb.stirmmy.com on internal-CA certs (auto-rotating 90-day
  leaves, timer-driven) — the cert.sh / manual-DNS-01 LE renewal path
  (2026-12-06 entry) is dead; vault-caddy retired, its material archived
  under vault-stack/archive-2026-12-08/. Technitium: the wildcard local
  zone stirmmy.com -> .240 supersedes the per-name couchdb zone (which is
  gone — verified NXDOMAIN pre-flip). The phone Setup URI (embedded URL
  https://couchdb.stirmmy.com, device owner-iphone) is unchanged and valid;
  delivery to owner in progress (secrets stay out of chat, per the
  2026-12-06 entry). Pre-cutover matrix 37/37 — see
  plans/caddy-edge-plan-2026-12-08.md.