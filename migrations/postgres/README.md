# PostgreSQL migration and connection groundwork

The hosted POS schema is defined in `001_initial_schema.sql`. It creates a
dedicated `pos` schema so products, sales, sale items, staff users, and sessions
remain isolated from other applications in a shared PostgreSQL database.

## Implemented in this branch

- PostgreSQL client dependency.
- `postgres_db.rs` connection wrapper with a mutex-protected client.
- Explicit schema migration method using the versioned SQL file.
- A simple PostgreSQL connectivity check.
- Search path is set to `pos, public` after connecting and migrating.

The migration is explicit: merely connecting does not modify the database.

## Not yet implemented

The POS web handlers still use the existing SQLite `Store`. The PostgreSQL
connection wrapper is not yet wired into checkout, inventory, reports, or staff
authentication. Do not set `DATABASE_URL` on the live service or deploy this
branch as a PostgreSQL-backed POS until those operations are ported and tested.

The remaining adapter must preserve atomic stock decrement + sale creation,
sale void/restock, case-insensitive SKU lookup, Argon2 password verification,
session expiry, and report date handling.

## Render connection requirements

The current bootstrap uses PostgreSQL `NoTls`, intended for Render's private
internal database URL when the web service and database are in the same region.
If the selected database is in another region, or only an external URL is
available, a TLS-capable connector and an explicit connection policy are
required before deployment. Never commit a database URL or credentials.

Render free PostgreSQL instances are temporary and should only be used for
testing; they are not durable production storage.
