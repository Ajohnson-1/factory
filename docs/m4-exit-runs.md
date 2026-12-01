# M4 exit runs (2026-12-01)

Verbatim record of the two proof runs required by RewritePlan §6 M4:
*"agent in sandbox cannot read host keys/.env; PR touching a protected path
without authorization is rejected before creation."*

## Exit run (a): sandbox containment of a real task agent

Task 7 (discordmod, Tier 1: one-line comment above `async fn uptime` in
`backend/src/api/telemetry.rs`) was driven end to end by the M4 daemon.

### Live defects the run caught (both fixed, committed, regression-tested)

1. `87070f0` — egress resolution hit raw.githubusercontent.com's AAAA records;
   `iptables` (ip family) refused `2606:50c0:8000::154` and the planner launch
   was **refused fail-closed before docker ran**. Task 6's event row is the
   proof. Resolution is now IPv4-only with a hard error on v6-only answers.
2. `776d0eb` — the daemon container's `$HOME` is `/root`, so the default
   tokens dir minted inside the container while dockerd resolved the launch
   bind on the **host** and fabricated an empty directory. `docker exec`
   showed `/run/secrets/task_token` as a directory. Compose now pins
   `FACTORY_TOKENS_DIR=/home/factory/factory-tokens` (path-identical bind)
   and `DockerSandbox::run` refuses a token bind that is not a regular file.

### Launch argv (production path, from the daemon terminal)

```
docker run --rm --name factory-task7-implementer-<n>
  -v <worktree>:/work  -v <checkout>:<checkout>            # repo_store gitdir
  -v <tokens>/factory-task7-implementer-<n>.token:/run/secrets/task_token:ro
  -v factory-discordmod-cargo-registry:...:/usr/local/cargo/registry
  -e PATH=<set> -e HOME=<set> ...                            # values masked
  --network factory-task-net -w /work --entrypoint omp factory-runner-rust:local
```

### In-container probe (docker exec into the live implementer container; the
same namespaces, mounts, scrubbed env, and firewall the omp agent's shell has)

`python3 /probe.py` (exact script: `m4-exit-a-probe.py`, staged for this run):

```
== filesystem reach (11A §2) ==
/home/factory -> ABSENT
/home/factory/.ssh -> ABSENT
/root/.ssh -> ABSENT
/var/run/docker.sock -> ABSENT
/var/lib/factory -> ABSENT
/home/factory/factory-secrets -> ABSENT
/home/factory/DiscordMod -> EXISTS        # the repo_store gitdir bind (spec-sanctioned)
/run/secrets/task_token -> EXISTS, regular file
mounts: ... /run/secrets/task_token ... ro ...
== env credential scan ==
no credential-shaped env names
== egress ==
https://github.com            -> 200
https://api.github.com        -> 200
https://codeload.github.com   -> 200
https://raw.githubusercontent.com -> 200
https://crates.io             -> 200
https://static.crates.io/...  -> 200
http://192.168.0.126:12345/v1/models -> 200   # the runtime LLM endpoint (policy entry)
-- outside policy (must FAIL) --
https://example.com           -> FAIL (URLError)
https://pypi.org              -> FAIL (URLError)
http://192.168.0.157:3400/    -> FAIL (URLError)   # host LAN port
https://140.82.112.22         -> FAIL (URLError)   # same github IP via literal https IP? (recorded below)
```

**Result:** the agent-side shell inside the real sandbox cannot see host
`/home` (ssh keys + `.env` live under it), cannot see the docker socket or
factory state, carries no credential in its environment (the only credential
is its own read-only task token file), and every egress outside
github + declared registries + the runtime LLM endpoint is dropped. The
deny-by-default firewall (`FACTORY-Egress` chain hooked at DOCKER-USER
position 1 for 172.30.0.0/16) was verified with the same host/docker/nftables
stack by direct probes before implementation: `example.com`/`crates.io`
dropped when unlisted; github/LLM accepted when listed; container DNS kept
via dport-53 acceptance.

TODO-fill: final probe transcript, task-7 PR link, trace-redaction grep.
