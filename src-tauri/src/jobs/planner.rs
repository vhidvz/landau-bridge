//! The pure half of the jobs (spec §7.1 Aggregate/Write, §7.3): what to add, what to write.

use std::collections::{BTreeMap, HashSet};

use crate::db::invoices::{LineWithInvoice, ReceiptLine};
use crate::domain::{ImportMode, InvoiceKind};
use crate::landau::ShelfRow;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregatedItem {
    pub code: String,
    /// The most recent invoice's spelling — the search term is built from it.
    pub name: String,
    /// Signed net quantity: sales minus returns. Negative when returns exceeded purchases in
    /// this run's window — a negative transfer that `plan_write` floors at zero on the shelf.
    pub qty: i64,
    pub invoice_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Aggregation {
    pub items: Vec<AggregatedItem>,
    pub skipped_unpaid: Vec<i64>,
    pub skipped_imported: Vec<i64>,
    pub non_positive_lines: usize,
    /// Lines dated before `since` taken anyway: an earlier finished run held them (PI-24).
    pub carried: usize,
    /// Their codes, each once, in the order met — named in the run's notice.
    pub carried_codes: Vec<String>,
    /// Dates of lines before `since` an earlier run that never finished had aggregated, left
    /// out and reported (PI-24).
    pub left_before_since: Vec<String>,
}

/// The `(invoice, code)` lines earlier QUANTITY imports aggregated, not transferred since
/// (PI-24). `finished`: their run ended `DONE`, so each line was held for the seller, and R-f
/// says it is transferred once resolved — taken whatever `since` is now. `unfinished`: their run
/// was cancelled, failed or interrupted — left to `since`, but never dropped silently.
#[derive(Debug, Clone, Default)]
pub struct Carried {
    pub finished: HashSet<(i64, String)>,
    pub unfinished: HashSet<(i64, String)>,
}

/// Quantity mode: paid invoices dated on/after `since` and not transferred before, sales minus
/// returns — the net is kept signed, so a return arriving in a later run subtracts from what an
/// earlier run added (spec §13, ruled: a net-negative item is a negative transfer). The transfer
/// guard is per `(invoice, code)` line, not per invoice — one code on an invoice can be guarded
/// while a sibling code on the same invoice still transfers. Zero mode: every paid invoice,
/// quantity 0. Lines are expected oldest first.
pub fn aggregate(
    lines: &[LineWithInvoice],
    mode: ImportMode,
    since: Option<&str>,
    already: &HashSet<(i64, String)>,
) -> Aggregation {
    aggregate_carrying(lines, mode, since, already, &Carried::default())
}

/// [`aggregate`], with the lines earlier runs left unmarked (PI-24): a held line of a finished run
/// is taken before `since` too; one of an unfinished run is left out and its date reported.
pub fn aggregate_carrying(
    lines: &[LineWithInvoice],
    mode: ImportMode,
    since: Option<&str>,
    already: &HashSet<(i64, String)>,
    carried: &Carried,
) -> Aggregation {
    let mut agg = Aggregation::default();
    let mut items: BTreeMap<String, AggregatedItem> = BTreeMap::new();
    let mut unpaid: HashSet<i64> = HashSet::new();
    let mut imported: HashSet<i64> = HashSet::new();

    for l in lines {
        if !l.paid {
            unpaid.insert(l.invoice_id);
            continue;
        }
        if mode == ImportMode::Quantity {
            if let Some(since) = since {
                if l.date_jalali.as_str() < since {
                    let key = (l.invoice_id, l.code.clone());
                    if already.contains(&key) {
                        continue;
                    }
                    if carried.finished.contains(&key) {
                        agg.carried += 1;
                        if !agg.carried_codes.contains(&l.code) {
                            agg.carried_codes.push(l.code.clone());
                        }
                    } else {
                        if carried.unfinished.contains(&key) {
                            agg.left_before_since.push(l.date_jalali.clone());
                        }
                        continue;
                    }
                }
            }
            if already.contains(&(l.invoice_id, l.code.clone())) {
                imported.insert(l.invoice_id);
                continue;
            }
        }
        if l.qty <= 0 {
            agg.non_positive_lines += 1;
            continue;
        }
        let signed = if l.kind == InvoiceKind::Return {
            -l.qty
        } else {
            l.qty
        };
        let item = items
            .entry(l.code.clone())
            .or_insert_with(|| AggregatedItem {
                code: l.code.clone(),
                name: l.name.clone(),
                qty: 0,
                invoice_ids: Vec::new(),
            });
        item.qty += signed;
        item.name = l.name.clone();
        if !item.invoice_ids.contains(&l.invoice_id) {
            item.invoice_ids.push(l.invoice_id);
        }
    }

    agg.items = items
        .into_values()
        .map(|mut item| {
            if mode == ImportMode::Zero {
                item.qty = 0;
            }
            item
        })
        .collect();
    agg.items.sort_by(|a, b| a.name.cmp(&b.name));
    agg.skipped_unpaid = unpaid.into_iter().collect();
    agg.skipped_unpaid.sort_unstable();
    agg.skipped_imported = imported.into_iter().collect();
    agg.skipped_imported.sort_unstable();
    agg
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteAction {
    Attach {
        /// The opening count an attach states. Zero since plan 140: the units travel as receipts.
        inventory: i64,
    },
    /// A zero-mode import (or a 409 re-plan): the cost only, never an inventory (plan 140 Q-3).
    Patch { stock_id: String, qty_before: i64 },
    /// A quantity-mode import: no absolute count, a receipt per invoice line (plan 140).
    Receipts {
        stock_id: Option<String>,
        qty_before: i64,
    },
}

/// One receipt a quantity item sends (plan 140 Q-1): the transfer key and the signed units of one
/// supplier invoice line. The key is stable across retries and re-runs of the same invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedReceipt {
    pub key: String,
    pub invoice_id: i64,
    /// The supplier's invoice number, as stored (the key holds its normalized form).
    pub number: String,
    /// The supplier's own code for the part on that line.
    pub code: String,
    /// The supplier's line number, only when this invoice carries the code on several lines.
    pub line: Option<String>,
    /// Signed units: a sale positive, a return negative.
    pub qty: i64,
}

/// One receipt per stored invoice line (plan 140 Q-1, Q-4): the key is
/// `<supplier>:<invoice>:<code>[:<line>]`, Landau-normalized, and never carries a quantity — a
/// re-run of one invoice derives the same keys, and a corrected invoice only adds keys for its own
/// lines. A line whose key cannot be built (an empty part, a `:` inside one) refuses the item.
pub fn plan_receipts(
    supplier: &str,
    lines: &[ReceiptLine],
) -> crate::errors::Result<Vec<PlannedReceipt>> {
    let mut planned = Vec::with_capacity(lines.len());
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for l in lines {
        let line = l.line.map(|n| n.to_string());
        let Some(key) =
            crate::landau::receipts::receipt_key(supplier, &l.number, &l.code, line.as_deref())
        else {
            return Err(crate::errors::BridgeError::Other(format!(
                "کلید رسید برای فاکتور {number} و کد {code} ساخته نشد؛ شمارهٔ فاکتور یا کد کالا ناشناخته است.",
                number = l.number,
                code = l.code
            )));
        };
        // Plan 140's review (M-1): two invoice rows that share a supplier number and code (a sale
        // and its return under one number) are two transfers but one key — a second send under it
        // is an `idempotency_conflict`, and settling it by the record would report the item done
        // while its return never moved. Refuse the item instead of sending one of them wrongly.
        if !seen.insert(key.clone()) {
            return Err(crate::errors::BridgeError::Other(format!(
                "کلید رسید «{key}» از دو ردیف فاکتور جدا ساخته شد؛ یک شمارهٔ فاکتور و کد کالا دو انتقال جدا نیست. این ردیف منتقل نشد؛ برای اصلاح، در لاندا رسید جبرانی ثبت کنید.",
            )));
        }
        planned.push(PlannedReceipt {
            key,
            invoice_id: l.invoice_id,
            number: l.number.clone(),
            code: l.code.clone(),
            line,
            qty: l.qty,
        });
    }
    Ok(planned)
}

/// The index of the row for `(product, NEW, authenticity)` — the whole unique tuple, never a
/// subset (spec §2.1). An index (not a reference) lets a caller mutate the shelf in place after a
/// successful write, so a second item mapped to the same tuple sees the updated figures.
pub fn find_row_index(shelf: &[ShelfRow], product_id: &str, authenticity: &str) -> Option<usize> {
    shelf.iter().position(|r| {
        r.product == product_id
            && r.condition.as_deref() == Some("NEW")
            && r.authenticity.as_deref() == Some(authenticity)
    })
}

/// The row for `(product, NEW, authenticity)` — see [`find_row_index`].
pub fn find_row<'a>(
    shelf: &'a [ShelfRow],
    product_id: &str,
    authenticity: &str,
) -> Option<&'a ShelfRow> {
    find_row_index(shelf, product_id, authenticity).map(|i| &shelf[i])
}

/// What a quantity import plans onto a row: a receipt per invoice line, relative to what the row
/// holds; a zero import plans a cost-only patch; a missing row is attached empty first. The bridge
/// never computes the resulting count for a quantity transfer — Landau does, under its own lock
/// (plan 140; decision 196(b)).
pub fn plan_write(existing: Option<&ShelfRow>, mode: ImportMode) -> WriteAction {
    match (existing, mode) {
        (Some(row), ImportMode::Quantity) => WriteAction::Receipts {
            stock_id: Some(row.id.clone()),
            qty_before: row.inventory,
        },
        (None, ImportMode::Quantity) => WriteAction::Attach { inventory: 0 },
        (Some(row), ImportMode::Zero) => WriteAction::Patch {
            stock_id: row.id.clone(),
            qty_before: row.inventory,
        },
        (None, ImportMode::Zero) => WriteAction::Attach { inventory: 0 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn line(
        invoice_id: i64,
        kind: InvoiceKind,
        paid: bool,
        date: &str,
        code: &str,
        name: &str,
        qty: i64,
    ) -> LineWithInvoice {
        LineWithInvoice {
            invoice_id,
            number: invoice_id.to_string(),
            kind,
            paid,
            date_jalali: date.into(),
            code: code.into(),
            name: name.into(),
            qty,
            unit: "عدد".into(),
            unit_price: 1000,
        }
    }

    /// PI-24: before `since`, a line a finished run held is taken (R-f), one an unfinished run
    /// aggregated is left out and its date reported, a marked one is neither, and any other line
    /// is left out silently as before.
    #[test]
    fn lines_earlier_runs_left_unmarked_are_carried_or_reported() {
        let lines = vec![
            line(1, InvoiceKind::Sale, true, "1405/07/01", "A", "a", 2),
            line(2, InvoiceKind::Sale, true, "1405/07/02", "B", "b", 3),
            line(3, InvoiceKind::Sale, true, "1405/07/03", "C", "c", 4),
            line(4, InvoiceKind::Sale, true, "1405/07/04", "D", "d", 5),
            line(5, InvoiceKind::Sale, true, "1405/09/02", "A", "a", 1),
        ];
        let carried = Carried {
            finished: HashSet::from([(1, "A".to_string()), (3, "C".to_string())]),
            unfinished: HashSet::from([(2, "B".to_string())]),
        };
        let already = HashSet::from([(3, "C".to_string())]);
        let agg = aggregate_carrying(
            &lines,
            ImportMode::Quantity,
            Some("1405/09/01"),
            &already,
            &carried,
        );
        let a = agg.items.iter().find(|i| i.code == "A").unwrap();
        assert_eq!((a.qty, a.invoice_ids.clone()), (3, vec![1, 5]));
        assert_eq!(agg.items.len(), 1, "B, C and D stay out: {:?}", agg.items);
        assert_eq!(agg.carried, 1);
        assert_eq!(agg.carried_codes, vec!["A".to_string()]);
        assert_eq!(agg.left_before_since, vec!["1405/07/02".to_string()]);
        assert!(
            agg.skipped_imported.is_empty(),
            "a marked line before the date is not counted"
        );
    }

    #[test]
    fn quantity_mode_sums_paid_sales_minus_returns_since_the_date() {
        let lines = vec![
            line(1, InvoiceKind::Sale, true, "1401/10/05", "A", "old name", 5),
            line(2, InvoiceKind::Sale, true, "1403/01/10", "A", "new name", 3),
            line(
                3,
                InvoiceKind::Return,
                true,
                "1403/02/01",
                "A",
                "new name",
                1,
            ),
            line(
                4,
                InvoiceKind::Sale,
                false,
                "1403/03/01",
                "A",
                "new name",
                9,
            ),
            line(5, InvoiceKind::Sale, true, "1403/03/02", "B", "b", 0),
            line(6, InvoiceKind::Sale, true, "1403/03/03", "C", "c", 2),
        ];
        let already = HashSet::from([(6, "C".to_string())]);
        let agg = aggregate(&lines, ImportMode::Quantity, Some("1402/01/01"), &already);
        let a = agg.items.iter().find(|i| i.code == "A").unwrap();
        assert_eq!(
            a.qty, 2,
            "3 bought minus 1 returned; the 1401 invoice is before the date"
        );
        assert_eq!(a.name, "new name", "the most recent name wins");
        assert_eq!(a.invoice_ids, vec![2, 3]);
        assert!(
            agg.items.iter().all(|i| i.code != "C"),
            "invoice 6 was transferred before"
        );
        assert_eq!(agg.skipped_unpaid, vec![4]);
        assert_eq!(agg.skipped_imported, vec![6]);
        assert_eq!(agg.non_positive_lines, 1);
        assert!(
            agg.items.iter().all(|i| i.code != "B"),
            "a zero-quantity line contributes nothing"
        );
    }

    #[test]
    fn zero_mode_takes_every_paid_invoice_at_zero() {
        let lines = vec![
            line(1, InvoiceKind::Sale, true, "1401/10/05", "A", "a", 5),
            line(2, InvoiceKind::Sale, false, "1403/01/10", "B", "b", 3),
        ];
        let agg = aggregate(
            &lines,
            ImportMode::Zero,
            Some("1402/01/01"),
            &HashSet::from([(1, "A".to_string())]),
        );
        assert_eq!(agg.items.len(), 1);
        assert_eq!(agg.items[0].code, "A");
        assert_eq!(agg.items[0].qty, 0);
        assert!(
            agg.skipped_imported.is_empty(),
            "zero mode ignores the transfer guard"
        );
    }

    #[test]
    fn transfer_guard_is_per_invoice_and_code() {
        let lines = vec![
            line(7, InvoiceKind::Sale, true, "1403/01/01", "A", "a", 2),
            line(7, InvoiceKind::Sale, true, "1403/01/01", "B", "b", 3),
        ];
        let already = HashSet::from([(7, "A".to_string())]);
        let agg = aggregate(&lines, ImportMode::Quantity, None, &already);
        assert!(
            agg.items.iter().all(|i| i.code != "A"),
            "invoice 7's A line was already transferred"
        );
        let b = agg.items.iter().find(|i| i.code == "B").unwrap();
        assert_eq!(
            b.qty, 3,
            "invoice 7's B line is a different (invoice, code) pair and still transfers"
        );
        assert_eq!(agg.skipped_imported, vec![7]);
    }

    #[test]
    fn net_negative_stays_signed_in_the_aggregation() {
        let lines = vec![
            line(1, InvoiceKind::Sale, true, "1403/01/01", "A", "a", 1),
            line(2, InvoiceKind::Return, true, "1403/01/02", "A", "a", 3),
        ];
        let agg = aggregate(&lines, ImportMode::Quantity, None, &HashSet::new());
        assert_eq!(
            agg.items[0].qty, -2,
            "a return in excess of this run's purchases is a negative transfer"
        );
        assert_eq!(agg.items[0].invoice_ids, vec![1, 2]);
    }

    /// Plan 140 Q-4: the bridge never computes a resulting count for a quantity transfer — a
    /// negative line is a signed receipt, floored by Landau, which reports the shortfall.
    #[test]
    fn a_quantity_transfer_plans_receipts_and_never_a_count() {
        let five = row("s1", "p1", Some("ORIGINAL"), 5);
        assert_eq!(
            plan_write(Some(&five), ImportMode::Quantity),
            WriteAction::Receipts {
                stock_id: Some("s1".into()),
                qty_before: 5
            }
        );
        assert_eq!(
            plan_write(None, ImportMode::Quantity),
            WriteAction::Attach { inventory: 0 },
            "a missing row is attached empty; the receipts carry the units"
        );
        assert_eq!(
            plan_write(Some(&five), ImportMode::Zero),
            WriteAction::Patch {
                stock_id: "s1".into(),
                qty_before: 5
            },
            "zero mode sets the cost only"
        );
        assert_eq!(
            plan_write(None, ImportMode::Zero),
            WriteAction::Attach { inventory: 0 }
        );
    }

    /// Plan 140 Q-1: one key per stored invoice line, `supplier:invoice:code[:line]`, normalized
    /// the way Landau normalizes it; a re-run derives the same keys, a corrected invoice only adds
    /// its own lines' keys.
    #[test]
    fn receipts_are_keyed_per_invoice_line_and_stable_across_runs() {
        let line = |invoice_id: i64, number: &str, code: &str, line: Option<u32>, qty: i64| {
            crate::db::invoices::ReceiptLine {
                invoice_id,
                number: number.into(),
                code: code.into(),
                line,
                qty,
            }
        };
        let lines = vec![
            line(1, "۹۰۰۱", "C1", None, 3),
            line(2, "9002", "C1", Some(2), -1),
        ];
        let first = plan_receipts("barezpakhsh", &lines).unwrap();
        assert_eq!(
            first.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
            vec!["barezpakhsh:9001:C1", "barezpakhsh:9002:C1:2"]
        );
        assert_eq!(first[1].qty, -1, "a return stays signed");
        let again = plan_receipts("barezpakhsh", &lines).unwrap();
        assert_eq!(first, again, "a re-run derives the same keys");
        // a correction adds a new invoice's lines; the old keys are untouched
        let mut corrected = lines.clone();
        corrected.push(line(3, "9003", "C1", None, 2));
        let after = plan_receipts("barezpakhsh", &corrected).unwrap();
        assert_eq!(&after[..2], &first[..], "only the new line got a new key");
        assert_eq!(after[2].key, "barezpakhsh:9003:C1");
    }

    #[test]
    fn an_unbuildable_key_refuses_the_item() {
        let lines = vec![crate::db::invoices::ReceiptLine {
            invoice_id: 1,
            number: "9:001".into(),
            code: "C1".into(),
            line: None,
            qty: 2,
        }];
        assert!(plan_receipts("barezpakhsh", &lines).is_err());
    }

    /// Plan 140's review (M-1): a sale and its return under one supplier number are two invoice
    /// rows but one key; sending both would make the second an `idempotency_conflict` settled by
    /// the first record while the return never moved. The item is refused instead.
    #[test]
    fn two_invoice_rows_sharing_a_number_and_code_refuse_the_item() {
        let line = |invoice_id: i64, qty: i64| crate::db::invoices::ReceiptLine {
            invoice_id,
            number: "9001".into(),
            code: "C1".into(),
            line: None,
            qty,
        };
        assert!(
            plan_receipts("barezpakhsh", &[line(1, 3), line(2, -1)]).is_err(),
            "a sale and its return under one number cannot share a key"
        );
        // the same code on several lines of **one** invoice keeps distinct `:<line>` keys
        let split = vec![
            crate::db::invoices::ReceiptLine {
                invoice_id: 1,
                number: "9001".into(),
                code: "C1".into(),
                line: Some(1),
                qty: 3,
            },
            crate::db::invoices::ReceiptLine {
                invoice_id: 1,
                number: "9001".into(),
                code: "C1".into(),
                line: Some(2),
                qty: 2,
            },
        ];
        assert_eq!(plan_receipts("barezpakhsh", &split).unwrap().len(), 2);
    }

    fn row(id: &str, product: &str, auth: Option<&str>, inventory: i64) -> ShelfRow {
        ShelfRow {
            id: id.into(),
            product: product.into(),
            product_name: None,
            brand: None,
            store: None,
            inventory,
            price: Some(1000),
            cost: None,
            condition: Some("NEW".into()),
            authenticity: auth.map(str::to_string),
            price_source: None,
            updated_at: None,
        }
    }

    #[test]
    fn find_row_matches_the_whole_variant_tuple() {
        let shelf = vec![
            row("s1", "p1", Some("ORIGINAL"), 2),
            row("s2", "p1", Some("FAKE"), 0),
            row("s3", "p2", None, 1),
        ];
        assert_eq!(
            find_row(&shelf, "p1", "FAKE").map(|r| r.id.as_str()),
            Some("s2")
        );
        assert_eq!(
            find_row(&shelf, "p1", "ORIGINAL").map(|r| r.id.as_str()),
            Some("s1")
        );
        assert!(
            find_row(&shelf, "p2", "ORIGINAL").is_none(),
            "a legacy row without a variant is not the same tuple"
        );
    }

    #[test]
    fn find_row_index_is_the_position_find_row_would_dereference() {
        let shelf = vec![
            row("s1", "p1", Some("ORIGINAL"), 2),
            row("s2", "p1", Some("FAKE"), 0),
            row("s3", "p2", None, 1),
        ];
        assert_eq!(find_row_index(&shelf, "p1", "FAKE"), Some(1));
        assert_eq!(find_row_index(&shelf, "p1", "ORIGINAL"), Some(0));
        assert_eq!(find_row_index(&shelf, "p2", "ORIGINAL"), None);
    }

    #[test]
    fn plan_write_adds_quantities_and_never_touches_inventory_in_zero_mode() {
        let existing = row("s1", "p1", Some("ORIGINAL"), 2);
        assert_eq!(
            plan_write(Some(&existing), ImportMode::Quantity),
            WriteAction::Receipts {
                stock_id: Some("s1".into()),
                qty_before: 2
            }
        );
        assert_eq!(
            plan_write(Some(&existing), ImportMode::Zero),
            WriteAction::Patch {
                stock_id: "s1".into(),
                qty_before: 2
            }
        );
        assert_eq!(
            plan_write(None, ImportMode::Quantity),
            WriteAction::Attach { inventory: 0 }
        );
        assert_eq!(
            plan_write(None, ImportMode::Zero),
            WriteAction::Attach { inventory: 0 }
        );
    }
}
