# Point of Sale — Rust + SQLite

A terminal point-of-sale application with an integrated inventory module. Inventory and checkout use the **same SQLite product records**; no separate inventory file or duplicate stock database is created.

## POS features
- Product catalogue and stock control
- Cart with percentage/fixed discounts and configurable tax
- Cash, card and mobile-money payment recording
- Receipts, sales history, sale voiding with stock restoration
- Daily sales reports

## Inventory module
- Add products with SKU, name, category, unit price, opening quantity and per-product minimum stock
- List and search by SKU, product name or category
- Receive/restock inventory and manually adjust stock
- Change prices and deactivate/reactivate products
- Low-stock report based on each product's own minimum threshold
- Inventory summary: active product count, total units and stock valuation
- Completed POS sales reduce inventory automatically; voided sales restore stock
- Existing SQLite databases are upgraded automatically with category and minimum-stock columns

## Run
```sh
cargo run --release -- --seed
cargo test
```

## Configuration
- `POS_DB`: SQLite database path (default `pos.db`)
- `POS_SHOP`: shop name on receipts (default `My Shop`)
- `POS_CURRENCY`: currency code (default `KES`)
- `POS_TAX_BPS`: tax rate in basis points (default `1600` = 16%)

Money remains stored as integer minor units. The standalone inventory program's TSV persistence is replaced by the POS application's SQLite database so sales and stock remain consistent.

## Browser dashboard and staff access

Start the web server:

```sh
cargo run --release -- --web
```

On first startup with an empty database, set the bootstrap administrator credentials.

Linux/macOS:
```sh
export POS_ADMIN_EMAIL="admin@example.com"
export POS_ADMIN_PASSWORD="use-a-unique-password-of-at-least-12-characters"
cargo run --release -- --web
```

Windows PowerShell:
```powershell
$env:POS_ADMIN_EMAIL = "admin@example.com"
$env:POS_ADMIN_PASSWORD = "use-a-unique-password-of-at-least-12-characters"
cargo run --release -- --web
```

Open `http://localhost:8080` and sign in with those credentials. The initial administrator is created once; later staff accounts are managed from the Staff page. After the first administrator is successfully created in production, remove `POS_ADMIN_EMAIL` and `POS_ADMIN_PASSWORD` from the Render service environment to reduce secret exposure.

### Web configuration

- `POS_ADMIN_EMAIL` and `POS_ADMIN_PASSWORD`: required only when the SQLite database has no staff accounts; password minimum is 12 characters.
- `PORT`: HTTP listen port (default `8080`; supplied automatically by Render).
- `POS_DB`, `POS_SHOP`, `POS_CURRENCY`, `POS_TAX_BPS`: same settings as the terminal application.

### Staff security

- Passwords are stored as Argon2 password hashes, never plaintext.
- Login creates a random bearer session whose SHA-256 hash is stored in SQLite.
- Sessions expire after 12 hours and can be revoked on sign-out or when a staff account is disabled.
- Roles: administrators can manage staff, products and stock; cashiers can process sales and view inventory/reports.
- Public registration is disabled. Only an administrator can create additional staff accounts.

Use HTTPS when hosting. The browser stores the active session token in session storage; keep the dashboard protected from cross-site scripting and do not expose secrets in source control.


## Inventra integration

Inventra is the source of truth for connected branch inventory, prices, tax policy, sales, voids and returns. The Rust POS serves the cashier interface and talks to Inventra only from its server process.

Configure these variables on the POS server (Render Environment page):
- `INVENTRA_API_URL`: HTTPS Inventra API base URL, without a trailing slash or `/api` suffix.
- `INVENTRA_API_TOKEN`: a tenant-scoped Inventra bearer session for a dedicated owner/manager integration account. Never expose this secret to browser code or commit it.
- `INVENTRA_BRANCH_ID`: positive ID of an active branch in that tenant.

When configured, POS checkout is remote-only: it resolves products to Inventra IDs, uses Inventra prices and tenant tax, sends discounts, and relies on Inventra's transaction to deduct stock. Upstream failures never fall back to local checkout. The POS reads remote sales history and proxies manager-authorized voids and returns to Inventra. Catalog cache is for display only.

Checkout uses a stable idempotency key and reconciles an uncertain response through Inventra before retrying. Connected M-Pesa checkout calculates the amount from the current Inventra catalogue and tax policy, starts Daraja STK Push through Inventra, waits for a confirmed payment intent, and only then records the sale. Daraja STK Push requires whole-KES totals. Card is currently a tender classification only; card acquiring is not wired into this POS flow.

The POS server exposes authenticated proxy routes:
- `GET /api/integrations/inventra/catalog`
- `POST /api/integrations/inventra/mpesa`
- `GET /api/integrations/inventra/payments/{id}`
- `GET /api/sales`, `POST /api/sales/{id}/void`, and `POST /api/sales/{id}/returns`

Do not enable connected mode until a dedicated tenant-scoped bearer session and branch ID are configured and checkout, retry, stock deduction, void, return and M-Pesa callback flows have been verified against a test tenant. If a payment is confirmed but stock changes before the sale is recorded, manual payment reconciliation/refund may be required; automatic Daraja reversal is not implemented.
