# Timberborn as a Management Cybernetics Lab

Source: `transcript.md` (the video's four "Rex plays" exercises plus the VSM
mapping chapters). Timberborn (Kinda Fantastic) — "a citybuilder where you
command a society of hyper-intelligent beavers surviving in a post-
apocalyptic wasteland. Instead of fighting monsters, your real enemy is the
environment": dams, aqueducts, mechanical power grids storing water before
droughts wipe out the colony. Chosen because the game "is about managing
flows" — "just like a modern executive routes data, you use automated
floodgates and sluices to channel water without constantly micromanaging the
river."

## Exercise 1 — Manual micromanagement (ch. 6)

Constraints: no linking any water sensor/logic gate/automation to floodgates;
dams may only be floodgates; build a multi-tier dam network of dozens of gates
across a river basin, then survive a drought while adjusting **every gate
height by hand, one by one, in real time at max game speed**.
Feel target: the threshold "where human processing capacity breaks down under
environmental volatility" — the strategic planner becomes a frantic
firefighter. Paper bureaucracy fails identically: report-up/command-down is
slower than the water ("by the time a report reaches top management … the
flawed waters have already drowned the colony").

## Exercise 2 — Lean/no-buffer collapse (ch. 10)

Constraints: no dams, levees, reservoirs, or storage of any kind — live
hand-to-mouth on instantaneous flow. "On paper, the ultimate lean operation":
no heavy infrastructure, no regulatory machinery, full workforce free.
Mechanism: **buffers exist to convert sudden spikes into manageable delays,
buying leadership time to adjust before vital signs drop**; strip them and
the delay between shock and total collapse shrinks to zero. The video's
real-world anchor: the 2021 hack of a Dutch supermarket chain left no fresh
produce for days — JIT taken literally. This is the "Law of Requisite
Complexity" collapse setup preceding the Ashby chapter.

## Exercise 3 — Single-metric dashboard trap (ch. 14)

Constraints: manage the colony by exactly one KPI — **carrot harvest yield
per day**; optimize everything for it. The metric "manufactures a fatal
second-order blind spot": roads reconfigured for farm hauling, all beavers on
farming, carrot number green — and no water infrastructure, so the drought
arrives into a colony that looked like peak performance. "Silent
self-inflicted collapse": green dashboards at the moment of death (connects
`05-metrics-goodhart.md` and `09-second-order-cybernetics.md`).

## Exercise 0 premise — the bad tide (ch. 13)

The rule "if water drops, close the gates to hold supply" works through every
standard drought, then the environment introduces a **bad tide** (toxic
polluted water): the too-simple internal model treats poison as routine
drought and stores it in the main reservoir — crops poisoned, drinking water
contaminated, colony dead. "Failing not from a lack of physical dams, but
because your internal rules were too simple to see what was actually
happening."

## VSM mapping of the game (ch. 8)

| VSM | Timberborn |
| --- | --- |
| S1 operations | self-contained production hubs: farming district, lumberjack outpost, engine block |
| S2 coordination | distribution posts, route priorities, power-shaft connectors, automated logic gates / floodgate thresholds |
| S3 control | labor allocation panel, district workplace priorities, building toggle states |
| S3\* audit | the player manually inspecting one bakery or water tank — actual inventory and worker status, not the global top-bar totals |
| S4 intelligence | cycle-forecasting UI, disaster/drought prediction timers, higher-tier science/R&D unlocks |
| S5 policy | faction identity (Folk Tales vs Iron Teeth) and the run's strategic blueprint: ecocentric natural irrigation and windmills vs bioreactor/automation industrialism |
| Recursion | an S1 hub can itself contain the full five systems; the whole colony can be one S1 unit of a larger system |
