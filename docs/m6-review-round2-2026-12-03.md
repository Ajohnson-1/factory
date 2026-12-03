# M6 review round 2 (reviewer: the daemon's own deploy semantics, found while implementing P1)

Round 1 audited the plan text against the tree. Round 2 audits one claim the
first round could not: whether P1's restart mechanism, as revised and
approved, actually delivers what its liveness sentence says. It does not.
The finding is method-the-same (reproducible commands, no inference), the
scope is one finding, and the disposition is the owner's, recorded below.

## MAJOR

1. **A sentinel restart re-runs the OLD binary: the plan's liveness claim is
   false under docker semantics.** P1 as revised says the merged factory
   change "is live at the next daemon restart, which the sentinel guarantees
   happens at the first lease-idle tick". A policy restart is a
   `docker restart`, and a restart reuses the container's **pinned image ID**
   — it does not re-resolve the tag. Evidence, live host 2026-12-03:

   ```
   $ docker inspect factory-factory-1 --format '{{.Image}} {{.HostConfig.RestartPolicy}}'
   sha256:34e8e44ecdb1260db8df28d9bb52f787a1869cb6c140a17afa2902b2af26aa83 {unless-stopped 0}
   $ docker images factory:local --format '{{.ID}} {{.CreatedSince}}'
   23f66086a05f  3 hours ago
   ```

   The container is `34e8e44e`, the tag is `23f66086a05f`: restart on the
   current host reproduces the drift M6's own baseline section complains
   about. And the image bakes the binary in (`Dockerfile:16
   COPY .docker-bin/factory /usr/local/bin/factory`), so the restarted
   container is the pre-merge `factory` executable. Recreate — the operation
   that WOULD pick up the new image — is not available to the daemon from
   inside:

   ```
   $ docker exec factory-factory-1 docker compose version
   docker: 'compose' is not a docker command.
   ```

   The daemon image carries the docker CLI (20.10.24+dfsg1, enough to launch
   siblings) but no compose plugin. So the exit-75 mechanism buys a
   scheduled, lease-safe restart; it buys no deployment.

   **Consequence for the milestone:** the honest content of P1 is that the
   daemon stops being the thing that must be restarted at a bad moment — the
   restart request is durable (a file in `factory-home`), it is honored only
   at a lease-idle tick, it is consumed exactly once, and the pending-deploy
   fact is voiced at boot and at exit. The merge goes live at the next image
   fold-forward (`make daemon`), which remains a human act next to the merge
   trigger (13A §5). Nothing about the event machine changes: the sentinel is
   a file, not a second fact about a merge the log already records.

   **Disposition: ACCEPTED (owner decision 2026-12-03, option A — narrow
   honestly).** Three options were put with their costs: (A) ship the
   sentinel and correct the liveness sentence; (B) bind-mount
   `${HOME}/factory/.docker-bin/factory` over `/usr/local/bin/factory` — one
   protected `compose.yaml` line plus a daemon-run release build into the
   mounted checkout, which makes "live at next boot" literally true but makes
   `docker compose up` on a checkout without a built binary mount a
   directory over the entrypoint; (C) daemon-built image plus a
   sibling-driven recreate — true self-deploy, with a stop/start crash window
   owned by nobody and no compose-carrying image today. A was chosen: the
   reviewed P1 definition of done ("no compose change") stands, and the
   self-deploy gap stays recorded rather than papered over. B remains the
   cheapest way to close it later.

   **Corrections carried by the P1 PR:** `docs/specs/13A-self-modification.md`
   §3 gains the mechanism plus the corrected liveness statement with this
   evidence; the plan's P1 section, its liveness line, its Definition-of-done
   bullet and its Decisions log are corrected in place (round-1 style); the
   daemon's own exit and boot voices say "waits on an image fold-forward"
   instead of "goes live on next boot".

## What round 2 verified as sound (not padding)

- The lease-idle gate is still the right gate for what P1 now does: with the
  payload being a restart rather than a deploy, an unguarded exit would still
  kill sibling implementers mid-run for nothing.
- rc 75 under `unless-stopped` remains correct and unchanged (round-1
  finding 2's conclusion survives the corrected mechanism).
- The sentinel's boot-side consumption is exactly-once by construction
  (`remove_file` before the first claim), so the corrected story adds no
  replay risk.
