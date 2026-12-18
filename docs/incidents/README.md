# Incident reports

Real failures encountered in production, how the database behaved under
them, the root causes, and the fixes and regression tests that closed
each class. Each report focuses on the engine's behavior and invariants
rather than deployment-specific details.

| Date | Incident | Fix |
|---|---|---|
| 2026-12-18 | [Unbounded data-file growth from checkpoint free-list chains](2026-12-18-checkpoint-freelist-growth.md) | PR #110 (`014ee0c`) |
