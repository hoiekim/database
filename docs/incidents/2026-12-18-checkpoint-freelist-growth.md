# 2026-12-18: Unbounded data-file growth from checkpoint free-list chains

**Fix:** PR #110 (`014ee0c`, `engine/src/store.rs`)
**Data loss:** None

## Summary

Under a long-running workload that writes small updates every few seconds
with log archiving enabled (`DATABASE_ARCHIVE_SECONDS=60`), a database's
data file grew exponentially across repeated checkpoints until it filled
the host disk and triggered `ENOSPC`.

When the disk filled, the engine stopped accepting writes rather than
corrupting data or acknowledging unpersisted commits. After freeing disk
space and restarting, every database recovered cleanly from its
checkpoint and write-ahead log. The underlying allocation bug was fixed
in `Store::capture()` so checkpoints reuse free pages for the free list's
own chain, and the bloated data files were compacted with `database dump`
and `database restore --replace`.

## What held up under `ENOSPC`

- **No silent corruption or lost commits.** On `Error::Io` (`ENOSPC`),
  the database latched `failed = true` and refused further writes until
  restarted. Every commit that had been acknowledged before the disk
  filled was intact on disk and recovered cleanly on restart.
- **Logical compaction rebuilt cleanly.** `database dump` streamed live
  tables, rows, sequences, and roles from a consistent snapshot;
  `database restore --replace` verified every record's CRC-32 checksum
  and swapped the compacted database atomically.

## Root cause

In `engine/src/store.rs`, `Store::capture()` writes the catalog and the
free list into page chains for each checkpoint. While `catalog_ids`
reused pages from `alloc.free`, the free list's own chain pages
(`free_ids`) were always allocated from `alloc.next_page` (the end of
the file), and `Store::write_checkpoint()` returned the previous
checkpoint's chain pages to `alloc.free`:

- Each chain page holds `CHAIN_PAYLOAD = PAGE_SIZE - HEADER` bytes
  (`8176` bytes, or `2044` 4-byte `PageId` entries).
- While `alloc.free` fit in one chain page (`<= 2044` entries), each
  checkpoint appended 1 page to the file and added 1 page to `alloc.free`
  (linear growth).
- Once `alloc.free` exceeded `2044` entries, each checkpoint needed
  `ceil(free.len() / 2044)` chain pages, appended them at
  `alloc.next_page`, and returned the previous chain's pages to
  `alloc.free`. That created a geometric recurrence
  (`× (1 + 1 / 2044)` per checkpoint).
- On a workload that triggered a checkpoint every 60 seconds, ~14,600
  checkpoints (~10 days) grew a database with ~25,000 live pages to over
  1.5 million pages (>96% free). A second low-write database on the same
  server showed the same pattern at smaller scale (>99% free).

## Fix

PR #110 (`014ee0c`) changed `engine/src/store.rs` in two places:

1. **Reuse free pages for `free_ids` (`Store::capture`):** Pop chain
   pages for the free list from `alloc.free` (the same crash-safe pool
   `catalog_ids` already uses), falling back to `alloc.next_page` only
   when `alloc.free` is empty or when popping one more entry would reduce
   `chain_pages_needed` below `free_ids.len() + 1` (preventing an unused
   chain page at exact `k * 2044 + 1` boundaries).
2. **Race-free tail extension (`Store::write_page`,
   `Store::write_checkpoint`):** When `free_ids` reuses earlier pages
   while a tail page was freed before ever being written, the data file
   can be shorter than `meta.next_page * PAGE_SIZE`. A leaf
   `extend: RwLock<()>` on `Store` (shared read guard in `write_page`,
   exclusive write guard around a double-checked `file.len() < end` →
   `file.set_len(end)` in `write_checkpoint`) ensures the file matches
   `meta.next_page` before sync without risking truncation of concurrent
   page writes past `end`.

## Regression tests added

All four unit tests were added in `engine/src/store.rs`:

- `repeated_checkpoints_do_not_grow_the_file` — seeds a multi-page free
  list (`> CHAIN_PAYLOAD / 4`), runs 300 update+checkpoint cycles,
  asserts `file_pages()` stays constant, and reopens with `Store::open`
  to verify every page is accounted for exactly once.
- `freelist_chain_boundary_does_not_leave_an_unused_page` — exercises
  the exact `1` and `CHAIN_PAYLOAD / 4 + 2` free-list boundary counts
  across 10 checkpoints with zero file growth and full page accounting on
  reopen.
- `a_checkpoint_extends_file_when_tail_page_was_freed_before_writing` —
  exercises an unwritten freed tail page while the free-list chain reuses
  an earlier page, verifying `file.len() == next_page * PAGE_SIZE`,
  `read_file`, and `store.named()`.
- `a_checkpoint_extension_does_not_truncate_a_concurrent_page_write` —
  injects a concurrent `Writer::spill_all()` past `capture.meta.next_page`
  inside the `len()` → `extend` window and verifies the spilled page
  survives intact.

## Recovery and operational lesson

- **Deploying the fix stops further growth**, but does not shrink an
  already-bloated file in place. Reclaiming the free pages uses
  `database dump` followed by `database restore --replace`, which
  rebuilds the database from its live rows with zero free pages.
- **Compacting on a tight disk with archiving enabled:** Before dropping
  the old database during `restore --replace`, the engine runs
  `checkpoint_archived()` so no unarchived commits are lost. If the old
  archive directory was removed to free space, `checkpoint_archived()`
  attempts to write a fresh base copy of the old bloated file into the
  archive and fails with `ENOSPC`. Running `restore --replace` against a
  temporary server instance with `DATABASE_ARCHIVE` unset avoids copying
  the pre-compaction file while still swapping atomically, after which
  the main server resumes archiving with a clean compacted base.
