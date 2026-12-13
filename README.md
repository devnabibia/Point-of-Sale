# pos — terminal point of sale in Rust

Features: product catalog & stock, cart with percent/fixed discounts, tax,
cash / card / mobile-money payments with change, 40-column receipts,
sales history, voids that restock, low-stock list, daily report.
Data lives in SQLite (bundled; no system library needed). Money is integer cents.

    cargo run --release -- --seed      # load demo products
    cargo test

Config (env): POS_DB, POS_SHOP, POS_CURRENCY, POS_TAX_BPS (1600 = 16%).
Sale commands: add <sku> [qty], qty, rm, find, disc 10% | disc 5.00 | disc off, list, pay, cancel.
