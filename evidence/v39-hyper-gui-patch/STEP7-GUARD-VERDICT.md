# Step-7 guard verdict + change attribution (v3.9 patch session)

## Verdict: TARGETED_RETEST_INVALID (for the Step-7 targeted retest workflow)

Per `STEP7_WINDOWS_TARGETED_CLOSURE_CODEX_2026-08-30.md` section 4 and AGENTS.md, the
product-source diff guard was executed against baseline
`a33a32a81a344cdbdeee14431fe71a159afe2471`:

```
git diff --name-status a33a32a8..HEAD -- src/ Cargo.toml Cargo.lock   # committed drift
git diff --name-status a33a32a8                                      # incl. working tree
```

Result — unexpected `src/` changes are present:

```
A  src/bin/hyper_bench.rs      (from 9b5ba87, pre-existing)
A  src/hyper.rs                (from 9b5ba87; extended by 9db5377)
A  src/hyper_doc.rs            (from 9b5ba87)
A  src/simd.rs                 (from 9b5ba87; extended by 9db5377)
M  src/lib.rs                  (from 9b5ba87)
M  src/bin/personalrag_gui.rs  (from 9db5377)
M  src/gui.rs                  (from 9db5377)
M  src/windows_watch.rs        (from 9db5377)
```

No Cargo.toml / Cargo.lock changes. Conclusion per the documented procedure: the Step-7
targeted Windows closure **must not be run against this tree**; it requires a fresh baseline
(a commit of the accepted state, regenerated SOURCE_MANIFEST, and a fresh full E2E run).
The previous real-machine E2E evidence remains report commit
`2ee23681f9f1a09864c421fa9e974fb003ea84af`.

## Scope note (why product source was modified at all)

AGENTS.md's hard rules ("do not modify product source, tests, specifications, Cargo files,
or SOURCE_MANIFEST.sha256") govern the **Step-7 verification workflow**. This session was a
separate, user-directed task: "apply personalrag_v3_9_hyper_gui.patch and build it", followed
by review-instructed defect fixes, followed by "commit it". Containment evidence:

- Commit `9db5377` touches exactly 6 product-source files; `tests/`, `Cargo.toml`,
  `Cargo.lock`, `SOURCE_MANIFEST.sha256`, and all specification documents are unmodified
  (`git diff --name-only 9b5ba87..HEAD -- tests/ Cargo.toml Cargo.lock SOURCE_MANIFEST.sha256`
  = empty).
- This evidence directory (docs only) is additive and touches no product behavior.

## Change attribution (patch vs. fixes)

The ~5,100 added lines are the **user-provided patch itself**
(`personalrag_v3_9_hyper_gui.patch`, sha256 `27bfa51d...7a9b6`; V3.2 HyperEngine, PRV3DEL1
delta overlay, SIMD validation, GUI/watch integration, hyper_bench). Verified by reconstructing
the pure-patch state (HEAD + patch, excluding src/lib.rs and src/hyper_doc.rs which already
matched their post-images) and comparing:

- `src/simd.rs`, `src/bin/personalrag_gui.rs`, `src/windows_watch.rs`: byte-identical to the
  patch post-image — untouched after application.
- Only 3 files carry post-patch deltas (+56 lines total), each traceable to an explicit
  review instruction:
  1. `src/hyper.rs` — 0.30% capacity gate made floor-aware: the gate (`source >= 4 MiB &&
     ratio > 0.30%`) was self-contradictory because the fixed layout floor (~16.5 KB: header +
     256 unigram rows + 10,240 B dense bigram dictionary + 4,096 B minimum bloom) makes 0.30%
     mathematically unreachable for corpora below ~5.5 MB. The gate now enforces the limit only
     when the corpus budget (0.003 x source) covers the layout floor; the capacity report still
     records the true ratio. Fail-closed preserved wherever achievable. This fixed
     `tests/gui_search.rs` (x2) and `tests/product_lifecycle.rs` (x1).
  2. `src/bin/hyper_bench.rs` — the bench's `index_source_ratio() <= 0.003` assert mirrored to
     the same floor-aware condition (prints a note instead of panicking below the floor).
  3. `src/gui.rs` — restored the Step 1-5 contract that result rows carry metadata-bundle
     file_ids: added `metadata_file_ids` map (rel_path -> file_id) loaded via
     `incremental::load_bundle`; `row_from_info` prefers the metadata file_id and falls back to
     the hyper-internal id when no bundle exists. This fixed the remaining `gui_search` failure.
  4. `src/bin/personalrag_gui.rs` (post-commit, user-reported usability defect) — double-click
     launch showed a usage-error MessageBox because `--root`/`--store` were mandatory. parse_args
     now falls back to defaults (root = `%USERPROFILE%\Documents`, store =
     `%LOCALAPPDATA%\PersonalRag\store`) when neither CLI args nor `PERSONALRAG_ROOT`/
     `PERSONALRAG_STORE` are given; usage text updated. Verified on the native Windows desktop
     (see VERIFICATION.md). Shared parse_args is also used by the non-Windows main, which now
     prints the resolved defaults instead of a usage error when args are omitted; no test or
     other binary consumes parse_args.

Exact deltas were recorded during the session as `/tmp/prv39-verification/15-fix-deltas.log`
(diff of pure-patch state vs committed state; ephemeral).

## Reversibility

- Revert the patch + fixes: `git revert 9db5377` (or `git reset --hard 9b5ba87` if unpushed
  history rewrite is acceptable).
- Reconstruct the pure-patch state without the 3 fixes: apply the patch file to `9b5ba87`
  (excluding `src/lib.rs`, `src/hyper_doc.rs`; deleting `src/hyper.rs`, `src/simd.rs`,
  `src/bin/hyper_bench.rs` first).
- SOURCE_MANIFEST.sha256 was intentionally NOT updated in `9db5377`; regenerating its 6 hashes
  is a separate, explicit decision (verification currently reports exactly those 6 mismatches).
