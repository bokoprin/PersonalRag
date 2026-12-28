# Step 7 Windows targeted closure — 20261228-124404

Final decision: **`TARGETED_RETEST_INVALID`**.

Executed from a fresh disposable clone of latest GitHub `main`
(HEAD `ca00fa268961b1eec7632ae97aa674ea13037b99`). The product-source
diff guard against `a33a32a81a344cdbdeee14431fe71a159afe2471` failed
(extensive unexpected `src/` and Cargo changes; `SOURCE_MANIFEST.sha256`
has 23 mismatches). Verification stopped at the diff guard per
`STEP7_WINDOWS_TARGETED_CLOSURE_CODEX_2026-08-30.md`. No product source
was modified. `S7-DOC-002`, capacity measurement, and the oversized
`496256` check were **not executed** and are not claimed as PASS.

Files:

- `PersonalRag_STEP7_WINDOWS_CLOSURE_REPORT_20261228-124404.md` — full report
- `PersonalRag_STEP7_WINDOWS_CLOSURE_COMMANDS_20261228-124404.txt` — exact commands
- `PersonalRag_STEP7_WINDOWS_CLOSURE_LOGS_20261228-124404.txt` — raw log excerpts
- `PersonalRag_STEP7_WINDOWS_CLOSURE_RESULTS_20261228-124404.zip` — evidence bundle
- `SHA256SUMS.txt` — SHA-256 of the above files
