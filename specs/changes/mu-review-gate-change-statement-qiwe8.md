## Problem

The review gate (scripts/ai-review.sh) gives reviewers the diff, the changed files and the
invariants, and nothing that says what the change is for or what a correct result is. Reviewers
and author each infer the expected behaviour, so findings do not converge (spline-connect PR
#345: eleven gate runs; one expected text changed three times). Written up in
~/work/spline/handoffs/review-board-findings-2026-12-23.md.

## Approach

A change statement is a markdown file kept in the repo, one per bead, at
<statement.dir>/<bead-id>.md, where statement.dir and statement.id_pattern come from the
subject template (.ai-review.json). The gate finds the bead ids named in the branch's commit
messages, loads those files, checks their shape, and puts them in every reviewer prompt. A
subject that configures `statement` and has none for the branch is refused before the build.
A subject without `statement` in its template behaves exactly as today.

This is the first increment. Not in it: the spec-critic reading the statement, the independent
test author, the cross-run ledger, the convergence stop, orchestrate.sh changes.

## Acceptance criteria

1. With `statement` configured and no statement file for any bead id in the branch's commit
   messages, the gate exits non-zero before the build or any model call, and the message names
   the path it looked for and the sections the file needs.
   Source: handoff suggestion 1; AGENTS.md invariant 7 (fail fast, fail loud).
2. A statement file missing any of the sections Problem, Approach, Acceptance criteria, or
   with no numbered item under Acceptance criteria, is refused the same way, naming what is
   missing.
   Source: handoff suggestion 1.
3. With a well-formed statement, the single-shot reviewer prompt contains the statement text
   inside an untrusted-content fence, and an instruction to judge the diff against the
   numbered criteria and to report a disagreement with the statement itself as a finding
   marked STATEMENT.
   Source: handoff suggestion 1; operator: "reviewers should be given the problem description".
4. The chunked path's synthesis prompt carries the same statement and instruction.
   Source: same as 3; the chunked path already carries SPEC sections there.
5. A subject template with no `statement` key produces a prompt byte-identical to today's.
   Source: the spline-connect port and other subjects must not break on upgrade.
6. A template with `statement` present but dir or id_pattern empty is refused at preflight,
   like the existing spec.* fields. This holds with and without jq installed, and whatever
   order the objects come in: a field the `statement` object lacks is never answered from
   another object in the file.
   Source: existing subject_die behaviour for spec.dir / spec.id_pattern; AGENTS.md
   invariant 7 (a misconfiguration is a refusal to start).
7. The statement reaches convergence rounds 2 and later, not only round 1.
   Source: scripts/review-panel/consensus.sh carries only the first ```diff fence of the
   round-1 prompt into later rounds (line 92), so anything outside that fence is lost.

8. A fault in finding the statement is reported as that fault, at exit 2, and not as a
   missing statement: a statement.id_pattern that is not a valid regular expression is
   refused at preflight naming the field, and a failure to read the branch's commit
   messages names the range that could not be read.
   Source: AGENTS.md invariant 7 (report a fault as itself, name the thing that faulted).

## Amendments

- Criterion 7 added after reading consensus.sh, before any implementation: the round-1 prompt
  is not what later rounds see. The statement therefore rides inside the first fence, and has
  to be unable to close it.
- mu's own .ai-review.json does not get the `statement` entry in this change (operator,
  2026-12-23): the mechanism merges switched off, and a later one-line change turns it on
  once it has been tried on real mu branches. No criterion changes; criterion 5 is the one
  that covers mu until then.
- Criterion 6 widened and criterion 8 added after review board run 1 (PR #850, 2026-12-24).
  The no-jq template parser read past the end of the `statement` object and took a missing
  field from `spec`; the tests had only run the jq path. The board also found that an
  unreadable commit range and an invalid id_pattern were both reported as "no bead id".
