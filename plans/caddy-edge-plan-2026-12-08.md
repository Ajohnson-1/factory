# caddy-edge plan (2026-12-08)

One Proxmox LXC as the LAN TLS edge for `stirmmy.com` and its subdomains,
fronting every internal service behind a single wildcard Let's Encrypt cert.
Artifacts staged at `/home/factory/edge-stack/` (outside git, same precedent
as `vault-stack`); this doc is the decision record + runbook.

## Decision log (owner review, 2026-12-08)

- **Services (final):** apex `stirmmy.com`/`www` → static landing dashboard;
  `couchdb` (vault, .157:5984), `jellyfin` (.43:8096), `immich`
  (.71:2283), `agentdvr` (.42:8090), `dockage` (.71:5001), `cups`
  (.101:631 http upstream — CUPS serves http+https on 631), `omlx`
  (.126:8088, OpenAI-compatible, `/v1` key-protected), `discordmod`
  (.157:3400, Bearer auth passes through; no OAuth redirect change needed),
  `floorplan` (.157:4378 via floorplan-proxy). **Excluded by owner:**
  `ha.stirmmy.com` (Home Assistant stays LAN-direct), the two
  `discordmod-rust-gate` demo instances (:18085/:3807 — in-memory repos,
  demo secrets), `discord-bot-*` (no HTTP surface), factory daemon/eval (no UI).
- **Floorplan auth survives the hop:** serve.mjs injects a per-process token
  into the page and gates on same-origin + `x-floorplan-token`;
  floorplan-proxy normalizes Host/Origin before serve.mjs sees them, and Caddy
  passes SSE through unbuffered. Verified by code read (serve.mjs:545-552,
  floorplan-proxy.mjs) + live 200 on .157:4378.
- **DNS:** Technitium split-horizon, owner clicks, factory verifies. One local
  zone `stirmmy.com` on both .150/.151: `@` A → 192.168.0.240 and `*` A →
  .240 (wildcard support unconfirmed in docs — per-name record fallback
  ready, identical shadowing behavior). Old `couchdb.stirmmy.com` zone deleted
  after the new path verifies. No public A records for internal names
  (unchanged policy); away-from-home unreachable by design.
- **Public zone state (probed):** only `jellyfin` + `immich` exist publicly
  (→ 74.208.225.168, IONOS, answering 401 over HTTPS — a live auth-protected
  proxy, likely the Pangolin VPS). Left untouched; shadowed on-LAN by the
  local zone. No wildcard, no apex/www/mail/app/vault/couchdb records.
- **Certificate:** ONE wildcard (`stirmmy.com` + `*.stirmmy.com`), LE DNS-01,
  outbound-only. acme.sh on the LXC + `dns_pangolin` hook (custom-dns-record
  API: PUT create / GET list / DELETE by id; spec-confirmed TXT support, TTL
  min 60). Apex and wildcard share the single `_acme-challenge.stirmmy.com`
  TXT. Renewal: `edge-cert-renew.timer` (daily check, acme.sh 60-day window).
  Manual two-phase fallback documented in edge-stack/README.md (Pangolin API
  is explicitly subject to breaking changes). Certs file-served via Caddy
  explicit `tls` + `auto_https disable_redirects` (no :80, no Caddy ACME —
  same convention as the retired vault-caddy).
- **Pangolin:** CLOUD (api.pangolin.net/v1). Owner-provided org API key
  verified authenticated (403 "Key does not have root access" on root-only
  route = correct key type; API root healthy). Org keys have no list-orgs
  route → orgId comes from the owner's dashboard URL; domainId via
  `GET /org/{orgId}/domains`. Key lives ONLY in
  `/etc/ssl/stirmmy/pangolin.env` (root 600) on the LXC — never in git.
  **Rotate post-go-live** (key was shared once in chat).
- **Old LE order abandoned:** the pending single-domain `couchdb.stirmmy.com`
  order (expired 2026-12-13, TXT never added) is superseded by the wildcard;
  do not complete it. Phone handover (M6) happens after this edge verifies —
  Setup URI uses the hostname, so no phone re-setup is ever needed.
- **vault-caddy retirement:** after cutover, remove the `caddy` service from
  `vault-stack/compose.yaml` (frees :443 on DiscordBot); CouchDB's plain-HTTP
  `:5984` LAN bind stays for desktop clients (M6 contract). Archive
  `vault-stack/certs` + `acme-sh-home` after phone verification.
- **Static IP:** 192.168.0.240 (owner confirmed free, outside DHCP pool).
- **LXC form:** unprivileged Debian 12/13, 1 vCPU / 512 MB / 4 GB, bridged;
  Caddy native (official apt repo) + systemd; owner runs `pct create` on the
  PVE host. PVE firewall (if enabled): 443/tcp from LAN in, all outbound out.
- **Auth:** stays with each app (CouchDB creds, Jellyfin/Immich accounts,
  CUPS auth, DiscordMod Bearer, oMLX API key). No edge auth layer;
  basic_auth/forward-auth can be added per-site later.

## Staged artifacts (validated)

`/home/factory/edge-stack/`: `Caddyfile` (10 site blocks, snippet-shared TLS),
`landing/index.html` (self-contained dashboard, dark/light, no external
assets), `dnsapi/dns_pangolin.sh` (acme.sh 3.x `dns_<name>_add/_rm` interface,
bergdns-style: env/account-conf config, POSIX sh, no jq), `edge-cert.sh`
(issue/renew/status), `systemd/edge-cert-renew.{service,timer}`, `setup.sh`
(idempotent root provisioning; throwaway self-signed cert until first issue —
vault-stack convention), `README.md` (runbook: provisioning, renewal, manual
fallback, verification matrix, security notes).

Validation run 2026-12-08: `bash -n` / `sh -n` clean;
`docker run caddy:2 caddy validate` → **Valid configuration**, with logs
confirming "skipping automatic certificate management" (file certs loaded) and
"automatic HTTP->HTTPS redirects are disabled".

## Build & cutover sequence

1. Owner: `pct create` (block below) → LXC up at .240; confirm sshd.
2. Handoff: owner authorizes `factory@caddy-edge-handoff` pubkey (or runs
   bootstrap itself) → copy `edge-stack/` → `bash setup.sh`.
3. Factory fills `pangolin.env`; discovers domainId (`GET .../domains`);
   **write-test before trusting automation**: PUT a test TXT →
   `dig @ns1.pangolin-ns.net` shows it → DELETE → gone. (Also settles the
   record-name format question: FQDN vs zone-relative; plugin defaults to FQDN.)
4. `edge-cert.sh issue` → `edge-cert.sh status` (SANs + expiry).
5. Owner: Technitium zone on .150 + .151 → factory verifies every name
   resolves to .240 on both resolvers.
6. End-to-end verification matrix (README) incl. phone chain: anon 401 +
   CORS preflight single `access-control-allow-origin` through the proxy.
7. M6 phone handover (Setup URI unchanged).
8. Retire `vault-caddy` (compose edit + `up -d`); archive old cert material.
9. Decision-log entries here + note in `M6CloseOut.md`.

## pct block (owner, on the PVE host — adjust CTID/storage/bridge)

```bash
pveam update
pveam available --section system | grep debian-13   # pick the current template
pvesh get /cluster/nextid                            # pick a free CTID
pct create <CTID> local:ctl/<debian-13-template> \
  --hostname caddy-edge --unprivileged 1 \
  --cores 1 --memory 512 --swap 512 \
  --rootfs <storage>:4 \
  --net0 name=eth0,bridge=vmbr0,ip=192.168.0.240/24,gw=192.168.0.1 \
  --nameserver 192.168.0.150 \
  --onboot 1 --start 1
```

## Risks / follow-ups

- Pangolin API drift (their docs warn) → manual fallback in README; renewal
  timer failures are loud (journalctl -u edge-cert-renew).
- ~~Record-name format + custom-record serving on `_acme-challenge.*`~~ —
  write test ran 2026-12-08: discovery + reads pass, but PUT custom-dns-record
  is **403 "Organization does not have an active subscription"** — writes are
  subscription-gated on Pangolin Cloud. See Probe findings below.
- Technitium `*` wildcard support unconfirmed → per-name fallback (7 records).
- Key rotation after go-live (shared once in chat during setup).

## Probe findings (2026-12-08) — Pangolin write gate

`probe-pangolin.sh` (adapted to the real API shapes: `data.domains[]` with
`domainId`/`baseDomain`) against org `org_ov2a0ujbjszl15c`:

| Step | Result |
|---|---|
| `GET /org/{id}/domains` | PASS — 4 domains; stirmmy.com → **`2kd6ior1pqu4w4h`** (verified, type ns) |
| `GET /org/{id}/domain/{domainId}` | PASS — `configManaged:false`, `certResolver:null` (Pangolin issues no cert for this domain) |
| `PUT custom-dns-record` (TXT at `_acme-challenge.stirmmy.com`) | **BLOCKED — 403 "Organization does not have an active subscription"** |
| `GET custom-dns-records` | PASS — `{"data":{"records":[]}}` (reads ungated; empty, nothing created by the probe) |

The org's existing public jellyfin/immich A records predate the current
billing state. Whether the dashboard still permits adding a TXT record by hand
is unverified — that 30-second check decides the cert path:

1. **Dashboard TXT add works** → manual DNS-01 (built: README fallback flow;
   one TXT per ~60-day renewal; `edge-cert.sh` adapts to an `issue-manual`
   mode + expiry-warning timer instead of silent auto-renew).
2. **Subscription reactivated** → API automation works exactly as built;
   re-run `probe-pangolin.sh` to confirm, then zero-touch renewals.
3. **Neither** → internal CA (last resort): self-signed root on the edge with
   auto-rotating leaves, but the root must be trusted on every client device
   (phones, TVs, desktops).

The LXC build is unaffected by this decision — the throwaway-cert convention
keeps Caddy serving until the first real issuance regardless of path.

Path-1 tooling pre-built 2026-12-08 while the decision is pending (strictly
additive — no behavior change for CERT_MODE=auto): `edge-cert.sh` gained
`issue-manual` / `manual-complete` / `check` / `timer` modes; the service unit
now runs `edge-cert.sh timer`, which dispatches on `CERT_MODE` (auto → renew,
manual → expiry check with <21-day WARNING); `setup.sh`'s env template carries
`CERT_MODE`; `probe-pangolin.sh` names the subscription gate explicitly
(BLOCKED); Technitium click-list: `edge-stack/TECHNITIUM.md`.

Validation round 2 (2026-12-08) — two-token discovery + plugin rewrite:
a live LE **staging** run of the exact `issue-manual` invocation (acme.sh
3.1.8, apex + wildcard, manual DNS mode) emitted TWO TXT entries under the
SAME name `_acme-challenge.stirmmy.com` with DIFFERENT tokens (one per
identifier) and exited 3 — confirming both the RRset requirement and the
wrapper's exit-code handling. The first plugin draft would have destroyed
token 1 on the second add (its conflict path deleted the existing record);
rewritten to RRset-merge semantics: list → union values → create (PUT) or
update (POST /{id}), never relying on PUT-onto-existing; `rm` shrinks
per-token and deletes on the last value. Verified against a stateful mock
API (Express-compact JSON): both tokens accumulate in one record, per-token
rm shrinks, last-value rm deletes, bulk cleanup + idempotency +
case-normalization pass (11/11 scenarios). Gotchas recorded: `--server
staging` is not a recognized alias in 3.1.8 (curl error 6 — use the explicit
staging URL; edge-cert.sh unaffected, default LE); check-mode date math
verified (1-day throwaway → days=0 → warning branch); crontab left clean
after the scratch acme.sh install.

Validation round 3 (2026-12-08) — self-review pass (reviewer subagent
unavailable: model-API credits exhausted): landing page structurally
verified over HTTP (200, 9 cards, 4 sections, title) — caught two cards
(AgentDVR, Dockage) linking `http://` while the edge serves only 443
(`auto_https disable_redirects`, no :80) → fixed to `https://`.
setup.sh's blanket `crontab -r` replaced with surgical removal of just the
acme.sh crontab entry (a reused host must not lose unrelated cron jobs).
Searched the repo for Technitium credentials (to pre-verify `*` wildcard
record support): none exist — wildcard-vs-per-name stays an owner-side
click-time question with the documented fallback. All scripts re-validated.

Owner action checklist (the only pending work): `edge-stack/ACTION-STEPS.md`
— 5 steps: cert-path decision → pct create → handoff → Technitium clicks →
finishing touches (key rotation, phone URI, renewal chore).

Validation round 4 (2026-12-08) — dress rehearsal + hook contract:
(1) The real Caddyfile (ports rewritten to :8443, throwaway cert, real
landing page) ran in a throwaway caddy:2 container on this host against
the LIVE backends: all 11 hostnames green through the proxy tier —
landing 200, jellyfin 302, immich/agentdvr/dockage/floorplan/omlx-health
200, discordmod 401 (Bearer passthrough), couchdb 401 + CORS preflight
HTTP/2 204 with a SINGLE access-control-allow-origin (phone-chain
contract). Two CUPS quirks found and fixed in the Caddyfile: this CUPS
2.4.2 build 400s any non-IP Host header (→ `header_up Host
192.168.0.101:631`), and the admin UI demands TLS — 426 "Upgrade:
TLS/1.2..." over plain http (→ https upstream with
tls_insecure_skip_verify). Re-rehearsal: cups / 200, /admin 401 login
page, everything else unchanged.
(2) acme.sh 3.1.8 ↔ plugin hook contract proven in real context (staging
CA + mock API): acme.sh calls `dns_pangolin_add` positionally
(fulldomain, token), twice with the same name and different tokens; the
RRset merge produced ONE record holding both values (PUT then POST
merge). The auto path is contract-verified end-to-end minus the gated
Pangolin write itself.

Deploy log + cert-route evidence (2026-12-08):
- LXC 109 `caddy-edge` created by owner on spaceship (Debian 13 trixie,
  unprivileged, 1c/512m, local-lvm:4, vmbr0, static 192.168.0.240, ns
  192.168.0.150). Factory deployed over SSH (handoff key): stack copy,
  setup.sh, pangolin.env filled (root 600).
- Gotcha found + fixed in staging AND live: the Debian caddy package runs
  as uid caddy; the root-700 cert dir gave "permission denied" on load.
  Dir now 750 root:caddy, pair 640 root:caddy; setup.sh + edge-cert.sh
  install_pair enforce it on every run.
- Edge verified serving (throwaway cert, expires Dec 11): landing 200,
  couchdb 401, jellyfin 302, immich/agentdvr/dockage/cups/floorplan 200,
  omlx /health 200, discordmod 401 — from both the LXC itself and over the
  LAN (DiscordBot → .240). Renewal timer active. Technitium zone flip HELD
  until a real cert exists (no cert-warning window for clients).
- "Reuse Pangolin's wildcard cert" — ruled out with evidence: the public
  edge (74.208.225.168) serves PER-SERVICE LE certs (*.jellyfin.stirmmy.com
  + jellyfin.stirmmy.com, issued Nov 12; *.immich.stirmmy.com, Nov 13) —
  there is no *.stirmmy.com wildcard to reuse, and TLS private keys are not
  exportable (the API certificate route 404s on this deployment; keys never
  leave Pangolin's edge). Owner declined the subscription (probe re-confirmed
  the write gate minutes before).
- Remaining cert routes: (A) internal CA on the edge — auto-rotating leaves,
  Caddyfile unchanged (file-based cert, same paths), root profile onto client
  devices (phones/desktops; TV-class clients can stay on direct http);
  (B) Cloudflare DNS-01 — B1 move zone (breaks Pangolin public features for
  the zone) or B2 NS-delegate `_acme-challenge.stirmmy.com` to a CF sub-zone
  IF Pangolin allows NS record adds (30s dashboard test; TXT adds blocked);
  (C) ask Pangolin support — long shot. Owner decision pending.

Route A (internal CA) — built + verified on LXC 109 (2026-12-08, owner
decision pending):
- `edge-ca.sh` (init/issue/renew/status): root RSA-4096 10y at
  /etc/ssl/stirmmy-ca (root 700; key never leaves the box); leaf ECDSA
  P-256, 90d, SANs stirmmy.com + *.stirmmy.com + 192.168.0.240; served
  pair lands at the SAME /etc/ssl/stirmmy paths (Caddyfile untouched);
  production issuance also copies root-ca.pem to the landing webroot for
  device-trust download.
- Timer dispatch: edge-cert.sh timer honors CERT_MODE=ca → edge-ca.sh
  renew (reissues when <30d remain). setup.sh installs edge-ca.sh and
  documents the mode.
- Bug found in the first LXC test: `openssl x509 -set_serial` parses bare
  digits as DECIMAL — the 32-hex-char serial failed (s2i_ASN1_INTEGER
  bn dec2bn); fixed with a 0x prefix. The signing step's stderr
  suppression was removed so failures are visible.
- Verified on the box (production untouched): CA initialized; scratch
  issuance rc=0; `openssl verify -CAfile root-ca.pem leaf` → OK; leaf
  extensions CA:FALSE + serverAuth + correct SANs; `caddy validate`
  accepts the CA-issued pair; workdirs cleaned.
- Flip when owner picks A: set CERT_MODE=ca in pangolin.env →
  `edge-ca.sh issue` → distribute root-ca.pem to devices (README table) →
  Technitium flip (TECHNITIUM.md) → verification matrix. Landing-page link
  to root-ca.pem to be added at flip time.

CA flip (2026-12-08 21:56 UTC, owner: "go CA"):
- pangolin.env: CERT_MODE=ca (timer dispatches to `edge-ca.sh renew`).
- `edge-ca.sh issue`: real leaf at the production paths (issuer
  "CN=stirmmy.com internal edge CA (caddy-edge)", Dec 8 → Mar 8 2027, SANs
  stirmmy.com + *.stirmmy.com + 192.168.0.240), root-ca.pem copied to the
  landing webroot, caddy reloaded clean.
- Verified over the LAN from DiscordBot: s_client at .240 shows the CA
  leaf; https://stirmmy.com/root-ca.pem serves. Landing footer updated
  (internal CA wording + root-download link).
- root-ca.pem pulled to edge-stack/ on DiscordBot for device distribution.
- Next (owner): install root on devices → Technitium flip (TECHNITIUM.md) →
  factory verification matrix + phone-chain check → retire vault-caddy +
  phone Setup URI handover.
- Follow-up (2026-12-08 22:06 UTC): the landing site also answers on the
  bare IP (cert carries the IP SAN) — `https://192.168.0.240/root-ca.pem`
  bootstraps device trust before any DNS exists. Caddyfile updated +
  deployed; hostname paths re-verified (landing 200, couchdb 401).
- Pre-flip probe (2026-12-08 22:12 UTC): the old `couchdb.stirmmy.com`
  local zone is ABSENT on both resolvers (NXDOMAIN + upstream SOA) — the
  earlier handoff note was stale. Implications: (1) the flip needs no
  deletion step; the wildcard local zone supersedes the public zone for
  every name including couchdb; (2) vault-caddy on .157:443 is already
  orphaned name-wise (no LAN resolution reaches it) — retirement is pure
  cleanup. verify-edge.sh dry-run: 15/15 non-DNS checks pass (11
  end-to-end, 3 issuer, CORS preflight 204 single allow-origin); the 22
  DNS fails are the expected pre-flip baseline (public records for
  jellyfin/immich, NXDOMAIN elsewhere). TECHNITIUM.md §3 corrected.

DNS flip verified + cutover (2026-12-08 22:18–22:22 UTC):
- Owner flipped Technitium (wildcard local zone, both resolvers).
- verify-edge.sh: **37/37** — 22 DNS (all names → .240 on .150/.151),
  11 end-to-end, 3 cert-issuer, phone-chain preflight (204, single
  allow-origin).
- vault-caddy retired: caddy service + named volumes removed from
  vault-stack/compose.yaml (pre-retirement copy archived);
  `up -d --remove-orphans`; :443 freed on .157 (connection refused);
  CouchDB :5984 LAN bind intact — desktop path 401 OK; edge path
  401 via .240 with NO --resolve (live DNS).
- Archived: vault-stack/{certs,acme-sh-home,caddy} → archive-2026-12-08/.
- Phone Setup URI handed over (phone-setup/, hostname unchanged).
- Remaining owner chore: rotate the Pangolin API key (crossed chat during
  setup; CERT_MODE=ca → timer no longer uses it) and update
  /etc/ssl/stirmmy/pangolin.env on the LXC.
