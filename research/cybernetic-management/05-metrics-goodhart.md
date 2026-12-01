# Metrics, Goodhart's Law, and Dashboard Blind Spots

Primary source: David Manheim, "Building Less Flawed Metrics: Dodging Goodhart
and Campbell's Laws", MPRA 90649 (2018),
https://mpra.ub.uni-muenchen.de/90649/1/MPRA_paper_90649.pdf (journal version:
*Patterns*, cell.com/patterns/fulltext/S2666-3899(23)00221-0). Also: CNA,
"Goodhart's Law: Recognizing and Mitigating the Manipulation of Measures"
(2022), https://www.cna.org/reports/2022/09/Goodharts-Law-Recognizing-Mitigating-Manipulation-Measures-in-Analysis.pdf;
Manheim & Garrabrant, "Categorizing Variants of Goodhart's Law" (2018).

## The four failure modes

Goodhart/Campbell ("when a measure becomes a target, it ceases to be a good
measure", Strathern's paraphrase) is actually **four distinct problems**:

1. **Regression-to-target collapse**: a metric correlated with the goal
   becomes a *weaker* signal once you condition on high metric values (among
   the tallest people, the best basketball players aren't the tallest).
   Selecting/acting on the top of the metric selects noise, not goal.
2. **Explicit Goodhart**: optimizing the metric changes the system so the
   correlation disappears (seating policy becomes the grade → grades stop
   measuring learning).
3. **Campbell (gaming)**: participants analyze the system and intentionally
   or unintentionally undermine the goal to hit the measure.
4. **Incoherent goals**: conflicting/unclear goals mean no metric captures
   them; the proxy chosen measures the convenient, not the important
   ("easy to measure is rarely the same as important" — Hubbard). Lines of
   code vs. code performing well.

## Less-flawed metric design

Process levers: insist on **goal coherence** first; structured discussion and
compromise (satisfice, don't optimize — Simon 1947); **causal forethought**
(theory of change: does the measured thing *cause* the goal?); **pre-gaming /
pre-mortem** (imagine how it will be gamed, patch the metric); **monitor
behaviors the metric incentivizes** over time — metrics drift as the system
adapts; second-order signals (repeat sales, satisfaction) reveal the
distortion.

Metric-feature levers, with trade-offs (desiderata: immediacy, simplicity,
fairness, non-corruptibility):

- **Diversification**: multiple metrics in tension are harder to game than one
  good one; any single metric implicitly puts unmeasured goals at 0%.
- **Secret metrics**: ungameable while secret; secrecy degrades with repeated
  use; hurts immediacy/trust.
- **Post-hoc specification**: metric/weights chosen after actions — gaming is
  punished, transparency preserved for the *process*; fairness risk.
- **Randomization**: random weights make gaming unprofitable and enable
  clean before/after evaluation of the metric itself.
- **Soft metrics**: human/peer judgment (and by extension model-judgment)
  catches sloppy-fast work that quantitative metrics reward; own gaming mode
  (currying favor).
- **Limiting metrics**: use as a satisficing threshold, not a maximization
  target — removes overoptimization pressure. Caveat (Shorrock's law of
  limits): *an efficiency limit becomes a target* (flight duty-hour caps →
  crews scheduled to the cap).
- **Abandoning measurement** where the honest system can't be measured —
  "what isn't measured isn't managed," but a mediocre premature metric is
  worse than none (Muller, *The Tyranny of Metrics*).

## Dashboard blind spots (video point 5)

- Dashboards collapse multifaceted issues into one number — the regression
  failure then selects noise at the top of the displayed ranking
  (PMC10376445, "Signaling and meaning in organizational analytics": workers
  alter behavioral *signaling* to meet situated goals — the measure becomes
  performance art).
- A dashboard is a sensor without an actuator if the viewer cannot correct
  what it shows; visibility ≠ regulation (cf. `01-feedback-loops-control.md`).
- Metrics on AI/ML systems fail the same way (Reliance on metrics is a
  fundamental challenge for AI, ScienceDirect S2666389922000563: recommender
  radicalization, teachers fired by an algorithm's metric).
