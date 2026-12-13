# PostgreSQL migration groundwork

The hosted POS PostgreSQL schema is defined in `001_initial_schema.sql`.
It creates a dedicated `pos` schema and keeps products, sales, sale items,
staff users, and sessions separate from any other application schemas in the
same PostgreSQL database.

## Important status

This migration file is groundwork only. The Rust application currently uses
SQLite through `rusqlite`; it does not yet connect to PostgreSQL or execute
this migration. Do not point the production POS service at a PostgreSQL
`DATABASE_URL` until the Rust PostgreSQL storage adapter is implemented and
integration-tested.

The SQL is designed for PostgreSQL and uses identity columns, booleans,
timestamp-with-time-zone values, foreign keys, and indexes. The application
adapter must explicitly set its search path to `pos` or schema-qualify every
table reference. It must also preserve atomic stock decrement + sale creation,
sale void/restock, Argon2 password verification, and session expiry behavior.

The free Render database is temporary and should only be used for testing.
