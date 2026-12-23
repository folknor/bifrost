# Technical implementation specification

This document defines the contract for a technical implementation
specification: the single document from which an open TODO item is built to
completion without re-deriving its design. Two implementers working from the
same spec independently produce the same artifact.

## What it is

A spec commits to every step of the implementation before coding starts:

1. **Every brick.** Lay each step on the road from the current code to the
   finished item. Leave no step to discover during implementation.
2. **Obstacles resolved inline.** Solve anything blocking the road inside
   the spec itself. An unresolved obstacle is a missing brick.
3. **No deferral.** Push nothing in the originating TODO to "later".
   Deferred work is a hole in the road. Work that belongs to a separate TODO
   is named and excluded, which is not deferral.
4. **No shoehorning.** Do not fit the work into existing abstractions,
   structures, or conventions only because they already exist. Build the
   structure that best serves the end goal and rip out whatever stands in
   its way. Pre-1.0, breaking any internal API is allowed.

## What it must also pin (or it is aspiration, not a spec)

A spec is incomplete unless it pins verification, landing order, concrete
types, ground survey, scope boundaries, and standing references:

5. **Verification per brick.** Every change names its gate, matched to what
   the change can break:
   - A named `brokkr test -p <crate> <NAME>` case for any behavior a
     deterministic, in-process test can pin (parsers, encoders, type-level
     and object-safety checks, validation rules, error classification and
     recovery mapping, serde round-trips, state-machine sequencing through
     in-crate test doubles, and byte-level protocol transcripts over an
     in-memory duplex).
   - `brokkr check` (gremlins, header, textlint, manifest, script checks,
     dependency rules, publish cycle, clippy, and every declared test sweep
     plus doctests) as the green-tree gate every landing must pass.

   Bifrost excludes live sockets or listeners, fixed ports, Docker, live
   credentials, external accounts, and wall-clock sleeps from its test
   suite. If a behavior cannot be pinned by an in-process test, the spec
   says so explicitly and names the `brokkr check` outcome that stands in.
   Each gate states the exact copy-pasteable command with flags, not "run
   the relevant tests". If no test currently pins the behavior, writing the
   smallest deterministic test that pins it is itself a brick laid before
   the change it gates.
6. **A keep/revert path.** Each implementation unit is one coherent,
   self-contained change that lands and is kept or reverted on its gate
   results, never a gated probe or an env-var experiment switch. Order the
   landings so `brokkr check` stays green at every boundary between them.
   Complete-but-unorderable is a failed spec.
7. **The target as concrete artifacts.** Pin the target structure to exact
   types, signatures, ownership, and data flow so it is buildable rather
   than directional.
8. **A survey of the ground.** Inventory the current structure and
   everything depending on it before teardown so the rip drops no
   load-bearing work. Specs authored as a batch reconcile their surveys
   against siblings covering the same ground before any is implemented,
   because a sibling's survey may refute a spec's premise.
9. **A stopping rule.** State the blast radius explicitly: where the
   teardown stops and what is out of scope.
10. **The standing references.** Every spec cites, by path, and directs
    reviewers and implementers to read:
    - this document (`reference/technical-implementation-spec.md`) as the
      contract it is written against;
    - `reference/error-model.md`, the cross-cutting `AccountError` contract
      that binds every `Account` method;
    - the originating TODO item that spawned the spec;
    - `reference/<crate>.md` for every crate the spec targets, as the
      source of truth for module layout, trait surfaces, and invariants.

    A spec missing any of these references is incomplete. Bifrost keeps no
    performance-baseline ledger and runs no live-network or benchmark gates,
    so correctness (verified by `brokkr check` and named `brokkr test`
    cases) is the only measured gate.

## Stance

These principles govern how a spec trades off scope against reuse:

- **Structural over micro.** Pursue the structural change that materially
  moves the goal (real capability for feature work, real correctness for fix
  work) rather than local tweaks. Label full rewrites distinctly from local
  changes.
- **Cleanliness is a deliverable.** Leave no env-var scaffolding, benchmark
  knobs, or temporary routing switches behind.
- **Aggressive internal rewrites assumed.** Old abstractions earn no
  protection from age, and shared writer abstractions or generic reuse are
  not goals in themselves. Correctness and maintainability of the result
  still hold.
