//! A terminal point-of-sale system.
//!
//! Environment variables:
//!   POS_DB        database file            (default: pos.db)
//!   POS_SHOP      shop name on receipts    (default: "My Shop")
//!   POS_CURRENCY  currency code            (default: KES)
//!   POS_TAX_BPS   tax rate, basis points   (default: 1600 = 16%)
//! Flags:
//!   --seed        load demo products

mod cart;
mod db;
mod money;
mod inventra;
mod postgres_db;
mod receipt;
mod web;

use cart::{Cart, Discount};
use chrono::Local;
use db::Store;
use std::io::{self, BufRead, Write};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Config {
    shop: String,
    currency: String,
    tax_bps: i64,
}

impl Config {
    fn from_env() -> Self {
        let get = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        Config {
            shop: get("POS_SHOP", "My Shop"),
            currency: get("POS_CURRENCY", "KES"),
            tax_bps: get("POS_TAX_BPS", "1600").parse().unwrap_or(1600),
        }
    }
}

// ---------- input helpers ----------

/// Read one trimmed line. Exits cleanly on EOF (Ctrl-D / closed pipe).
fn prompt(msg: &str) -> String {
    print!("{msg}");
    let _ = io::stdout().flush();
    let mut buf = String::new();
    match io::stdin().lock().read_line(&mut buf) {
        Ok(0) | Err(_) => {
            println!();
            std::process::exit(0);
        }
        Ok(_) => buf.trim().to_string(),
    }
}

fn ask_money(msg: &str) -> Option<i64> {
    let v = money::parse(&prompt(msg));
    if v.is_none() {
        println!("  ! invalid amount");
    }
    v
}

fn ask_int(msg: &str) -> Option<i64> {
    let v = prompt(msg).parse::<i64>().ok();
    if v.is_none() {
        println!("  ! invalid number");
    }
    v
}

fn report_err<T>(r: Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            println!("  ! {e}");
            None
        }
    }
}

// ---------- main ----------

#[tokio::main]
async fn main() {
    let result = if std::env::args().any(|a| a == "--web") {
        let path = std::env::var("POS_DB").unwrap_or_else(|_| "pos.db".into());
        let cfg = Config::from_env();
        web::serve(path, cfg.shop, cfg.currency, cfg.tax_bps).await
    } else {
        run()
    };
    if let Err(e) = result {
        eprintln!("fatal: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let path = std::env::var("POS_DB").unwrap_or_else(|_| "pos.db".into());
    let mut store = Store::open(&path)?;
    let cfg = Config::from_env();
    if std::env::args().any(|a| a == "--seed") {
        store.seed_demo()?;
        println!("Demo products loaded.");
    }

    println!("=== {} — Point of Sale ===", cfg.shop);
    if store.product_count()? == 0 {
        println!("No products yet. Add some under 'Inventory', or run with --seed.");
    }
    loop {
        println!(
            "
[1] New sale   [2] Inventory   [3] Sales history   [4] Daily report   [0] Quit"
        );
        match prompt("> ").as_str() {
            "1" => new_sale(&mut store, &cfg),
            "2" => products_menu(&store, &cfg),
            "3" => history_menu(&mut store, &cfg),
            "4" => daily_report(&store, &cfg),
            "0" | "q" | "quit" | "exit" => break,
            "" => {}
            _ => println!("  ! unknown option"),
        }
    }
    println!("Goodbye.");
    Ok(())
}

// ---------- selling ----------

fn print_cart(cart: &Cart, cfg: &Config) {
    if cart.is_empty() {
        println!("  (cart is empty)");
        return;
    }
    println!("  {:<8} {:<22} {:>4} {:>10} {:>11}", "SKU", "Item", "Qty", "Price", "Total");
    for i in &cart.items {
        let name: String = i.name.chars().take(22).collect();
        println!(
            "  {:<8} {:<22} {:>4} {:>10} {:>11}",
            i.sku, name, i.qty, money::fmt(i.unit_price), money::fmt(i.line_total())
        );
    }
    let t = cart.totals();
    println!("  {:-<60}", "");
    println!("  {:<48}{:>12}", "Subtotal", money::fmt(t.subtotal));
    if t.discount > 0 {
        println!("  {:<48}{:>12}", "Discount", format!("-{}", money::fmt(t.discount)));
    }
    println!("  {:<48}{:>12}", format!("Tax ({}%)", money::fmt(cart.tax_bps)), money::fmt(t.tax));
    println!("  {:<48}{:>12}", format!("TOTAL ({})", cfg.currency), money::fmt(t.total));
}

fn sale_help() {
    println!(
        "  add <sku> [qty]   add an item          find <text>      search products
  qty <sku> <n>     set quantity         rm <sku>         remove item
  disc 10%          percent discount     disc 5.00        fixed discount
  disc off          clear discount       list             show cart
  pay               take payment         cancel           abandon sale"
    );
}

fn new_sale(store: &mut Store, cfg: &Config) {
    let mut cart = Cart::new(cfg.tax_bps);
    println!("
-- New sale (type 'help' for commands) --");
    loop {
        let line = prompt("sale> ");
        let mut parts = line.split_whitespace();
        let cmd = parts.next().unwrap_or("").to_lowercase();
        let args: Vec<&str> = parts.collect();
        match cmd.as_str() {
            "" => {}
            "help" | "?" => sale_help(),
            "list" | "ls" => print_cart(&cart, cfg),
            "add" | "a" => {
                let Some(sku) = args.first() else {
                    println!("  ! usage: add <sku> [qty]");
                    continue;
                };
                let qty = args.get(1).map_or(Some(1), |q| q.parse::<i64>().ok());
                let Some(qty) = qty else {
                    println!("  ! invalid quantity");
                    continue;
                };
                match report_err(store.get_product(sku)) {
                    Some(Some(p)) => {
                        if report_err(cart.add(&p, qty)).is_some() {
                            print_cart(&cart, cfg);
                        }
                    }
                    Some(None) => println!("  ! no product with SKU '{sku}'"),
                    None => {}
                }
            }
            "find" | "f" => {
                if let Some(list) = report_err(store.search_products(&args.join(" "))) {
                    print_products(&list);
                }
            }
            "qty" => match (args.first(), args.get(1).and_then(|n| n.parse::<i64>().ok())) {
                (Some(sku), Some(n)) => {
                    if report_err(cart.set_qty(sku, n)).is_some() {
                        print_cart(&cart, cfg);
                    }
                }
                _ => println!("  ! usage: qty <sku> <n>"),
            },
            "rm" | "remove" => match args.first() {
                Some(sku) => {
                    if report_err(cart.remove(sku)).is_some() {
                        print_cart(&cart, cfg);
                    }
                }
                None => println!("  ! usage: rm <sku>"),
            },
            "disc" | "discount" => match args.first().copied() {
                Some("off") | Some("none") => {
                    cart.discount = Discount::None;
                    print_cart(&cart, cfg);
                }
                Some(a) => {
                    let parsed = if let Some(p) = a.strip_suffix('%') {
                        money::parse_percent_bps(p)
                            .filter(|b| *b <= 10_000)
                            .map(Discount::Percent)
                    } else {
                        money::parse(a).map(Discount::Fixed)
                    };
                    match parsed {
                        Some(d) => {
                            cart.discount = d;
                            print_cart(&cart, cfg);
                        }
                        None => println!("  ! usage: disc 10%  |  disc 5.00  |  disc off"),
                    }
                }
                None => println!("  ! usage: disc 10%  |  disc 5.00  |  disc off"),
            },
            "pay" | "p" => {
                if cart.is_empty() {
                    println!("  ! cart is empty");
                    continue;
                }
                if checkout(store, cfg, &cart) {
                    return;
                }
            }
            "cancel" | "x" => {
                if cart.is_empty() || prompt("Abandon this sale? (y/N) ").eq_ignore_ascii_case("y") {
                    println!("  sale cancelled");
                    return;
                }
            }
            _ => println!("  ! unknown command (try 'help')"),
        }
    }
}

/// Returns true if the sale was completed.
fn checkout(store: &mut Store, cfg: &Config, cart: &Cart) -> bool {
    print_cart(cart, cfg);
    let total = cart.totals().total;
    let method = match prompt("Payment — [1] cash  [2] card  [3] mobile money  [b] back: ").as_str() {
        "1" | "cash" => "cash",
        "2" | "card" => "card",
        "3" | "mpesa" | "mobile" => "mobile",
        _ => return false,
    };
    let tendered = if method == "cash" {
        loop {
            let s = prompt(&format!("Cash received (total {}): ", money::fmt(total)));
            if s.eq_ignore_ascii_case("b") {
                return false;
            }
            match money::parse(&s) {
                Some(v) if v >= total => break v,
                Some(v) => println!("  ! not enough — short by {}", money::fmt(total - v)),
                None => println!("  ! invalid amount (or 'b' to go back)"),
            }
        }
    } else {
        total
    };
    match store.record_sale(cart, method, tendered) {
        Ok(id) => {
            println!();
            show_receipt(store, cfg, id);
            true
        }
        Err(e) => {
            println!("  ! could not complete sale: {e}");
            false
        }
    }
}

fn show_receipt(store: &Store, cfg: &Config, id: i64) {
    match store.get_sale(id) {
        Ok(Some((sale, items))) => {
            println!("{}", receipt::render(&cfg.shop, &cfg.currency, cfg.tax_bps, &sale, &items));
        }
        Ok(None) => println!("  ! sale #{id} not found"),
        Err(e) => println!("  ! {e}"),
    }
}

// ---------- products ----------

fn print_products(list: &[db::Product]) {
    if list.is_empty() {
        println!("  (no products)");
        return;
    }
    println!("  {:<8} {:<22} {:<14} {:>10} {:>6} {:>6}", "SKU", "Name", "Category", "Price", "Stock", "Min");
    for p in list {
        let name: String = p.name.chars().take(26).collect();
        println!(
            "  {:<8} {:<22} {:<14} {:>10} {:>6} {:>6}{}",
            p.sku, name, p.category.chars().take(14).collect::<String>(), money::fmt(p.price), p.stock, p.min_stock,
            if p.active { "" } else { "  (inactive)" }
        );
    }
}

fn products_menu(store: &Store, cfg: &Config) {
    loop {
        println!(
            "
-- Inventory --
[1] List  [2] Add item  [3] Restock  [4] Adjust stock  \
             [5] Change price  [6] Deactivate/reactivate  [7] Low stock  [8] Valuation  [0] Back"
        );
        match prompt("products> ").as_str() {
            "1" => {
                if let Some(l) = report_err(store.list_products(true)) {
                    print_products(&l);
                }
            }
            "2" => {
                let sku = prompt("SKU: ");
                let name = prompt("Name: ");
                let category = prompt("Category (blank = General): ");
                let Some(price) = ask_money("Unit price: ") else { continue };
                let Some(stock) = ask_int("Opening quantity: ").filter(|s| *s >= 0) else {
                    println!("  ! quantity must be 0 or more");
                    continue;
                };
                let Some(min_stock) = ask_int("Minimum stock alert level: ").filter(|s| *s >= 0) else {
                    println!("  ! minimum stock must be 0 or more");
                    continue;
                };
                if report_err(store.add_product_with_details(&sku, &name, &category, price, stock, min_stock)).is_some() {
                    println!("  added '{name}'");
                }
            }
            "3" | "4" => {
                let sku = prompt("SKU: ");
                let Some(n) = ask_int("Quantity (negative to remove in option 4): ") else { continue };
                if report_err(store.adjust_stock(&sku, n)).is_some() {
                    if let Some(Some(p)) = report_err(store.get_product(&sku)) {
                        println!("  {} now has {} in stock", p.name, p.stock);
                    }
                }
            }
            "5" => {
                let sku = prompt("SKU: ");
                let Some(price) = ask_money("New price: ") else { continue };
                if report_err(store.set_price(&sku, price)).is_some() {
                    println!("  price updated");
                }
            }
            "6" => {
                let sku = prompt("SKU: ");
                if let Some(Some(p)) = report_err(store.get_product(&sku)) {
                    if report_err(store.set_active(&sku, !p.active)).is_some() {
                        println!("  '{}' is now {}", p.name, if p.active { "inactive" } else { "active" });
                    }
                } else {
                    println!("  ! unknown SKU");
                }
            }
            "7" => {
                if let Some(l) = report_err(store.low_stock()) {
                    println!("  Items at or below their own minimum stock level:");
                    print_products(&l);
                }
            }
            "8" => {
                if let Some((items, units, value)) = report_err(store.inventory_summary()) {
                    println!("  Active products : {items}");
                    println!("  Total units     : {units}");
                    println!("  Stock value     : {} {}", cfg.currency, money::fmt(value));
                }
            }
            "0" | "" => return,
            _ => println!("  ! unknown option"),
        }
    }
}

// ---------- history & reports ----------

fn history_menu(store: &mut Store, cfg: &Config) {
    loop {
        println!("
-- Sales history --
[1] Recent sales  [2] View receipt  [3] Void sale  [0] Back");
        match prompt("history> ").as_str() {
            "1" => {
                if let Some(list) = report_err(store.recent_sales(15)) {
                    if list.is_empty() {
                        println!("  (no sales yet)");
                    }
                    for s in list {
                        println!(
                            "  #{:<6} {}  {:>8}  {:>12}{}",
                            s.id, s.created_at, s.method, money::fmt(s.total),
                            if s.voided { "  VOID" } else { "" }
                        );
                    }
                }
            }
            "2" => {
                if let Some(id) = ask_int("Sale #: ") {
                    show_receipt(store, cfg, id);
                }
            }
            "3" => {
                if let Some(id) = ask_int("Sale # to void: ") {
                    if prompt(&format!("Void sale #{id} and restock items? (y/N) ")).eq_ignore_ascii_case("y")
                        && report_err(store.void_sale(id)).is_some()
                    {
                        println!("  sale #{id} voided, stock restored");
                    }
                }
            }
            "0" | "" => return,
            _ => println!("  ! unknown option"),
        }
    }
}

fn daily_report(store: &Store, cfg: &Config) {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let input = prompt(&format!("Date (YYYY-MM-DD) [{today}]: "));
    let date = if input.is_empty() { today } else { input };
    let Some(r) = report_err(store.report(&date)) else { return };
    println!("
=== Report for {} ({}) ===", r.date, cfg.currency);
    println!("  Sales:        {}", r.sales_count);
    println!("  Voided:       {}", r.voided_count);
    println!("  Subtotal:     {:>12}", money::fmt(r.subtotal));
    println!("  Discounts:    {:>12}", money::fmt(-r.discounts));
    println!("  Tax:          {:>12}", money::fmt(r.tax));
    println!("  Total:        {:>12}", money::fmt(r.total));
    if !r.by_method.is_empty() {
        println!("  By payment method:");
        for (m, n, t) in &r.by_method {
            println!("    {:<8} {:>3} sales {:>12}", m, n, money::fmt(*t));
        }
    }
    if !r.top_products.is_empty() {
        println!("  Top products:");
        for (name, units, rev) in &r.top_products {
            println!("    {:<24} {:>4} units {:>12}", name, units, money::fmt(*rev));
        }
    }
}
