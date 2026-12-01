# Algorithmic Management

Sources: OECD, "How widespread is algorithmic management in workplaces?"
(2025), https://www.oecd.org/en/publications/how-widespread-is-algorithmic-management-in-workplaces_cda7a114-en/full-report.html;
EU JRC, "Algorithmic Management" (2021),
https://publications.jrc.ec.europa.eu/repository/bitstream/JRC124874/JRC124874_01.pdf;
EU commission study KE-01-25-099-EN (2024),
https://employment-social-affairs.ec.europa.eu/document/download/f82f1939-8e32-4f6f-a5ba-933bb5445940_en;
ScienceDirect topic-modeling review S0268401225001264 (2025).

## Definition

Algorithmic management: **use of technological tools to fully or partially
automate tasks traditionally carried out by human managers** — including
collection/analysis of worker data, and direction, evaluation, and discipline
of the workforce (OECD 2025). The JRC framework distinguishes it from
*algorithmic assistance*: management is algorithmic when the algorithm
allocates tasks, evaluates, and enforces, not merely informs.

Core mechanics observed empirically (JRC, EU study):

- **Data collection and monitoring** as the foundation: rosters, task
  assignment, and evaluation flow through the system's telemetry.
- **Direction**: work tasks and schedules allocated automatically by the
  system (app assigns the gig, dashboard assigns the ticket).
- **Evaluation**: continuous scoring, often opaque to the managed.
- **Discipline**: automated consequences (ranking, access loss, throttled
  work supply) with weak appeal channels.

Known failure modes from the literature:

- **Opacity + accountability gap**: the managed cannot see the rule that
  judges them, so they optimize signals instead of goals (connects to
  `05-metrics-goodhart.md`); no one owns the error when the metric is wrong
  ("well-loved teachers fired by an algorithm").
- **Perverse incentives at scale**: gaming, signal management, burnout under
  limits-used-as-targets (Shorrock).
- **Contestation**: workers develop counter-strategies ("algoactivism",
  Information Systems Research 2024) — any managed population evolves to
  exploit the scoring system, including AI populations.
- **The human managers above it get managed too**: dashboards become the
  boss; judgment is displaced by whatever the system measures.

## The cybernetics link (video point 6)

Algorithmic management is cybernetic management implemented in software: the
platform is the regulator (sensor = monitoring, comparator = scoring rules,
actuator = allocation/discipline). Understanding feedback loops, requisite
variety, and metric failure is prerequisite to understanding what these
systems do to an organization — including when the "workers" are agents.
Where an AI factory is the managed population, every Goodhart dynamic applies
with shorter latency: agents read their evaluation criteria (prompts, review
contracts, budgets) and can adapt to them within one run.
