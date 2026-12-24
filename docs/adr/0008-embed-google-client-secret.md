# Embed the Google client secret in the Desktop OAuth client

Google's token endpoint rejects authorization-code exchanges and refreshes from
Desktop-type OAuth clients that omit `client_secret` with HTTP 400
`invalid_request`, even when PKCE is used — the parameter is documented as
optional for installed apps, but the endpoint requires it in practice.
Runegale's desktop binary is a public client that, per Google's own guidance,
cannot keep a secret confidential anyway, so the secret is compiled in at build
time from `RUNEGALE_GOOGLE_CLIENT_SECRET`, mirroring `RUNEGALE_GOOGLE_CLIENT_ID`;
a missing secret fails the flow early with `missing_client_secret` instead of
surfacing the provider error. The value is covered by the existing log
redaction (sensitive-key fragment `secret`) and never appears in auth URLs or
committed files.

## Considered Options

- Omit the secret and rely on PKCE alone: rejected — the endpoint answers 400
  `invalid_request` for Desktop clients.
- Proxy the exchange through a server that holds the secret: rejected —
  Runegale is a local desktop app with no backend; a proxy would add an
  operational dependency and a failure mode to every token refresh.
- Embed the secret at build time: accepted — matches how the client ID is
  already supplied and how Google expects desktop clients to behave.