//! PostgreSQL connection and migration bootstrap for the hosted POS backend.
//!
//! This module deliberately does not replace the SQLite Store yet. The business
//! operations must be ported and tested before the web server selects PostgreSQL.

use crate::Result;
use postgres::Client;
use postgres_native_tls::MakeTlsConnector;
use std::sync::Mutex;

pub struct PostgresDatabase {
    client: Mutex<Client>,
    timezone: String,
}

impl PostgresDatabase {
    /// Connect using TLS so Render external/cross-region PostgreSQL URLs can be used.
    /// Certificate and hostname validation remain enabled by the native TLS connector.
    pub fn connect(database_url: &str) -> Result<Self> {
        if database_url.trim().is_empty() {
            return Err("DATABASE_URL must not be empty".into());
        }
        let tls = native_tls::TlsConnector::builder().build()?;
        let connector = MakeTlsConnector::new(tls);
        let mut client = Client::connect(database_url, connector)?;
        client.batch_execute("SET search_path TO pos, public")?;
        let timezone = std::env::var("POS_TIMEZONE").unwrap_or_else(|_| "Africa/Nairobi".to_string());
        // Validate the configured PostgreSQL timezone at startup.
        client.query_one("SELECT now() AT TIME ZONE $1", &[&timezone])?;
        Ok(Self { client: Mutex::new(client), timezone })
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
            "SELECT COUNT(*),COALESCE(SUM(stock),0)::BIGINT,COALESCE(SUM(stock*price_cents),0)::BIGINT FROM pos.products WHERE active=TRUE",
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
        let mut tx = client.transaction()?;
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
            "SELECT id,to_char(created_at AT TIME ZONE $2,'YYYY-MM-DD HH24:MI:SS'),subtotal,discount,tax,total,method,tendered,change_due,voided FROM pos.sales WHERE id=$1",
            &[&id, &self.timezone],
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
            "SELECT id,to_char(created_at AT TIME ZONE $2,'YYYY-MM-DD HH24:MI:SS'),subtotal,discount,tax,total,method,tendered,change_due,voided FROM pos.sales ORDER BY id DESC LIMIT $1",
            &[&limit.max(0), &self.timezone],
        )?;
        Ok(rows.iter().map(Self::sale_from_row).collect())
    }

    /// Mark a sale void and restore its quantities in one transaction.
    pub fn void_sale(&self, id: i64) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let mut tx = client.transaction()?;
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


    pub fn user_count(&self) -> crate::Result<i64> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        Ok(client.query_one("SELECT COUNT(*) FROM pos.users", &[])?.get(0))
    }

    pub fn create_user(&self, email: &str, password: &str, role: &str) -> crate::Result<i64> {
        use argon2::{Argon2, PasswordHasher};
        use password_hash::{rand_core::OsRng, SaltString};
        let email = email.trim().to_lowercase();
        if !email.contains('@') || email.len() > 254 { return Err("Enter a valid email address".into()); }
        if password.len() < 12 { return Err("Passwords must contain at least 12 characters".into()); }
        if role != "admin" && role != "cashier" { return Err("Role must be admin or cashier".into()); }
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default().hash_password(password.as_bytes(), &salt)
            .map_err(|e| format!("Password hashing failed: {e}"))?.to_string();
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_one(
            "INSERT INTO pos.users (email,password_hash,role) VALUES ($1,$2,$3) RETURNING id",
            &[&email,&hash,&role],
        )?;
        Ok(row.get(0))
    }

    pub fn verify_user(&self, email: &str, password: &str) -> crate::Result<Option<crate::db::UserAccount>> {
        use argon2::{Argon2, PasswordHash, PasswordVerifier};
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_opt(
            "SELECT id,email,password_hash,role FROM pos.users WHERE lower(email)=lower($1) AND active=TRUE",
            &[&email.trim()],
        )?;
        let Some(row) = row else { return Ok(None); };
        let hash: String = row.get(2);
        let parsed = match PasswordHash::new(&hash) { Ok(p) => p, Err(_) => return Ok(None) };
        if Argon2::default().verify_password(password.as_bytes(), &parsed).is_err() { return Ok(None); }
        Ok(Some(crate::db::UserAccount { id:row.get(0), email:row.get(1), role:row.get(3) }))
    }

    pub fn create_session(&self, user_id: i64, token_hash: &str, now: i64, expires_at: i64) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        client.execute("INSERT INTO pos.sessions (token_hash,user_id,expires_at,created_at) VALUES ($1,$2,$3,$4)", &[&token_hash,&user_id,&expires_at,&now])?;
        Ok(())
    }

    pub fn user_for_session(&self, token_hash: &str, now: i64) -> crate::Result<Option<crate::db::UserAccount>> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_opt(
            "SELECT u.id,u.email,u.role FROM pos.sessions s JOIN pos.users u ON u.id=s.user_id WHERE s.token_hash=$1 AND s.expires_at>$2 AND u.active=TRUE",
            &[&token_hash,&now],
        )?;
        Ok(row.map(|r| crate::db::UserAccount { id:r.get(0), email:r.get(1), role:r.get(2) }))
    }

    pub fn delete_session(&self, token_hash: &str) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        client.execute("DELETE FROM pos.sessions WHERE token_hash=$1", &[&token_hash])?;
        Ok(())
    }

    pub fn delete_expired_sessions(&self, now: i64) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        client.execute("DELETE FROM pos.sessions WHERE expires_at<=$1", &[&now])?;
        Ok(())
    }

    pub fn list_users(&self) -> crate::Result<Vec<crate::db::UserSummary>> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let rows = client.query(
            "SELECT id,email,role,active,to_char(created_at AT TIME ZONE $1,'YYYY-MM-DD HH24:MI:SS') FROM pos.users ORDER BY id",
            &[&self.timezone],
        )?;
        Ok(rows.iter().map(|r| crate::db::UserSummary {
            id:r.get(0), email:r.get(1), role:r.get(2), active:r.get(3), created_at:r.get(4),
        }).collect())
    }

    pub fn set_user_active(&self, user_id: i64, active: bool) -> crate::Result<()> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let mut tx = client.transaction()?;
        let changed = tx.execute("UPDATE pos.users SET active=$1 WHERE id=$2", &[&active,&user_id])?;
        if changed == 0 { return Err("Staff account not found".into()); }
        if !active { tx.execute("DELETE FROM pos.sessions WHERE user_id=$1", &[&user_id])?; }
        tx.commit()?;
        Ok(())
    }


    pub fn report(&self, date: &str) -> crate::Result<crate::db::Report> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let mut report = crate::db::Report { date:date.to_string(), ..Default::default() };
        let totals = client.query_one(
            "SELECT COUNT(*),COALESCE(SUM(subtotal),0)::BIGINT,COALESCE(SUM(discount),0)::BIGINT,COALESCE(SUM(tax),0)::BIGINT,COALESCE(SUM(total),0)::BIGINT FROM pos.sales WHERE to_char((created_at AT TIME ZONE $2)::date,'YYYY-MM-DD')=$1 AND voided=FALSE",
            &[&date, &self.timezone],
        )?;
        report.sales_count=totals.get(0);
        report.subtotal=totals.get(1);
        report.discounts=totals.get(2);
        report.tax=totals.get(3);
        report.total=totals.get(4);
        report.voided_count=client.query_one(
            "SELECT COUNT(*) FROM pos.sales WHERE to_char((created_at AT TIME ZONE $2)::date,'YYYY-MM-DD')=$1 AND voided=TRUE",
            &[&date, &self.timezone],
        )?.get(0);
        let methods=client.query(
            "SELECT method,COUNT(*),SUM(total)::BIGINT FROM pos.sales WHERE to_char((created_at AT TIME ZONE $2)::date,'YYYY-MM-DD')=$1 AND voided=FALSE GROUP BY method ORDER BY SUM(total) DESC",
            &[&date, &self.timezone],
        )?;
        report.by_method=methods.iter().map(|r| (r.get(0),r.get(1),r.get(2))).collect();
        let products=client.query(
            "SELECT si.name,SUM(si.qty)::BIGINT,SUM(si.line_total)::BIGINT FROM pos.sale_items si JOIN pos.sales s ON s.id=si.sale_id WHERE to_char((s.created_at AT TIME ZONE $2)::date,'YYYY-MM-DD')=$1 AND s.voided=FALSE GROUP BY si.product_id,si.name ORDER BY SUM(si.qty) DESC,SUM(si.line_total) DESC LIMIT 5",
            &[&date, &self.timezone],
        )?;
        report.top_products=products.iter().map(|r| (r.get(0),r.get(1),r.get(2))).collect();
        Ok(report)
    }

    /// Return the current calendar date in the configured shop timezone.
    pub fn business_date(&self) -> crate::Result<String> {
        let mut client = self.client.lock().map_err(|_| "PostgreSQL connection lock is poisoned")?;
        let row = client.query_one("SELECT to_char(CURRENT_TIMESTAMP AT TIME ZONE $1, 'YYYY-MM-DD')", &[&self.timezone])?;
        Ok(row.get(0))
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


    /// Runs against a disposable PostgreSQL database when CI supplies the URL.
    /// Never point POS_TEST_DATABASE_URL at a production or shared application DB.
    #[test]
    fn postgres_checkout_void_and_staff_sessions_round_trip() {
        let Ok(url) = std::env::var("POS_TEST_DATABASE_URL") else { return; };
        let db = PostgresDatabase::connect(&url).expect("connect to disposable PostgreSQL test database");
        db.migrate().expect("apply isolated POS schema");
        db.check_connection().expect("database readiness check");

        let suffix = std::process::id();
        let sku = format!("CI-POSTGRES-{suffix}");
        let email = format!("ci-pos-{suffix}@example.invalid");

        let product_id = db.add_product_with_details(&sku, "CI test product", "Testing", 1250, 5, 1)
            .expect("create test product");
        let product = db.get_product(&sku).expect("lookup product").expect("product exists");
        assert_eq!(db.inventory_summary().unwrap(), (1, 5, 6250));
        let mut cart = crate::cart::Cart::new(0);
        cart.add(&product, 2).expect("add product to cart");
        let total = cart.totals().total;
        let sale_id = db.record_sale(&cart, "cash", total)
            .expect("checkout should commit");
        let business_date: String = db.client.lock().unwrap()
            .query_one("SELECT to_char(CURRENT_TIMESTAMP AT TIME ZONE $1, 'YYYY-MM-DD')", &[&db.timezone])
            .unwrap().get(0);
        assert_eq!(db.business_date().unwrap(), business_date);
        let daily = db.report(&business_date).unwrap();
        assert_eq!(daily.sales_count, 1);
        assert_eq!(daily.total, total);
        assert_eq!(daily.by_method, vec![("cash".to_string(), 1, total)]);
        assert_eq!(daily.top_products[0].1, 2);
        assert_eq!(db.get_product(&sku).unwrap().unwrap().stock, 3);
        assert_eq!(db.get_sale(sale_id).unwrap().unwrap().1.len(), 1);
        db.void_sale(sale_id).expect("void should restore stock");
        assert_eq!(db.get_product(&sku).unwrap().unwrap().stock, 5);
        assert!(db.void_sale(sale_id).is_err(), "a sale cannot be voided twice");

        let user_id = db.create_user(&email, "CI-test-password-long-enough", "cashier")
            .expect("create test staff account");
        assert!(db.verify_user(&email, "wrong-password").unwrap().is_none());
        assert_eq!(db.verify_user(&email, "CI-test-password-long-enough").unwrap().unwrap().id, user_id);
        db.create_session(user_id, &format!("ci-token-{suffix}"), 100, 200).unwrap();
        assert!(db.user_for_session(&format!("ci-token-{suffix}"), 150).unwrap().is_some());
        db.set_user_active(user_id, false).unwrap();
        assert!(db.user_for_session(&format!("ci-token-{suffix}"), 150).unwrap().is_none());

        let mut client = db.client.lock().unwrap();
        client.execute("DELETE FROM pos.sale_items WHERE sale_id=$1", &[&sale_id]).unwrap();
        client.execute("DELETE FROM pos.sales WHERE id=$1", &[&sale_id]).unwrap();
        client.execute("DELETE FROM pos.products WHERE id=$1", &[&product_id]).unwrap();
        client.execute("DELETE FROM pos.users WHERE id=$1", &[&user_id]).unwrap();
    }

    #[test]
    fn postgres_connection_rejects_an_empty_url_before_network_access() {
        let error = PostgresDatabase::connect("   ").err().unwrap();
        assert!(error.to_string().contains("DATABASE_URL"));
    }
}


impl crate::db::PosStore for PostgresDatabase {
    fn add_product_with_details(&self,a:&str,b:&str,c:&str,d:i64,e:i64,f:i64)->crate::Result<i64>{PostgresDatabase::add_product_with_details(self,a,b,c,d,e,f)}
    fn get_product(&self,a:&str)->crate::Result<Option<crate::db::Product>>{PostgresDatabase::get_product(self,a)}
    fn list_products(&self,a:bool)->crate::Result<Vec<crate::db::Product>>{PostgresDatabase::list_products(self,a)}
    fn search_products(&self,a:&str)->crate::Result<Vec<crate::db::Product>>{PostgresDatabase::search_products(self,a)}
    fn low_stock(&self)->crate::Result<Vec<crate::db::Product>>{PostgresDatabase::low_stock(self)}
    fn inventory_summary(&self)->crate::Result<(i64,i64,i64)>{PostgresDatabase::inventory_summary(self)}
    fn adjust_stock(&self,a:&str,b:i64)->crate::Result<()>{PostgresDatabase::adjust_stock(self,a,b)}
    fn set_price(&self,a:&str,b:i64)->crate::Result<()>{PostgresDatabase::set_price(self,a,b)}
    fn set_active(&self,a:&str,b:bool)->crate::Result<()>{PostgresDatabase::set_active(self,a,b)}
    fn record_sale(&mut self,a:&crate::cart::Cart,b:&str,c:i64)->crate::Result<i64>{PostgresDatabase::record_sale(self,a,b,c)}
    fn get_sale(&self,a:i64)->crate::Result<Option<(crate::db::Sale,Vec<crate::db::SaleItem>)>>{PostgresDatabase::get_sale(self,a)}
    fn recent_sales(&self,a:i64)->crate::Result<Vec<crate::db::Sale>>{PostgresDatabase::recent_sales(self,a)}
    fn void_sale(&mut self,a:i64)->crate::Result<()>{PostgresDatabase::void_sale(self,a)}
    fn report(&self,a:&str)->crate::Result<crate::db::Report>{PostgresDatabase::report(self,a)}
    fn business_date(&self)->crate::Result<String>{PostgresDatabase::business_date(self)}
    fn product_count(&self)->crate::Result<i64>{PostgresDatabase::product_count(self)}
    fn user_count(&self)->crate::Result<i64>{PostgresDatabase::user_count(self)}
    fn create_user(&self,a:&str,b:&str,c:&str)->crate::Result<i64>{PostgresDatabase::create_user(self,a,b,c)}
    fn verify_user(&self,a:&str,b:&str)->crate::Result<Option<crate::db::UserAccount>>{PostgresDatabase::verify_user(self,a,b)}
    fn create_session(&self,a:i64,b:&str,c:i64,d:i64)->crate::Result<()>{PostgresDatabase::create_session(self,a,b,c,d)}
    fn user_for_session(&self,a:&str,b:i64)->crate::Result<Option<crate::db::UserAccount>>{PostgresDatabase::user_for_session(self,a,b)}
    fn delete_session(&self,a:&str)->crate::Result<()>{PostgresDatabase::delete_session(self,a)}
    fn delete_expired_sessions(&self,a:i64)->crate::Result<()>{PostgresDatabase::delete_expired_sessions(self,a)}
    fn list_users(&self)->crate::Result<Vec<crate::db::UserSummary>>{PostgresDatabase::list_users(self)}
    fn set_user_active(&self,a:i64,b:bool)->crate::Result<()>{PostgresDatabase::set_user_active(self,a,b)}
}
