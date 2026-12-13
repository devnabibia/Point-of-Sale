//! Plain-text receipt rendering (40 columns, suitable for thermal printers).

use crate::db::{Sale, SaleItem};
use crate::money::fmt;

const W: usize = 40;

fn line(left: &str, right: &str) -> String {
    let l = left.chars().count();
    let r = right.chars().count();
    if l + r + 1 >= W {
        let keep = W.saturating_sub(r + 2);
        let cut: String = left.chars().take(keep).collect();
        format!("{cut}  {right}")
    } else {
        format!("{left}{}{right}", " ".repeat(W - l - r))
    }
}

fn center(s: &str) -> String {
    let n = s.chars().count();
    if n >= W {
        return s.to_string();
    }
    format!("{}{s}", " ".repeat((W - n) / 2))
}

pub fn render(shop: &str, currency: &str, tax_bps: i64, sale: &Sale, items: &[SaleItem]) -> String {
    let rule = "-".repeat(W);
    let mut out = Vec::new();
    out.push(center(shop));
    out.push(center(&format!("Receipt #{:06}", sale.id)));
    out.push(center(&sale.created_at));
    if sale.voided {
        out.push(center("*** VOIDED ***"));
    }
    out.push(rule.clone());
    for i in items {
        out.push(i.name.chars().take(W).collect());
        out.push(line(
            &format!("  {} x {}", i.qty, fmt(i.unit_price)),
            &fmt(i.line_total),
        ));
    }
    out.push(rule.clone());
    out.push(line("Subtotal", &fmt(sale.subtotal)));
    if sale.discount > 0 {
        out.push(line("Discount", &format!("-{}", fmt(sale.discount))));
    }
    out.push(line(
        &format!("Tax ({}%)", fmt(tax_bps)),
        &fmt(sale.tax),
    ));
    out.push(line(&format!("TOTAL ({currency})"), &fmt(sale.total)));
    out.push(rule.clone());
    out.push(line(&format!("Paid by {}", sale.method), &fmt(sale.tendered)));
    if sale.change_due > 0 {
        out.push(line("Change", &fmt(sale.change_due)));
    }
    out.push(rule);
    out.push(center("Thank you!"));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_aligned_to_width() {
        assert_eq!(line("Total", "10.00").chars().count(), W);
        assert!(line(&"x".repeat(60), "10.00").chars().count() <= W + 1);
    }

    #[test]
    fn renders_receipt() {
        let sale = Sale {
            id: 7, created_at: "2026-12-12 10:00:00".into(), subtotal: 2000, discount: 200,
            tax: 288, total: 2088, method: "cash".into(), tendered: 2100, change_due: 12, voided: false,
        };
        let items = vec![SaleItem { sku: "A".into(), name: "Apple".into(), unit_price: 1000, qty: 2, line_total: 2000 }];
        let r = render("Test Shop", "KES", 1600, &sale, &items);
        assert!(r.contains("Receipt #000007"));
        assert!(r.contains("20.88"));
        assert!(r.contains("Tax (16.00%)"));
        assert!(r.contains("Change"));
    }
}
