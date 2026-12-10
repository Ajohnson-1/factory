#!/usr/bin/env python3
"""One-way mirror of the factory's canonical docs into the Obsidian vault.

The vault (/home/factory/vault-stack/vault by default) is the read surface
synced to devices over self-hosted LiveSync (`make push-vault`); the repo
docs are canonical. This script copies managed .md trees repo -> vault:

    docs/          -> factory/docs/
    review-guide/  -> review-guide/
    research/      -> factory/research/
    plans/         -> factory/plans/
    RewritePlan.md -> factory/rewrite-plan.md

Safety rules (the vault is edited on devices, so it is never blindly
overwritten):

- A managed vault note that is missing is (re)created.
- A note still matching what the last sync wrote is overwritten when the
  repo copy changed.
- A note edited in place since the last sync (Obsidian device, or a
  `mirror` pull) is SKIPPED and reported — never clobbered. Annotations
  belong in new vault notes, not edits to mirrored ones.
- The first run has no state: differing existing notes are adopted (the
  repo is canonical) and reported as `adopted`.
- Vault-only notes (knowledge/, repos/, hand-written overviews) and files
  whose repo source disappeared are never touched or deleted.

State lives in <repo>/.vault-sync-state.json (gitignored): vault-relative
path -> sha256 of the content the last sync wrote.

Run via `make sync-vault` (container — the host rule applies); the repo is
mounted path-identically and the vault at /vault.
"""

import argparse
import hashlib
import json
import shutil
import sys
from pathlib import Path

MAPPINGS = [
    ("docs", "factory/docs"),
    ("review-guide", "review-guide"),
    ("research", "factory/research"),
    ("plans", "factory/plans"),
]
SINGLE_FILES = [("RewritePlan.md", "factory/rewrite-plan.md")]
STATE_FILE = ".vault-sync-state.json"


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def main() -> int:
    ap = argparse.ArgumentParser(description="Mirror factory repo docs into the Obsidian vault.")
    ap.add_argument("--vault", required=True, type=Path, help="vault directory (container path: /vault)")
    ap.add_argument("--repo", type=Path, default=Path.cwd(), help="repo root (default: cwd)")
    args = ap.parse_args()

    repo, vault = args.repo.resolve(), args.vault.resolve()
    if not vault.is_dir():
        print(f"sync-vault: vault not found at {vault}", file=sys.stderr)
        return 1

    state_path = repo / STATE_FILE
    try:
        state = json.loads(state_path.read_text())
    except FileNotFoundError:
        state = {}

    copied, updated, adopted, unchanged, skipped = [], [], [], [], []

    def consider(src: Path, vault_rel: str):
        data = src.read_bytes()
        dst = vault / vault_rel
        h = sha256(data)
        if not dst.exists():
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(src, dst)
            state[vault_rel] = h
            copied.append(vault_rel)
            return
        dst_h = sha256(dst.read_bytes())
        if dst_h == h:
            state[vault_rel] = h
            unchanged.append(vault_rel)
            return
        recorded = state.get(vault_rel)
        if recorded is None:
            # First sync, no state: the repo is canonical, adopt the vault copy.
            shutil.copyfile(src, dst)
            state[vault_rel] = h
            adopted.append(vault_rel)
        elif recorded == dst_h:
            # Vault still matches what we last wrote: repo changed, update.
            shutil.copyfile(src, dst)
            state[vault_rel] = h
            updated.append(vault_rel)
        else:
            # Edited in the vault since our last write: never clobber.
            skipped.append(vault_rel)

    for rel, vault_rel in MAPPINGS:
        root = repo / rel
        if not root.is_dir():
            continue
        for src in sorted(root.rglob("*.md")):
            if src.is_file():
                consider(src, f"{vault_rel}/{src.relative_to(root).as_posix()}")

    for src_rel, vault_rel in SINGLE_FILES:
        src = repo / src_rel
        if src.is_file():
            consider(src, vault_rel)

    state_path.write_text(json.dumps(state, indent=1, sort_keys=True) + "\n")

    print(f"sync-vault: {len(copied)} copied, {len(updated)} updated, {len(adopted)} adopted, "
          f"{len(unchanged)} unchanged, {len(skipped)} skipped (vault-edited)")
    for label, items in (("copied", copied), ("updated", updated), ("adopted", adopted),
                         ("skipped", skipped)):
        for it in items:
            print(f"  {label}: {it}")
    if skipped:
        print("skipped notes differ from the repo: move annotations to new vault notes, "
              "or delete the vault copy to re-adopt the repo version", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())