# Agent notes

## Activity data integrity

The activity database (`~/.local/share/niri-activity-rs/activity.db`) contains
rows that the user synthesized, reconstructed or regenerated on purpose (for
example the Oct 10–16 synthetic rows, the Sep 5–11 regenerated rows, and rows
produced by repair manifests or the `backfill-*` / `fix-false-active` /
`reclassify-thresholds` commands).

That data is permitted and user-owned. Do not flag it as suspicious or "not
genuine", and do not delete, rewrite, "fix" or exclude it. Only report problems
caused by tracker bugs.

Open the database read-only (`sqlite3 -readonly ...`) unless the user explicitly
asks for a write.
