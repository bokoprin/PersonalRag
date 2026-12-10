# Adoption decision — which binary to use (v3.9 hyper+GUI patch)

## Decision

**Use `personalrag-v2-gui.exe`** — it is the application itself (the GUI product of the
v3.9 hyper_gui patch). All other binaries are development/benchmark tools, not for daily use.

Location: `C:\shinsuke\app\PersonalRag\target\x86_64-pc-windows-gnu\release\`
(git-ignored `target/`; note file `BUILD-OUTPUTS.txt` in the parent dir; removed by `cargo clean`).

## Binary roles

| binary | role | adopt? |
|---|---|---|
| **personalrag-v2-gui.exe** | Win32 GUI app: root picking, V3.2 index build/load, search, live watch | **YES — main product** |
| personalrag-v2-indexer.exe | index/bundle CLI (power use; GUI builds its own index on first load) | no |
| personalrag-v2-bench.exe | V2 search benchmark CLI | no |
| hyper_bench.exe | V3.2 HyperEngine benchmark + delta-ops demo (requires the author's demo corpus) | no |
| metadata_bench.exe / persistent_bench.exe / incremental_storm_bench.exe | subsystem benchmarks | no |

## Usage

**Double-click now works** (fix in commit after 9db5377): with no arguments the GUI opens
with defaults — root = `%USERPROFILE%\Documents`, store = `%LOCALAPPDATA%\PersonalRag\store`.
Before the fix, double-click showed a usage-error dialog because `--root`/`--store` were
mandatory.

Explicit form:
```
personalrag-v2-gui.exe --root <documents-folder> --store <index-store-folder>
```

Optional extractor overrides (only needed for DOCX/PDF/Office extraction):
`--pdftotext <path> --unzip <path> --zstd <path>`.
Env vars `PERSONALRAG_ROOT` / `PERSONALRAG_STORE` are equivalent to `--root` / `--store`
and take precedence over the defaults.

## Caveats (status: not yet verified on native Windows)

1. The .exe files are **mingw-w64 cross-builds** (`x86_64-pc-windows-gnu`, linker
   `x86_64-w64-mingw32-gcc`) produced in WSL. The project's official Windows procedure uses
   native MSVC; a native build on the Windows machine is the recommended final step:
   `cargo build --release` (rust-toolchain 1.97.1).
2. GUI runtime behavior WAS verified on the native Windows desktop (see VERIFICATION.md,
   "Native Windows behavior verification" + screenshots/): launch, index build, path search,
   content search with Hits/Location/preview, and no-argument default launch all confirmed.
   Directory-watch behavior was not exercised separately.
3. For document-extraction features on Windows, provisioning must use the repository-provided
   `tools/setup_windows_helpers.ps1 -Install` only (Poppler/Zstandard/tar.exe), per AGENTS.md.
4. Linux ELF binaries exist under `$CARGO_TARGET_DIR/release/` for reference; they are not
   usable on Windows.
