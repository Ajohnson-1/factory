#!/usr/bin/env python3
"""Mirror files into Trilium (ETAPI), edit-safe. Replaces the Obsidian-vault
mirror (`scripts/sync_vault.py`, retired 2026-12-11): Trilium
(http://192.168.0.172:8080) is now the memory/notes backend.

Default mappings (repo is canonical for these; Trilium is the read surface
for humans and agents):

    docs/          -> factory-docs/docs/
    review-guide/  -> factory-docs/review-guide/
    research/      -> factory-docs/research/
    plans/         -> factory-docs/plans/
    RewritePlan.md -> factory-docs/RewritePlan.md
    ~/.omp/agent/memories/ -> omp-memory/   (omp `local` backend artifacts,
                                             mirrored; local files stay the
                                             pipeline's output)

`--import-dir SRC DEST` adds a one-time canonical import (SRC tree ->
DEST book chain, DEST may contain '/'); used to move ~/notes/ and the
vault-only notes into Trilium. Canonical trees are written directly in
Trilium afterwards (MCP tools), not re-synced from disk.

Storage form: every file becomes a Trilium *code* note (mime by extension,
.md -> text/markdown). Verified 2026-12-11: code notes round-trip bytes
exactly over ETAPI, while text notes store HTML (MCP markdown is
normalized on read-back), which would break hash-based edit safety.

Safety rules (same contract as the retired vault sync):

- A managed note that is missing is (re)created.
- A note still matching what the last sync wrote is overwritten when the
  source changed.
- A note edited in Trilium since the last sync is SKIPPED and reported —
  never clobbered.
- First sync with no state: differing existing notes are adopted (source
  is canonical) and reported as `adopted`.
- Notes whose source disappeared are never touched or deleted.

State lives in <repo>/.trilium-sync-state.json (gitignored):
dest-relative path -> {noteId, sha256 of content last written}.

Auth: TRILIUM_ETAPI_TOKEN env, else the trilium server's Authorization
header from the host mcp.json (--mcp-json, default
/home/factory/.omp/agent/mcp.json — the same file factory-github reads
for the gist token). Base URL: TRILIUM_BASE_URL env or
http://192.168.0.172:8080.

Run via `make sync-trilium` (container, host network — the host rule
applies); the repo and the omp memories tree are mounted path-identically,
mcp.json read-only at its host path.
"""

import argparse
import hashlib
import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

STATE_FILE = ".trilium-sync-state.json"
DEFAULT_BASE_URL = "http://192.168.0.172:8080"
DEFAULT_MCP_JSON = "/home/factory/.omp/agent/mcp.json"
DEFAULT_MEMORIES = "/home/factory/.omp/agent/memories"

# repo-relative source dir -> dest book chain under root
MAPPINGS = [
    ("docs", "factory-docs/docs"),
    ("review-guide", "factory-docs/review-guide"),
    ("research", "factory-docs/research"),
    ("plans", "factory-docs/plans"),
]
SINGLE_FILES = [("RewritePlan.md", "factory-docs/RewritePlan.md")]

MIME_BY_EXT = {
    ".md": "text/markdown",
    ".sh": "text/x-shellscript",
    ".py": "text/x-python",
    ".json": "application/json",
    ".toml": "text/x-toml",
    ".txt": "text/plain",
}


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def resolve_token(mcp_json: Path) -> str:
    env = os.environ.get("TRILIUM_ETAPI_TOKEN", "").strip()
    if env:
        return env
    data = json.loads(mcp_json.read_text())
    server = data.get("mcpServers", {}).get("trilium", {})
    token = server.get("headers", {}).get("Authorization", "").strip()
    if not token:
        raise SystemExit(f"sync-trilium: no trilium Authorization in {mcp_json} "
                         "and TRILIUM_ETAPI_TOKEN unset")
    return token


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
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                payload = resp.read()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            raise SystemExit(f"sync-trilium: {method} {path} -> HTTP {e.code}: "
                             f"{e.read()[:300]!r}") from e
        if not payload:
            return None
        try:
            return json.loads(payload)
        except ValueError:
            return payload.decode("utf-8", "replace")

    def children(self, note_id: str) -> list:
        # ETAPI has no /children route: GET the note, then fetch each
        # id in childNoteIds (verified against 192.168.0.172:8080).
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
        return got["note"]["noteId"]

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

    def create_file_note(self, parent_id: str, title: str, data: bytes) -> str:
        mime = MIME_BY_EXT.get(Path(title).suffix, "text/plain")
        got = self._req("POST", "/etapi/create-note", {
            "parentNoteId": parent_id, "title": title, "type": "code",
            "mime": mime, "content": data.decode("utf-8"),
        })
        return got["note"]["noteId"]

    def note_content(self, note_id: str):
        return self._req("GET", f"/etapi/notes/{note_id}/content", raw=True)

    def put_content(self, note_id: str, data: bytes) -> None:
        self._req("PUT", f"/etapi/notes/{note_id}/content", body=data, raw=True)


class Syncer:
    def __init__(self, trilium: Trilium, state: dict):
        self.t = trilium
        self.state = state
        self.copied, self.updated, self.adopted = [], [], []
        self.unchanged, self.skipped = [], []

    def consider(self, src: Path, dest_key: str, parent_id: str, title: str):
        data = src.read_bytes()
        h = sha256(data)
        entry = self.state.get(dest_key)
        note_id = entry.get("noteId") if entry else self.t.find_note(parent_id, title)
        if note_id is None:
            note_id = self.t.create_file_note(parent_id, title, data)
            self.state[dest_key] = {"noteId": note_id, "sha256": h}
            self.copied.append(dest_key)
            return
        current = self.t.note_content(note_id)
        if current is None:  # note vanished (deleted in Trilium): recreate
            note_id = self.t.create_file_note(parent_id, title, data)
            self.state[dest_key] = {"noteId": note_id, "sha256": h}
            self.copied.append(dest_key)
            return
        current_h = sha256(current if isinstance(current, bytes)
                           else str(current).encode())
        if current_h == h:
            self.state[dest_key] = {"noteId": note_id, "sha256": h}
            self.unchanged.append(dest_key)
        elif entry is None:
            # First sync, no state: source is canonical, adopt.
            self.t.put_content(note_id, data)
            self.state[dest_key] = {"noteId": note_id, "sha256": h}
            self.adopted.append(dest_key)
        elif entry.get("sha256") == current_h:
            # Trilium still matches what we last wrote: source changed, update.
            self.t.put_content(note_id, data)
            self.state[dest_key] = {"noteId": note_id, "sha256": h}
            self.updated.append(dest_key)
        else:
            # Edited in Trilium since our last write: never clobber.
            self.skipped.append(dest_key)

    def mirror_tree(self, src_root: Path, dest_chain: str):
        if not src_root.is_dir():
            return
        for src in sorted(p for p in src_root.rglob("*") if p.is_file()):
            rel = src.relative_to(src_root).as_posix()
            parent = self.t.ensure_chain(dest_chain + "/" + str(Path(rel).parent)
                                         if str(Path(rel).parent) != "." else dest_chain)
            self.consider(src, f"{dest_chain}/{rel}", parent, src.name)

    def report(self, label: str):
        print(f"{label}: {len(self.copied)} copied, {len(self.updated)} updated, "
              f"{len(self.adopted)} adopted, {len(self.unchanged)} unchanged, "
              f"{len(self.skipped)} skipped (edited in Trilium)")
        for name, items in (("copied", self.copied), ("updated", self.updated),
                            ("adopted", self.adopted), ("skipped", self.skipped)):
            for it in items:
                print(f"  {name}: {it}")
        if self.skipped:
            print("skipped notes differ from the source: move annotations to new "
                  "Trilium notes, or delete the Trilium note to re-adopt the "
                  "source version", file=sys.stderr)


def main() -> int:
    ap = argparse.ArgumentParser(description="Mirror files into Trilium (ETAPI).")
    ap.add_argument("--repo", type=Path, default=Path.cwd(),
                    help="repo root for state + default mappings (default: cwd)")
    ap.add_argument("--base-url", default=os.environ.get("TRILIUM_BASE_URL", DEFAULT_BASE_URL))
    ap.add_argument("--mcp-json", type=Path, default=Path(DEFAULT_MCP_JSON))
    ap.add_argument("--memories", type=Path, default=Path(DEFAULT_MEMORIES),
                    help="omp memories tree to mirror under omp-memory/")
    ap.add_argument("--no-memories", action="store_true",
                    help="skip the omp-memory mirror")
    ap.add_argument("--import-dir", action="append", nargs=2, metavar=("SRC", "DEST"),
                    help="one-time import: SRC tree -> DEST book chain (repeatable)")
    args = ap.parse_args()

    repo = args.repo.resolve()
    trilium = Trilium(args.base_url, resolve_token(args.mcp_json))

    state_path = repo / STATE_FILE
    try:
        state = json.loads(state_path.read_text())
    except FileNotFoundError:
        state = {}

    syncer = Syncer(trilium, state)

    mappings = list(MAPPINGS)
    if not args.no_memories:
        mappings.append((str(args.memories), "omp-memory"))
    for rel, dest in mappings:
        root = Path(rel) if Path(rel).is_absolute() else repo / rel
        syncer.mirror_tree(root, dest)

    for src_rel, dest in SINGLE_FILES:
        src = repo / src_rel
        if src.is_file():
            parent = trilium.ensure_chain("/".join(dest.split("/")[:-1]))
            syncer.consider(src, dest, parent, src.name)

    for src, dest in (args.import_dir or []):
        syncer.mirror_tree(Path(src), dest)

    state_path.write_text(json.dumps(state, indent=1, sort_keys=True) + "\n")
    syncer.report("sync-trilium")
    return 1 if syncer.skipped else 0




if __name__ == "__main__":
    sys.exit(main())
