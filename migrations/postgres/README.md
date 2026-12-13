# PostgreSQL migration and connection groundwork

The hosted POS schema is defined in `001_initial_schema.sql`. It creates a
dedicated `pos` schema so POS data remains isolated from other applications
that may share the same PostgreSQL server.

## Implemented in this branch

- PostgreSQL client dependency and mutex-protected connection wrapper.
- Explicit schema migration and connectivity check.
- Product operations: create, fetch, list, search, low-stock, inventory summary,
  stock adjustment, price/active updates, and product count.
- Atomic checkout: stock decrements, sale row, and sale items commit together.
- Sale retrieval, recent sales, and transactional void/restock.
- Staff creation with Argon2 hashes, credential verification, session lifecycle,
  staff listing, and deactivation with session revocation.
- Daily report totals, payment-method breakdown, and top products.

## Not yet implemented / verified

The web handlers still use the existing SQLite `Store`; this PostgreSQL adapter
is not yet selected by the application at runtime. It must not be deployed as
a PostgreSQL-backed POS yet. Remaining work includes a backend abstraction for
the web layer, integration tests against a disposable PostgreSQL database,
migration/compatibility review, and successful CI verification.

The adapter preserves atomic checkout and void/restock using PostgreSQL
transactions. The report currently groups timestamps by UTC date; confirm this
matches the shop's intended business timezone before switching production data.

## Render connection requirements

The current bootstrap uses PostgreSQL `NoTls`, intended for Render's private
internal database URL when the web service and database are in the same region.
If the selected database is in another region, or only an external URL is
available, a TLS-capable connector and an explicit connection policy are
required before deployment. Never commit a database URL or credentials.

Render free PostgreSQL instances are temporary and should only be used for
testing; they are not durable production storage.
