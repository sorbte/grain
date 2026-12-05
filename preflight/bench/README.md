# Grain preflight benchmark — design schema v1 (Tantivy 0.27)

P0 Go/No-Go #1 (`docs/feasibility-report.md` §7 #1): measure the **design schema** from
`docs/architecture.md` §5.6 (not the research prototype's single `content` field), i.e.:

- `path/project/tags/title_display/keywords_display/created/updated/type` → STRING｜STORED
  (`tags` written as multiple values),
- `title/keywords/body` → TEXT + `WithFreqsAndPositions` (**not** stored), tokenized by
  the application-layer §5.6.1 preprocessing and then tantivy's `whitespace` tokenizer,
- field weights title=5 / keywords=4 / body=1; `tags` filter-only (never in the scoring path).

The binary generates a deterministic synthetic corpus (fixed-seed LCG; no external files),
builds the index (`writer_with_num_threads(1, 200 MiB)`, a commit every 1000 docs, then an
explicit merge to 1 segment), benchmarks 8 required queries (25 adaptive samples each, tight
loop until ≈10 ms/sample, `limit=20`, `totalHits` via `Count`), and samples `/proc/self/status`
`VmRSS`/`VmHWM` before build / after build / after query.

## Run (inside WSL2 Ubuntu-22.04)

```bash
bash /mnt/e/M/Rust/grain/preflight/bench/scripts/run.sh        # 2k + 10k + 50k, 3 processes each
bash /mnt/e/M/Rust/grain/preflight/bench/scripts/run.sh test   # cargo test --release
```

`scripts/run.sh` builds with `--release`, keeps `CARGO_TARGET_DIR=/tmp/grain-bench-target` and the
index on ext4 (`/tmp`), runs each rep in a **separate process** (so RSS is not inflated by the
previous rep's retained allocator memory), then `scripts/merge_reps.py` keeps the median rep by
`buildMs` and archives all reps under `"reps"`.

Results land in `../results/schema-bench-{2k,10k,50k}.json`; the analysis is in
`../results/BENCH_SUMMARY.md`.

## Single run

```bash
export CARGO_TARGET_DIR=/tmp/grain-bench-target
cargo build --release
/tmp/grain-bench-target/release/grain-schema-bench \
  --docs 50000 --seed 20261205 --reps 1 --out /tmp/rep0.json
```

Options: `--docs N --out FILE [--seed N] [--samples N] [--target-ms N] [--reps N]
[--index-dir DIR] [--commit-every N] [--writer-threads N] [--writer-budget-mb N]`.

Exit codes: `0` ok; `1` error; `2` an honesty check failed (a required query got 0 hits, doc
count mismatch, segments not merged to 1, or the 2-char CJK query was not a `TermQuery`).

## Known scope limits (also recorded in the JSON)

- ASCII prefix expansion is not exercised: tantivy 0.27 has no `PrefixQuery` (the design allows
  `PhrasePrefixQuery` single-term or `RangeQuery`), so ASCII query latency here is a lower bound.
- The `notes_scan` scan sidecar is **not** built: `indexBytesPerCorpusByte` is the Tantivy-only
  component of the §9.1 `index/语料 ≤2.0×` budget.
- The synthetic corpus is uniform (≈613 B/note, small vocabulary, no deletes/updates); absolute
  latency is optimistic vs. a real 50k-note corpus (§9.4 makes the same caveat for the prototype).
- RSS is measured in the benchmark harness, **not** as the daemon steady state of §9.1: the
  in-memory corpus and rebuild-time allocator retention are included. Real daemon RSS must be
  measured in P0 #2/#12.
