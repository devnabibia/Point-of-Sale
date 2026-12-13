# PostgreSQL migration and runtime adapter

The hosted POS schema is defined in `001_initial_schema.sql`. It creates a
dedicated `pos` schema so POS data remains isolated from other applications
that may share the same PostgreSQL server.

## Implemented in this branch

- PostgreSQL client dependency and mutex-protected connection wrapper.
- Explicit schema migration and connectivity check.
- Shared `PosStore` persistence contract used by the web dashboard.
- Runtime backend selection: SQLite remains the default; PostgreSQL can be
  selected explicitly with `POS_STORAGE=postgres`.
- Product operations: create, fetch, list, search, low-stock, valuation,
  stock adjustment, price/active updates.
- Atomic checkout: stock decrements, sale row, and sale items commit together.
- Sale retrieval, recent sales, and transactional void/restock.
- Staff creation with Argon2 hashes, credential verification, session lifecycle,
  staff listing, deactivation with session revocation.
- Daily report totals, payment-method breakdown, and top products.

## PostgreSQL runtime configuration

Set `POS_STORAGE=postgres` and provide `DATABASE_URL`. The migration is
opt-in: set `POS_AUTO_MIGRATE=true` for the first startup (or apply the SQL
file manually with a database role authorized to create the isolated schema).
After the schema exists, leave automatic migration disabled unless you
intentionally want startup to apply the versioned migration again.

SQLite remains the default when `POS_STORAGE` is unset or set to `sqlite`.
The web dashboard uses the same persistence contract for both backends.

## Remaining verification and deployment requirements

The adapter still requires successful CI checks and integration tests against a
disposable PostgreSQL database before production use. The report currently
groups timestamps by UTC date; confirm this matches the shop's intended
business timezone before switching production data.

The current connection uses PostgreSQL `NoTls`, intended only for a private
internal database URL when the web service and database share a region. A
cross-region or external Render database requires a TLS-capable connection
before deployment. Never commit a database URL or credentials.

Render free PostgreSQL instances are temporary and are suitable only for
testing, not durable production storage.
