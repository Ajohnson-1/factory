#!/bin/sh
# root_file_watchdog.sh — reclaim host-user ownership from root:root files
# in the repo checkouts + the shared worktrees root.
#
# Why: the daemon/foreman/bridge containers must run as root (the egress-chain
# sync needs netfilter; runc clears CapEff for non-root users — compose.yaml),
# and the daemon's checkout-sync merge + the root task containers leave
# root:root files behind. The repo gates already run as the host user (the
# Makefile CARGO pins -u); this watchdog reclaims the rest. It runs every
# minute from the host user's crontab; the chown happens inside a root
# container (factory has no host root — docker.sock is the sanctioned path,
# the same shape the journal/sync scripts use).
#
# omp-state is deliberately NOT watched: task/diag containers run root with
# --cap-drop ALL and need root-owned scratch (a 1000-owned scratch dir makes
# agent.db unwritable — SQLITE_CANTOPEN — and crashes omp; see the
# 2026-12-19 incident note in Trilium notes/factory/foreman-build-2026-12-18).
#
# Keep the mounted paths in sync with config/repos.toml (each repo's
# `checkout` + the shared `worktrees_root`). Missing paths are skipped, never
# created (docker auto-creates absent bind sources as root — that would
# defeat the watchdog). Logs only non-empty runs + errors (cron redirects).
set -u

MOUNTS=""
TARGETS=""
add() {
	[ -d "$1" ] || return 0
	MOUNTS="$MOUNTS -v $1:$2"
	TARGETS="$TARGETS $2"
}
add /home/factory/factory /w-factory
add /home/factory/DiscordMod /w-discordmod
add /home/factory/discord-bot /w-discordbot
add /home/factory/factory-worktrees /w-worktrees
[ -n "$TARGETS" ] || exit 0

out=$(docker run --rm $MOUNTS --entrypoint sh factory-runner-rust:local -c "
find $TARGETS -user root -print -exec chown 1000:996 {} + 2>/dev/null | wc -l
" 2>&1)
rc=$?
if [ "$rc" -ne 0 ]; then
	echo "$(date -u +%FT%TZ) watchdog: docker run failed (rc=$rc): $out" >&2
	exit "$rc"
fi

n=$(printf '%s' "$out" | tr -d '[:space:]')
if [ -n "$n" ] && [ "$n" != "0" ]; then
	echo "$(date -u +%FT%TZ) reclaimed $n root-owned path(s)"
fi
exit 0