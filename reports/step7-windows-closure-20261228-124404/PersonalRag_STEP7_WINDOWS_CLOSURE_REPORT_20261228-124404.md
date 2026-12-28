# PersonalRag Step 7 Windows Targeted Closure Report — 20261228-124404

## Final decision: `TARGETED_RETEST_INVALID`

The targeted closure procedure in
`STEP7_WINDOWS_TARGETED_CLOSURE_CODEX_2026-08-30.md` was executed from a
fresh disposable clone of latest GitHub `main`. The product-source diff
guard (section 4) failed: current `main` contains extensive unexpected
`src/` and Cargo changes relative to the previous full real-machine E2E
product source `a33a32a81a344cdbdeee14431fe71a159afe2471`. Per the
procedure, verification stopped at the diff guard. No product source,
tests, Cargo files, specifications, or `SOURCE_MANIFEST.sha256` were
modified during verification. No unexecuted item is claimed as PASS.

## Checkout

- Clone: `C:\Temp\PersonalRag-Step7-Closure` (fresh, disposable)
- Branch: `main` (`git pull --ff-only origin main`: Already up to date)
- HEAD: `ca00fa268961b1eec7632ae97aa674ea13037b99`
- Tree: `1e5d5c82a6a2ab2c8245a965e001a3f7b5687d24`
- `git status --porcelain`: clean (empty)

## Source manifest

- `tools/verify_source_manifest.ps1` (Windows PowerShell 5.1): FAIL —
  `Get-FileHash` is unavailable in this PowerShell environment
  (`CommandNotFoundException`), exit code 1.
- Manual `sha256sum -c SOURCE_MANIFEST.sha256` on the fresh clone:
  100 files OK, **23 FAILED**. The failed entries are exactly the files
  changed by Steps 0–6 (e.g. `src/content_index/*`, `src/governor.rs`,
  `src/hash.rs`, `src/hyper/*`, `src/gui.rs`, `tests/optimization_regression.rs`).
  The manifest is stale relative to current `main`.

## Product-source diff guard (section 4)

`git diff --name-status a33a32a81a344cdbdeee14431fe71a159afe2471..HEAD`
shows, among others:

- `Cargo.toml`, `Cargo.lock` — modified
- `src/bin/e2e_perf_bench.rs`, `src/bin/hyper_bench.rs`,
  `src/bin/personalrag_gui/scan.rs` — added
- `src/bin/personalrag_gui.rs`, `src/gui.rs`, `src/lib.rs`,
  `src/metadata.rs`, `src/pattern.rs`, `src/persistent.rs`,
  `src/unicode.rs`, `src/usn.rs`, `src/windows_watch.rs` — modified
- `src/content_index/{codec,compress,decoder,mod,query,scan,search,storage}.rs`,
  `src/governor.rs`, `src/hash.rs`, `src/hyper/*`, `src/hyper_doc.rs`,
  `src/simd.rs` — added/modified

Expected changes per the procedure were limited to
`tests/document_extraction.rs`, `tools/measure_product_capacity.ps1`, and
documentation/AGENTS/evidence/manifest. The guard therefore **fails**;
verification stopped here. A full retest (not the targeted procedure) is
required for current `main`.

## Toolchain and helpers

- `rustc 1.97.1`, `cargo 1.97.1`, `git version 2.43.0` (required 1.97.1: met)
- Helpers (Windows, via pre-built `personalrag-v2-indexer.exe`):
  pdftotext 25.07.0 available; native `tar.exe` (bsdtar 3.8.9) available;
  Zstandard 1.5.7 available.
- `where.exe zip`: not found (exit 1) — desirable evidence, but
  `document_extraction` was not executed in this closure.

## Post-deletion re-verification (fresh clone, no `real_bench.rs`)

The temporary `src/bin/real_bench.rs` used for real-corpus measurement was
never committed; the fresh clone confirms its absence
(`src/bin/` contains only committed files). Gates run on the fresh clone:

- `cargo fmt -- --check`: PASS
- `cargo clippy --offline --locked --all-targets -- -D warnings`: **FAIL**
  — 3 unused-import errors in `src/content_index/mod.rs` lines 147–149
  (`super::*`, `GuiContentMode`, `SystemTime`/`UNIX_EPOCH`). Root cause:
  the Step 6 split dropped the `#[cfg(test)]` attribute above
  `mod tests`, so the tests module is compiled unconditionally and
  clippy's dead-code treatment flags its imports. This is a regression in
  committed `ca00fa2` that earlier cached builds masked.
- `cargo test --offline --locked --lib`: PASS (34 passed, 0 failed)

## Not executed (diff guard stop)

- Full `cargo test --offline --locked`: NOT EXECUTED
- `cargo test --test document_extraction`: NOT EXECUTED — `S7-DOC-002` cannot be re-evaluated
- `cargo test --test windows_document_helper`: NOT EXECUTED
- PowerShell 5.1 capacity measurement (`4,96,256` MiB): NOT EXECUTED
- Oversized `496256` request rejection: NOT EXECUTED

## Results

- `S7-DOC-002`: NOT EXECUTED (diff guard stop) — not PASS
- Capacity PowerShell 5.1 anomaly: NOT EXECUTED
- Final: **`TARGETED_RETEST_INVALID`**

Unchanged product-path PASS results from report commit
`2ee23681f9f1a09864c421fa9e974fb003ea84af` are retained only for the
`a33a32a` product source; they do not transfer to current `main`.
