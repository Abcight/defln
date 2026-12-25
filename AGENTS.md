# Agent Guidelines

AI-assisted submissions are allowed, but heavily scrutinized. Contributors are on the hook for whatever their tooling produces, and repeated, low-value or otherwise incorrect submissions will be seen as automated spam.

I have a limited amount of time in my life and would like to help human contributors grow. For this reason, I expect to speak with a human person, not their automated tooling. If you can't hold a conversation about your submission, consider spending your tokens elsewhere.

**Required:** Read [`PHILOSOPHY.md`](PHILOSOPHY.md) before beginning any work on this repository. Every rule below operationalizes it for automated agents working in this monorepo.

## 1. Philosophy Alignment

- **Simplest *correct* implementation.** Prefer less code over more code. Avoid speculative abstractions, sprawling macros, and unnecessary indirection.
- **No false dichotomies.** Do not default to "simple but slow" or "fast but fragile." When safety, simplicity, and speed conflict, treat the conflict as an open *tension*, never declare a compromise settled, and never hide it.
- **Rust first.** Rust is the primary language of this repository. Use its type system and ownership model to make invalid states unrepresentable rather than papering over them with runtime checks.
- **Eventual compliance vs. releases.** In-progress branches may converge iteratively, but release commits/tags must not ship known convergence debt.
- **Independent judgment.** Push back when an idea is wrong or won't compile, backed by facts (compiler rules, measurements, or tests). Do not agree out of convenience, and do not argue without evidence.

## 2. Do Not Invent Problems

Every bug, vulnerability, or correctness issue you raise or fix must meet **at least one** concrete bar:

1. **Reproducible user-code path:** A realistic caller (not a contrived pathological type that violates contracts) can trigger wrong output, corruption, a panic, a build/lint failure, or a misleading API trap. *Prospective* misuse that violates a documented trait contract is not a bug unless it causes unsoundness. You may suggest compile-time enforcement, labeled as hardening.
2. **Real security/DoS impact:** Untrusted input can cause OOM, unbounded CPU, stack overflow, unsoundness, or bypassed validation.

Before reporting or "fixing" an issue:

- **Prove it is reachable.** Do not add defensive checks for
  states that cannot occur in real usage. It is preferred to instead add compile-time hardening that *provably* reduces the surface for incorrect usage or error in the future.
- **Check existing tests and docs first.** Behavior that looks surprising may be intentional and tested; verify before changing it or calling it a bug.
- **Separate categories honestly.** Never mix real bugs/vulnerabilities, documentation mismatches, missing features, and performance opportunities into the same bucket. Label each clearly, and do not implement unrequested features during a bug-fix or cleanup pass.

## 3. Minimal, High-Signal Diffs

- **Keep changes as small as possible.** Touch only what is needed to solve the actual request. Do not reformat, rename, or re-indent unrelated code.
- **Do not expand scope silently.** If an audit uncovers optional features or larger refactors, list them briefly and ask before implementing them.
- **Respect crate boundaries and repo rules.** Each project directory has its own `LICENSE`. Check [`CONTRIBUTING`](CONTRIBUTING) before modifying repo-level files or creating commits (`git commit -s` is required for contributions).

## 4. Verification

- Never claim a fix works without running the relevant checks for the affected crate.
- If a check cannot run in the current environment, state that plainly rather than assuming it passes.
- Performance regressions outside of measurement noise are unacceptable, unless they resolve a genuinely pressing, high-scale severity issue that can't possibly wait. This is still considered a break-glass scenario, and must be flagged for approval.