# Milestone Report — Template

Copy this file to `milestone-report-<slug>.md` for every milestone
(round, wave, bundle). Fill every section; write **PENDING** or
**UNPROVEN** where evidence does not exist yet. Never delete a section
to hide a gap, and never edit a filed report to improve it — append a
dated correction instead.

---

# Milestone: <name> (<date IST>)

## 1. What was ordered
Owner's order in substance, dated. Scope limits in force (modes,
compartments, bundle rule, performance-never-drops).

## 2. What changed
Commits/bundle identity, files/lines touched, per-engine summary.
Distinguish committed vs working-tree vs delivered vs installed.

## 3. Root causes killed
For each defect addressed: the root mechanism and why the fix kills the
whole class (no symptom patches). Link register IDs (R-xx).

## 4. Verification actually performed
Machine, OS, build type, test suites with pass/fail counts, what was
exercised live. State plainly what was **not** verified (especially:
Windows build, Lenovo install, live provider turn).

## 5. Benchmarks
Numbers measured this milestone with full context (see benchmarks.md
rules), baseline vs candidate per task. Budgets without measurements
stay UNPROVEN. Performance regression check vs previous milestone.

## 6. Owner verdict
Prtha's judgement after using it on the Lenovo, dated, in substance —
including negative verdicts verbatim in substance. If not yet used:
**Lenovo proof: PENDING** and what exactly he needs to try.

## 7. Register & matrix movement
Rows opened / moved / closed, with evidence. Rows that did not move,
and why.

## 8. Known defects carried forward
Open register IDs that remain, new defects found, risks introduced by
this milestone's changes.

## 9. Delivery state
Bundle/repo state, what the owner must do (ideally: install one bundle,
nothing else), rollback path.

## 10. Next milestone
What happens next, what it must prove, and what would stop it.
