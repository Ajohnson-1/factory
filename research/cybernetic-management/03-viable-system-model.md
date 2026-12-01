# Stafford Beer's Viable System Model (VSM)

Sources: Beer, *Brain of the Firm* (https://ia800706.us.archive.org/31/items/brain-of-the-firm-reclaimed-v-1/Brain%20of%20the%20Firm%20-%20Stafford%20Beer.pdf) and *The Heart of Enterprise*; https://organizational-development.github.io/topics/viable-system-model (with an explicit evidence-quality caveat); https://viable-systems.github.io/vsm-docs/overview; https://sk.sagepub.com/ency/edvol/download/organization/chpt/viable-system-model.pdf.

Honesty note carried from the source: VSM is internally coherent and derived
from cybernetics, but has **weak empirical validation** as a predictive model.
Use it as a diagnostic checklist for *why responses are slow, why everything
escalates, and why self-management fails* — not as a law.

## The five functions

Any viable (self-maintaining) organization must perform all five:

- **S1 — Operations**: the units doing the primary work and producing value.
  Each S1 unit is itself a viable system.
- **S2 — Coordination**: damping oscillation and conflict *between* S1 units —
  schedules, standards, shared protocols, resource calendars. Anti-oscillatory,
  **not** commanding. Weak S2 = units tripping over each other, or every
  inter-unit conflict escalating to S3.
- **S3 — Control**: day-to-day management of the whole: resource allocation,
  accountability, synergy. "Inside and now."
- **S3\* — Audit**: sporadic **direct inspection of S1 that bypasses the
  normal reporting line**. Without it, S3 knows only what S1 chooses to
  report. Corrosion mode: audit experienced as punitive → the channel lies.
- **S4 — Intelligence**: "outside and forward" — environment scanning,
  adaptation, strategy. Chronically starved by S3 ("today's numbers crowd out
  tomorrow's adaptation").
- **S5 — Policy**: identity, purpose, values; balances S3 (now) against S4
  (future). A board that only reviews quarterly numbers has collapsed S5 into
  S3 — nobody holds identity, and the environment will surprise it.

## From the video (transcript ch. 7–9) — channel design and escalation

- **Viability vs efficiency** is Beer's central criterion (1972/1979/1985
  texts): *"an efficient organization might use its resources economically
  under familiar stable conditions, yet become completely incapable of
  functioning the moment the environment suddenly shifts."* A viable
  organization preserves identity and core operations while **fluidly
  altering behavior** in response to shocks; viability is a *stricter*
  long-run criterion than efficiency.
- **Channel capacity is the design object.** Information must move fast and
  in useful enough form to support *immediate corrective action*; intelligent
  filtering keeps the executive from drowning — but **excessive filtering
  conceals critical disturbances** (the dashboard blind spot, see
  `09-second-order-cybernetics.md`).
- **Algedonic channels**: Beer's specialized escalation routes for
  existential shocks — high-priority alerts that **completely bypass the
  ordinary reporting layers** the moment systemic tolerances are breached.
  This is the mechanism, not a metaphor: every threshold breach class needs
  a pre-built bypass path to the apex.
- **Feedback ≠ command.** The design "carefully distinguishes a raw feedback
  signal from a command": measurements are interpreted against explicit
  tolerances, and **any chosen response must itself be audited for
  unexpected consequences** requiring further adjustment. (The video also
  restates the source's honesty caveat: VSM is a diagnostic/organizing
  framework, not a validated engineering formula; identifying missing
  functions still requires contextual judgment.)
- **Recursion's purpose** (ch. 8): neither unrestricted decentralization nor
  universal central control, but *empowered local decision-making plus
  sufficient integration to preserve collective coherence*.
- The video's Timberborn mapping is in `08-timberborn-analogy.md`.

## Core principles

- **Recursion**: the same five systems must exist at every level (task,
  factory, portfolio). A function missing at a level *is the diagnosis*.
- **Autonomy within cohesion**: S1 units get maximum autonomy consistent with
  the whole remaining viable. Centralizing past that point destroys local
  variety-handling capacity (ties to `02-requisite-variety.md`: central
  overload).
- **Variety engineering** runs through all channels: each interface amplifies
  and attenuates variety (S2 attenuates inter-unit variety via standards; S3
  amplifies central response via resource pools).

## Diagnostic questions (verbatim from source, adapted)

- Which units are genuinely S1 — producing value, not supporting it?
- Is there a real S2, or do units coordinate by escalating to a manager?
- Does S3 dominate S4? (Almost always yes.)
- Does S3\* exist, or does leadership see only filtered reports?
- Is S5 doing identity work, or has it collapsed into S3?
- At which recursion level is a function missing?

## Software-org reading

Platform teams are S2 when they provide standards that reduce inter-team
friction — and become bottlenecks when misused as S3 command. Naming which one
is intended settles coordination arguments (source's software example; cf.
Team Topologies). The S2/S3 distinction transfers directly to automated
orchestration: coordination machinery (scheduling, standards, dedupe,
protocols) must not silently turn into command machinery (approving/deciding
work content), and vice versa.
