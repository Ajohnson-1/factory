# eval/fixtures — canned GitHub API shapes (S4, cybernetic plan A5/C2)

Each `*.json` is the ACTUAL canned body a factory-github unit test maps
(`source` in the sibling `.meta.json` names the test). Each `.meta.json`
lists the `required_key_paths` that shape must carry — the exact keys
`map_workflow_run_ids`, `map_jobs`, `map_commit_list_entries`,
`map_commit_files`, and `map_pr_file_names` read, with the same
presence-vs-null discipline (a running job ships `"conclusion": null`; the
key must still exist).

Why these live here, outside the crate's tests: factory-github's tests fail
when the MAPPING breaks, but they carry their fixtures compiled in — nobody
notices an upstream Actions API shape change until a task is already
stranded mid-run (`resolve_checks` treats a missing `jobs` array as an API
failure, which parks the task). `run_eval.py fixtures` (and `make eval`,
scheduled by the compose `factory-eval` service) asserts the same shapes
OFFLINE, on a schedule, before a task pays for the surprise: an API-shape
change must fail a scan here before it strands tasks (collapse risk C2:
"Actions API shape change" is a named fault-injection sequence; the
Checks-API denial was the environment surprise that motivated this).

Maintenance rule: when a factory-github test fixture changes shape, copy
the new canned body here and retune the meta's key list in the same PR —
the tests and this scan must drift together or the scan is lying.

Key-path syntax (implemented in `scripts/run_eval.py`): `a.b` nested keys,
`x[].k` every element of array `x` carries key `k` (key presence; null
values count), `x[0].k` the first element, bare `[]` the root is a
non-empty array.
