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
