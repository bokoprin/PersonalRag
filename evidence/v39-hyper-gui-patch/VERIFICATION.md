# PersonalRag v3.9 hyper+GUI patch — verification record

date: 2026-12-10 | state: committed `9db53775409a94630f112a2e872c19ef88f3be3a` (branch main, not pushed)
toolchain: rustc/cargo 1.97.1 | host: WSL2 Linux x86_64 (GUI Win32 path cross-built only)
patch source: `C:\shinsuke\GoogleDrive\gemini\personalrag_v3_9_hyper_gui.patch`
patch sha256: `27bfa51d7ded8199d2d9a588cbd08367fde9352341b4fb8369d526979107a9b6`

## Committed files (sha256, commit 9db5377)

```
c4c0ba7862a13145c148923f643ec4fdfb39c98e80bb8ce08aa42f514ae463e7  src/hyper.rs
24cc32483dfb4a03a1fcd187214d9060af04ddd378148745ce802bcd0446d00c  src/simd.rs
9318c620c4b8100502d25b0c22875eec77a62e43167de994bf4278170835a2f2  src/gui.rs
0fe88652e9088782947d61676c9203ed0558b239c1c6e168f7138e69c4dbbd0b  src/bin/hyper_bench.rs
7cf0e8e33956a91254cc1e3ba2d34a61c6b1fe56bb1664a249220895d9a8a679  src/bin/personalrag_gui.rs
1825a4cf5b30ec72ca2d21860f9ec08b2f1622f21b37f27e6e8cc1a3402217b4  src/windows_watch.rs
```

## Build verification (all run against committed state, all EXIT=0)

| command | result |
|---|---|
| `cargo check --all-targets` | Finished, EXIT=0 |
| `cargo build` | Finished, EXIT=0 |
| `cargo build --release` | Finished, EXIT=0 |
| `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc cargo build --release --target x86_64-pc-windows-gnu` | Finished, EXIT=0 |

Linux binaries: `$CARGO_TARGET_DIR/release/`. Windows .exe:
`target/x86_64-pc-windows-gnu/release/` (= `C:\shinsuke\app\PersonalRag\target\x86_64-pc-windows-gnu\release\`),
PE32+ GUI executable confirmed via `file`.

Earlier scratch rebuilds (pre-commit, same content) also recorded: check 3.05s / dev 6.70s /
release 19.99s from `cargo clean`; cross-build 27.88s.

## Test verification

Command: `cargo test --no-fail-fast` (exit 101 due to 9 pre-existing failures; breakdown below)

| target | result |
|---|---|
| unittests src/lib.rs | ok. 26 passed |
| tests/document_extraction.rs | **FAILED. 0 passed; 9 failed** (pre-existing, see below) |
| tests/gui_search.rs | ok. 2 passed |
| tests/hyper_index.rs | ok. 1 passed |
| tests/incremental_index.rs | ok. 19 passed |
| tests/metadata_index.rs | ok. 6 passed |
| tests/p0_search.rs | ok. 12 passed |
| tests/persistent_index.rs | ok. 9 passed |
| tests/product_lifecycle.rs | ok. 1 passed |
| tests/search_semantics.rs | ok. 6 passed |
| windows_document_helper / windows_watch | 0 tests on Linux (cfg(windows)-gated) |

Total: **82 passed / 9 failed**.

The 9 failures are ALL in `tests/document_extraction.rs` and are pre-existing/environmental:
the same 9 tests fail identically on the patch-free baseline (verified in a throwaway worktree
of `a668f73` during this session), with `Os { code: 2, kind: NotFound }` — the WSL host lacks
`zip`, `pdftotext`, and `zstd` executables (only `/usr/bin/unzip` and Windows `tar.exe` exist).
They are unrelated to the patch.

Regression history (documented for the record): applying the patch as-is initially broke
`tests/gui_search.rs` (x2) and `tests/product_lifecycle.rs` (x1) via the 0.30% capacity gate
false-rejection on ~4 MiB corpora, and after fixing the gate, `gui_search` exposed a dropped
metadata-file_id contract in the patched `GuiSearchSession`. Both were fixed in commit 9db5377
(minimal deltas; see STEP7-GUARD-VERDICT.md). All three tests pass at the committed state.

## Guards

- Product-source diff guard vs baseline `a33a32a81a344cdbdeee14431fe71a159afe2471`:
  unexpected `src/` drift present (8 files incl. pre-existing commit 9b5ba87) ->
  **TARGETED_RETEST_INVALID** for the Step-7 workflow. See STEP7-GUARD-VERDICT.md.
- `Cargo.toml`, `Cargo.lock`, `tests/`, `SOURCE_MANIFEST.sha256`: 0 files modified by commit
  9db5377 (verified via `git diff --name-only 9b5ba87..HEAD -- <paths>` = empty).
- SOURCE_MANIFEST verification (`tools/verify_source_manifest.ps1` semantics, bash-replicated
  due to powershell.exe 5.1 interop failure on Get-FileHash): FAIL with exactly 6 problems —
  the 6 files changed by the patch. Expected: the patch does not update the seal. Regenerating
  the 6 hashes is a separate decision, deliberately not taken in this commit.

## Native Windows behavior verification (2026-12-10, real desktop)

Fix under test: `src/bin/personalrag_gui.rs` parse_args now falls back to defaults
(root = `%USERPROFILE%\Documents`, store = `%LOCALAPPDATA%\PersonalRag\store`) when neither
CLI args nor env vars are given, so double-click launch works instead of showing the
usage-error MessageBox. Linux suite re-run after the fix: 82 passed / 9 failed (same
pre-existing document_extraction environmental failures; no new failures).

Test corpus: `C:\shinsuke\prtest\root\{alpha,beta,gamma}.txt` (3 small files, English +
Japanese tokens). Launches performed from WSL via `powershell.exe Start-Process`; window
state verified via `Get-Process` (Responding=True) and full-screen captures.

| scenario | result | evidence |
|---|---|---|
| launch with `--root`/`--store` | window "PersonalRag V3.2 — Hyper SIMD + Live Delta", Responding=True, index built at startup | screenshots/gui-noarg-launch.png (analog), Get-Process |
| path search "alpha" (typed into File/path; live search on EN_CHANGE) | row: alpha.txt, 73 B, Modified 2026-12-10 12:34:20Z | screenshots/gui-path-search.png |
| content search "quantum" (Content field) | row: alpha.txt, **Hits=1, Location "Line 1 · byte 10"**, preview pane shows "zebrafish quantum flux study" | screenshots/gui-content-search.png |
| **no-argument launch (double-click equivalent)**, USERPROFILE/LOCALAPPDATA overridden to an isolated test home | window opens directly (no usage dialog), default store created at `%LOCALAPPDATA%\PersonalRag\store`, default root indexed and searchable ("sunflower" -> sunflower.txt row) | screenshots/gui-noarg-launch.png, gui-noarg-search.png |

Automation observations (product UX notes, not defects blocking use):
- The message loop does not call `IsDialogMessage`, so Tab does not move focus between
  controls in this non-dialog window; mouse click is the way to switch fields.
- Ctrl+A select-all did not replace text when driven via SendKeys in automation; direct
  user typing/mouse selection was not affected in observed behavior.

Privacy note: screenshots are full-desktop captures and include the user's other open
windows (chat app sidebar). Review or strip them before pushing this repo to a public remote.

## Raw logs (WSL, outside repo; may be ephemeral)

`/tmp/prv39-final/{builds,test,guards,file-hashes}.log`,
`/tmp/prv39-verification/00-SUMMARY.md` + logs 00..22 (rounds 1-3).
