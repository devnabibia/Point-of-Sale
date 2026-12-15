# Inventra SSO integration contract

The Point of Sale service is a trusted server-side client of Inventra, not an independent inventory system.

## Browser flow

- POS is launched from an authenticated Inventra session with a short-lived one-time handoff code.
- POS exchanges the code server-to-server. The browser never receives the Inventra bearer token or the POS service secret.
- After exchange, open the checkout screen directly. Do not show the POS local login overlay for a valid Inventra handoff.
- The POS session must be bound to Inventra user ID, tenant ID, branch ID, role, and expiry.

## Backend flow

- Add a server-side handoff exchange endpoint.
- Store only a hash of the POS session token; associate the session with the verified Inventra identity and scope.
- Derive tenant, branch, and role from the verified POS session on every request. Ignore corresponding values supplied by the browser.
- Send catalog, checkout, sales, void, and return operations to Inventra with the short-lived POS-scoped grant.
- Remove global branch selection and global Inventra user credentials from production request paths. Never use a single global token to represent all cashiers.
- Keep local login only as a temporary development fallback, not as the normal Inventra-launched path.

## Verification checklist

- Valid code works once and opens checkout directly.
- Replay, expired code, wrong audience, and invalid service authentication are rejected.
- Tenant A cannot read or modify Tenant B data.
- A branch from another tenant is rejected.
- Cashier permissions are enforced by Inventra, not inferred from the POS UI.
- POS cannot create or alter products/stock independently of Inventra.
