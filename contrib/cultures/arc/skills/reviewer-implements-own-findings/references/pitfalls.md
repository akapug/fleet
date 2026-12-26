# reviewer-implements-own-findings: pitfalls

Read this when you review a review, or a cure went wrong and you want the known failure list. Moved verbatim from SKILL.md (CHANGELOG.md, Unreleased); SKILL.md keeps the steps and the hard rules.

## From SKILL.md: Pitfalls

## Pitfalls

- Parking a REVERSIBLE lane on "no reviewer available" instead of taking the
  ladder above.
- Calling a read input-only because of its model's name: every model is
  provisional and its non-author read binds unless `review_policy.never_review_models`
  disqualifies it based on its earned outcome record.
- Stepping down to a weaker model solely because one credential hit a rate limit;
  route through another credential or seat instead.
- Sending a vague fix recipe instead of a committed PATCH cure or the exact
  MELD-DIFF diff in the pair meld with its message id in the evidence.
- Mistaking prose for the typed diff
  receipt: prose proves no cure, including on historical FIXes.
- Committing a MELD-DIFF cure instead of letting the author apply the diff.
- Sending every finding back to the original author regardless of mode.
- Pushing a PATCH cure branch, or committing it on the shared checkout.
- Patching a DESIGN finding instead of melding it.
- Letting hot context justify unrelated refactors.
- Landing a composed tip that every one of its authors has already read.
