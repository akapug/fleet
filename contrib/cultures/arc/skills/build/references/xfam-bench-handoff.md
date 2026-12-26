# Cross-family hand-off on a tapped-out performance target

When one family has genuinely exhausted its ideas on a performance target, the next move is
not another round from the same family. A family that has run out of hypotheses tends to
produce a fourth variant of the third idea it already tried, and each round costs the same as
a round that could have come from a different set of priors.

## The hand-off

- **Hand over the SAME bench, unchanged.** The bench is the artefact that transfers, not the
  diagnosis. If the second family is given a rewritten or "cleaned up" bench, its number is
  not comparable with the first family's, and the comparison that justified the hand-off is
  gone. The second family's first job is to reproduce the first family's number on the
  unchanged bench; a number that does not reproduce is a finding about the bench.
- **Performance-first families before general ones.** The ordering is about fit, not rank:
  every family is an equal counterpart, and a family asked for a performance win is being
  asked for the thing it is best at.
- **Ask for the biggest win it can find, not for a tidy diff.** At this stage the question is
  whether a win exists at all. Politeness in the diff is a later problem, and asking for it
  first shrinks the search.
- **One family holds the bench at a time.** A hand-off is not a way to have two families
  optimising the same seam at once. Two families racing one bench produce numbers nobody can
  attribute, and they perturb each other's measurements.

## The distillation

When the second family finds a win, a careful family distils it into small commits a reviewer
can refuse one at a time. The winning idea is not landed as found. The distiller's job is to
separate the win from the scaffolding that found it, so each commit can be judged on its own
and any one of them can be dropped without taking the others with it.

This is the converge meld applied to implementations rather than designs: the first family and
the second family converge on a measured number, and the distiller converts the agreement into
commits the ordinary review and land path can carry.
