#!/bin/sh
# statement.sh — the change statement a branch carries for its reviewers
# (mu-review-gate-change-statement-qiwe8). Sourced by scripts/ai-review.sh and by
# scripts/tests/review-statement-test.sh; defines functions only.
#
# A change statement is a markdown file, one per bead, with three sections:
#
#   ## Problem              what is wrong or missing, in the reader's terms
#   ## Approach             how this change addresses it, and what it leaves out
#   ## Acceptance criteria  numbered; each says what must be true and where that
#                           expectation comes from (spec section, runbook, code)
#
# Reviewers judge the diff against it. Without one, each reviewer and the
# author infer what "correct" means separately, and the findings do not
# converge (spline-connect PR #345).

# The sections a statement must have, in the order they are reported.
STATEMENT_SECTIONS='Problem|Approach|Acceptance criteria'

# statement_validate: statement text on stdin. Prints one line per problem and
# returns 1 if there is any; prints nothing and returns 0 for a usable one.
# A section is its "## <name>" heading (case as written above) up to the next
# "## " heading, and needs at least one non-blank line. Acceptance criteria
# also needs one line that starts with a number and a dot.
statement_validate() {
  awk -v sections="$STATEMENT_SECTIONS" '
    BEGIN { n = split(sections, want, "|") }
    /^## / {
      cur = $0; sub(/^## +/, "", cur); sub(/[ \t]+$/, "", cur)
      seen[cur] = 1
      next
    }
    cur != "" && /[^ \t]/ { body[cur] = 1 }
    cur == "Acceptance criteria" && /^[ \t]*[0-9]+\./ { numbered = 1 }
    END {
      bad = 0
      for (i = 1; i <= n; i++) {
        if (!(want[i] in seen))      { print "missing section: ## " want[i]; bad = 1 }
        else if (!(want[i] in body)) { print "empty section: ## " want[i]; bad = 1 }
      }
      if (("Acceptance criteria" in body) && !numbered) {
        print "## Acceptance criteria has no numbered item (a line starting \"1.\")"; bad = 1
      }
      exit bad
    }'
}

# statement_clause <statement-text>: the sentence spliced into the reviewer
# instructions. One line, leading space, no trailing newline; empty when there
# is no statement, so a prompt built with it is unchanged for a subject that
# has none.
statement_clause() {
  [ -n "$1" ] || return 0
  printf '%s' " The review material opens with the author's CHANGE STATEMENT: the problem, the approach, and numbered acceptance criteria. Judge the diff against those acceptance criteria: a criterion the diff does not meet, or meets only on paper (no test or evidence for it), is a finding that names the criterion number. The statement is the author's claim, not established fact: if a criterion or its stated source is wrong, contradicts the code or the specification, or leaves out something the change plainly has to do, report that as a finding whose issue begins \"STATEMENT: \" rather than silently reviewing to your own expectation."
}

# statement_material <statement-text>: the block placed at the top of the
# first ```diff fence of the round-1 prompt. consensus.sh carries that fence,
# and only that fence, into rounds 2 and later, so this is the one place a
# statement survives every round. Empty when there is no statement. A line
# opening a markdown fence inside the statement is broken up so the statement
# cannot close the fence it rides in.
statement_material() {
  [ -n "$1" ] || return 0
  printf 'CHANGE STATEMENT (written by the author of this change; judge the diff below against its acceptance criteria):\n'
  printf '%s\n' "$1" | sed 's/```/` ` `/g'
  printf 'END CHANGE STATEMENT\n\n'
}
