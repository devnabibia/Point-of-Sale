# Rust POS ↔ Inventra integration

## Decision

Inventra is the authoritative system for business accounts, branches, products, prices and stock. The Rust POS remains the cashier client. The POS must not independently change Inventra stock or write directly to Inventra's database.

The integration is server-to-server over HTTPS. No Inventra bearer token, database URL or other secret is sent to browser JavaScript.

## Existing Inventra API contract

The Go API already provides the core primitives:

- `POST /auth/login` issues a tenant-scoped bearer session.
- `GET /auth/me` identifies the current user, tenant and role.
- `GET /branches?active_only=true` lists the signed-in tenant's active branches.
- `GET /products?active_only=true&limit=500&offset=0` lists its active products.
- `GET /stock?branch_id=<id>&limit=5000&offset=0` returns branch-specific stock and product IDs.
- `POST /sales` creates a sale, validates active products and stock, records payments, and deducts stock in one transaction.
- `GET /sales/{id}` reads the resulting sale.
- `POST /sales/{id}/void` is manager/owner-only and restores stock transactionally.

All tenant-scoped calls require `Authorization: Bearer <Inventra session>`. The integration must use the selected tenant's session and an active branch belonging to that tenant.

## Product and stock synchronization

The POS should refresh its catalog from Inventra and join products to stock by `product_id` for the configured branch. Use SKU as the stable human-readable matching key, but use Inventra's numeric `product_id` when creating a sale.

Inventra's `Product` response currently exposes `id`, `sku`, `barcode`, `name`, `category`, `unit_price`, `cost_price`, `reorder_level`, and `is_active`. Stock rows expose `branch_id`, `product_id`, `sku`, `product_name`, `quantity`, and `reorder_level`.

A catalog refresh must be paginated until all rows are retrieved. Inactive products must not be sold. The POS may cache catalog data for display/offline browsing, but it must refresh availability and rely on Inventra's transactional stock validation at checkout.

## Checkout mapping

Inventra currently accepts this request at `POST /sales`:

```json
{
  "branch_id": 1,
  "customer": null,
  "customer_id": null,
  "items": [
    { "product_id": 123, "quantity": 2 }
  ],
  "payments": [
    { "method": "cash", "amount": 250.00, "reference": null }
  ],
  "shift_id": 0
}
```

Send a unique `Idempotency-Key` header for every checkout attempt and reuse that same key when retrying the same checkout. Never create a new key merely because a network request timed out. Inventra returns the existing committed sale for a repeated key with the same request body and rejects reuse with a different body.

Map Rust payment methods as follows: `cash` → `cash`, `card` → `card`, `mobile` → `mpesa`. Amounts in the Inventra API are decimal currency units; Rust POS money is integer minor units, so convert cents to a two-decimal amount without floating-point rounding drift.

## Important checkout compatibility gap

Inventra currently computes the sale total from its stored product prices and requires payment amounts to equal that total exactly. Its current `POST /sales` request does not accept POS discount or tax amounts. The Rust POS currently supports discounts and configurable tax (default 16%).

Therefore, do not enable live checkout synchronization while non-zero POS discounts or tax are possible. Before enabling production checkout, extend Inventra's sale model and migration to persist subtotal, discount and tax, and calculate the final amount server-side using an explicitly agreed tax policy. Do not trust a client-supplied final total or unit price. Until that contract is implemented and tested, the integration may safely provide read-only catalog/stock synchronization only.

## Authentication and tenant isolation

For the first rollout, configure one Inventra integration session and one active branch per POS deployment using server-side environment variables. The bearer token must belong to the intended Inventra tenant and must never be committed to Git or exposed to the browser. The POS must fail closed if the token, branch, or API URL is missing or invalid.

A later multi-tenant rollout should exchange each cashier's Inventra login for a short-lived POS session or use a dedicated scoped integration credential. Do not silently map unrelated local POS accounts to a shared Inventra tenant.

## Failure and offline behavior

- A failed catalog refresh must not overwrite a previously good cache with an empty catalog.
- A checkout timeout is an unknown outcome, not a failed sale. Retry with the same idempotency key or query the result before attempting another checkout.
- Never decrement local stock and then assume Inventra accepted the sale.
- If Inventra rejects checkout because stock changed, show the rejection and refresh the catalog.
- Offline checkout remains pending and must not be reported as a completed Inventra sale until the API confirms it.
- Void/refund actions must be initiated in Inventra so its stock ledger remains authoritative.

## Current implementation status

The POS server now routes checkout to Inventra whenever `INVENTRA_API_TOKEN` is configured. In that mode it:
- Loads the configured Inventra branch catalogue and stock before checkout.
- Resolves each SKU to exactly one active Inventra product ID; duplicate SKUs are rejected as ambiguous.
- Uses Inventra's current unit prices and tenant tax policy to calculate the expected payment amount in integer minor units.
- Sends product IDs, quantities, the discount amount and one exact payment line to `POST /sales`.
- Requires the browser to supply an `Idempotency-Key`; the dashboard retains the key for the same payload across retries and creates a new key when the payload changes.
- Does not write a connected checkout to the POS-local sales or stock ledger.

When the Inventra token is configured, an upstream checkout error never falls back to a local sale. Cash change is calculated by the POS; the payment amount recorded in Inventra is the exact server-calculated sale total. Card and mobile methods map to Inventra `card` and `mpesa` records. This records the tender type only; it does not itself initiate a card or Daraja payment transaction.

The POS still has local-only sales history, reporting and void flows. Do not use those local-only views to reconcile Inventra-connected transactions. Remote sale history, remote void/return operations, automated M-Pesa collection and end-to-end deployment verification remain follow-up work before production rollout.

## Rollout gates

1. Read-only branch, product and stock sync.
2. Tests for pagination, branch isolation, token rejection and stale stock.
3. Add Inventra-side persisted tax/discount support and migration.
4. Idempotent checkout and reconciliation tests.
5. Controlled deployment with a test tenant and branch before production credentials are configured.
