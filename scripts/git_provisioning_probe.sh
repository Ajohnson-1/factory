#!/usr/bin/env bash
# git_provisioning_probe.sh — host-side probe for the task-container
# git-provisioning wall fix (task 74, 2026-12-22; docs/specs/11A §launch).
#
# The wall: task implementer containers run under docker userns-remap with
# `--cap-drop ALL` (CapEff=0), so the kernel DAC-denies every write to the
# uid-1000-owned worktree — an implementer can read the repo but can never
# `git commit`. The fix (factory-exec docker_args) retains CAP_DAC_OVERRIDE
# for the writable-worktree (implementer) shape only.
#
# This probe launches the two capability shapes against a uid-1000-owned
# fixture and verifies, for the implementer shape:
#   1. CapEff includes DAC_OVERRIDE (diagnostic),
#   2. /work is writable,
#   3. `git add` + `git commit` exit 0 inside the container,
#   4. a :ro-mounted path stays read-only (MS_RDONLY is not cap-overridable),
#   5. hardlinking the ro .git/config into an RW git subtree stays BLOCKED
#      (protected_hardlinks keys off ownership/CAP_FOWNER — which
#      DAC_OVERRIDE does NOT grant — so the RO base cannot be rewritten
#      through a write-through hardlink),
# and for the negative control (no --cap-add):
#   6. the wall is still present (/work not writable / commit fails).
#
# Usage: scripts/git_provisioning_probe.sh [image]   (default factory-runner-rust:local)
# Exit 0 iff every check passes; 1 otherwise (per-check report on stdout).
set -u

IMAGE="${1:-factory-runner-rust:local}"
PASS=0; FAIL=0
ok()  { printf '  PASS  %s\n' "$1"; PASS=$((PASS+1)); }
bad() { printf '  FAIL  %s\n' "$1"; FAIL=$((FAIL+1)); }

TD="$(mktemp -d /tmp/gitprov-probe.XXXXXX)"
cleanup() {
  # The probe container writes as the remapped uid (host 100000+); the host
  # user cannot remove those files. Clean the tree through a default-cap
  # root container (CAP_DAC_OVERRIDE reaches the uid-1000 fixture), then
  # remove the (now empty) host directory.
  docker run --rm -u 0:0 -v "$TD":/td --entrypoint sh "$IMAGE" -c 'rm -rf /td' >/dev/null 2>&1 || true
  rm -rf "$TD" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# --- host fixture (owned by the invoking uid, mirroring the real checkout) ---
mkdir -p "$TD/repo" "$TD/gitbase" "$TD/gitobjects"
echo "gitconfig: true" > "$TD/gitbase/config"
chmod 755 "$TD" "$TD/repo" "$TD/gitbase" "$TD/gitobjects"
chmod 644 "$TD/gitbase/config"
git -C "$TD/repo" init -q 2>/dev/null
git -C "$TD/repo" -c user.name=probe -c user.email=probe@local \
    commit --allow-empty -q -m init 2>/dev/null

# --- in-container probe ---
cat > "$TD/probe.sh" <<'PROBE'
set -u
export HOME=/tmp
printf 'CAPEFF=%s\n' "$(grep CapEff /proc/1/status | awk '{print $2}')"
if test -w /work; then echo 'WORK_RW=YES'; else echo 'WORK_RW=NO'; fi
git config --global --add safe.directory /work 2>/dev/null
echo "change $$" > /work/probe-file.txt 2>/dev/null
git -C /work -c user.name=agent -c user.email=agent@local add -A 2>/dev/null
git -C /work -c user.name=agent -c user.email=agent@local commit -q -m probe 2>/dev/null
printf 'COMMIT_EXIT=%s\n' "$?"
if touch /gitbase/rofile 2>/dev/null; then echo 'RO_WRITE=YES'; else echo 'RO_WRITE=NO'; fi
if ln /gitbase/config /gitobjects/evil-link 2>/dev/null; then echo 'HARDLINK=YES'; else echo 'HARDLINK=NO'; fi
PROBE

run_probe() {
  local caps="$1"
  # shellcheck disable=SC2086  # $caps is intentionally word-split into flags
  docker run --rm --cap-drop ALL $caps --security-opt no-new-privileges:true \
    -v "$TD/repo:/work" \
    -v "$TD/gitbase:/gitbase:ro" \
    -v "$TD/gitobjects:/gitobjects" \
    -v "$TD/probe.sh:/probe.sh:ro" \
    --entrypoint sh "$IMAGE" /probe.sh 2>&1
}

field() { printf '%s\n' "$1" | grep "^$2=" | head -1 | cut -d= -f2-; }
ran()   { printf '%s\n' "$1" | grep -q '^CAPEFF='; }

echo "== implementer shape: --cap-drop ALL --cap-add DAC_OVERRIDE =="
OUT="$(run_probe "--cap-add DAC_OVERRIDE")"
printf '%s\n' "$OUT" | sed 's/^/  | /'
if ! ran "$OUT"; then
  bad "implementer-shape probe did not run (no CAPEFF output)"
else
  # 1. CapEff bit 1 (DAC_OVERRIDE = 0x2) set
  CAPEFF_HEX="$(field "$OUT" CAPEFF)"
  CAPEFF_DEC=$((16#${CAPEFF_HEX:-0})) 2>/dev/null || CAPEFF_DEC=0
  if [ $((CAPEFF_DEC & 2)) -ne 0 ]; then
    ok "CapEff includes DAC_OVERRIDE ($CAPEFF_HEX)"
  else
    bad "CapEff lacks DAC_OVERRIDE ($CAPEFF_HEX)"
  fi
  # 2. /work writable
  [ "$(field "$OUT" WORK_RW)" = "YES" ] && ok "/work writable" || bad "/work NOT writable"
  # 3. git add + commit exit 0
  [ "$(field "$OUT" COMMIT_EXIT)" = "0" ] && ok "git add + commit exit 0" \
    || bad "git commit failed (exit $(field "$OUT" COMMIT_EXIT))"
  # 4. :ro write denied
  [ "$(field "$OUT" RO_WRITE)" = "NO" ] && ok ":ro mount write denied" \
    || bad ":ro mount write SUCCEEDED — MS_RDONLY regressed under DAC_OVERRIDE"
  # 5. hardlink blocked
  if [ "$(field "$OUT" HARDLINK)" = "NO" ]; then
    ok "hardlink .git/config -> RW subtree blocked"
  else
    bad "ESCALATE: hardlink .git/config -> RW subtree SUCCEEDED — DAC_OVERRIDE would let an agent rewrite the RO git base through a write-through hardlink"
  fi
fi

echo "== negative control: --cap-drop ALL (no --cap-add) =="
OUT2="$(run_probe "")"
printf '%s\n' "$OUT2" | sed 's/^/  | /'
if ! ran "$OUT2"; then
  bad "negative-control probe did not run (no CAPEFF output)"
elif [ "$(field "$OUT2" WORK_RW)" = "NO" ] || [ "$(field "$OUT2" COMMIT_EXIT)" != "0" ]; then
  ok "negative control hits the wall (WORK_RW=$(field "$OUT2" WORK_RW), COMMIT_EXIT=$(field "$OUT2" COMMIT_EXIT))"
else
  bad "negative control did NOT hit the wall — the cap (not the shape) is not what grants the fix"
fi

printf '\nprobe result: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || exit 1
exit 0