# runegale

Desktop mail client (Tauri v2 + Rust + React).

## Development

All commands run **from the repository root**.

```bash
npm install      # root: Tauri CLI (dev entry point)
npm run setup    # frontend deps (one-time; also after pulling frontend changes)
npm run dev      # start vite + tauri dev with hot reload
npm run build    # production frontend + Rust build
npm test         # frontend tests (vitest)
npm run lint     # frontend type-check (tsc --noEmit)
```

### Google OAuth client id

The app compiles the Google Client ID in at build time from the
`RUNEGALE_GOOGLE_CLIENT_ID` environment variable (there is no default).
Set it before `npm run dev` / `npm run build`:

```bash
RUNEGALE_GOOGLE_CLIENT_ID=<client-id> npm run dev
```

### Layout notes

- The frontend npm project lives in `frontend/`; the Tauri app is in
  `src-tauri/` (Rust crate at the workspace root). The root `package.json`
  exists only to run the Tauri CLI from the repo root — it drives vite via
  `beforeDevCommand`/`beforeBuildCommand` in `src-tauri/tauri.conf.json`.
- Rust workspace crates: `crates/*` plus `src-tauri`. Test them with
  `cargo test -p runegale-gmail -p runegale-store` etc.