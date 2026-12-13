//! SQLite persistence: products, sales, stock, reports.

use crate::cart::Cart;
use crate::Result;
use chrono::Local;
use rusqlite::{params, Connection, OptionalExtension, Row};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use password_hash::{rand_core::OsRng, SaltString};

#[derive(Debug, Clone, serde::Serialize)]
pub struct Product {
    pub id: i64,
    pub sku: String,
    pub name: String,
    pub category: String,
    pub price: i64,
    pub stock: i64,
    pub min_stock: i64,
    pub active: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Sale {
    pub id: i64,
    pub created_at: String,
    pub subtotal: i64,
    pub discount: i64,
    pub tax: i64,
    pub total: i64,
    pub method: String,
    pub tendered: i64,
    pub change_due: i64,
    pub voided: bool,
}

#[derive(Debug, Clone)]
pub struct SaleItem {
    pub sku: String,
    pub name: String,
    pub unit_price: i64,
    pub qty: i64,
    pub line_total: i64,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Report {
    pub date: String,
    pub sales_count: i64,
    pub voided_count: i64,
    pub subtotal: i64,
    pub discounts: i64,
    pub tax: i64,
    pub total: i64,
    /// (method, count, total)
    pub by_method: Vec<(String, i64, i64)>,
    /// (product name, units, revenue)
    pub top_products: Vec<(String, i64, i64)>,
}

pub struct Store {
    conn: Connection,
}

#[derive(Debug, Clone)]
pub struct UserAccount { pub id: i64, pub email: String, pub role: String }

#[derive(Debug, Clone, serde::Serialize)]
pub struct UserSummary { pub id: i64, pub email: String, pub role: String, pub active: bool, pub created_at: String }

const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS products (
    id          INTEGER PRIMARY KEY,
    sku         TEXT NOT NULL UNIQUE COLLATE NOCASE,
    name        TEXT NOT NULL,
    category    TEXT NOT NULL DEFAULT 'General',
    price_cents INTEGER NOT NULL CHECK (price_cents >= 0),
    stock       INTEGER NOT NULL DEFAULT 0 CHECK (stock >= 0),
    min_stock   INTEGER NOT NULL DEFAULT 5 CHECK (min_stock >= 0),
    active      INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS sales (
    id          INTEGER PRIMARY KEY,
    created_at  TEXT NOT NULL,
    subtotal    INTEGER NOT NULL,
    discount    INTEGER NOT NULL,
    tax         INTEGER NOT NULL,
    total       INTEGER NOT NULL,
    method      TEXT NOT NULL,
    tendered    INTEGER NOT NULL,
    change_due  INTEGER NOT NULL,
    voided      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS sale_items (
    id          INTEGER PRIMARY KEY,
    sale_id     INTEGER NOT NULL REFERENCES sales(id),
    product_id  INTEGER NOT NULL REFERENCES products(id),
    sku         TEXT NOT NULL,
    name        TEXT NOT NULL,
    unit_price  INTEGER NOT NULL,
    qty         INTEGER NOT NULL,
    line_total  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sales_created ON sales(created_at);
CREATE INDEX IF NOT EXISTS idx_items_sale ON sale_items(sale_id);
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY,
    email TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('admin', 'cashier')),
    active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    token_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_expiry ON sessions(expires_at);
";

fn product_from(r: &Row) -> rusqlite::Result<Product> {
    Ok(Product {
        id: r.get(0)?,
        sku: r.get(1)?,
        name: r.get(2)?,
        category: r.get(3)?,
        price: r.get(4)?,
        stock: r.get(5)?,
        min_stock: r.get(6)?,
        active: r.get::<_, i64>(7)? != 0,
    })
}

fn sale_from(r: &Row) -> rusqlite::Result<Sale> {
    Ok(Sale {
        id: r.get(0)?,
        created_at: r.get(1)?,
        subtotal: r.get(2)?,
        discount: r.get(3)?,
        tax: r.get(4)?,
        total: r.get(5)?,
        method: r.get(6)?,
        tendered: r.get(7)?,
        change_due: r.get(8)?,
        voided: r.get::<_, i64>(9)? != 0,
    })
}

const PRODUCT_COLS: &str = "id, sku, name, category, price_cents, stock, min_stock, active";
const SALE_COLS: &str =
    "id, created_at, subtotal, discount, tax, total, method, tendered, change_due, voided";

impl Store {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        // Upgrade databases created before category and per-product minimum stock existed.
        let mut columns = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(products)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for column in rows { columns.push(column?); }
        }
        if !columns.iter().any(|c| c == "category") {
            conn.execute("ALTER TABLE products ADD COLUMN category TEXT NOT NULL DEFAULT 'General'", [])?;
        }
        if !columns.iter().any(|c| c == "min_stock") {
            conn.execute("ALTER TABLE products ADD COLUMN min_stock INTEGER NOT NULL DEFAULT 5", [])?;
        }
        Ok(Store { conn })
    }

    // ---------- products ----------

    pub fn add_product(&self, sku: &str, name: &str, price: i64, stock: i64) -> Result<i64> {
        self.add_product_with_details(sku, name, "General", price, stock, 5)
    }

    pub fn add_product_with_details(&self, sku: &str, name: &str, category: &str, price: i64, stock: i64, min_stock: i64) -> Result<i64> {
        if sku.trim().is_empty() || name.trim().is_empty() {
            return Err("SKU and name are required".into());
        }
        if price < 0 || stock < 0 || min_stock < 0 {
            return Err("price, quantity and minimum stock cannot be negative".into());
        }
        if self.get_product(sku)?.is_some() {
            return Err(format!("SKU '{sku}' already exists").into());
        }
        let category = if category.trim().is_empty() { "General" } else { category.trim() };
        self.conn.execute(
            "INSERT INTO products (sku, name, category, price_cents, stock, min_stock) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![sku.trim(), name.trim(), category, price, stock, min_stock],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn get_product(&self, sku: &str) -> Result<Option<Product>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {PRODUCT_COLS} FROM products WHERE sku = ?1"),
                [sku.trim()],
                product_from,
            )
            .optional()?)
    }

    pub fn list_products(&self, include_inactive: bool) -> Result<Vec<Product>> {
        let sql = format!(
            "SELECT {PRODUCT_COLS} FROM products {} ORDER BY name COLLATE NOCASE",
            if include_inactive { "" } else { "WHERE active = 1" }
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], product_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn search_products(&self, term: &str) -> Result<Vec<Product>> {
        let like = format!("%{}%", term.trim());
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {PRODUCT_COLS} FROM products
             WHERE active = 1 AND (name LIKE ?1 OR sku LIKE ?1 OR category LIKE ?1) ORDER BY name COLLATE NOCASE"
        ))?;
        let rows = stmt.query_map([like], product_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn low_stock(&self) -> Result<Vec<Product>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {PRODUCT_COLS} FROM products
             WHERE active = 1 AND stock <= min_stock ORDER BY stock, name COLLATE NOCASE"
        ))?;
        let rows = stmt.query_map([], product_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn inventory_summary(&self) -> Result<(i64, i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(stock), 0), COALESCE(SUM(stock * price_cents), 0) FROM products WHERE active = 1",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        )?)
    }

    /// Add (or remove, if negative) stock. Fails if it would go below zero.
    pub fn adjust_stock(&self, sku: &str, delta: i64) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE products SET stock = stock + ?1 WHERE sku = ?2 AND stock + ?1 >= 0",
            params![delta, sku.trim()],
        )?;
        if n == 0 {
            return Err(match self.get_product(sku)? {
                None => format!("unknown SKU '{sku}'"),
                Some(_) => "adjustment would make stock negative".to_string(),
            }
            .into());
        }
        Ok(())
    }

    pub fn set_price(&self, sku: &str, price: i64) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE products SET price_cents = ?1 WHERE sku = ?2",
            params![price, sku.trim()],
        )?;
        if n == 0 {
            return Err(format!("unknown SKU '{sku}'").into());
        }
        Ok(())
    }

    pub fn set_active(&self, sku: &str, active: bool) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE products SET active = ?1 WHERE sku = ?2",
            params![active as i64, sku.trim()],
        )?;
        if n == 0 {
            return Err(format!("unknown SKU '{sku}'").into());
        }
        Ok(())
    }

    // ---------- sales ----------

    /// Atomically record a sale and decrement stock. Returns the new sale id.
    pub fn record_sale(&mut self, cart: &Cart, method: &str, tendered: i64) -> Result<i64> {
        if cart.is_empty() {
            return Err("cart is empty".into());
        }
        let t = cart.totals();
        if tendered < t.total {
            return Err("amount tendered is less than the total".into());
        }
        let tx = self.conn.transaction()?;
        for item in &cart.items {
            let n = tx.execute(
                "UPDATE products SET stock = stock - ?1 WHERE id = ?2 AND stock >= ?1",
                params![item.qty, item.product_id],
            )?;
            if n == 0 {
                return Err(format!("insufficient stock for '{}'", item.name).into());
            }
        }
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        tx.execute(
            "INSERT INTO sales (created_at, subtotal, discount, tax, total, method, tendered, change_due)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![now, t.subtotal, t.discount, t.tax, t.total, method, tendered, tendered - t.total],
        )?;
        let sale_id = tx.last_insert_rowid();
        for i in &cart.items {
            tx.execute(
                "INSERT INTO sale_items (sale_id, product_id, sku, name, unit_price, qty, line_total)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![sale_id, i.product_id, i.sku, i.name, i.unit_price, i.qty, i.line_total()],
            )?;
        }
        tx.commit()?;
        Ok(sale_id)
    }

    pub fn get_sale(&self, id: i64) -> Result<Option<(Sale, Vec<SaleItem>)>> {
        let sale = self
            .conn
            .query_row(&format!("SELECT {SALE_COLS} FROM sales WHERE id = ?1"), [id], sale_from)
            .optional()?;
        let Some(sale) = sale else { return Ok(None) };
        let mut stmt = self.conn.prepare(
            "SELECT sku, name, unit_price, qty, line_total FROM sale_items WHERE sale_id = ?1 ORDER BY id",
        )?;
        let items = stmt
            .query_map([id], |r| {
                Ok(SaleItem {
                    sku: r.get(0)?,
                    name: r.get(1)?,
                    unit_price: r.get(2)?,
                    qty: r.get(3)?,
                    line_total: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some((sale, items)))
    }

    pub fn recent_sales(&self, limit: i64) -> Result<Vec<Sale>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {SALE_COLS} FROM sales ORDER BY id DESC LIMIT ?1"))?;
        let rows = stmt.query_map([limit], sale_from)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Void a sale and return its items to stock.
    pub fn void_sale(&mut self, id: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        let voided: Option<i64> = tx
            .query_row("SELECT voided FROM sales WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        match voided {
            None => return Err(format!("sale #{id} not found").into()),
            Some(1) => return Err(format!("sale #{id} is already voided").into()),
            _ => {}
        }
        tx.execute(
            "UPDATE products SET stock = stock + (
                 SELECT COALESCE(SUM(qty), 0) FROM sale_items
                 WHERE sale_items.product_id = products.id AND sale_items.sale_id = ?1)
             WHERE id IN (SELECT product_id FROM sale_items WHERE sale_id = ?1)",
            [id],
        )?;
        tx.execute("UPDATE sales SET voided = 1 WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    // ---------- reports ----------

    /// End-of-day style report for `date` (YYYY-MM-DD). Voided sales are excluded from totals.
    pub fn report(&self, date: &str) -> Result<Report> {
        let mut rep = Report { date: date.to_string(), ..Default::default() };
        let (n, sub, disc, tax, total): (i64, i64, i64, i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(subtotal),0), COALESCE(SUM(discount),0),
                    COALESCE(SUM(tax),0), COALESCE(SUM(total),0)
             FROM sales WHERE substr(created_at,1,10) = ?1 AND voided = 0",
            [date],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        rep.sales_count = n;
        rep.subtotal = sub;
        rep.discounts = disc;
        rep.tax = tax;
        rep.total = total;
        rep.voided_count = self.conn.query_row(
            "SELECT COUNT(*) FROM sales WHERE substr(created_at,1,10) = ?1 AND voided = 1",
            [date],
            |r| r.get(0),
        )?;

        let mut stmt = self.conn.prepare(
            "SELECT method, COUNT(*), SUM(total) FROM sales
             WHERE substr(created_at,1,10) = ?1 AND voided = 0 GROUP BY method ORDER BY SUM(total) DESC",
        )?;
        rep.by_method = stmt
            .query_map([date], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let mut stmt = self.conn.prepare(
            "SELECT si.name, SUM(si.qty), SUM(si.line_total) FROM sale_items si
             JOIN sales s ON s.id = si.sale_id
             WHERE substr(s.created_at,1,10) = ?1 AND s.voided = 0
             GROUP BY si.product_id ORDER BY SUM(si.qty) DESC, SUM(si.line_total) DESC LIMIT 5",
        )?;
        rep.top_products = stmt
            .query_map([date], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rep)
    }

    pub fn product_count(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM products", [], |r| r.get(0))?)
    }


    // ---------- staff accounts and sessions ----------

    pub fn user_count(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?)
    }

    pub fn create_user(&self, email: &str, password: &str, role: &str) -> Result<i64> {
        let email = email.trim().to_lowercase();
        if !email.contains('@') || email.len() > 254 {
            return Err("Enter a valid email address".into());
        }
        if password.len() < 12 {
            return Err("Passwords must contain at least 12 characters".into());
        }
        if role != "admin" && role != "cashier" {
            return Err("Role must be admin or cashier".into());
        }
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default().hash_password(password.as_bytes(), &salt).map_err(|e| format!("Password hashing failed: {e}"))?.to_string();
        let created_at = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.conn.execute(
            "INSERT INTO users (email, password_hash, role, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![email, hash, role, created_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn verify_user(&self, email: &str, password: &str) -> Result<Option<UserAccount>> {
        let row: Option<(i64, String, String, i64)> = self.conn.query_row(
            "SELECT id, email, password_hash, active FROM users WHERE email = ?1 COLLATE NOCASE",
            [email.trim()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).optional()?;
        let Some((id, email, hash, active)) = row else { return Ok(None) };
        if active != 1 { return Ok(None); }
        let parsed = match PasswordHash::new(&hash) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(None),
        };
        if Argon2::default().verify_password(password.as_bytes(), &parsed).is_err() {
            return Ok(None);
        }
        let role: String = self.conn.query_row("SELECT role FROM users WHERE id = ?1", [id], |r| r.get(0))?;
        Ok(Some(UserAccount { id, email, role }))
    }

    pub fn create_session(&self, user_id: i64, token_hash: &str, now: i64, expires_at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sessions (token_hash, user_id, expires_at, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, user_id, expires_at, now],
        )?;
        Ok(())
    }

    pub fn user_for_session(&self, token_hash: &str, now: i64) -> Result<Option<UserAccount>> {
        Ok(self.conn.query_row(
            "SELECT u.id, u.email, u.role FROM sessions s
             JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.active = 1",
            params![token_hash, now],
            |r| Ok(UserAccount { id: r.get(0)?, email: r.get(1)?, role: r.get(2)? }),
        ).optional()?)
    }

    pub fn delete_session(&self, token_hash: &str) -> Result<()> {
        self.conn.execute("DELETE FROM sessions WHERE token_hash = ?1", [token_hash])?;
        Ok(())
    }

    pub fn delete_expired_sessions(&self, now: i64) -> Result<()> {
        self.conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", [now])?;
        Ok(())
    }

    pub fn list_users(&self) -> Result<Vec<UserSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, email, role, active, created_at FROM users ORDER BY id"
        )?;
        let rows = stmt.query_map([], |r| Ok(UserSummary {
            id: r.get(0)?, email: r.get(1)?, role: r.get(2)?,
            active: r.get::<_, i64>(3)? != 0, created_at: r.get(4)?,
        }))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn set_user_active(&self, user_id: i64, active: bool) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE users SET active = ?1 WHERE id = ?2",
            params![active as i64, user_id],
        )?;
        if changed == 0 { return Err("Staff account not found".into()); }
        if !active {
            self.conn.execute("DELETE FROM sessions WHERE user_id = ?1", [user_id])?;
        }
        Ok(())
    }

    pub fn seed_demo(&self) -> Result<()> {
        let demo = [
            ("COF001", "Coffee (cup)", 15000, 100),
            ("TEA001", "Tea (cup)", 10000, 100),
            ("MND001", "Mandazi", 5000, 60),
            ("SAM001", "Samosa", 8000, 40),
            ("WAT500", "Water 500ml", 5000, 80),
            ("SOD330", "Soda 330ml", 8000, 50),
            ("BRD001", "Bread loaf", 6500, 25),
            ("MLK500", "Milk 500ml", 6000, 30),
        ];
        for (sku, name, price, stock) in demo {
            if self.get_product(sku)?.is_none() {
                self.add_product(sku, name, price, stock)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::Cart;

    fn store() -> Store {
        Store::open(":memory:").unwrap()
    }

    #[test]
    fn sale_flow_decrements_stock_and_void_restores() {
        let mut s = store();
        s.add_product("A1", "Apple", 1000, 10).unwrap();
        let p = s.get_product("a1").unwrap().unwrap(); // case-insensitive
        let mut cart = Cart::new(1600);
        cart.add(&p, 3).unwrap();
        let total = cart.totals().total;
        assert!(s.record_sale(&cart, "cash", total - 1).is_err());
        let id = s.record_sale(&cart, "cash", total + 500).unwrap();
        assert_eq!(s.get_product("A1").unwrap().unwrap().stock, 7);

        let (sale, items) = s.get_sale(id).unwrap().unwrap();
        assert_eq!(sale.change_due, 500);
        assert_eq!(items.len(), 1);

        let today = Local::now().format("%Y-%m-%d").to_string();
        let rep = s.report(&today).unwrap();
        assert_eq!((rep.sales_count, rep.total), (1, total));

        s.void_sale(id).unwrap();
        assert_eq!(s.get_product("A1").unwrap().unwrap().stock, 10);
        assert!(s.void_sale(id).is_err());
        assert_eq!(s.report(&today).unwrap().sales_count, 0);
    }

    #[test]
    fn stale_cart_cannot_oversell() {
        let mut s = store();
        s.add_product("B1", "Bun", 100, 2).unwrap();
        let p = s.get_product("B1").unwrap().unwrap();
        let mut cart = Cart::new(0);
        cart.add(&p, 2).unwrap();
        s.adjust_stock("B1", -1).unwrap(); // someone else sold one
        assert!(s.record_sale(&cart, "cash", 200).is_err());
        assert_eq!(s.get_product("B1").unwrap().unwrap().stock, 1); // rolled back
    }

    #[test]
    fn inventory_metadata_search_low_stock_and_valuation() {
        let s = store();
        s.add_product_with_details("INV1", "Desk Lamp", "Lighting", 2500, 4, 5).unwrap();
        s.add_product_with_details("INV2", "Office Chair", "Furniture", 7500, 20, 3).unwrap();

        let lamp = s.get_product("INV1").unwrap().unwrap();
        assert_eq!(lamp.category, "Lighting");
        assert_eq!(lamp.min_stock, 5);
        assert_eq!(s.search_products("furn").unwrap().len(), 1);
        let low = s.low_stock().unwrap();
        assert_eq!(low.len(), 1);
        assert_eq!(low[0].sku, "INV1");

        let (products, units, value) = s.inventory_summary().unwrap();
        assert_eq!((products, units, value), (2, 24, 4 * 2500 + 20 * 7500));
    }

    #[test]
    fn duplicate_sku_and_negative_stock_rejected() {
        let s = store();
        s.add_product("C1", "Cake", 100, 1).unwrap();
        assert!(s.add_product("c1", "Cake 2", 100, 1).is_err());
        assert!(s.adjust_stock("C1", -2).is_err());
        assert!(s.adjust_stock("ZZZ", 1).is_err());
    }
    #[test]
    fn staff_passwords_and_expiring_sessions_work() {
        let s = store();
        let id = s.create_user("manager@example.com", "a-very-long-test-password", "admin").unwrap();
        assert_eq!(s.user_count().unwrap(), 1);
        assert!(s.verify_user("manager@example.com", "wrong-password").unwrap().is_none());
        let user = s.verify_user("MANAGER@example.com", "a-very-long-test-password").unwrap().unwrap();
        assert_eq!(user.id, id);
        assert_eq!(user.role, "admin");

        s.create_session(id, "hashed-session-token", 100, 200).unwrap();
        assert!(s.user_for_session("hashed-session-token", 150).unwrap().is_some());
        assert!(s.user_for_session("hashed-session-token", 200).unwrap().is_none());
        s.delete_session("hashed-session-token").unwrap();
        assert!(s.user_for_session("hashed-session-token", 150).unwrap().is_none());
    }

    #[test]
    fn disabled_staff_cannot_reuse_sessions() {
        let s = store();
        let id = s.create_user("cashier@example.com", "another-long-test-password", "cashier").unwrap();
        s.create_session(id, "cashier-token-hash", 100, 500).unwrap();
        s.set_user_active(id, false).unwrap();
        assert!(s.user_for_session("cashier-token-hash", 150).unwrap().is_none());
    }

}


/// Common persistence contract used by the web dashboard. Implementations must
/// preserve transactional checkout and void/restock semantics.
pub trait PosStore: Send {
    fn add_product_with_details(&self, sku:&str,name:&str,category:&str,price:i64,stock:i64,min_stock:i64)->Result<i64>;
    fn get_product(&self,sku:&str)->Result<Option<Product>>;
    fn list_products(&self,include_inactive:bool)->Result<Vec<Product>>;
    fn search_products(&self,term:&str)->Result<Vec<Product>>;
    fn low_stock(&self)->Result<Vec<Product>>;
    fn inventory_summary(&self)->Result<(i64,i64,i64)>;
    fn adjust_stock(&self,sku:&str,delta:i64)->Result<()>;
    fn set_price(&self,sku:&str,price:i64)->Result<()>;
    fn set_active(&self,sku:&str,active:bool)->Result<()>;
    fn record_sale(&mut self,cart:&Cart,method:&str,tendered:i64)->Result<i64>;
    fn get_sale(&self,id:i64)->Result<Option<(Sale,Vec<SaleItem>)>>;
    fn recent_sales(&self,limit:i64)->Result<Vec<Sale>>;
    fn void_sale(&mut self,id:i64)->Result<()>;
    fn report(&self,date:&str)->Result<Report>;
    fn business_date(&self)->Result<String>;
    fn product_count(&self)->Result<i64>;
    fn user_count(&self)->Result<i64>;
    fn create_user(&self,email:&str,password:&str,role:&str)->Result<i64>;
    fn verify_user(&self,email:&str,password:&str)->Result<Option<UserAccount>>;
    fn create_session(&self,user_id:i64,token_hash:&str,now:i64,expires_at:i64)->Result<()>;
    fn user_for_session(&self,token_hash:&str,now:i64)->Result<Option<UserAccount>>;
    fn delete_session(&self,token_hash:&str)->Result<()>;
    fn delete_expired_sessions(&self,now:i64)->Result<()>;
    fn list_users(&self)->Result<Vec<UserSummary>>;
    fn set_user_active(&self,user_id:i64,active:bool)->Result<()>;
}

impl PosStore for Store {
    fn add_product_with_details(&self,a:&str,b:&str,c:&str,d:i64,e:i64,f:i64)->Result<i64>{Store::add_product_with_details(self,a,b,c,d,e,f)}
    fn get_product(&self,a:&str)->Result<Option<Product>>{Store::get_product(self,a)}
    fn list_products(&self,a:bool)->Result<Vec<Product>>{Store::list_products(self,a)}
    fn search_products(&self,a:&str)->Result<Vec<Product>>{Store::search_products(self,a)}
    fn low_stock(&self)->Result<Vec<Product>>{Store::low_stock(self)}
    fn inventory_summary(&self)->Result<(i64,i64,i64)>{Store::inventory_summary(self)}
    fn adjust_stock(&self,a:&str,b:i64)->Result<()>{Store::adjust_stock(self,a,b)}
    fn set_price(&self,a:&str,b:i64)->Result<()>{Store::set_price(self,a,b)}
    fn set_active(&self,a:&str,b:bool)->Result<()>{Store::set_active(self,a,b)}
    fn record_sale(&mut self,a:&Cart,b:&str,c:i64)->Result<i64>{Store::record_sale(self,a,b,c)}
    fn get_sale(&self,a:i64)->Result<Option<(Sale,Vec<SaleItem>)>>{Store::get_sale(self,a)}
    fn recent_sales(&self,a:i64)->Result<Vec<Sale>>{Store::recent_sales(self,a)}
    fn void_sale(&mut self,a:i64)->Result<()>{Store::void_sale(self,a)}
    fn report(&self,a:&str)->Result<Report>{Store::report(self,a)}
    fn business_date(&self)->Result<String>{Ok(Local::now().format("%Y-%m-%d").to_string())}
    fn product_count(&self)->Result<i64>{Store::product_count(self)}
    fn user_count(&self)->Result<i64>{Store::user_count(self)}
    fn create_user(&self,a:&str,b:&str,c:&str)->Result<i64>{Store::create_user(self,a,b,c)}
    fn verify_user(&self,a:&str,b:&str)->Result<Option<UserAccount>>{Store::verify_user(self,a,b)}
    fn create_session(&self,a:i64,b:&str,c:i64,d:i64)->Result<()>{Store::create_session(self,a,b,c,d)}
    fn user_for_session(&self,a:&str,b:i64)->Result<Option<UserAccount>>{Store::user_for_session(self,a,b)}
    fn delete_session(&self,a:&str)->Result<()>{Store::delete_session(self,a)}
    fn delete_expired_sessions(&self,a:i64)->Result<()>{Store::delete_expired_sessions(self,a)}
    fn list_users(&self)->Result<Vec<UserSummary>>{Store::list_users(self)}
    fn set_user_active(&self,a:i64,b:bool)->Result<()>{Store::set_user_active(self,a,b)}
}
