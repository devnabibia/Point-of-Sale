# Rust POS ↔ Inventra integration

## System of record

Inventra is authoritative for tenant businesses, branches, products, prices, stock, sales, sale payments, voids and returns. The Rust POS is the cashier interface. Connected sales must never be written to the POS-local sales or stock ledger.

The integration is server-to-server over HTTPS. `INVENTRA_API_TOKEN` is read only by the POS server and is never sent to browser JavaScript, returned by an endpoint, or written to logs.

## Runtime configuration

Configure these variables on the POS server only:

- `INVENTRA_API_URL`: HTTPS base URL of the Inventra API.
- `INVENTRA_API_TOKEN`: tenant-scoped bearer session belonging to the intended Inventra business.
- `INVENTRA_BRANCH_ID`: positive ID of an active branch in that tenant.

Use a dedicated least-privilege Inventra manager account. Inventra bearer sessions expire after 30 days and must be rotated in Render before expiry. The first rollout supports one configured tenant session and one branch per POS deployment. Inventra remains responsible for authorization; its owner/manager roles are required for voids and returns.

## Catalogue and checkout

The POS fetches the configured branch, active products, branch stock and tenant tax settings. Product stock is joined by Inventra `product_id`. Checkout resolves a SKU only when exactly one active Inventra product matches it; duplicate SKUs are rejected rather than guessed.

The connected checkout path:
1. Uses Inventra's stored unit prices and current tenant tax settings.
2. Sends product IDs, quantities and `discount_cents` to `POST /sales`.
3. Maps POS `cash`, `card`, and `mobile` to Inventra `cash`, `card`, and `mpesa`.
4. Records a payment equal to the server-calculated sale total. Cash change is calculated by the POS; card/M-Pesa collection is not initiated by this integration.
5. Does not write the transaction to the local POS sales or stock ledger.

Inventra computes the final sale total server-side from its authoritative product prices, discount and tenant tax policy. Client-supplied prices or tax rates are not accepted as the source of truth. A tenant without a saved tax setting currently defaults to 0 basis points; an owner/manager must configure the business's approved rate before live sales.

## Idempotency and recovery

Every connected checkout must include an `Idempotency-Key`. The POS stores the key and exact request fingerprint in browser session storage. It reuses the key for the same payload, blocks a different payload while the previous outcome is uncertain, and clears the pending key only after success or a definitive client-side rejection.

Before attempting a sale, the POS asks Inventra's tenant-scoped `GET /pos/idempotency/{key}` endpoint whether that key already committed. This handles a lost response without creating a duplicate sale. Never create a fresh key simply because a network request timed out.

## Sales, voids and returns

When Inventra is configured:
- `GET /api/sales` reads recent sales from Inventra for the configured branch.
- `POST /api/sales/:id/void` proxies a void to Inventra. Inventra authorizes the action and restores stock transactionally.
- `POST /api/sales/:id/returns` proxies item return details to Inventra. Inventra validates quantities, records the refund method and optionally restores stock.

The dashboard exposes these actions to a POS administrator. The upstream Inventra API still enforces its own owner/manager permissions; the POS administrator role does not grant Inventra privileges. Local-only reports, voids and transaction records are not a reconciliation source for connected sales.

## Failure behavior and remaining work

- If Inventra is configured, checkout never falls back to local checkout after an upstream error.
- A failed catalogue refresh does not mutate local inventory.
- A checkout timeout is an unknown outcome; retain and reuse the same key and payload.
- A stock rejection must be followed by a catalogue refresh.
- Connected M-Pesa checkout now starts Daraja STK Push through Inventra using an amount calculated server-side from the current branch catalogue and tenant tax policy. The POS polls the Inventra payment intent and submits the sale only after Inventra confirms the payment; it binds the confirmed intent to one sale using the `INVENTRA-PAY:{id}` reference. Pending checkout key, cart snapshot and payment intent are retained in session storage for recovery after a reload. Daraja requires whole-KES amounts; amounts with fractional shillings are rejected before the prompt. Card remains a tender classification only; Stripe card collection is not wired into this POS flow.
- End-to-end verification against a dedicated Inventra test tenant and branch is still required before production rollout. Verify the Inventra service's Daraja environment and callback secrets before sending any STK Push; do not test against production credentials with a real customer's phone.
- Multi-tenant cashier identity mapping, richer remote sales reporting, and automated payment collection remain future work.

## Current implementation status

The POS PR includes server-side catalogue sync, connected checkout, idempotency reconciliation, remote sales history, and remote void/return proxy routes. The Inventra PR supplies tenant tax/discount persistence and the idempotency lookup endpoint.

Both pull requests remain draft and unmerged. No production deployment has been performed. Enable the integration only after CI passes on the latest commits and the configured test tenant has been used to verify checkout, retry, stock deduction, void, return and tenant isolation end to end.
