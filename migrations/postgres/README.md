# PostgreSQL migration and runtime adapter

The hosted POS schema is defined in `001_initial_schema.sql`. It creates a
dedicated `pos` schema so POS data remains isolated from other applications
that may share the same PostgreSQL server.

## Implemented in this branch

- PostgreSQL client with native TLS and certificate/hostname validation.
- Explicit schema migration and connectivity check.
- Shared `PosStore` persistence contract used by the web dashboard.
- Runtime backend selection: SQLite remains the default; PostgreSQL can be
  selected explicitly with `POS_STORAGE=postgres`.
- Product operations, inventory valuation, and stock adjustments.
- Atomic checkout, sale retrieval, recent sales, and transactional void/restock.
- Staff accounts with Argon2 hashes, credential verification, sessions, and
  deactivation with session revocation.
- Daily report totals, payment-method breakdown, and top products, grouped by the configured shop timezone.
- Storage-aware business date so dashboard 'today' metrics follow the shop timezone rather than the Render host timezone.
- CI starts a disposable PostgreSQL 16 service and exercises checkout,
  stock restoration, staff authentication, and session revocation.

## PostgreSQL runtime configuration

Set `POS_STORAGE=postgres` and provide `DATABASE_URL`. The connection uses
TLS with normal certificate and hostname verification. For the first startup,
set `POS_AUTO_MIGRATE=true` or apply the SQL migration manually using a role
authorized to create the isolated schema. Set `POS_TIMEZONE` to the shop's PostgreSQL/IANA timezone (defaults to `Africa/Nairobi`). The dashboard's today metrics, sales reports, and displayed timestamps use this timezone. After the schema exists, disable
automatic migration unless you intentionally want startup to apply the
versioned migration again.

SQLite remains the default when `POS_STORAGE` is unset or set to `sqlite`.

## Verification and deployment cautions

The CI integration test uses only its disposable PostgreSQL service. Never set
`POS_TEST_DATABASE_URL` to a production or shared application database. The shop timezone defaults to `Africa/Nairobi` and can be overridden with `POS_TIMEZONE`. Ensure this matches the business location before going live.

Render is configured as a free web service with an external PostgreSQL URL supplied through the secret `DATABASE_URL`; it has no local persistent disk. Use a database provider whose free-tier retention and limits you understand. Render's own free PostgreSQL is temporary and should be treated as test-only, not durable production storage. Do not reuse another application's database without an explicitly isolated schema and a reviewed backup/recovery plan. The first deployment runs the idempotent schema migration with `POS_AUTO_MIGRATE=true`.
