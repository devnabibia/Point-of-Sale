//! PostgreSQL connection and migration bootstrap for the hosted POS backend.
//!
//! This module deliberately does not replace the SQLite Store yet. The business
//! operations must be ported and tested before the web server selects PostgreSQL.

use crate::Result;
use postgres::{Client, NoTls};
use std::sync::Mutex;

pub struct PostgresDatabase {
    client: Mutex<Client>,
}

impl PostgresDatabase {
    /// Connect using a PostgreSQL URL. No TLS is used, so this is intended for
    /// Render's private/internal database URL when the services share a region.
    pub fn connect(database_url: &str) -> Result<Self> {
        if database_url.trim().is_empty() {
            return Err("DATABASE_URL must not be empty".into());
        }
        let mut client = Client::connect(database_url, NoTls)?;
        client.batch_execute("SET search_path TO pos, public")?;
        Ok(Self { client: Mutex::new(client) })
    }

    /// Apply the versioned POS schema. This is explicit; connecting never
    /// changes a database automatically.
    pub fn migrate(&self) -> Result<()> {
        let migration = include_str!("migrations/postgres/001_initial_schema.sql");
        let mut client = self.client.lock()
            .map_err(|_| "PostgreSQL connection lock is poisoned")?;
        client.batch_execute(migration)?;
        client.batch_execute("SET search_path TO pos, public")?;
        Ok(())
    }

    /// Lightweight connectivity check for readiness probes and integration tests.
    pub fn check_connection(&self) -> Result<()> {
        let mut client = self.client.lock()
            .map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_one("SELECT 1", &[])?;
        let value: i32 = row.get(0);
        if value != 1 {
            return Err("PostgreSQL readiness check returned an unexpected value".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_connection_rejects_an_empty_url_before_network_access() {
        let error = PostgresDatabase::connect("   ").err().unwrap();
        assert!(error.to_string().contains("DATABASE_URL"));
    }
}
