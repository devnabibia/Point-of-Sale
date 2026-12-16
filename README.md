# Point of Sale

The Rust cashier application for Inventra. The hosted browser POS is opened from an authenticated Inventra account and uses a short-lived, one-time SSO handoff. Inventra remains the source of truth for users, branches, products, prices, stock, sales, returns and payment state.

## Hosted architecture

- Inventra authenticates the user and issues a one-time handoff code.
- The browser sends that code to the POS server; the code is exchanged server-to-server with Inventra.
- The POS stores the resulting scoped credential in an HttpOnly, Secure cookie. The credential is not exposed to browser JavaScript.
- Every POS data request is validated against Inventra before the request is served.
- Catalogue, checkout, sales history, voids, returns and supported payment flows are proxied to Inventra.
- Checkout requires an idempotency key. Upstream failures do not fall back to a local stock ledger.
- The POS server does not require a separate cashier login or local administrator account.

## Render configuration

The hosted service uses PostgreSQL and requires these environment variables:

| Variable | Purpose |
|---|---|
| `POS_STORAGE` | Set to `postgres`. |
| `DATABASE_URL` | PostgreSQL connection string. |
| `POS_AUTO_MIGRATE` | Set to `true` to apply POS database migrations at startup. |
| `INVENTRA_API_URL` | HTTPS base URL of the Inventra API, without a trailing slash or `/api` suffix. |
| `POS_SSO_SHARED_SECRET` | Shared server-to-server secret; must match the value configured on Inventra. |
| `POS_SSO_AUDIENCE` | The POS audience configured in Inventra. |
| `POS_CURRENCY` | Display currency (default `KES`). |
| `POS_TIMEZONE` | Business timezone (Render deployment uses `Africa/Nairobi`). |
| `PORT` | Supplied by Render. |

Never put the SSO secret, database URL or POS session credential in frontend code, commit them to source control, or include them in support screenshots.

## Local development

Requirements: stable Rust toolchain and (for the hosted-mode database path) PostgreSQL.

Run the checks:

```sh
cargo check --all-targets
cargo test --all-targets
```

Run the web server locally with a PostgreSQL database and the same SSO environment variables used by a test Inventra environment:

```sh
cargo run --release -- --web
```

The root page serves the cashier interface. For an end-to-end browser test, launch Point of Sale from a signed-in Inventra test account; opening the POS URL directly should not grant access to business data.

## Terminal mode

The original local terminal interface remains available for isolated development and demonstrations:

```sh
cargo run --release
```

It uses a local SQLite file (`POS_DB`, default `pos.db`) and is separate from the hosted Inventra-connected browser workflow. Do not use terminal-mode data as production Inventra inventory or sales data.

## Security and operational notes

- Inventra-issued handoff codes are one-time and short-lived.
- POS credentials are held in HttpOnly, Secure cookies and checked against Inventra.
- Redirects are disabled for server-to-server requests.
- Remote error bodies are not echoed into logs or user-facing errors.
- Do not configure legacy local staff credentials for the hosted SSO service.
- Cash checkout is supported through the Inventra integration. Card acquiring and automatic Daraja reversal are not implemented by this POS; verify payment capabilities and callbacks in a test tenant before enabling them operationally.
- Run database backups and restore drills for the PostgreSQL service. A successful deployment is not a substitute for a verified recovery test.

## API routes

The authenticated POS proxy exposes:

- `GET /api/integrations/pos/me`
- `GET /api/integrations/pos/catalog`
- `GET /api/integrations/pos/sales`
- `POST /api/integrations/pos/sales`
- `POST /api/integrations/pos/sales/{id}/void`
- `POST /api/integrations/pos/sales/{id}/returns`
- `GET /api/integrations/pos/payments/config`
- `POST /api/integrations/pos/payments/mpesa`
- `GET /api/integrations/pos/payments/{id}`

The SSO exchange endpoints are intended for the browser bootstrap and POS server; they are not a substitute for Inventra authentication.
