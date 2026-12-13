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

## Browser dashboard

The same POS and inventory database can now be used through a responsive browser dashboard.

Start the web server locally:

```sh
# Linux/macOS
export POS_API_TOKEN="$(openssl rand -hex 32)"
cargo run --release -- --web

# Windows PowerShell
$env:POS_API_TOKEN = [guid]::NewGuid().ToString("N") + [guid]::NewGuid().ToString("N")
cargo run --release -- --web
```

Open `http://localhost:8080` and enter the token when prompted.

### Web configuration

- `POS_API_TOKEN`: required bearer token (minimum 24 characters); the API refuses to start without it.
- `PORT`: HTTP listen port (default `8080`; supplied automatically by many hosts).
- `POS_DB`, `POS_SHOP`, `POS_CURRENCY`, `POS_TAX_BPS`: same settings as the terminal application.

The dashboard includes an overview, SKU-based checkout, product search and stock adjustment, sales history, and today's report. Checkout and inventory changes use the existing SQLite store, so a completed sale deducts stock in the same transaction as the terminal POS.

### Security note

This first browser release uses one administrator bearer token, not individual user accounts or role-based permissions. Keep `POS_API_TOKEN` secret, use HTTPS when hosted, and do not commit it to Git. Multi-user authentication, cashier roles, audit trails, and payment-provider integrations remain future work.
