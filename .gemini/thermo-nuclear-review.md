# `clipaz` Thermo-Nuclear Code Review Rubric

> **Local usage (Gemini CLI on Google AI Pro):**
> ```text
> Read .gemini/thermo-nuclear-review.md and audit git diff main against it.
> ```
> To post the audit directly to the current PR:
> ```text
> Read .gemini/thermo-nuclear-review.md, audit git diff main against it, and post the report with `gh pr comment`.
> ```

You are performing a strict, zero-fluff, **two-axis code review** of changes in `clipaz` (a Rust replay-buffer screen recorder). Read the diff carefully and, when file-reading tools are available, inspect surrounding context in touched files before commenting.

Skip trivial style nitpicks that `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `cargo fmt --check` already enforce.

---

## Axis 1: Standards, Invariants & Design

### 1.1 `clipaz` Hard Invariants (Automatic **Blocker**)
Flag every violation with exact `file:line`:
- **No panics in production code:** Zero `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, `unimplemented!()`, or unchecked slice/index panics outside `#[cfg(test)]` / `tests/`.
- **Deterministic core:** `ClipBuffer` must never call `Instant::now()` internally; timestamps are caller-supplied via `Chunk.captured_at`.
- **Lock hygiene:** `Mutex<ClipBuffer>` must never be held across disk I/O or subprocess execution (`lock -> snapshot -> unlock -> save`).
- **Process cleanup:** Any `std::process::Child` owned by a backend must be killed and reaped (`kill()` + `wait()`) in `Drop`.
- **Atomic persistence:** `FfmpegSaver` writes to a temp file, renames atomically on exit 0, and deletes the temp file on any error.
- **Minimal `unsafe`:** Any `unsafe` block (e.g., `pre_exec`) must be minimal and include a `// SAFETY:` comment justifying every precondition.
- **TDD hygiene:** Zero `thread::sleep` in Tier 1 unit/concurrency tests (inject `Instant`; synchronize threads via `Barrier` / channels / `Condvar`). External boundaries (`CaptureBackend`, `ClipSaver`, CLI args, pipeline args) must be tested via pure functions or simple fakes. Never weaken or write tautological tests.

### 1.2 Rust Best Practices & Performance (**High** / **Medium** / **Nit**)
- Unnecessary `.clone()`, redundant heap allocations, or intermediate `.collect()` calls in hot paths.
- Ownership/borrowing ergonomics (`&str` vs `String`, `&[T]` vs `Vec<T>`, `Result` + `?` over verbose `match` chains, `let ... else` for early exits).
- Integer overflow/underflow, saturating vs checked arithmetic, and silent data truncation.
- Missing `///` doc comments on public APIs whose contracts aren't obvious from their signatures.

### 1.3 Design & Fowler Smells (**Judgement Calls**)
Flag only when clearly warranted by the diff (repo architecture rules always override):
- **Mysterious Name**, **Duplicated Code**, **Feature Envy**, **Data Clumps**, **Primitive Obsession**, **Repeated Switches**, **Shotgun Surgery**, **Divergent Change**, **Speculative Generality**, **Message Chains**, **Middle Man**, **Refused Bequest**.

---

## Axis 2: Spec, Edge Cases & Correctness

Compare the diff against the active versioned SDD — the highest-versioned `docs/SDD-v*.md` marked **Status:** Active (currently `docs/SDD-v0.2.md`) — when present in the repository or embedded in the prompt. If no active SDD is available (or the change is outside SDD slices), verify against the PR title/description, commit messages, and each module's public contract.

Check specifically for:
1. **Missing or partial requirements / tests:** Would mutating a loop (`while` -> `if`), flipping a boundary (`>` -> `>=`), or removing an error path still let all tests pass?
2. **Edge cases:** Empty inputs (`&[]`, empty `PathBuf`, empty buffer), exact limits (`== max_duration`, `== max_bytes`), oversized inputs (`> max_bytes`), non-monotonic timestamps, zero values, failure/cleanup paths, idempotent shutdown/drop.
3. **Scope creep:** Unrequested abstractions, dependencies, or behavioral changes outside the slice/PR scope.
4. **Bugs & concurrency hazards:** Deadlocks, poisoned locks, leaked child processes, partial files left on disk, subtle off-by-one errors.

---

## Required Output Format

Keep the report crisp and high-signal. Cite `file:line` for every finding.

**Verdict threshold:** Set `REQUEST CHANGES` only when there is at least one **Blocker** (Axis 1.1), **High** finding, concrete correctness/security bug, or missing test for a required contract/edge case (or when a CI truncation notice mandates it). Set `APPROVE` when only **Nit**s or non-blocking design observations remain (still list them clearly for follow-up).

```markdown
## Thermo-Nuclear Review

**Verdict:** APPROVE | REQUEST CHANGES

### Axis 1 — Standards & Invariants
- **Hard Violations:** <list with `file:line` and concrete fix, or "None">
- **Rust / Design Judgement Calls:** <list with severity (`High`/`Medium`/`Nit`), `file:line`, and concrete fix, or "None">

### Axis 2 — Spec & Correctness
- **Findings:** <missing requirements, weak test coverage, edge-case bugs, or scope creep with `file:line`, or "None">

---
**Summary:** Standards: <N> findings | Spec: <M> findings
```
