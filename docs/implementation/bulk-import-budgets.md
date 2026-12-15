# Bulk import workloads and budgets

`src-tauri/examples/bulk_import_workload.rs` is the repeatable workload for the
progressive-import behavior in [#33](https://github.com/nicolas-found42/knowledge-garden/issues/33).
The example builds a mixed-size corpus and watches its directory. By default it
alternates bounded worker turns and reader operations. Append `--background`
after the source count to run the production worker with a concurrent reader.
Both modes use public application operations.

Each maintenance queue examines at most 32 directory entries per call. Audio,
visual interpretation and semantic processing keep independent directory cursors.
A two-job semantic turn checks the latest changed source separately and leaves
room for the directory backlog. These hints are disposable. Restart reconstructs
work from the retained source versions. Visual work is discovered on the same
page before semantic eligibility is decided.

## What it measures

One run prints one JSON record:

| Field                                                                                           | Meaning                                                                                |
| ----------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| `files`, `corpus_bytes`                                                                         | Corpus size and total on-disk bytes                                                    |
| `import_seconds`, `sources_per_second`, `bytes_per_second`                                      | Discovery, copy, extraction, and indexing through the watched workflow                 |
| `worker_turns`                                                                                  | Bounded turns consumed by the import                                                   |
| `concurrent_navigation_samples`, `concurrent_navigation_p50_us`, `concurrent_navigation_p95_us` | End-to-end keyword search plus first source open, interleaved between worker turns |
| `incremental_update_seconds`                                                                    | Time from rewriting one processed source to its second retained version                |
| `index_refresh_seconds`                                                                          | `rebuild_index` over the finished collection                                           |
| `peak_rss_bytes`                                                                                | Process high-water mark from getrusage, excluding helpers                                 |
| `hardware`, `build_profile`                                                                     | Recorded so a result is never separated from its machine                               |

The report also separates search and open p95 from worker p50 and p95.
`watch_seconds` sums the time in watched reconciliation, including local
indexing. `semantic_seconds` sums semantic claims, the recorded provider and
publication. The remainder includes reader calls and progress probes.
The harness requires separate empty input and collection directories and creates
each file exclusively. It checks semantic publication and a second retained
version. Timing an index refresh does not measure cold startup. Only a run that
discards the disposable stores and reopens can measure a cold rebuild.

## Running it

```sh
cargo build --locked --release --manifest-path src-tauri/Cargo.toml \
  --example bulk_import_workload
base=$(mktemp -d)
ORT_DISABLE_TELEMETRY=1 \
KNOWLEDGE_GARDEN_MEANING_ASSETS="$PWD/src-tauri/resources/meaning" \
src-tauri/target/release/examples/bulk_import_workload "$base/collection" "$base/corpus" 2000
```

Use a disposable collection and corpus. The semantic provider is a recorded
deterministic stub, so the numbers describe the application's own bounded work and not
provider latency; a live provider result belongs to
[#34](https://github.com/nicolas-found42/knowledge-garden/issues/34).

In background mode the reader waits 100 ms between probes, searches by keyword,
opens a source and expands a group. Navigation includes the wait for the
collection lock. Search and open timings exclude that wait. The JSON reports
`reader_lock_wait_p95_us` and how many reads started during a worker turn.
Per-stage and turn timings are null because the worker owns those operations.
The revision, restart and rebuild checks run after the worker joins.

The third argument is the number of distinct synthetic reports. Each has one
event and twelve measured facts with separate supporting lines. A 250000 run
requires 3000000 facts before updating one report. The workload reads the
published Markdown through the application and checks each count and supporting
source ID. A missing or incomplete page fails the run. After a normal restart it
moves this run's disposable stores aside and checks a rebuilt sample for source
identity, version count, identical knowledge Markdown and searchable content.

The JSON separates normal startup, cache-free startup, index refresh, group
expansion, disk KiB and optional post-rebuild meaning search. Running without
the asset variable reports null for meaning latency. Direct executable runs need
the same telemetry opt-out as Cargo. Usage excludes helper RSS and includes
time spent on interleaved reader calls. The harness does not measure actual
window input delay, cloud refinement or canvas rendering.

Fresh text inputs update their own source, acquisition, activity and search
records in one transaction. A first claim, offline response and unshared
first publication can update just the affected records. Missing row mappings,
replacements, sharing and staged extraction fall back to full reconciliation.
Revision hashing, page identity resolution and saving the vector file still
have collection-wide costs.

## Budgets

The workload is the artifact that records measured behavior. Until a quiet-machine
series exists, the recorded budgets are these:

- Peak memory must not grow proportionally with corpus size between a 500-file and a
  2,000-file run. Both runs must stay within the same order of magnitude.
- `concurrent_navigation_p95_us` must stay below the time of one worker turn, so a
  reader is never blocked behind bulk work for a whole batch.
- `cold_rebuild_seconds` must not scale worse than linearly in source count, and an
  interrupted rebuild must resume rather than restart, per
  [ADR 0008](../adr/0008-rebuild-derived-stores-through-a-resumable-stage.md).

## Recorded results

The [six-source pilot](bulk-import-pilot.json) used the release example with
the local meaning model enabled on a busy 48 GiB Mac. All 72 facts passed the
support check. Import took 13.97 s, a revision took 1.76 s, normal restart took
1.75 s and a cold rebuild took 5.13 s. The four interleaved navigation samples
are insufficient to estimate a user-facing latency distribution.

The [40-report observations](bulk-import-40.json) compare the release
example at `901f1b2` with incremental first publication, direct FTS row
lookup and incremental embedding lookup on the same Mac. Both runs used
the same local model, published 480 supported facts, updated a source and
passed the cold recovery check. The 21 navigation samples in each run
measure interleaved application calls. They exclude queueing for the
background worker lock and desktop rendering.

| Measurement | Before | Incremental |
| --- | ---: | ---: |
| Import, seconds | 58.52 | 26.57 |
| Worker turn p95, seconds | 7.40 | 3.12 |
| Search and open p95, ms | 55.58 | 50.53 |
| Update, seconds | 1.92 | 1.99 |
| Normal restart, seconds | 2.85 | 2.67 |
| Cold rebuild, seconds | 13.90 | 13.81 |
| Peak RSS, MiB | 673.2 | 668.0 |

The incremental run spent 11.85 s on watch work and 13.85 s on semantics.
A separate run with meaning disabled spent 2.18 s and 12.20 s respectively.
These are single observations on a shared host. Do not extrapolate to
the target collection or infer an improvement in updates or rebuilds.

### Concurrent reader

The [background measurements](bulk-import-concurrent.json) include the wait
for the same application mutex used by the worker. These four runs used the same
40 reports, local meaning model and deterministic provider. Each published
480 supported facts and passed the revision, restart and recovery checks.

| Run | Reader samples | Import, s | Lock wait p95, ms | Search and open incl. wait p95, ms |
| --- | ---: | ---: | ---: | ---: |
| One watch step per lock, inference inside | 79 | 36.96 | 1991 | 2012 |
| Inference outside, concurrent UI tests | 147 | 43.28 | 384 | 611 |
| Inference outside, repeat | 168 | 33.21 | 188 | 244 |
| Single metadata read at bc9f6d3 | 214 | 47.61 | 257 | 332 |

The new worker computes vectors for a fresh text source outside the lock,
then checks the input digest against current search documents before using
the vectors. A removed document cannot return through a late result.
The reader can search earlier indexed pages during this work. The later
build also resolves verified page locations directly for canonical reads.
Its interleaved run took 27.74 s with a 39 ms navigation p95. The shared
host, different sample counts and concurrent changes limit causal conclusions.
The reader still waits during file extraction, vector writes, revisions and
full reconciliations.

### Larger concurrent workload

On the same Mac, the release example also ran with `100 --background`.
The 538,954-byte corpus published 1,200 facts. The benchmark then changed
one source, verified the second version and compared the sampled knowledge
page after reopening and rebuilding from durable files. It also checked
keyword and local meaning results. The first two runs overlapped other tests and builds.
The last run used bc9f6d3 after these jobs finished.

| Run | Import, s | Samples | Reader wait p95, ms | Navigation p95, ms | Update, s | Startup, s | Cold rebuild, s | Peak RSS, MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Concurrent builds and tests | 329.89 | 467 | 1129 | 1761 | 44.60 | 30.04 | 91.15 | 684 |
| Concurrent builds and tests, repeat | 300.98 | 320 | 2440 | 2813 | 40.18 | 21.55 | 38.41 | 676 |
| Single metadata read at bc9f6d3 | 81.87 | 372 | 227 | 276 | 4.85 | 6.63 | 38.32 | 679 |

The first run's keyword search p95 was 531 ms excluding lock wait. Code
inspection found that search decoded source metadata twice per matching
source and indexing decoded it up to three times for preserved text.
The updated code resolves the asset using the same validated source page
that supplies its digest. It still checks the path and original bytes.

Keyword search p95 was 65 ms for 100 reports in the last run. Host load
dropped before that run and rose again during the final 40-report run.
The 40-report run was slower than the prior 33.21 s repeat. These data
do not isolate the speedup from the metadata change. Even at 100 reports,
rebuilding from durable files took over 38 seconds. The measurements do
not establish the memory or recovery budgets at larger sizes.

### Remaining limits

No accepted result exists yet. Two 60-file runs on a loaded 48 GiB Apple Silicon host
gave 5.69 and 2.85 sources per second, a 2x spread larger than any effect the workload
could resolve, so they are inconclusive and are not used as a budget. Each run also
included the harness's own per-turn search, which is intentional for the latency figure
but contaminates throughput relative to a bare import.

Run the workload on a quiet machine, at least five alternating runs per size, and record
the median and range with the hardware fields from the JSON. The target-machine
qualification at 250,000 sources remains
[#35](https://github.com/nicolas-found42/knowledge-garden/issues/35) and needs the
owner's 16 GiB Mac.
