# Stack: gated GPUI spike; Tauri v2 wholesale fallback, no hybrid

First choice remains Rust + GPUI, but GPUI is 0.x, went standalone 2026-12-09, and feasibility research rates two spec-critical features unproven for a mail workload: sandboxed HTML mail rendering (TextView::html covers "common HTML" only) and the rich-text compose editor (no GPUI component exists). Commitment therefore requires a 1–2 week spike passing four gates, measured on a low-end baseline (8GB RAM, integrated GPU, SSD):

1. **HTML**: ≥18/20 real Gmail/Graph HTML messages render acceptably via TextView::html (no broken layout).
2. **IME**: Japanese composition works in a compose field (conversion + candidate-window placement).
3. **Tray**: close→tray→restore-session→quit lifecycle via gpui-tray.
4. **Perf**: cold start <2s and idle RAM <200MB with a 50k-message cache.

If any gate fails, switch wholesale to Tauri v2 — explicitly no patched-GPUI hybrid (WebView2 embeds in GPUI are experimental, render as unclippable native child HWNDs covering GPUI overlays/toasts/modals, and leave the rich-text editor fully custom either way). WinUI 3/C# is the last resort. Pin gpui/gpui_platform 0.3.0 during the spike; re-evaluate at GPUI 1.0.

## Outcome (2026-12-21): Gate 1 FAILED → Tauri v2 accepted

The spike ran on the pinned GPUI 0.3.0 / gpui-base 1.0.0 harness and failed **Gate 1 (HTML mail rendering)** at 5/5 representative messages (screenshots + originals in the private spike repo, `spike-evidence/gate1/`). Root cause is structural in gpui-base, not fixable at the application layer: `<style>` blocks are dropped, inline box styles (colors, backgrounds, padding) are ignored, and `parse_table_cell` flattens nested-table cell contents to plain text — so table-based HTML mail (the normal shape of real mail) collapses or loses all styling. Only simple flat-text tables render acceptably (1 of 5). Gates 2–4 were not run: the decision rule below makes their outcome irrelevant once Gate 1 fails ("Gate 1 fails but 2–4 pass → still Tauri").

Decision: **wholesale switch to Tauri v2**, per the rule above. No patched-GPUI hybrid; WinUI 3/C# fallback not needed. GPUI is abandoned for this app. Spec §1 updated to match (v1.4, 2026-12-21).
