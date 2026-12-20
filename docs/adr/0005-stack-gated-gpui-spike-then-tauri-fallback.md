# Stack: gated GPUI spike; Tauri v2 wholesale fallback, no hybrid

First choice remains Rust + GPUI, but GPUI is 0.x, went standalone 2026-12-09, and feasibility research rates two spec-critical features unproven for a mail workload: sandboxed HTML mail rendering (TextView::html covers "common HTML" only) and the rich-text compose editor (no GPUI component exists). Commitment therefore requires a 1–2 week spike passing four gates, measured on a low-end baseline (8GB RAM, integrated GPU, SSD):

1. **HTML**: ≥18/20 real Gmail/Graph HTML messages render acceptably via TextView::html (no broken layout).
2. **IME**: Japanese composition works in a compose field (conversion + candidate-window placement).
3. **Tray**: close→tray→restore-session→quit lifecycle via gpui-tray.
4. **Perf**: cold start <2s and idle RAM <200MB with a 50k-message cache.

If any gate fails, switch wholesale to Tauri v2 — explicitly no patched-GPUI hybrid (WebView2 embeds in GPUI are experimental, render as unclippable native child HWNDs covering GPUI overlays/toasts/modals, and leave the rich-text editor fully custom either way). WinUI 3/C# is the last resort. Pin gpui/gpui_platform 0.3.0 during the spike; re-evaluate at GPUI 1.0.
