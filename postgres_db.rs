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


    fn product_from_row(row: &postgres::Row) -> crate::db::Product {
        crate::db::Product {
            id: row.get(0), sku: row.get(1), name: row.get(2),
            category: row.get(3), price: row.get(4), stock: row.get(5),
            min_stock: row.get(6), active: row.get(7),
        }
    }

    /// Insert a product into the isolated PostgreSQL inventory.
    pub fn add_product_with_details(&self, sku: &str, name: &str, category: &str, price: i64, stock: i64, min_stock: i64) -> crate::Result<i64> {
        if sku.trim().is_empty() || name.trim().is_empty() {
            return Err("SKU and name are required".into());
        }
        if price < 0 || stock < 0 || min_stock < 0 {
            return Err("price, quantity and minimum stock cannot be negative".into());
        }
        let category = if category.trim().is_empty() { "General" } else { category.trim() };
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_one(
            "INSERT INTO pos.products (sku,name,category,price_cents,stock,min_stock) VALUES ($1,$2,$3,$4,$5,$6) RETURNING id",
            &[&sku.trim(), &name.trim(), &category, &price, &stock, &min_stock],
        )?;
        Ok(row.get(0))
    }

    pub fn get_product(&self, sku: &str) -> crate::Result<Option<crate::db::Product>> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_opt(
            "SELECT id,sku,name,category,price_cents,stock,min_stock,active FROM pos.products WHERE lower(sku)=lower($1)",
            &[&sku.trim()],
        )?;
        Ok(row.as_ref().map(Self::product_from_row))
    }

    pub fn list_products(&self, include_inactive: bool) -> crate::Result<Vec<crate::db::Product>> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let sql = if include_inactive {
            "SELECT id,sku,name,category,price_cents,stock,min_stock,active FROM pos.products ORDER BY lower(name)"
        } else {
            "SELECT id,sku,name,category,price_cents,stock,min_stock,active FROM pos.products WHERE active=TRUE ORDER BY lower(name)"
        };
        Ok(client.query(sql, &[])?.iter().map(Self::product_from_row).collect())
    }

    pub fn search_products(&self, term: &str) -> crate::Result<Vec<crate::db::Product>> {
        let pattern = format!("%{}%", term.trim());
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let rows = client.query(
            "SELECT id,sku,name,category,price_cents,stock,min_stock,active FROM pos.products WHERE active=TRUE AND (name ILIKE $1 OR sku ILIKE $1 OR category ILIKE $1) ORDER BY lower(name)",
            &[&pattern],
        )?;
        Ok(rows.iter().map(Self::product_from_row).collect())
    }

    pub fn low_stock(&self) -> crate::Result<Vec<crate::db::Product>> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let rows = client.query(
            "SELECT id,sku,name,category,price_cents,stock,min_stock,active FROM pos.products WHERE active=TRUE AND stock<=min_stock ORDER BY stock,lower(name)",
            &[],
        )?;
        Ok(rows.iter().map(Self::product_from_row).collect())
    }

    pub fn inventory_summary(&self) -> crate::Result<(i64,i64,i64)> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_one(
            "SELECT COUNT(*),COALESCE(SUM(stock),0),COALESCE(SUM(stock*price_cents),0) FROM pos.products WHERE active=TRUE",
            &[],
        )?;
        Ok((row.get(0),row.get(1),row.get(2)))
    }

    pub fn adjust_stock(&self, sku: &str, delta: i64) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let changed = client.execute(
            "UPDATE pos.products SET stock=stock+$1 WHERE lower(sku)=lower($2) AND stock+$1>=0",
            &[&delta,&sku.trim()],
        )?;
        if changed == 0 {
            let exists = client.query_opt("SELECT 1 FROM pos.products WHERE lower(sku)=lower($1)", &[&sku.trim()])?.is_some();
            return Err(if exists { "adjustment would make stock negative".into() } else { format!("unknown SKU '{sku}'").into() });
        }
        Ok(())
    }

    pub fn set_price(&self, sku: &str, price: i64) -> crate::Result<()> {
        if price < 0 { return Err("price cannot be negative".into()); }
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let n = client.execute("UPDATE pos.products SET price_cents=$1 WHERE lower(sku)=lower($2)", &[&price,&sku.trim()])?;
        if n == 0 { return Err(format!("unknown SKU '{sku}'").into()); }
        Ok(())
    }

    pub fn set_active(&self, sku: &str, active: bool) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let n = client.execute("UPDATE pos.products SET active=$1 WHERE lower(sku)=lower($2)", &[&active,&sku.trim()])?;
        if n == 0 { return Err(format!("unknown SKU '{sku}'").into()); }
        Ok(())
    }

    pub fn product_count(&self) -> crate::Result<i64> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        Ok(client.query_one("SELECT COUNT(*) FROM pos.products", &[])?.get(0))
    }


    fn sale_from_row(row: &postgres::Row) -> crate::db::Sale {
        crate::db::Sale {
            id: row.get(0), created_at: row.get(1), subtotal: row.get(2),
            discount: row.get(3), tax: row.get(4), total: row.get(5),
            method: row.get(6), tendered: row.get(7), change_due: row.get(8),
            voided: row.get(9),
        }
    }

    /// Commit a sale and all stock decrements atomically.
    pub fn record_sale(&self, cart: &crate::cart::Cart, method: &str, tendered: i64) -> crate::Result<i64> {
        if cart.is_empty() { return Err("cart is empty".into()); }
        if !matches!(method, "cash" | "card" | "mobile") { return Err("invalid payment method".into()); }
        let totals = cart.totals();
        if tendered < totals.total { return Err("amount tendered is less than the total".into()); }
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let tx = client.transaction()?;
        for item in &cart.items {
            let updated = tx.query_opt(
                "UPDATE pos.products SET stock=stock-$1 WHERE id=$2 AND active=TRUE AND stock >= $1 RETURNING id",
                &[&item.qty,&item.product_id],
            )?;
            if updated.is_none() { return Err(format!("insufficient stock for '{}'", item.name).into()); }
        }
        let sale = tx.query_one(
            "INSERT INTO pos.sales (subtotal,discount,tax,total,method,tendered,change_due) VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING id",
            &[&totals.subtotal,&totals.discount,&totals.tax,&totals.total,&method,&tendered,&(tendered-totals.total)],
        )?;
        let sale_id: i64 = sale.get(0);
        for item in &cart.items {
            tx.execute(
                "INSERT INTO pos.sale_items (sale_id,product_id,sku,name,unit_price,qty,line_total) VALUES ($1,$2,$3,$4,$5,$6,$7)",
                &[&sale_id,&item.product_id,&item.sku,&item.name,&item.unit_price,&item.qty,&item.line_total()],
            )?;
        }
        tx.commit()?;
        Ok(sale_id)
    }

    pub fn get_sale(&self, id: i64) -> crate::Result<Option<(crate::db::Sale,Vec<crate::db::SaleItem>)>> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let sale = client.query_opt(
            "SELECT id,to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS'),subtotal,discount,tax,total,method,tendered,change_due,voided FROM pos.sales WHERE id=$1",
            &[&id],
        )?.as_ref().map(Self::sale_from_row);
        let Some(sale) = sale else { return Ok(None); };
        let rows = client.query(
            "SELECT sku,name,unit_price,qty,line_total FROM pos.sale_items WHERE sale_id=$1 ORDER BY id",
            &[&id],
        )?;
        let items = rows.iter().map(|r| crate::db::SaleItem {
            sku:r.get(0), name:r.get(1), unit_price:r.get(2), qty:r.get(3), line_total:r.get(4),
        }).collect();
        Ok(Some((sale,items)))
    }

    pub fn recent_sales(&self, limit: i64) -> crate::Result<Vec<crate::db::Sale>> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let rows = client.query(
            "SELECT id,to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS'),subtotal,discount,tax,total,method,tendered,change_due,voided FROM pos.sales ORDER BY id DESC LIMIT $1",
            &[&limit.max(0)],
        )?;
        Ok(rows.iter().map(Self::sale_from_row).collect())
    }

    /// Mark a sale void and restore its quantities in one transaction.
    pub fn void_sale(&self, id: i64) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let tx = client.transaction()?;
        let sale = tx.query_opt("SELECT voided FROM pos.sales WHERE id=$1 FOR UPDATE", &[&id])?;
        match sale {
            None => return Err(format!("sale #{id} not found").into()),
            Some(row) if row.get::<_,bool>(0) => return Err(format!("sale #{id} is already voided").into()),
            _ => {}
        }
        let items = tx.query("SELECT product_id,SUM(qty)::BIGINT FROM pos.sale_items WHERE sale_id=$1 GROUP BY product_id", &[&id])?;
        for item in items {
            let product_id: i64 = item.get(0);
            let qty: i64 = item.get(1);
            tx.execute("UPDATE pos.products SET stock=stock+$1 WHERE id=$2", &[&qty,&product_id])?;
        }
        tx.execute("UPDATE pos.sales SET voided=TRUE WHERE id=$1", &[&id])?;
        tx.commit()?;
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
