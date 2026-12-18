# Point of Sale

A lightweight Rust cashier terminal for Kenyan businesses. The browser opens directly to the sale screen; there is no separate POS login or SSO handoff.

## Production architecture

- **Inventra is the system of record** for products, branch stock, prices, tax, cashier shifts and completed sales.
- The POS server proxies requests to Inventra. Integration credentials stay on the server and are never sent to browser JavaScript.
- Checkout is remote-only when Inventra integration is configured. An Inventra outage never falls back to a local stock ledger.
- Checkout requests use an idempotency key. If a network response is lost, retrying the same checkout reconciles the original sale instead of creating a duplicate.
- PostgreSQL is supported for the POS runtime. SQLite remains available for local standalone development.

## Render configuration

Set these variables on the POS web service:

| Variable | Purpose |
|---|---|
| `PORT` | Supplied by Render; HTTP listener uses this port. |
| `POS_STORAGE` | Set to `postgres` for the hosted PostgreSQL adapter. |
| `DATABASE_URL` | PostgreSQL connection string when `POS_STORAGE=postgres`. |
| `INVENTRA_API_URL` | HTTPS base URL of the Inventra API, without a trailing slash or `/api` suffix. |
| `INVENTRA_POS_INTEGRATION_KEY` | Server-to-server integration secret shared with Inventra. Keep it in Render environment variables only. |
| `INVENTRA_BRANCH_ID` | Positive ID of the Inventra branch served by this terminal. |
| `POS_SHOP` | Optional receipt/business label. |
| `POS_CURRENCY` | Optional currency code; defaults to `KES`. |

The Inventra API must be configured with the matching integration key and branch authorization. Do not put the integration key in HTML, JavaScript, source control, or a public build variable.

## Cashier workflow

1. Open the POS URL. The terminal loads directly into **New sale**.
2. Confirm the Inventra connection banner reports a successful catalogue sync.
3. Open or verify the current cashier shift.
4. Scan a barcode with a USB/Bluetooth scanner, or use the camera scanner on a supported HTTPS browser.
5. Add items and complete checkout. Inventra validates current prices, stock, tax and shift before recording the sale.

If the connection or shift cannot be verified, checkout remains blocked. Use **Sync from Inventra** or **Retry shift** after service connectivity is restored.

## Payments

- Cash and card are recorded as tender classifications in Inventra.
- M-Pesa uses Inventra's STK Push/payment-intent flow. The sale is recorded only after the payment intent is confirmed as paid.
- Card acquiring is not integrated by this terminal.
- Discount entry is restricted to an authenticated owner/manager workflow; the direct cashier terminal does not grant that permission.

## Local development

Requirements: Rust toolchain and Cargo.

Run the standalone terminal:

```sh
cargo run --release
```

Run the browser service locally:

```sh
cargo run --release -- --web
```

By default, local development uses SQLite at `pos.db`. To use PostgreSQL, set `POS_STORAGE=postgres` and `DATABASE_URL`.

Run tests:

```sh
cargo test
```

## Security and operational notes

- The Inventra integration secret is injected into the POS server environment and sent only in the server-to-server `X-POS-Integration-Key` header.
- The terminal has no browser login token and no SSO redirect.
- Inventra remains authoritative for stock deductions and sale records.
- Do not enable live payment processing until the full checkout and payment callback flows have been verified against a test tenant.
