# Area: maintainability (scoring guide)

## Area

Every path. The maintainability reviewer applies this guide to all files
touched by the round's diff; the path-map rows above still match
independently, and a reviewer whose path map fires applies both this
guide and the matched area docs as hard rules. This is the ground truth
humans and agents consult for how maintainability is judged.

## Failure mode

The diff works, the checks go green, and the repo quietly becomes harder
to change: a second helper for something the repo already does, a shim
kept beside its replacement "for now", a parameter no caller sets, a
test that asserts nothing. None of these break today; all of them tax
every future change. Typical bad rounds add indirection without a second
caller, synonyms for existing names, and flexibility whose only consumer
is the abstraction itself.

## Scoring criteria

Criteria are public; each is judged against the diff's touched code
only. Examples are deliberately abstract — they describe shapes, not
files in this repo.

1. **Six-month maintainability over cleverness.** The next maintainer
   must read the code the way its author did.
   - Good: one obvious loop over a named list with one explicit branch.
   - Bad: a chained fold that builds a lookup mid-expression to save
     five lines, readable only by whoever wrote it this morning.
2. **Dead weight the diff introduces is deleted in the same commit** —
   dead code, dead comments, commented-out blocks, shims kept "just in
   case".
   - Good: the commit that lands the replacement also deletes the old
     helper it supersedes.
   - Bad: `legacyThing()` kept next to `thing()` with no caller in the
     tree, commented "remove after migration" with no migration date.
3. **Existing patterns are reused; no second convention.** Before
   accepting a new mechanism, find the one the repo already uses for
   this job; a second way to do the same thing is a permanent tax on
   every reader.
   - Good: new persistence code follows the repo's existing store layer,
     including its error handling.
   - Bad: one more module talking to the database directly because
     going through the layer looked slower for one call site.
4. **Naming consistent with the repo's vocabulary.** New code joins the
   domain's existing words; inventing a synonym splits the mental model.
   - Good: a new entity follows the name the surrounding module already
     uses for the same concept.
   - Bad: one diff calls the same concept three different things in
     three files.
5. **Complexity not paid for by unexercised flexibility.** Generic
   parameters, flags, hooks, and config knobs must have a caller using
   them today; otherwise the abstraction's cost is paid and its benefit
   banked by no one.
   - Good: a plain fixed-size read, because there is one caller and one
     size.
   - Bad: a generic wrapper with strategy and policy knobs every current
     caller leaves at the default.
6. **Tests readable as contracts.** Each test states a behavior a
   maintainer can check the code against; the test name and assertion
   together are the specification.
   - Good: a test named for the contract it pins ("apply rejects the
     event from the wrong state") asserting exactly that.
   - Bad: a test that only proves the call did not panic — it forbids no
     regression.

## Paths to skip

Pre-existing debt outside the diff: this reviewer never files findings
against untouched code, except debt the diff *makes worse* (the change
that deepens an existing mess is judged on the deepening). Prose style
and formatting handled by formatters. Behavior bugs and attack-surface
findings — they belong to the correctness and security reviewers; filing
one here is a scope violation, not a bonus.

## Evidence format

Every finding cites `file:line` **at the frozen head SHA** of the round
— a finding citing any other commit is discarded — names the criterion
above it violates, and names the evidence: the duplicate it duplicates,
the caller list that shows the dead weight or the unused knob, the
existing convention the new code bypasses. "Could be cleaner" without a
named duplicate, caller, or convention is a complaint, not a finding.

## Severity

The shared severity/class vocabulary applies unchanged; only
Blocking-tier findings (`class: blocking_defect` or
`severity: blocking`) keep the round open. A maintainability finding is
Blocking when the diff actively damages the codebase for its next
maintainer — a duplicated convention, dead weight that will rot, a test
that asserts nothing. Preference reads as `non_blocking_suggestion`.

## Weights are private

The criteria above are public; the scoring weights that combine them are
deliberately **unpublished**, so agents cannot game them. Criteria are
visible, weights are private: optimize for the criteria, not for a
guessed weighting, and a good change never needs to know how its points
were tallied.

## Criteria rotation

Weights and criteria rotate periodically; this guide is the stable part
— when a rotation changes what is judged, this document is updated with
it and remains the single ground truth.
