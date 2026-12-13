//! The in-progress sale: line items, discount and tax calculation.

use crate::db::Product;
use crate::Result;

#[derive(Debug, Clone, PartialEq)]
pub enum Discount {
    None,
    /// Percentage in basis points (1000 = 10%).
    Percent(i64),
    /// Fixed amount in cents.
    Fixed(i64),
}

#[derive(Debug, Clone)]
pub struct CartItem {
    pub product_id: i64,
    pub sku: String,
    pub name: String,
    pub unit_price: i64,
    pub qty: i64,
    pub stock: i64,
}

impl CartItem {
    pub fn line_total(&self) -> i64 {
        self.unit_price * self.qty
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub subtotal: i64,
    pub discount: i64,
    pub tax: i64,
    pub total: i64,
}

#[derive(Debug, Clone)]
pub struct Cart {
    pub items: Vec<CartItem>,
    pub discount: Discount,
    /// Tax rate in basis points (1600 = 16%). Prices are tax-exclusive.
    pub tax_bps: i64,
}

impl Cart {
    pub fn new(tax_bps: i64) -> Self {
        Cart { items: Vec::new(), discount: Discount::None, tax_bps }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn add(&mut self, p: &Product, qty: i64) -> Result<()> {
        if qty <= 0 {
            return Err("quantity must be positive".into());
        }
        if !p.active {
            return Err(format!("'{}' is no longer sold", p.name).into());
        }
        let existing = self.items.iter().position(|i| i.product_id == p.id);
        let new_qty = existing.map_or(0, |i| self.items[i].qty) + qty;
        if new_qty > p.stock {
            return Err(format!("only {} of '{}' in stock", p.stock, p.name).into());
        }
        match existing {
            Some(i) => self.items[i].qty = new_qty,
            None => self.items.push(CartItem {
                product_id: p.id,
                sku: p.sku.clone(),
                name: p.name.clone(),
                unit_price: p.price,
                qty,
                stock: p.stock,
            }),
        }
        Ok(())
    }

    pub fn set_qty(&mut self, sku: &str, qty: i64) -> Result<()> {
        let idx = self.find(sku)?;
        if qty <= 0 {
            self.items.remove(idx);
        } else if qty > self.items[idx].stock {
            return Err(format!("only {} in stock", self.items[idx].stock).into());
        } else {
            self.items[idx].qty = qty;
        }
        Ok(())
    }

    pub fn remove(&mut self, sku: &str) -> Result<()> {
        let idx = self.find(sku)?;
        self.items.remove(idx);
        Ok(())
    }

    fn find(&self, sku: &str) -> Result<usize> {
        self.items
            .iter()
            .position(|i| i.sku.eq_ignore_ascii_case(sku))
            .ok_or_else(|| format!("'{sku}' is not in the cart").into())
    }

    pub fn totals(&self) -> Totals {
        let subtotal: i64 = self.items.iter().map(|i| i.line_total()).sum();
        let discount = match self.discount {
            Discount::None => 0,
            Discount::Percent(bps) => div_round(subtotal * bps, 10_000),
            Discount::Fixed(c) => c,
        }
        .clamp(0, subtotal);
        let taxable = subtotal - discount;
        let tax = div_round(taxable * self.tax_bps, 10_000);
        Totals { subtotal, discount, tax, total: taxable + tax }
    }
}

/// Integer division rounding half up (inputs are non-negative).
fn div_round(n: i64, d: i64) -> i64 {
    (n + d / 2) / d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prod(id: i64, sku: &str, price: i64, stock: i64) -> Product {
        Product { id, sku: sku.into(), name: format!("Item {sku}"), category: "General".into(), price, stock, min_stock: 5, active: true }
    }

    #[test]
    fn totals_with_tax() {
        let mut c = Cart::new(1600);
        c.add(&prod(1, "A", 1000, 10), 2).unwrap();
        c.add(&prod(2, "B", 550, 10), 1).unwrap();
        let t = c.totals();
        assert_eq!(t.subtotal, 2550);
        assert_eq!(t.tax, 408); // 16% of 25.50
        assert_eq!(t.total, 2958);
    }

    #[test]
    fn percent_and_fixed_discounts() {
        let mut c = Cart::new(1000);
        c.add(&prod(1, "A", 10000, 5), 1).unwrap();
        c.discount = Discount::Percent(2000); // 20%
        let t = c.totals();
        assert_eq!((t.discount, t.tax, t.total), (2000, 800, 8800));
        c.discount = Discount::Fixed(999_999); // clamped to subtotal
        assert_eq!(c.totals().total, 0);
    }

    #[test]
    fn merges_lines_and_enforces_stock() {
        let mut c = Cart::new(0);
        let p = prod(1, "A", 100, 3);
        c.add(&p, 2).unwrap();
        c.add(&p, 1).unwrap();
        assert_eq!(c.items.len(), 1);
        assert_eq!(c.items[0].qty, 3);
        assert!(c.add(&p, 1).is_err());
        assert!(c.add(&p, 0).is_err());
    }

    #[test]
    fn set_qty_and_remove() {
        let mut c = Cart::new(0);
        c.add(&prod(1, "A", 100, 5), 1).unwrap();
        c.set_qty("a", 4).unwrap();
        assert_eq!(c.items[0].qty, 4);
        assert!(c.set_qty("A", 6).is_err());
        c.set_qty("A", 0).unwrap();
        assert!(c.is_empty());
        assert!(c.remove("A").is_err());
    }
}
