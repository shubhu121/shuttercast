# Structural Comprehension Algorithm

A repeatable method for understanding `shuttercast` without re-reading source files on every question.

## Problem

Naive exploration reads whole files per question: cost is `O(files × questions)`, context is lost between questions, and different readers build inconsistent mental models.

## Core idea

Compute a **compressed, line-anchored representation once per subsystem**, then answer questions by **lookup + minimal anchored reads**. Source files become random-access references, not sequential reading material.

## Data structures

| Artifact | Generated? | Role | Cost to consult |
| --- | --- | --- | --- |
| `docs/SYMBOL_INDEX.md` | Yes, `scripts/code_index.py` | `symbol -> file:line`, crate dependency graph, file line counts | 1 grep |
| `docs/CODEBASE_MAP.md` | No, curated | One Card per subsystem + global flows + master task routes | 1 document read |
| `docs/.code_index_snapshot.json` | Yes | Per-subsystem hash to detect what changed | automatic |

### Card schema (fixed 6 fields, ~1 page per subsystem)

1. **Scope** — responsibility in 2–3 sentences and position in the dependency graph.
2. **API anchors** — key public types/functions as `symbol (path:line)`.
3. **Edges** — modules/crates it calls and who calls it.
4. **Flow trace** — ordered call graph for the main paths, `fn (path:line) -> fn (path:line)`.
5. **Invariants & gotchas** — wire/ABI contracts, threading, ownership, error conventions, surprises.
6. **Routes** — task -> ordered minimal anchor list.

Cards store *contracts and navigation*, not restated code. Restatement is the symbol index's job.

## Build algorithm (once; parallelizable)

```
BUILD():
  1. partition workspace by crate / dependency layer -> independent units
     (no two units own the same source file)
  2. for each unit IN PARALLEL:
       read each owned file EXACTLY ONCE
       emit a Card with the fixed 6-field schema
  3. consolidate Cards into docs/CODEBASE_MAP.md
       + cross-subsystem end-to-end flow traces
       + master task -> subsystem/anchors routing table
  4. python3 scripts/code_index.py      # docs/SYMBOL_INDEX.md + snapshot hashes
  5. python3 scripts/code_index.py --check   # validate all file:line anchors
```

Partitions used for this repo (see `docs/CODEBASE_MAP.md`):

`core` | `codec` | `vcam + vcam-dal` | `desktop` | `android + android/app` | `tools/synth` | workspace meta

## Query algorithm (per task)

```
QUERY(task):
  1. route   = master_routes.match(task)        # task keywords -> subsystem
  2. card    = CODEBASE_MAP.card[route.subsystem]
  3. anchors = card.routes[task] or symbol_index.lookup(symbol)
  4. for anchor in anchors:
       read_window(anchor, ±30 lines)           # targeted read, NOT whole file
       if question answered: STOP
  5. if unresolved:
       expand ONE hop along card.out_edges -> goto 4   (max 2 hops)
  6. if a new invariant or useful anchor was found:
       PATCH the Card in place (incremental write-back)
```

Cost: `O(1)` map lookup + `O(k)` bounded windows (`k` typically 2–6), vs `O(N)` full-file reads.

## Refresh algorithm (after code changes)

```
REFRESH():
  1. python3 scripts/code_index.py --check
       -> lists stale/invalid anchors + changed subsystems (via snapshot diff)
  2. python3 scripts/code_index.py
       -> regenerates docs/SYMBOL_INDEX.md and updates snapshot
  3. re-map ONLY the changed subsystems; patch their Cards; fix invalid anchors
  4. python3 scripts/code_index.py --check   # must report "All doc anchors valid"
```

## Operating rules

- If a Card already answers the question, **do not open the source file**.
- Use `path:line` anchors everywhere; `--check` can then verify them mechanically.
- If a single question requires opening 3+ whole files, the Card is incomplete — update it rather than repeating the exploration next time.
- When spawning parallel mapping agents, enforce disjoint file ownership and the identical Card schema so their outputs compose without reconciliation.
- Keep `docs/SYMBOL_INDEX.md` generated, never hand-edited.
