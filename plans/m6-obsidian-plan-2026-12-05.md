# M6 Obsidian/Livesync vault plan (2026-12-05)

The last unbuilt milestone. RewritePlan §6 M6 exit criterion, verbatim: a
self-hosted obsidian-livesync stack — a CouchDB container on this docker
host, port `5984` bound to the LAN, vault content covering the factory
itself, every repo the factory runs (docs/review-guide as editable notes),
and the general team knowledge base; clients connect over the local network;
credentials per user, no anonymous writes. Exit: a note created on one
device appears on another within the sync window, with no conflict records
in the `_localdocs` db.

## Baseline (verified 2026-12-05)

- No CouchDB/Obsidian container on the host (`docker ps -a` clean of
  couch/livesync); host LAN address `192.168.0.157`.
- No plan existed: the m5-plan (2026-12-02) deferred it — "M6 (Obsidian
  vault) stays out of scope — it's M6's own plan." This is that plan.
- Standing owner directive (m6-plan decisions log 2026-12-03): no systemd
  user units; extra services ship as containers. This stack complies.
- Host rule (AGENTS.md): nothing is installed on the host. The livesync
  provisioning tooling needs Deno 2 — it runs in a `denoland/deno` container,
  never on the host.
- Server contract (official docs, `vrtmrz/obsidian-livesync`
  `docs/setup_own_server.md`, read 2026-12-05): `couchdb` image with
  `COUCHDB_USER`/`COUCHDB_PASSWORD` admin bootstrap; `data` + `local.d`
  bind mounts owned by uid 5984; init via `utils/couchdb/couchdb-init.sh`
  (Deno 2, network for the registry-pinned Commonlib; creates the database
  and its LiveSync version document); client onboarding via the plugin's
  Setup-URI generator (also Deno). Desktop clients on a trusted LAN may use
  plain HTTP — HTTPS is required only for mobile.
- Protected-path note: the factory `compose.yaml` is protected (13A §2), so
  this stack is its OWN compose project outside the factory repo
  (`/home/factory/vault-stack/`). The factory tree only gains this plan and
  the M6CloseOut log entries.

## P1 — Sync server (container + provisioning)

Goal: a healthy, initialized CouchDB on the LAN, credentials off-git.

Shape:

- `/home/factory/vault-stack/compose.yaml`: service `couchdb`, image pinned
  `couchdb:3` (docs say `latest`; pin the major — a point release must not
  drift the sync contract unannounced), `user: 5984:5984`,
  `ports: 5984:5984` (LAN bind per the milestone), volumes
  `couchdb-data` → `/opt/couchdb/data`, `couchdb-etc` →
  `/opt/couchdb/etc/local.d`, `restart: unless-stopped`. Env interpolated
  from the stack's own `.env` (host-side, chmod 600, never in git):
  `COUCHDB_USER`/`COUCHDB_PASSWORD` — admin credentials generated at
  provisioning, like the factory `.env` pattern for
  `FACTORY_LLM_API_KEY`.
- Init: `couchdb-init.sh` semantics executed inside a `denoland/deno:2`
  container against `http://192.168.0.157:5984`, `database=obsidiannotes`.
  The wrapper fetches the pinned Commonlib at run time, so the init container
  needs outbound network — host-networked, outside `factory-task-net`, so
  the FACTORY-Egress chain does not police it (that chain gates task
  containers only).
- Verification: init prints "CouchDB provisioning completed."; the database
  answers an authenticated GET; an anonymous request is refused (no anonymous
  writes/reads — the milestone's security floor, proven not assumed).

DoD: container up + restart-safe; `obsidiannotes` database exists with its
livesync version document; admin credentials exist only in
`/home/factory/vault-stack/.env`; anonymous probe fails.

## P2 — Vault content and first device

Owner/human steps (the server cannot do them): create the Obsidian vault on
the first desktop device — factory docs + `review-guide/` as editable notes,
the repos' docs, the team knowledge base — and connect it via the plugin's
Setup URI (generated from the first device per the official quick-setup).
The stack's contribution ends at the Setup-URI generator command recorded
here for the operator; the URI passphrase and the vault E2EE passphrase are
chosen by the owner and never stored in this repo.

## P3 — Second device + exit drill

Connect a second device (Setup URI generated FROM the first device, per the
docs — never reuse the provisioning URI). Then the milestone exit test:

1. Create a note on device A; it appears on device B within the sync window
   (livesync default is seconds; measure it).
2. Conflict check: no conflict records — query the vault db for documents
   with `_conflicts` and the plugin's local-docs scope; the record must be
   empty. (RewritePlan names the `_localdocs` db; the drill records the
   exact queries that proved it, so the criterion is measured, not vibes —
   the same rule the M6 throughput instrument follows.)

Record the drill verbatim (commands + outputs) in this file's decision log.

## Sequencing

```
P1 (server) ──► P2 (first device) ──► P3 (second device + exit drill)
```

P1 is code-free infrastructure and can run now. P2/P3 need the owner and a
second device; nothing in P1 blocks them beyond credentials.

## Decisions (owner, 2026-12-05)

1. **E2EE — RESOLVED: ON (encrypt at rest)**. Passphrase is chosen by the
   owner at the first device (livesync `LIVESYNC_PASSPHRASE`), never stored
   in this repo or the stack. It must be set BEFORE the first device syncs —
   a P2 gate, not a server setting.
2. **Per-user accounts — RESOLVED: two accounts.** Owner = admin
   (`vault-admin`, the bootstrap admin; password in the stack `.env`).
   Factory = its own non-admin account `factory`, created 2026-12-05 via the
   admin API (`PUT /_users/org.couchdb.user:factory` → 201;
   `obsidiannotes/_security` members → 200); password in the stack `.env`
   (`VAULT_FACTORY_*`). Verified same day: factory db read → 200, factory
   admin op (`_all_dbs`) → refused, anonymous → 401. Any future human user
   follows the same procedure.
3. **Mobile clients**: require HTTPS (reverse proxy/tunnel); out of scope
   for LAN desktops. Recorded, not built, unless the owner asks.

## Definition of done (milestone)

- P1 verified as above.
- A note created on one device appears on another within the sync window,
  with no conflict records in the `_localdocs` db (drill recorded here).
- Vault content covers factory + both run repos + team knowledge base
  (P2 checklist recorded here).
- Credentials per user, no anonymous writes — proven by the P1 anonymous
  probe and the P2 user list.

## Decision log

- 2026-12-05: plan written from the RewritePlan §6 M6 row + the official
  setup doc (read same day). Stack lives outside the factory repo to keep
  the protected `compose.yaml` untouched. Deno runs containerized (host
  rule). E2EE default OFF pending owner decision at P2.
- 2026-12-05 (P1 executed): stack live at `/home/factory/vault-stack/` —
  `compose.yaml` (couchdb:3, pinned major; `user: 5984:5984`; `5984:5984`
  LAN bind; data + local.d binds), credentials in the stack's `.env`
  (chmod 600, off-git; user `vault-admin`, 32-char generated password).
  Host user cannot chown uid 5984 — done through an `alpine` container
  (docker-only rule). Tooling repo cloned at
  `obsidian-livesync@48249603a6c0477141c8f905d17bb15d7b013bb1` (depth 1);
  `couchdb-init.sh` ran from its collocated provision.ts + frozen lockfile
  inside `denoland/deno:2.9.8` (the `:2` major tag does not exist on Docker
  Hub — pinned to the exact tag instead), host-networked, database
  `obsidiannotes`. Output: "CouchDB provisioning completed."
- 2026-12-05 (P1 verified): authenticated GET `/obsidiannotes` → 200 with
  the `obsydian_livesync_version` doc (upstream's own spelling); anonymous
  GET → 401 — no anonymous writes/reads proven, not assumed. `docker restart`
  + re-probe → 200/401 again: restart-safe. P1 DoD met; next is P2 (owner:
  first device, E2EE + per-user account decisions).
- 2026-12-05 (owner decisions + factory account): E2EE ON at rest —
  passphrase is owner-side at the first device, before first sync (P2 gate).
  Accounts: owner = admin (`vault-admin`); factory = its own non-admin
  `factory`, created via admin API (user 201, `_security` members 200) and
  verified: factory db read 200, factory admin op (`_all_dbs`) refused,
  anonymous 401. Password in the stack `.env` (`VAULT_FACTORY_*`, 600,
  off-git). Server-side work complete; P2 is owner device work.
- 2026-12-06 (P2 factory-side done): vault content seeded into the owner's
  CouchDB under the factory account. Content: `/home/factory/vault-stack/vault/`
  (37 files, ~616K: factory docs/specs/plans, review-guide, knowledge seeds,
  repo facts). Path: official headless CLI (`src/apps/cli/`, image
  `livesync-cli:local`, pinned clone) — the sanctioned client, same core +
  commonlib as the plugin; hand-crafted CouchDB docs are forbidden by
  `docs/datastructure.md`. Flow: `init-settings` → settings patched
  (remoteType "" = CouchDB, `couchDB_*` top-level keys, encrypt v2 +
  passphrase, `deviceAndVaultName=factory-headless`) → Setup-URI generated via
  commonlib `encodeSettingsToSetupURI` → `setup` (establishes the
  configuration passphrase in `.livesync/runtime/local-storage.json`) →
  `mirror /vault` → `sync`. Observed: sync `↑1457 ↓1`, replication completed;
  remote `_all_docs` total 1457 (path-keyed metadata docs + `h:` content-hash
  chunk docs); chunk `data` fields are opaque ciphertext (`%=…`), no plaintext
  leak; `cat factory/00-overview.md` round-trip byte-identical; anon 401.
  Gotchas recorded: (1) the CLI reads `<database-path>/.livesync/settings.json`,
  not `<database-path>/settings.json`; (2) connection-string grammar puts the
  DB name in the `?db=` query param, not the path — a path-style connstr
  projects an empty `couchDB_DBNAME` and the replicator silently skips
  ("No remote replicator configuration found"); (3) saving settings with
  connection fields needs the device-store configuration passphrase, which only
  the `setup` flow establishes; (4) `rebuild --force` destroys the remote db
  first — DELETE db requires SERVER ADMIN, so it is structurally impossible for
  the non-admin `factory` account; seeding uses mirror+sync instead, and the
  reconstruction record left by the failed rebuild was cleared (local phase had
  completed; remote untouched). The remote lock from the failed rebuild was
  released with `unlock-remote` (only client ever; safe). E2EE passphrase at
  `/home/factory/vault-stack/e2ee-passphrase.txt` (600) — owner needs it at
  first connect (server `http://192.168.0.157:5984`, db `obsidiannotes`, v2).
  P2 owner-side remains: connect a real Obsidian client with that passphrase.

- 2026-12-06 (TLS edge + manual DNS-01 tooling): LAN-only HTTPS for the vault
  is built and live at the proxy tier; Let's Encrypt issuance is staged and
  blocked on one owner DNS edit. Built: `vault-stack/caddy/Caddyfile` (site
  `couchdb.stirmmy.com`, explicit `tls` pair which disables Caddy ACME,
  `reverse_proxy couchdb:5984`; CORS stays with CouchDB — the plugin rejects
  duplicate headers, so the proxy adds none), bootstrap self-signed pair in
  `certs/` so `compose up` never crash-loops Caddy, and `cert.sh` (700)
  wrapping `neilpang/acme.sh`. First issuance attempt reached LE: account
  registered (no email), ECDSA P-256 key+CSR, order
  `…/order/4085143961/591138877261` + authz `…/authz/4085143961/832680109151`
  created, challenge TXT printed, exit 3 = manual-mode gate (expected, not a
  failure). Owner must add TXT `_acme-challenge.couchdb` (value handed over in
  chat 2026-12-06; recomputable from `Le_Vlist` in the domain conf) with a low
  TTL in Pangolin. Order expires 2026-12-13T04:24:21Z — re-check expiry before
  completing; if expired, re-run the issue phase for a fresh order/token.
  `cert.sh` restructured to the real two-phase manual flow: `issue [force]`
  (phase 1: tolerates exit 3, prints instructions) / `complete [force]`
  (phase 2: `--renew` resume → `--install-cert` copy into `certs/` → Caddy
  reload). Mechanics source-verified in acme.sh: the print loop + exit-3 gate
  live only in the new-order branch (`if [ -z "$Le_Vlist" ]`); a `--renew`
  run with saved `Le_Vlist` skips straight to the verification loop, which
  POSTs `__trigger_validation` and polls the authz (2 s × 30) → finalize →
  install. `--renew` IGNORES `--key-file`/`--fullchain-file` (dispatcher
  omits them) and the conf carries no `Le_Real*Path`, hence the separate
  `--install-cert --ecc` step. Hard rule: do NOT run `complete` before
  `dig +short TXT _acme-challenge.couchdb.stirmmy.com @1.1.1.1` shows the
  value — a failed validation makes LE mint a NEW token, staling the owner's
  record (recovery: `issue force` → add new TXT → `complete force`). A record
  `couchdb` → 192.168.0.157 is NOT needed for issuance; add later for the
  phone. Caddyfile format warning fixed via `caddy fmt`. Remaining: owner TXT
  → completion run → real-cert verification (issuer LE, no `-k`) → phone
  Setup URI (vault-admin creds, E2EE v2, out-of-band, never logged) →
  first/second-device connect drill.

- 2026-12-06 (phone Setup URI generated + verified): first-device credential
  for the owner's iPhone is ready under `/home/factory/vault-stack/phone-setup/`
  (dir 700): `phone-setup-uri.txt` (7010 bytes,
  `obsidian://setuplivesync?settings=…`) and `phone-setup-passphrase.txt`
  (32-char base64url). Two separate secrets per docs/quick_setup.md: the URI
  carries the vault-admin credentials + the E2EE v2 passphrase (encrypted
  under the setup passphrase); the setup passphrase is entered once at import.
  Built from fresh `init-settings` defaults patched per
  `applyRemoteSyncSettings` (COUCHDB branch): URI `https://couchdb.stirmmy.com`
  (no `:5984`), db `obsidiannotes`, `encrypt` + `E2EEAlgorithm=v2`, device
  `owner-iphone`, `isConfigured=true`. NOT cloned from the headless post-setup
  settings — those keep the connection encrypted under a device-local
  configuration passphrase the phone could never decrypt (top-level `couchDB_*`
  fields there are empty; the live connection sits in `remoteConfigurations` /
  `encryptedCouchDBConnection`). Round-trip verified with commonlib
  `decodeSettingsFromSetupURI` + the passphrase: all fields asserted (user
  vault-admin, secret fields present; values never printed). Throwaway scripts
  deleted. Delivery: owner reads both files on the host (secrets never pass
  through chat) AFTER the real LE cert + A record are live. Phone steps:
  Obsidian mobile → install Self-hosted LiveSync (≥ 1.0.52) → setup →
  "Use a Setup URI (Recommended)" → paste URI → setup passphrase → "Test
  Settings and Continue" → initial sync (37 files). NEVER the manual onboarding
  dialogue ("Overwrite Server" could wipe seeded content). Renewal:
  `cert.sh issue force` → owner adds the new TXT → `cert.sh complete force`
  (~every 60 days).

- 2026-12-07 (Technitium split-horizon live; public A record superseded):
  owner added a local zone `couchdb.stirmmy.com` → A `192.168.0.157` on both
  LAN Technitium resolvers (`.150`/`.151` — the DNS the factory host and DHCP
  clients use). Verified: dig on both → `192.168.0.157`; `getent` (system
  resolver path, same as the phone) → `192.168.0.157`; curl via normal DNS
  (no `--resolve`) → 401 at `192.168.0.157` (Caddy→CouchDB chain OK over the
  resolved name; still bootstrap self-signed until LE completion). Consequences:
  do NOT publish a public A record for `couchdb` — the internal IP stays out
  of public DNS and the rebinding-stripping concern is moot. New hard
  dependency: phone connectivity requires the Technitium zones to exist; if
  they are removed, the name silently stops resolving on-LAN (away-from-home
  unreachable remains by design). Certificate blocker unchanged: Pangolin TXT
  still unpublished (swept 1.1.1.1 + authoritative ns1 on 2026-12-07); LE
  order pending, expires 2026-12-13T04:24:21Z.