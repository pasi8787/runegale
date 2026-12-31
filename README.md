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

### Google OAuth credentials

The app compiles the Google Client ID and Client Secret in at build time from
the `RUNEGALE_GOOGLE_CLIENT_ID` and `RUNEGALE_GOOGLE_CLIENT_SECRET`
environment variables (there are no defaults). Google's token endpoint
requires the client secret even for PKCE flows on a Desktop-type client;
per Google's installed-app guidance the secret of such a client is not
treated as a confidential value, but the values are baked into the binary
and must never be committed to the repository. Set them before
`npm run dev` / `npm run build`:

```bash
RUNEGALE_GOOGLE_CLIENT_ID=<client-id> \
  RUNEGALE_GOOGLE_CLIENT_SECRET=<client-secret> \
  npm run dev
```

### Layout notes

- The frontend npm project lives in `frontend/`; the Tauri app is in
  `src-tauri/` (Rust crate at the workspace root). The root `package.json`
  exists only to run the Tauri CLI from the repo root — it drives vite via
  `beforeDevCommand`/`beforeBuildCommand` in `src-tauri/tauri.conf.json`.
- Rust workspace crates: `crates/*` plus `src-tauri`. Test them with
  `cargo test -p runegale-gmail -p runegale-store` etc.

### Logging and troubleshooting

The app writes structured logs to the console and to a daily-rotating file in
the platform app data directory (next to `runegale.sqlite3`). See
[`docs/logging.md`](docs/logging.md) for locations, levels, and how to read
sync lifecycle events.