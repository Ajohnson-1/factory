# Ashby's Law of Requisite Variety

Primary source: F. Heylighen & C. Joslyn, "The Law of Requisite Variety",
Principia Cybernetica, https://pespmc1.vub.ac.be/REQVAR.html (referencing
Ashby, *An Introduction to Cybernetics*, 1956).

## The law

> "The larger the variety of actions available to a control system, the larger
> the variety of perturbations it is able to compensate."

Variety = number of distinct states a system can exhibit. Regulation is
**variety reduction**: disturbances (high variety) push the system's essential
variables away from the goal state (low variety); the regulator must block
that transmission. For perfect regulation, each distinct disturbance needs a
distinct counteraction, so:

```
V(E) ≥ V(D) − V(R) − K
```

V(E) = variety left in essential variables, V(D) = disturbance variety,
V(R) = regulator variety, K = variety destroyed by buffering. In active
regulation, **only variety can destroy variety**.

Two directions of the same budget:

- The regulator needs at least as much variety as the disturbances it faces.
- The regulator's **model** bounds what it can control: "a controller can only
  control something to the extent that it has sufficient internal variety to
  represent it."

Note the caveat: the strong popular formulation ("control system variety must
be ≥ perturbation variety") ignores buffering K — passive buffers/absorbers
can destroy variety without counteractions (a bacterium with two actions copes
with a complex environment). So the law is about **the whole regulatory
system**, including buffers and slack, not only about decision rules.

## Organizational failure modes

From the org-theory reading (Sage Handbook of Complexity & Management, ch.
"Complexity and Organization–Environment Relations: Revisiting Ashby's Law",
https://sk.sagepub.com/hnbk/edvol/hdbk_complexmanagement/chpt/complexity-organization-environment-relations-revisiting;
VSM diagnostics, https://organizational-development.github.io/topics/viable-system-model):

Organizations fail requisite variety in two symmetric ways:

1. **Bad attenuation** — ignoring signals the environment sends (variety
   destroyed before the regulator sees it): dashboards that collapse
   multifaceted reality into one number; policies that pretend a class of
   disturbances doesn't exist.
2. **Central overload** — trying to handle all variety centrally, overwhelming
   the center: everything escalates to one manager/approver, the regulator
   saturates, latency explodes, then signals get dropped (attenuation again,
   by exhaustion).

The design response is **variety engineering** (Schwaninger 2024,
https://onlinelibrary.wiley.com/doi/full/10.1002/sres.2964): match variety
budgets at each level — amplify the regulator's response variety (more
counteraction types, self-organizing local response) and attenuate the
disturbance variety meaningfully (classification, triage, tiering) so the
center only sees what needs center-level variety.

Also relevant: moving control **down** to where intervention happens is the
recommended way to avoid *pseudo-control* — the Taylorist separation of
control and execution creates regulators that cannot see, and workers who
cannot correct (IIASA RR-82-45,
https://pure.iiasa.ac.at/id/eprint/1565/1/RR-82-45.pdf).

## The counting form (video, ch. 11)

Ashby's *An Introduction to Cybernetics* (1956), model = disturbances D →
regulator R → outcomes E. Variety = number of distinguishable states. The
video's arithmetic (its point: control is "an exact match between the number
of problems that can happen and your structural capacity to check and solve
them", not executive willpower):

- 10 distinct crisis states, 10 effective counteractions → residual outcome
  variety 0: every disturbance neutralized.
- 10 disturbances, monitoring/response capacity for 6 → **exactly 4 problem
  states are mathematically guaranteed unmanaged** — failure is certainty,
  not bad luck.
- 15 responses for 10 disturbances → **structural slack**: a buffer that
  absorbs volatility without saturating regulator bandwidth.

Caveats the video itself stresses: real threats differ in likelihood and
damage (not uniform states); requisite control shifts with technology;
regulation succeeds by *preventing harmful consequences*, not by eliminating
disturbances.

Two strategy families for feasibility (ch. 12), each with a failure mode of
its own:

- **Keep chaos out (attenuate/buffer):** physical barriers, extra inventory
  reserves, strict standard rules. Failure mode: insulating too well blinds
  the organization to real environment changes.
- **Boost capacity to absorb (amplify):** widen the action set leaders may
  take, **give frontline workers direct decide-on-the-spot authority**,
  install earlier sensors, write rules that adapt automatically. Failure
  mode: internal complexity overwhelms the regulator itself.

## Law of Requisite Complexity — two additional collapse modes

Boisot & McKelvey extended Ashby: internal **complexity** (not just action
count) must match external complexity for effective adaptation
(https://en.wikipedia.org/wiki/Variety_(cybernetics); Sage Handbook ch.
citing Boisot & McKelvey). The video's Timberborn illustrations (ch. 13):

- **Collapse through internal blindness:** the internal model is too simple
  to categorize a *novel* disturbance; it is misclassified as a familiar one
  and processed straight into the core. The floodgate rule "water drops →
  close gates" handles droughts but traps a **bad tide** (toxic polluted
  water) in the reservoir — the colony dies not for lack of dams but because
  the rules couldn't *distinguish* the state. Silent drain of vital signs
  while the dashboard shows "drought handled".
- **Collapse through regulation-cost exhaustion (resource starvation):**
  every sense-decide-respond act costs energy; when operating the regulatory
  machinery costs more than the core operation produces, margins go negative
  and the system **starves rather than being attacked**. Timberborn: harvest
  carrots, never build pumps (regulation infrastructure), die of thirst —
  a "negative flywheel".

So under requisite complexity there are three distinct collapses: variety
shortfall (capacity ran out), blindness (classification too coarse), and
regulation cost exceeding production (control too expensive to sustain).

Applying the law mechanically ("just add counteractions") is critiqued —
Poulis & Poulis, *Academy of Management Review* 41(3), 2016, "Problematizing
fit and survival" — complexity misalignment means more regulator variety can
itself become a source of failure (the regulator's own states become new
disturbances). Every added regulator response must itself be regulated.
