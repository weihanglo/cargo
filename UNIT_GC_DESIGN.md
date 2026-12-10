# Build-dir garbage collection: whole directories and build units

Status: prototype, not posted upstream.
Code: the target-dir GC PR ([#17524](https://github.com/rust-lang/cargo/pull/17524), 4 commits)
plus 7 prototype commits on top,
rebased 2026-12-10 onto master
[`540b2d80`](https://github.com/rust-lang/cargo/tree/540b2d80a24353e7ca6096f2a7cf5d963abc8daa).
Upstream issue for the unit tier: [#17889](https://github.com/rust-lang/cargo/issues/17889).
Code links below are pinned to that master commit;
prototype code is named by file, since its commits are local.

## Problem

A build-dir that is in use only grows.
Every new toolchain, `cargo update`, feature set, profile or `RUSTFLAGS` value
creates new build units, and the old ones stay.

- Whole-directory GC ([#13136](https://github.com/rust-lang/cargo/issues/13136), PR #17524)
  never fires for a project someone builds every day.
- `cargo clean` deletes the units still in use and forces a full rebuild.
- Since the 1.100 layout ([#15010](https://github.com/rust-lang/cargo/issues/15010)),
  every unit owns `<profile>/build/<pkg>/<hash>/`,
  so Cargo can delete one unit and leave the rest intact.

Measured growth (earlier runs E1, E2, E6, recorded in `build-unit-gc/README.md`):

| Churn | Build-dir growth | Reclaimable by the unit tier |
|---|---|---|
| 4 toolchains | 356 → 1409 MiB | 1063 MiB (75%) with incremental inside units, 670 MiB (48%) without |
| 7 ripgrep tags (`cargo update`) | 336 → 1960 MiB | 1597 MiB (to 363 MiB) |
| 100 `RUSTFLAGS` variants of `check` | 83 MiB → 8.2 GiB | all but 83 MiB |

## Model: two tiers in one GC pass

| Tier | Unit of deletion | Reclaims | Code |
|---|---|---|---|
| Whole-dir | a target-dir or build-dir no workspace used recently | abandoned projects, deleted worktrees | PR #17524: `workspace`, `build_cache_dir`, `workspace_build` tables; `--max-target-age` |
| Unit | `<profile>/build/<pkg>/<hash>/` | stale units inside dirs still in use | prototype `src/workspace/build_unit_gc.rs`; `--max-build-unit-age` |

Both run in `Gc::gc` under the package cache lock,
whole-dir first, so the unit tier only visits dirs that survived.
The unit tier needs only one thing from the PR:
the list of build-dirs on the machine (`SELECT` over `build_cache_dir` joined with `workspace_build` of kind `build`).
Cleaning the current workspace's build-dir alone would need nothing from the PR.

Worktrees are usually deleted soon after use,
so the whole-dir tier covers them;
the unit tier is for long-lived checkouts.

## Invariant: kept units keep their dependencies

A build records use of every unit in its graph, fresh or dirty, at the same time.
So the set of units used since any cutoff is closed under dependencies:
deleting by last use never strands a kept unit without the dependency it was built against.
For LRU-by-size the same holds:
a dependency's last use is never older than its dependent's,
so oldest-first deletes dependents first,
and a cut inside a tie only costs a rebuild.

Checked after every GC in this round:
the next `cargo check` of the kept configuration compiled nothing and finished in 0.04 s
(1 and 100 stale sets, `exp/2026-12-rebase/raw/inc/verify2-unit-del.log`).

## Decision 1: where last use is recorded (open)

Every build has to record "this unit was used now" for each unit in its graph.

- **A. Marker file per unit** (prototype, `compile()` in `src/compiler/mod.rs`):
  set the mtime of `<unit>/.last-use`.
- **B. One sqlite row per unit** (Dongpo's proposal in #17889):

  ```sql
  CREATE TABLE build_unit (
      dir_id INTEGER NOT NULL,
      path BLOB NOT NULL,          -- unit dir relative to the build-dir
      timestamp INTEGER NOT NULL,
      PRIMARY KEY (dir_id, path),
      FOREIGN KEY (dir_id) REFERENCES build_cache_dir (id) ON DELETE CASCADE
  )
  ```

| | A. marker file | B. `build_unit` table |
|---|---|---|
| Recording cost, 410 / 1500 / 5000 units (in-process, median) | 9.4 / 34.6 / 145.9 ms, every build | rows fresh (< 5 min): 0.37 / 1.2 / 4.2 ms; rows past the resolution: 9.7 / 12.2 / 37.2 ms; first build (insert): 9.9 / 14.0 / 33.6 ms |
| No-op build, end to end | +26 ms at 1001 units, +2.4 ms at 101, +4.4 ms at 394 (cargo `check --all-targets`) vs the PR binary | not built; the microbenchmark says reads only while rows are fresh, one commit with fsyncs once per [`UPDATE_RESOLUTION`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/workspace/global_cache_tracker.rs#L152) (5 min) |
| Cost grows with | units in the build's graph (about 25 µs each), not with stale units on disk | same, but the per-unit cost is a B-tree lookup; the write is one transaction |
| Lock | none | package cache lock; the tracker asserts `DownloadExclusive` ([`GlobalCacheTracker::new`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/workspace/global_cache_tracker.rs#L355)). The unit list is known before compiling, so the rows could ride the deferred save the PR already makes; not prototyped |
| Several `CARGO_HOME`s share one build-dir | every Cargo sees every use | each database sees only its own uses; GC from home A can delete units used only from home B (the build locks protect only a build running at that moment) |
| Unit deleted by `rm -rf`, `cargo clean`, other tools | record goes with it | stale row until GC reconciles it with the disk |
| Older Cargo (no recording) | its units have no marker and are kept; units it uses but a newer Cargo marked long ago can be deleted (costs a rebuild) | the same two cases, with "no row" in place of "no marker" |
| Forward / backward compat | a file name inside the build-dir layout, which is not a stable interface; renaming later means reading both names for a while | an additive migration; older Cargo ignores the table; downgrades keep working because migrations only append |
| GC scan | one `stat` per unit dir: 23 ms for 48 units, 1.05 s dry run over 4848 (dry run also sizes every file) | one query for ordering, but GC still has to `stat` dirs to drop rows for units deleted by other means |
| Size-based policy | needs a size source either way (Decision 3) | can carry a size column; Dongpo's schema has none |

Options:

1. A only (prototype today).
2. B only (#17889).
3. B for ordering and size, plus an existence check per unit at GC time.

Questions to settle first:
whether sharing a build-dir across `CARGO_HOME`s must be supported by the unit tier
(it rules out B alone),
and whether recording should skip a unit marked within the resolution
(A with one `stat` instead of `open` + `utimensat` per unit; not measured).

## Decision 2: GC policy per tier (open)

Weihang and Dongpo both lean towards:

- **whole-dir tier: time-based**, "delete a dir unused for T" (the PR's `--max-target-age`);
- **unit tier: size-based**, "when a build-dir grows past N, drop least recently used units",
  with no per-unit age parameter.

Reasons given:
a build-dir edited every day (agents edit code daily) is always "used",
and its unit churn is fast, so an age cutoff for units keeps too much or must be very short;
deleting whole dirs by size forces a full rebuild;
per-package size totals have no use.
Deleting everything stays possible with `0s`, or through blob-store GC (#17512).

| Option | Unit tier | Whole-dir tier | Note |
|---|---|---|---|
| a. time / time | `--max-build-unit-age` | `--max-target-age` | prototype today |
| b. size / time | `max-build-dir-size`, LRU by last use | `--max-target-age` | the lean; needs Decision 3 |
| c. size with an age floor / time | as b, but never delete units used within a floor (for example 1 day) | `--max-target-age` | protects a branch switch inside the floor |

Forward compatibility, if config later exposes only a subset:
name each key by its tier (`max-build-dir-size` cannot later mean "per unit");
a unit age or a generation count (cargo-gc's model) can be added later as a new key;
the invariant above holds for any mix of age and LRU cut-offs.

## Decision 3: measuring build-dir size (open)

The size-based unit tier needs each build-dir's size.
Dongpo measured `du -sch target/` on a 9.7 GiB dir at 1.75 s (M-series MacBook);
workspaces internally have 100+ members.

Measured here (prototype build-dir, ripgrep `check`, warm cache, ext4 on NVMe):

| Method | 96 units, 109 MiB | 4848 units, 5.4 GiB, 48888 files |
|---|---:|---:|
| `du -sb` | 20.8 ms | 775.5 ms |
| full walk in Rust (`std::fs`, one thread) | 13.7 ms | 582.8 ms |
| per-unit sizes cached, revalidated by the unit's fingerprint stamp; no cache | 16.9 ms | 736.2 ms |
| same, every unit unchanged | 6.0 ms | 170.7 ms |
| same, one unit rebuilt | 5.9 ms | 169.8 ms |

With `CARGO_INCREMENTAL=0` the full walk is 17 % faster (2.7 GiB, 38284 files); the cached runs are the same.
The cache key is the newest `fingerprint/*.timestamp` mtime,
which Cargo rewrites whenever it starts the unit;
in the 1.100 layout the old `invoked.timestamp` is named `<kind>-<target>.timestamp`.
Cost of the cached method is one `readdir` of `fingerprint/` plus one `stat` per unit (about 35 µs).

Options:

1. Walk at GC time only, never during builds.
   Auto-gc runs at most once a day, so 0.6-0.8 s per 5 GiB is paid once a day.
2. Cache per-unit sizes keyed by the fingerprint stamp (above):
   3.4x cheaper than a full walk at 4848 units once the cache is warm.
3. Keep a running total per build-dir: after a build, add the sizes of the units it rebuilt.
   Cargo knows exactly which units ran, so no walk is needed;
   a no-op build updates only the time.
   Drifts when files are deleted by other means; reconcile on a full walk. Not measured.
4. Detached background process, as `git gc --auto` does. Not measured.
5. Track size only at the build-dir level, per workspace.

On a no-op build none of these needs to recompute size.
Bytes freed with #17512's shared blobs should count only files with link count 1
(or report "references removed").

## Decision 4: incremental state moves into the unit

Today `-C incremental` points at the shared `<profile>/incremental/`
([`layout.rs#L231`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/compiler/layout.rs#L231)).
rustc names its subdirectories itself,
so Cargo cannot map them back to units, and nothing removes them after a unit hash changes.
This is the open question in [#17889](https://github.com/rust-lang/cargo/issues/17889#issuecomment-7598003778).

Agreed with Dongpo: treat it as orthogonal, and assume it moves into the unit dir.
No layout v3 is needed:
incremental caches hold absolute paths and are not reusable across checkouts anyway.

Prototype commit "keep incremental state inside each build unit" passes
`-C incremental=<unit>/incremental`, a sibling of `out/`,
so #17512 never deduplicates it (rustc writes it in place).
Size: incremental is about half of a debug build-dir.
Here, the unit tier removed 5.2 GiB from 100 stale `check` sets with incremental on
and 2.6 GiB with `CARGO_INCREMENTAL=0`;
in E1 it was 515 of 1409 MiB, and for Dongpo it is larger than all units combined.

Alternatives not taken:
delete `incremental/<crate>-*` when no unit of that crate remains (coarse, depends on rustc naming);
match caches to units by crate name (cargo-gc; a wrong guess costs a cold compile).

## Decision 5: locking

- GC holds the package cache lock (`MutateExclusive`).
  A build under the same `CARGO_HOME` holds it `Shared` for the whole compile
  ([`build_runner/mod.rs#L155`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/compiler/build_runner/mod.rs#L155)),
  so GC waits (E4: 23.9 s).
- A build from another `CARGO_HOME` is not excluded by that lock.
  The prototype's "skip target and build dirs that a build has locked" commit try-locks
  `.cargo-build-lock`, `.cargo-lock` and `.cargo-artifact-lock` of every profile dir exclusively,
  skips the dir if any is held, and holds the locks until deletion ends.
  Before the fix, GC deleted 144 MiB under a running build, which then failed (E4b).
  cargo-gc arrived at the same rule independently.
  The unit tier uses the same locks per profile dir.
- `-Zfine-grain-locking` builds hold `.cargo-build-lock` shared, so the same check excludes them.
- Builds do not lock on NFS, so GC skips NFS profile dirs.
- Within a unit, `fingerprint/` is deleted first:
  an interrupted delete leaves no fingerprint, so the next build rebuilds the unit.
- Units with no marker are kept: they may belong to a Cargo that does not record.
  Falling back to the fingerprint stamp was rejected:
  it is a lower bound on last use and would delete units that are used but never rebuilt.

Not covered: the run phase of `cargo run`/`cargo test` holds no lock,
so GC can delete a unit whose test binary is running.
Narrow, since only units outside the age or size budget are deleted.

## Interaction with the shared blob store (#17512)

#17512 merged on 2026-12-07 as
[`3839da72`](https://github.com/rust-lang/cargo/commit/3839da725f038617bb0907b53fb39b0d386d6ea9)
([`shared_storage.rs`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/compiler/shared_storage.rs)).
The analysis below was done at its pre-merge head `d13ab44dc0ac`,
and the prototype was not built with it enabled.

- After a unit compiles, its `out/` files are linked (reflink, else hardlink) into `$CARGO_HOME/storage/v1` objects,
  and every build writes a build manifest of unit-output hashes.
- Blob GC (`--max-shared-storage-age`) is mark-and-sweep from manifests used within the age;
  it never looks at build-dirs.
- So the two do not conflict on correctness:
  unit GC removes the build-dir's names for files, blob GC removes the store's names.

| Issue | Handling |
|---|---|
| Deleting a deduplicated unit frees nothing until blob GC sweeps | run unit GC before blob GC in one pass; count freed bytes only for link count 1 |
| Store age shorter than unit age | default `max-shared-storage-age >= max-build-unit-age`, or the next build re-links each kept unit once |
| Size caps double count shared blobs | cap the store by bytes; size the unit tier by physical bytes |
| Incremental must not be deduplicated | it lives next to `out/`, not inside it |

## When GC runs

Today neither tier runs in auto-gc:
[`update_for_auto_gc_config`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/workspace/gc.rs#L165)
sets only the download-cache ages,
so `--max-target-age` and `--max-build-unit-age` take effect only in a manual `cargo clean gc -Zgc`.

Auto-gc ([`auto_gc`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/workspace/gc.rs#L52),
called from [`cargo_compile/mod.rs#L205`](https://github.com/rust-lang/cargo/blob/540b2d80a24353e7ca6096f2a7cf5d963abc8daa/src/ops/cargo_compile/mod.rs#L205))
runs synchronously before compiling, at most once per `cache.auto-clean-frequency` (default 1 day),
not when offline, and only if `MutateExclusive` can be taken without waiting.
Everything it does is added to that one build's start.

| Part | Cost (this round) |
|---|---|
| Unit scan, nothing to delete | 23 ms (48 units) |
| Size, per-unit cache warm | 6 ms (96 units) to 171 ms (4848 units) |
| Unit delete | 51 ms (1 stale set, 53 MiB) to 2.9 s (100 sets, 5.2 GiB, 48400 files) |
| Whole-dir delete | 2.6 s (PR) to 3.8 s (prototype, 5.4 GiB), same 100-set workload |

Plan, not prototyped:

1. Auto-gc runs both tiers' scans; deletion renames stale units into `<build-dir>/.trash/`
   under the locks (earlier E7: 186-276 ms for 4752 units)
   and empties the trash after the build finishes, or on the next GC.
2. Cap each auto run by bytes or time and continue on the next one,
   so a large first backlog does not land on one build.
3. Open: auto-gc runs before this build takes its own build-dir lock;
   whether the unit tier then cleans the current workspace's build-dir or skips it is unchecked.

## Config sketch

Start from the existing `[cache]` table
(`cache.auto-clean-frequency` is stable since 1.88; `[cache.global-clean]` is `-Zgc` only),
stabilize behavior first, then move the `cargo clean gc` flags to config layers:

```toml
[cache]
auto-clean-frequency = "1 day"      # stable today

[cache.build-artifacts]
max-unused-age = "1 month"          # whole-dir tier (--max-target-age)
max-build-dir-size = "20 GiB"       # unit tier, LRU by last use (Decision 2b)

[cache.crate-source]                # today's [cache.global-clean] keys
max-src-age = "1 month"
```

Key names are placeholders; each key belongs to one tier (Decision 2).
epage prefers the GC CLI outside `cargo clean`.

## Windows

- The lock-skip fix deletes a whole dir while holding handles to lock files inside it,
  which Windows refuses; it needs rename-then-delete or releasing the inner lock files first.
  The unit tier is not affected: lock files are not inside unit dirs.
- A failed marker update is only logged (the unit then looks older; worst case a rebuild),
  so a marker file another process holds open does not fail the build.
- Metadata operations (scan, size walk, delete) are slower on NTFS than on ext4.
- None of this was measured on Windows.

## Value and cost by workflow

Values from earlier runs (E1-E8, `build-unit-gc/README.md`); build cost from this round.

| Workflow | Growth without unit GC | Unit GC value | Build-time cost | Risk |
|---|---|---|---|---|
| No-op build | none | none | marker touch, about 25 µs per unit in the graph; flat in stale units on disk | none |
| Local edits of a crate | none (E8: 20 edits, 345.6 → 344.6 MiB) | none | hidden by the compile (leaf edit 734 ms, no change) | none |
| Toolchain upgrade | one full build per toolchain | 75 % of the dir with incremental inside units | none extra | switching back after the cutoff rebuilds |
| `cargo update`, tag or branch switches | 336 → 1960 MiB over 7 tags | 1960 → 363 MiB | none extra | an old lockfile after the cutoff rebuilds changed deps |
| `RUSTFLAGS`, features, profiles | one unit set per variant | all unused variants | none extra | a rarely used variant rebuilds |
| `check`/`build`/`test`/rust-analyzer in one dir | bounded | none | none extra | none |
| Abandoned workspace or deleted worktree | everything | none; whole-dir tier | none | none |
| macOS `split-debuginfo=unpacked` | `.rcgu.o` files pile up inside live units | none; fix is in rustc ([rust#162561](https://github.com/rust-lang/rust/pull/162561)) | | |

## Benchmarks (2026-12-10)

Machine: AMD EPYC 9R14, 96 cores, Linux 5.10, ext4 on NVMe, warm page cache.
rustc 1.100.1 (`20ddd0171`), real toolchain binary (not the rustup proxy).
Binaries (release):
master `540b2d80a243`,
PR tip `700aab554ce2`,
prototype tip `a7ce54b5fd3a` (identical to the final tip `5bd0027fdc9d` except a test snapshot).
Each binary has its own `CARGO_HOME`, project copies and target dirs.
hyperfine 2.0, rounds run one at a time.
Projects: ripgrep 15.1.0 (48 units for `build`, 59 for `check --all-targets`),
the cargo workspace at master (28 members, 376 units for `build`, 394 for `check --all-targets`),
and synthetic workspaces of N leaf libs plus one bin.
"incr" is Cargo's default; "incr 0" is `CARGO_INCREMENTAL=0`.
Scripts and raw JSON: `build-unit-gc/exp/2026-12-rebase/`.

### Build cost

| Scenario | master | PR | prototype | prototype − PR |
|---|---:|---:|---:|---:|
| no-op `build`, ripgrep, incr | 58.3 ± 1.9 ms | 57.4 ± 0.4 ms | 58.7 ± 0.5 ms | +1.3 ms |
| no-op `build`, ripgrep, incr 0 | 59.2 ± 3.4 ms | 58.1 ± 1.3 ms | 59.3 ± 1.2 ms | +1.2 ms |
| no-op `check --all-targets`, ripgrep, incr | 61.2 ± 1.5 ms | 64.1 ± 1.9 ms | 64.2 ± 2.2 ms | +0.1 ms |
| no-op `check --all-targets`, ripgrep, incr 0 | 60.7 ± 1.1 ms | 60.5 ± 1.3 ms | 67.5 ± 17.3 ms | +7.0 ms (one outlier) |
| no-op `build`, cargo, incr | 306.5 ± 1.8 ms | 293.3 ± 2.8 ms | 314.4 ± 2.4 ms | +21.1 ms |
| no-op `build`, cargo, incr 0 | 308.4 ± 4.4 ms | 302.9 ± 2.0 ms | 314.8 ± 2.3 ms | +11.9 ms |
| no-op `check --all-targets`, cargo, incr | 316.1 ± 3.8 ms | 322.8 ± 4.8 ms | 327.2 ± 2.0 ms | +4.4 ms |
| no-op `check --all-targets`, cargo, incr 0 | 320.8 ± 3.4 ms | 316.1 ± 3.4 ms | 334.1 ± 16.9 ms | +18.1 ms (one outlier) |
| leaf edit (`rg` bin), `build`, incr | 734.7 ± 8.1 ms | 734.6 ± 4.9 ms | 734.1 ± 4.0 ms | −0.5 ms |
| leaf edit (`rg` bin), `build`, incr 0 | 1.681 ± 0.018 s | 1.678 ± 0.013 s | 1.666 ± 0.011 s | −11.6 ms |
| cold `build`, ripgrep, incr | 6.516 ± 0.052 s | 6.472 ± 0.011 s | 6.530 ± 0.082 s | +58 ms |
| cold `build`, ripgrep, incr 0 | 5.670 ± 0.073 s | 5.656 ± 0.023 s | 5.725 ± 0.059 s | +69 ms |

Master and the PR differ by up to 13 ms on the 400-unit workspace in both directions,
so differences under about 10 ms there are noise.

### No-op `check` vs units in the graph

| Units | master | PR | prototype | prototype − PR |
|---:|---:|---:|---:|---:|
| 2 | 25.2 ms | 25.7 ms | 25.6 ms | −0.1 ms |
| 11 | 28.0 ms | 28.8 ms | 29.0 ms | +0.2 ms |
| 101 | 58.5 ms | 58.9 ms | 61.3 ms | +2.4 ms |
| 1001 | 380.8 ms | 381.1 ms | 407.2 ms | +26.1 ms |

incr 0 gives the same numbers within 3 ms.
The marker costs about 25 µs per unit in the build's graph.

### No-op ripgrep `check` with stale units on disk

Each stale set is one `check` under a distinct `RUSTFLAGS="--cfg stale_<i>"` (48 new unit dirs),
marked 40 days old; the current configuration is built last.

| On disk | master | PR | prototype |
|---|---:|---:|---:|
| 48 units | 57.2 ms | 57.4 ms | 58.4 ms |
| 96 units | 57.0 ms | 57.5 ms | 58.7 ms |
| 4848 units | 57.5 ms | 58.4 ms | 58.7 ms |

incr 0 is within 1.3 ms. Build cost does not depend on stale units on disk.

### GC time

| Run | Binary | State | incr | incr 0 |
|---|---|---|---:|---:|
| unit scan, nothing stale | prototype | 48 units | 23.2 ms | 23.1 ms |
| unit `--dry-run` | prototype | 4848 units, 4800 stale | 1.048 s | 0.930 s |
| unit delete | prototype | 96 units, 48 stale (53 MiB / 27 MiB) | 51.2 ms | 46.1 ms |
| unit delete | prototype | 4848 units, 4800 stale (5.2 GiB / 2.6 GiB) | 2.897 s | 2.587 s |
| whole-dir, nothing old enough | PR | 4848 units | 21.6 ms | 21.4 ms |
| whole-dir delete (`0 seconds`) | PR | 4848 units | 2.589 s | 2.886 s |
| whole-dir delete (`0 seconds`) | prototype | 4848 units | 3.782 s | 3.126 s |

Delete rounds restore the state from a hardlinked copy before each run,
so they measure `unlink`/`rmdir` cost, not freeing data blocks.

### Recording last use: marker vs sqlite row

In-process time of the recording step only, median of 30 builds
(`gcbench record`, rusqlite 0.42 bundled, Cargo's sqlite defaults: rollback journal, `synchronous=FULL`, one transaction).

| Units | marker touch | sqlite, rows fresh | sqlite, rows older than 5 min | sqlite, first build (insert) |
|---:|---:|---:|---:|---:|
| 410 | 9.35 ms | 0.37 ms | 9.69 ms | 9.85 ms |
| 1500 | 34.6 ms | 1.23 ms | 12.2 ms | 14.0 ms |
| 5000 | 145.9 ms | 4.20 ms | 37.2 ms | 33.6 ms |

Not measured: an end-to-end Cargo build with the table, its lock handling, and a marker that skips recently touched files.

## Not measured

- Windows, macOS (APFS), cold page cache, network filesystems.
- Builds with #17512's shared storage enabled together with the unit tier.
- Size options 3-5 in Decision 3, and size-based eviction itself.
- Auto-gc integration and trash-rename deletion in Cargo (E7 measured renames standalone).
