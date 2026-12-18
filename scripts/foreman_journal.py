#!/usr/bin/env python3
"""Mirror foreman episodes into Trilium (ETAPI) — the 15A §9 journal.

One note per `foreman_episodes` row under the book chain
`notes/factory/foreman/` (created if missing), titled

    foreman episode <id> — <cluster_key> (<created date>)

e.g. `foreman episode 12 — protected-path-gate-livelock (2026-12-18)`.
The title carries the episode id, the cluster key, and the episode's
CREATED date — created_at is the stable identity: updated_at moves on
every status transition and would retitle (and duplicate) the note on
re-runs. The body carries both timestamps.

The note is a pure MIRROR: the factory DB is canonical and every run
rewrites its notes from the DB (update-always). That deliberately
differs from sync_trilium.py's edit-safe skip — that script guards
human-edited docs from clobbering; the journal has no human-authored
content to protect, and a skipped note would silently go stale. Edits
made in Trilium are overwritten on the next run by design.

Advisory by contract (15A §9): the foreman never calls this script and
no gate depends on it. A Trilium outage is reported and exits non-zero;
nothing blocks. Run via `make foreman-journal` after episode closes or
on schedule.

Sources read (read-only connection, `mode=ro`):
- `foreman_episodes` — the episode rows (id, cluster_key, title,
  task_ids json, status, packet_msg_id, created_at, updated_at);
- `foreman_diagnoses` — matched by episode_id OR by the verdict
  envelope's `cluster_key` (parsed in python, no LIKE fragility); the
  ok envelope is preferred (non-over-cap first, then over-cap, latest
  wins); failures/over-caps are counted, not rendered;
- `foreman_acts` — by episode_id; the act JSON is parsed for
  verb/outcome/reason (the P3 act shape); an unparseable act falls back
  to truncated raw JSON;
- `foreman_observations` — attributed to episodes by task_id membership
  in the episode's task_ids (NULL-task observations are unattributable
  and skipped), bounded to the most recent OBS_LIMIT per episode;
- `tasks` — cheap per-task state (state, repo, PR) for the task list.

`foreman_episodes.packet_msg_id` stores the DISCORD MESSAGE ID of the
cluster packet (15A §6), not the packet body — the note renders the id
and points at Discord; there is no packet text in the DB to mirror.

Notes are Trilium *code* notes with mime text/markdown (the same shape
sync-trilium uses for .md files: code notes round-trip bytes exactly
over ETAPI; text notes store HTML).

Auth: TRILIUM_ETAPI_TOKEN env, else the trilium server's Authorization
header from the host mcp.json (--mcp-json, default
/home/factory/.omp/agent/mcp.json — same source as sync-trilium.py).
Base URL: TRILIUM_BASE_URL env or http://192.168.0.172:8080. DB path:
--db, else FACTORY_DB env, else /var/lib/factory/factory.sqlite3 (the
compose path on the factory-home volume; `make foreman-journal` mounts
that volume read-only).
"""

import argparse
import json
import os
import sqlite3
import sys
import urllib.error
import urllib.request
from pathlib import Path

DEFAULT_BASE_URL = "http://192.168.0.172:8080"
DEFAULT_MCP_JSON = "/home/factory/.omp/agent/mcp.json"
DEFAULT_DB = "/var/lib/factory/factory.sqlite3"

# The journal book chain under Trilium root (15A §9).
PARENT_CHAIN = "notes/factory/foreman"
# Observations are high-volume; the note carries at most this many per
# episode (most recent first).
OBS_LIMIT = 50
# Truncation bounds for the long text fields (episode title, act JSON
# fallback, diagnosis errors, evidence).
TITLE_TRUNC = 160
RAW_TRUNC = 200
ERR_TRUNC = 300


def trunc(s, n):
    s = str(s)
    return s if len(s) <= n else s[: n - 1] + "…"


def jload(raw, default=None):
    try:
        return json.loads(raw)
    except (ValueError, TypeError):
        return default


# --------------------------------------------------------------------------
# ETAPI client — same minimal shape as sync_trilium.py (urllib, token in
# the Authorization header).


class Trilium:
    def __init__(self, base_url: str, token: str):
        self.base = base_url.rstrip("/")
        self.token = token
        self._book_cache = {}

    def _req(self, method: str, path: str, body=None, raw=False):
        data = None
        headers = {"Authorization": self.token}
        if body is not None:
            if raw:
                data = body if isinstance(body, bytes) else str(body).encode()
                headers["Content-Type"] = "text/plain; charset=utf-8"
            else:
                data = json.dumps(body).encode()
                headers["Content-Type"] = "application/json"
        req = urllib.request.Request(self.base + path, data=data,
                                     headers=headers, method=method)
        with urllib.request.urlopen(req, timeout=30) as resp:
            payload = resp.read()
        if not payload:
            return None
        try:
            return json.loads(payload)
        except ValueError:
            return payload.decode("utf-8", "replace")

    def children(self, note_id: str) -> list:
        # ETAPI has no /children route: GET the note, then fetch each
        # id in childNoteIds (same as sync_trilium.py).
        note = self._req("GET", f"/etapi/notes/{note_id}")
        if not note:
            return []
        out = []
        for child_id in note.get("childNoteIds") or []:
            child = self._req("GET", f"/etapi/notes/{child_id}")
            if child:
                out.append(child)
        return out

    def ensure_book(self, parent_id: str, title: str) -> str:
        key = (parent_id, title)
        if key in self._book_cache:
            return self._book_cache[key]
        for child in self.children(parent_id):
            if child.get("title") == title and child.get("type") == "book":
                self._book_cache[key] = child["noteId"]
                return child["noteId"]
        got = self._req("POST", "/etapi/create-note", {
            "parentNoteId": parent_id, "title": title,
            "type": "book", "content": "",
        })
        self._book_cache[key] = got["note"]["noteId"]
        return self._book_cache[key]

    def ensure_chain(self, chain: str) -> str:
        """Resolve/create a '/'-separated book chain under root."""
        note_id = "root"
        for part in chain.split("/"):
            if part:
                note_id = self.ensure_book(note_id, part)
        return note_id

    def find_note(self, parent_id: str, title: str):
        for child in self.children(parent_id):
            if child.get("title") == title:
                return child["noteId"]
        return None

    def create_note(self, parent_id: str, title: str, body: str) -> str:
        got = self._req("POST", "/etapi/create-note", {
            "parentNoteId": parent_id, "title": title, "type": "code",
            "mime": "text/markdown", "content": body,
        })
        return got["note"]["noteId"]

    def put_content(self, note_id: str, body: str) -> None:
        # Raw text/plain PUT — the verified shape sync_trilium.py uses
        # against the live server (code-note content round-trips bytes).
        self._req("PUT", f"/etapi/notes/{note_id}/content",
                  body=body.encode(), raw=True)


def resolve_token(mcp_json: Path) -> str:
    env = os.environ.get("TRILIUM_ETAPI_TOKEN", "").strip()
    if env:
        return env
    data = json.loads(mcp_json.read_text())
    server = data.get("mcpServers", {}).get("trilium", {})
    token = server.get("headers", {}).get("Authorization", "").strip()
    if not token:
        raise SystemExit(f"foreman-journal: no trilium Authorization in {mcp_json} "
                         "and TRILIUM_ETAPI_TOKEN unset")
    return token


# --------------------------------------------------------------------------
# DB reads (read-only)


def open_db(path: Path) -> sqlite3.Connection:
    if not path.exists():
        raise SystemExit(f"foreman-journal: no DB at {path} "
                         "(--db / FACTORY_DB; `make foreman-journal` mounts "
                         "the factory-home volume)")
    return sqlite3.connect(f"file:{path}?mode=ro", uri=True)


def episode_rows(conn):
    out = []
    for (eid, cluster_key, title, task_ids, status, packet_msg_id,
         created_at, updated_at) in conn.execute(
            "SELECT id, cluster_key, title, task_ids, status, packet_msg_id, "
            "created_at, updated_at FROM foreman_episodes ORDER BY id"):
        out.append({
            "id": eid, "cluster_key": cluster_key, "title": title,
            "task_ids": jload(task_ids, []) or [], "status": status,
            "packet_msg_id": packet_msg_id, "created_at": created_at,
            "updated_at": updated_at,
        })
    return out


def diagnosis_rows(conn):
    """All diagnoses, envelopes parsed once; sorted by (at, id)."""
    out = []
    for (did, episode_id, question_id, kind, verdict, usage, trace_path,
         at) in conn.execute(
            "SELECT id, episode_id, question_id, kind, verdict, usage, "
            "trace_path, at FROM foreman_diagnoses ORDER BY at, id"):
        env = jload(verdict, None)
        if not isinstance(env, dict):
            env = {}
        inner = env.get("verdict")
        out.append({
            "id": did, "episode_id": episode_id, "question_id": question_id,
            "kind": kind, "at": at, "trace_path": trace_path,
            "ok": env.get("ok") is True,
            "over_cap": env.get("over_cap") is True,
            "error": env.get("error"),
            "verdict": inner if isinstance(inner, dict) else None,
            "tokens": (jload(usage, {}) or {}).get("tokens", 0),
        })
    return out


def acts_for(conn, episode_id):
    out = []
    for (aid, task_id, act, verdict_excerpt, at) in conn.execute(
            "SELECT id, task_id, act, verdict_excerpt, at FROM foreman_acts "
            "WHERE episode_id = ? ORDER BY at, id", (episode_id,)):
        out.append({"id": aid, "task_id": task_id, "act": act,
                    "verdict_excerpt": verdict_excerpt, "at": at})
    return out


def observation_map(conn):
    """task_id -> observations (most recent first). NULL task_id rows are
    unattributable to any episode and dropped."""
    m = {}
    for (trigger, task_id, signature, at) in conn.execute(
            "SELECT trigger, task_id, signature, at FROM foreman_observations "
            "WHERE task_id IS NOT NULL ORDER BY at DESC, id DESC"):
        m.setdefault(task_id, []).append(
            {"trigger": trigger, "signature": signature, "at": at})
    return m


def task_states(conn, task_ids):
    out = {}
    if not task_ids:
        return out
    q = ("SELECT id, state, repo, pr_number, pr_url FROM tasks "
         "WHERE id IN (%s)" % ",".join("?" * len(task_ids)))
    for (tid, state, repo, pr_number, pr_url) in conn.execute(q, tuple(task_ids)):
        out[tid] = {"state": state, "repo": repo, "pr_number": pr_number,
                    "pr_url": pr_url}
    return out


# --------------------------------------------------------------------------
# Note composition


def pick_diagnosis(matches):
    """The latest ok envelope (non-over-cap preferred), plus counts.

    `matches` is already sorted by (at, id) ascending; scanning back
    gives the latest first.
    """
    ok = [d for d in matches if d["ok"]]
    clean = [d for d in ok if not d["over_cap"]]
    chosen = clean[-1] if clean else (ok[-1] if ok else None)
    return {
        "chosen": chosen,
        "total": len(matches),
        # Exclusive breakdown: ok = clean-ok (over-cap is its own count,
        # so the three add up to total).
        "ok": len(clean),
        "over_cap": sum(1 for d in ok if d["over_cap"]),
        "failed": sum(1 for d in matches if not d["ok"]),
        "last_error": next((d["error"] for d in reversed(matches)
                            if not d["ok"] and d["error"]), None),
    }


def note_title(ep):
    date = (ep["created_at"] or "")[:10]
    return f"foreman episode {ep['id']} — {ep['cluster_key']} ({date})"


def render_options(options):
    lines = []
    for opt in options if isinstance(options, list) else []:
        if not isinstance(opt, dict):
            continue
        rec = " (recommended)" if opt.get("recommended") else ""
        label = opt.get("label") or ""
        detail = opt.get("detail") or ""
        cost, risk = opt.get("cost") or "?", opt.get("risk") or "?"
        lines.append(f"  - `{opt.get('verb', '?')}`{rec} — {label} — "
                     f"{trunc(detail, TITLE_TRUNC)} (cost: {cost}, "
                     f"risk: {risk})")
    return lines or ["  - (none offered)"]


def render_body(ep, diag, acts, obs, tasks):
    v = diag["chosen"]["verdict"] if diag["chosen"] else None
    lines = [
        f"# Foreman episode {ep['id']} — {ep['cluster_key']}",
        "",
        f"> Mirror of the factory DB (`foreman_episodes` row {ep['id']}). "
        "The DB is canonical; this note is regenerated by "
        "`make foreman-journal`. Do not edit — edits are overwritten.",
        "",
        f"- **Status:** {ep['status']}",
        f"- **Cluster key:** `{ep['cluster_key']}`",
        f"- **Title:** {trunc(ep['title'], TITLE_TRUNC)}",
        f"- **Created:** {ep['created_at']} · **Updated:** {ep['updated_at']}",
    ]
    if ep["packet_msg_id"]:
        lines.append(f"- **Packet:** Discord message "
                     f"`{ep['packet_msg_id']}` (the DB stores the message "
                     "id only; the packet body lives in Discord)")
    else:
        lines.append("- **Packet:** not posted")
    lines.append("")

    # Tasks
    lines.append(f"## Tasks ({len(ep['task_ids'])})")
    lines.append("")
    if ep["task_ids"]:
        lines.append("| Task | State | Repo | PR |")
        lines.append("| --- | --- | --- | --- |")
        for tid in ep["task_ids"]:
            t = tasks.get(tid)
            if t is None:
                lines.append(f"| {tid} | (no tasks row) | — | — |")
                continue
            pr = "—"
            if t["pr_url"]:
                pr = (f"[#{t['pr_number']}]({t['pr_url']})"
                      if t["pr_number"] else t["pr_url"])
            elif t["pr_number"]:
                pr = f"#{t['pr_number']}"
            lines.append(f"| {tid} | {t['state']} | {t['repo'] or '—'} | {pr} |")
    else:
        lines.append("(none)")
    lines.append("")

    # Diagnosis
    lines.append("## Diagnosis")
    lines.append("")
    if diag["chosen"]:
        d = diag["chosen"]
        head = (f"- kind `{d['kind']}` at {d['at']} · tokens {d['tokens']}"
                + (" · **over-cap** (recorded, never packeted from)"
                   if d["over_cap"] else ""))
        if d["trace_path"]:
            head += f" · trace `{d['trace_path']}`"
        lines.append(head)
        if v:
            lines.append(f"- **Root cause:** {v.get('root_cause', '?')}")
            lines.append(f"- **Confidence:** {v.get('confidence', '?')} · "
                         f"**Autonomous ok:** "
                         f"{'yes' if v.get('autonomous_ok') else 'no'}")
            ev = v.get("evidence")
            if isinstance(ev, list) and ev:
                lines.append("- **Evidence:**")
                lines.extend(f"  - {trunc(e, TITLE_TRUNC)}" for e in ev)
            lines.append("- **Options:**")
            lines.extend(render_options(v.get("options")))
        else:
            lines.append("- (ok envelope without a verdict object)")
    else:
        lines.append("- (no successful diagnosis yet)")
    if diag["total"]:
        lines.append(f"- Matched diagnoses: {diag['total']} "
                     f"({diag['ok']} ok, {diag['over_cap']} over-cap, "
                     f"{diag['failed']} failed)")
        if diag["last_error"]:
            lines.append(f"- Last failure: "
                         f"{trunc(diag['last_error'], ERR_TRUNC)}")
    lines.append("")

    # Acts
    lines.append(f"## Acts ({len(acts)})")
    lines.append("")
    if acts:
        for a in acts:
            parsed = jload(a["act"], None)
            if isinstance(parsed, dict) and ("verb" in parsed
                                             or "outcome" in parsed):
                lines.append(
                    f"- {a['at']} — task {a['task_id']} — "
                    f"`{parsed.get('verb', '?')}` → "
                    f"{parsed.get('outcome', '?')}"
                    + (f": {trunc(parsed.get('reason', ''), TITLE_TRUNC)}"
                       if parsed.get("reason") else ""))
            else:
                lines.append(f"- {a['at']} — task {a['task_id']} — "
                             f"{trunc(a['act'], RAW_TRUNC)}")
    else:
        lines.append("(none)")
    lines.append("")

    # Observations
    obs_total = sum(len(obs.get(tid, [])) for tid in ep["task_ids"])
    shown = min(obs_total, OBS_LIMIT)
    lines.append(f"## Observations (latest {shown} of {obs_total}, "
                 "by task membership)")
    lines.append("")
    if obs_total:
        seen = 0
        for tid in ep["task_ids"]:
            for o in obs.get(tid, []):
                if seen >= OBS_LIMIT:
                    break
                lines.append(f"- task {tid} · `{o['trigger']}` · "
                             f"`{o['signature']}` · {o['at']}")
                seen += 1
            if seen >= OBS_LIMIT:
                break
    else:
        lines.append("(none)")
    lines.append("")
    return "\n".join(lines)


def compose(conn):
    """(title, body) for every episode, DB order."""
    diags = diagnosis_rows(conn)
    obs_map = observation_map(conn)
    notes = []
    for ep in episode_rows(conn):
        # A diagnosis belongs to the episode by episode_id OR by the
        # verdict's cluster_key (NULL-episode rows are matched that way).
        matches = [d for d in diags
                   if d["episode_id"] == ep["id"]
                   or (d["verdict"] or {}).get("cluster_key")
                   == ep["cluster_key"]]
        diag = pick_diagnosis(matches)
        tasks = task_states(conn, ep["task_ids"])
        obs = {tid: obs_map.get(tid, []) for tid in ep["task_ids"]}
        body = render_body(ep, diag, acts_for(conn, ep["id"]), obs, tasks)
        notes.append((note_title(ep), body))
    return notes


# --------------------------------------------------------------------------


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Mirror foreman episodes into Trilium (ETAPI).")
    ap.add_argument("--db", type=Path,
                    default=Path(os.environ.get("FACTORY_DB", DEFAULT_DB)),
                    help="factory DB path (default: FACTORY_DB or "
                         "/var/lib/factory/factory.sqlite3)")
    ap.add_argument("--base-url",
                    default=os.environ.get("TRILIUM_BASE_URL", DEFAULT_BASE_URL))
    ap.add_argument("--mcp-json", type=Path, default=Path(DEFAULT_MCP_JSON))
    ap.add_argument("--dry-run", action="store_true",
                    help="print the notes that would be written; no ETAPI "
                         "calls (and no token resolution)")
    args = ap.parse_args()

    try:
        conn = open_db(args.db)
    except sqlite3.Error as e:
        print(f"foreman-journal: cannot open {args.db}: {e}", file=sys.stderr)
        return 1
    try:
        notes = compose(conn)
    finally:
        conn.close()

    if args.dry_run:
        print(f"foreman-journal: dry run — {len(notes)} episode note(s) "
              f"under {PARENT_CHAIN}/ (no ETAPI calls)")
        for title, body in notes:
            print(f"\n--- would write {PARENT_CHAIN}/{title} ---")
            print(body)
        return 0

    trilium = Trilium(args.base_url, resolve_token(args.mcp_json))
    try:
        parent = trilium.ensure_chain(PARENT_CHAIN)
    except (urllib.error.URLError, urllib.error.HTTPError, OSError,
            ValueError) as e:
        print(f"foreman-journal: Trilium unreachable at {args.base_url}: {e} "
              "(advisory — the DB is canonical, nothing is blocked)",
              file=sys.stderr)
        return 1

    created = updated = failed = 0
    for title, body in notes:
        try:
            note_id = trilium.find_note(parent, title)
            if note_id is None:
                trilium.create_note(parent, title, body)
                created += 1
                print(f"  created: {title}")
            else:
                trilium.put_content(note_id, body)
                updated += 1
        except (urllib.error.URLError, urllib.error.HTTPError, OSError,
                ValueError) as e:
            failed += 1
            print(f"  FAILED: {title}: {e}", file=sys.stderr)

    print(f"foreman-journal: {len(notes)} episode(s) — {created} created, "
          f"{updated} updated, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
