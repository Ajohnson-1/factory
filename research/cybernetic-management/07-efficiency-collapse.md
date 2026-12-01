# Why Efficient Organizations Collapse Under Pressure

Sources: Perrow, *Normal Accidents* (1984) and follow-ups: Rijpma 1997/2003
Wiley (https://onlinelibrary.wiley.com/doi/abs/10.1111/1468-5973.00033,
https://onlinelibrary.wiley.com/doi/full/10.1111/1468-5973.1101007);
"Normal Cyber-Crises" (Springer 2023); Fukushima root-cause study
(MDPI Symmetry 13(3):414, 2021); slack framework (Reliability Eng. &
System Safety 2016, S0951832016309887); operational/financial slack and
safety (J. Operations Mgmt 52, 2017); "Tight coupling and temporal
compression" (GJETA 2023).

## Normal Accident Theory (Perrow)

Two system properties determine accident proneness:

- **Complexity**: many interacting, non-linear subsystems; causes invisible
  to operators.
- **Tight coupling**: processes interdependent with little time, buffer, or
  slack between them; a failure in one propagates quickly, unavoidably, and
  in unpredictable sequences; **temporal compression** — the intervals for
  recognizing, diagnosing, and responding shrink as speed-pressure rises.

In complex + tightly coupled systems, multiple small independent failures
interact into a system accident that is *normal*: structurally inevitable,
not an anomaly. The "high reliability" counter-position (HRT) says such
accidents are not inevitable — organizations can practice mindful
attention, deference to expertise, and tolerance for slack (Weick/Sutcliffe).
The synthesis (Rijpma): reliability comes from **reducing complexity and
coupling where possible, and buying resilience capacity where not**.

## Efficiency vs. resilience

The collapse mechanism the video points at: the optimizations that maximize
efficiency are precisely the ones that remove the system's variety-handling
capacity:

- **Slack/buffer removal** (lean, JIT, utilization near 100%): slack absorbs
  variability; zero-slack systems propagate every perturbation. Empirical:
  operational slack mitigates safety incidents under adverse market
  conditions; JIT trades occasional vulnerability for constant cost.
- **Stripping "unused" response mechanisms** (Meadows' leverage-point
  observation): redundant/emergency loops look wasteful while idle, so they
  get cut — and the survivable range narrows invisibly until an impact
  arrives that only they could handle.
- **Utilization pressure** = tight coupling across time: at high utilization
  there is no time reserve to diagnose before propagating (temporal
  compression).
- **Efficiency metrics cause it behaviorally**: a KPI for utilization or
  throughput *is* a coupling-tightening actuator (see `05-metrics-goodhart.md`).

## Defenses the literature supports

- **Decouple**: add buffers/queues between stages, allow async/loose coupling
  so local failures stop instead of cascading (Fukushima lesson: restore
  decoupling and manual override during station blackout).
- **Loosen time coupling**: deadlines with float, retry windows, pause
  states — give the diagnosing loop time before the propagating actuator
  fires.
- **Keep dormant response mechanisms**: manual takeover, kill switches,
  degraded modes — and *periodically exercise them*, because untested
  emergency loops fail exactly when needed (HRT practice).
- **Distribute diagnosis**: deference to expertise at the point of failure,
  not to the dashboard at the center (connects to `02-requisite-variety.md`
  pseudo-control).
- **Complexity budget**: fewer interacting moving parts beats cleverer ones;
  every new component is a new potential accident sequence (Poulis & Poulis).
