use rusqlite::params;

use super::{now, Db};
use crate::domain::{InvoiceHeader, InvoiceKind, InvoiceLine};
use crate::errors::Result;

/// One invoice line joined with the header facts the planner needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineWithInvoice {
    pub invoice_id: i64,
    pub number: String,
    pub kind: InvoiceKind,
    pub paid: bool,
    pub date_jalali: String,
    pub code: String,
    pub name: String,
    pub qty: i64,
    pub unit: String,
    pub unit_price: i64,
}

/// One stored invoice line a quantity import transfers as a receipt (plan 140 Q-1): the invoice it
/// belongs to, its supplier code, the supplier's own line number when the invoice repeats that code,
/// and the signed units (a return is negative).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptLine {
    pub invoice_id: i64,
    pub number: String,
    pub code: String,
    pub line: Option<u32>,
    pub qty: i64,
}

const UPSERT_INVOICE: &str =
    "INSERT INTO invoices(supplier, number, kind, date_jalali, date_iso, paid, url)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
     ON CONFLICT(supplier, number, kind) DO UPDATE SET paid = excluded.paid, date_jalali = excluded.date_jalali";

impl Db {
    /// Insert or find the header. Returns the row id.
    pub fn upsert_invoice(&self, supplier: &str, h: &InvoiceHeader) -> Result<i64> {
        self.with(|c| {
            c.execute(
                UPSERT_INVOICE,
                params![
                    supplier,
                    h.number,
                    h.kind.as_str(),
                    h.date_jalali,
                    h.date_iso,
                    h.paid as i64,
                    h.url
                ],
            )?;
            c.query_row(
                "SELECT id FROM invoices WHERE supplier = ?1 AND number = ?2 AND kind = ?3",
                params![supplier, h.number, h.kind.as_str()],
                |r| r.get(0),
            )
        })
    }

    /// [`upsert_invoice`](Self::upsert_invoice) over a whole ledger read, in one transaction —
    /// a ledger of thousands of rows is one fsync, and a crash mid-way leaves no partial read.
    pub fn upsert_invoices(&self, supplier: &str, headers: &[InvoiceHeader]) -> Result<()> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            {
                let mut st = tx.prepare(UPSERT_INVOICE)?;
                for h in headers {
                    st.execute(params![
                        supplier,
                        h.number,
                        h.kind.as_str(),
                        h.date_jalali,
                        h.date_iso,
                        h.paid as i64,
                        h.url
                    ])?;
                }
            }
            tx.commit()
        })
    }

    pub fn invoice_url(&self, invoice_id: i64) -> Result<String> {
        self.with(|c| {
            c.query_row(
                "SELECT url FROM invoices WHERE id = ?1",
                params![invoice_id],
                |r| r.get(0),
            )
        })
    }

    /// Headers whose lines were never fetched.
    /// Invoices whose lines were never fetched, oldest row first; `since` keeps only those dated
    /// on/after it (Jalali `YYYY/MM/DD`, so string order is date order).
    pub fn unfetched_invoice_ids(&self, supplier: &str, since: Option<&str>) -> Result<Vec<i64>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id FROM invoices
                 WHERE supplier = ?1 AND fetched_at IS NULL AND (?2 IS NULL OR date_jalali >= ?2)
                 ORDER BY id",
            )?;
            let rows = st.query_map(params![supplier, since], |r| r.get(0))?;
            rows.collect()
        })
    }

    /// Replace the invoice's lines and stamp `fetched_at`. One transaction.
    pub fn replace_lines(&self, invoice_id: i64, lines: &[InvoiceLine]) -> Result<()> {
        self.with(|c| {
            c.execute_batch("BEGIN")?;
            let result = (|| {
                c.execute("DELETE FROM invoice_lines WHERE invoice_id = ?1", params![invoice_id])?;
                let mut st = c.prepare(
                    "INSERT INTO invoice_lines(invoice_id, line_no, code, name, qty, unit, unit_price) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?;
                for l in lines {
                    st.execute(params![invoice_id, l.line_no, l.code, l.name, l.qty, l.unit, l.unit_price])?;
                }
                c.execute("UPDATE invoices SET fetched_at = ?2 WHERE id = ?1", params![invoice_id, now()])?;
                Ok(())
            })();
            match result {
                Ok(()) => c.execute_batch("COMMIT"),
                Err(e) => {
                    let _ = c.execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        })
    }

    /// Every fetched line of the supplier, oldest invoice first.
    pub fn lines_with_invoices(&self, supplier: &str) -> Result<Vec<LineWithInvoice>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT i.id, i.number, i.kind, i.paid, i.date_jalali, l.code, l.name, l.qty, l.unit, l.unit_price
                 FROM invoice_lines l JOIN invoices i ON i.id = l.invoice_id
                 WHERE i.supplier = ?1 ORDER BY i.date_jalali, i.id, l.line_no",
            )?;
            let rows = st.query_map(params![supplier], |r| {
                let kind: String = r.get(2)?;
                Ok(LineWithInvoice {
                    invoice_id: r.get(0)?,
                    number: r.get(1)?,
                    kind: InvoiceKind::parse(&kind).unwrap_or(InvoiceKind::Sale),
                    paid: r.get::<_, i64>(3)? != 0,
                    date_jalali: r.get(4)?,
                    code: r.get(5)?,
                    name: r.get(6)?,
                    qty: r.get(7)?,
                    unit: r.get(8)?,
                    unit_price: r.get(9)?,
                })
            })?;
            rows.collect()
        })
    }

    pub fn count_invoices(&self, supplier: &str) -> Result<(i64, i64)> {
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(paid = 0), 0) FROM invoices WHERE supplier = ?1",
                params![supplier],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
    }

    /// The stored lines of `code` on the given invoices that the aggregator counted, oldest invoice
    /// first: what a quantity item sends as one receipt per `(invoice, code)` pair (plan 140 Q-1).
    /// A line of zero quantity is not aggregated (`aggregate_carrying` skips `qty <= 0`) and gets
    /// no receipt — the server refuses a 0 receipt without a cost. A code carried on several
    /// counted lines of one invoice is split per line, each carrying the supplier's own line number
    /// — those lines are separate transfers and must not share a key. A return is negative.
    pub fn receipt_lines(&self, invoice_ids: &[i64], code: &str) -> Result<Vec<ReceiptLine>> {
        if invoice_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with(|c| {
            let marks = vec!["?"; invoice_ids.len()].join(", ");
            let mut st = c.prepare(&format!(
                "SELECT i.id, i.number, l.code, l.line_no, l.qty, i.kind
                 FROM invoice_lines l JOIN invoices i ON i.id = l.invoice_id
                 WHERE i.id IN ({marks}) AND l.code = ?{} AND l.qty > 0
                 ORDER BY i.date_jalali, i.id, l.line_no",
                invoice_ids.len() + 1
            ))?;
            let mut params: Vec<rusqlite::types::Value> = invoice_ids
                .iter()
                .map(|id| rusqlite::types::Value::Integer(*id))
                .collect();
            params.push(rusqlite::types::Value::Text(code.to_string()));
            let rows: Vec<(i64, String, String, u32, i64, String)> = st
                .query_map(rusqlite::params_from_iter(params), |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut per_invoice: std::collections::HashMap<(i64, String), usize> =
                std::collections::HashMap::new();
            for (invoice, _, code, _, _, _) in &rows {
                *per_invoice.entry((*invoice, code.clone())).or_default() += 1;
            }
            Ok(rows
                .into_iter()
                .map(
                    |(invoice_id, number, code, line_no, qty, kind)| ReceiptLine {
                        invoice_id,
                        number,
                        line: (per_invoice[&(invoice_id, code.clone())] > 1).then_some(line_no),
                        qty: if InvoiceKind::parse(&kind) == Some(InvoiceKind::Return) {
                            -qty
                        } else {
                            qty
                        },
                        code,
                    },
                )
                .collect())
        })
    }

    /// Every `(invoice_id, code)` pair already transferred, ever — the per-line transfer guard.
    pub fn imported_lines(&self) -> Result<std::collections::HashSet<(i64, String)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT invoice_id, code FROM invoice_imports")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            rows.collect()
        })
    }

    /// The first of `lines` already transferred, if any — read right before a quantity write, since
    /// a recheck in the same job can mark lines the job aggregated before (plan 130 PI-23's review).
    pub fn first_imported(&self, lines: &[(i64, String)]) -> Result<Option<(i64, String)>> {
        self.with(|c| {
            let mut st =
                c.prepare("SELECT 1 FROM invoice_imports WHERE invoice_id = ?1 AND code = ?2")?;
            for (invoice, code) in lines {
                if st.exists(params![invoice, code])? {
                    return Ok(Some((*invoice, code.clone())));
                }
            }
            Ok(None)
        })
    }

    /// One transfer per `(invoice, code)` pair, ever (`INSERT OR IGNORE`; idempotent). The write
    /// that lands it is the receipt now — `applied_by` records that (plan 140 Q-2).
    pub fn mark_lines_imported(&self, lines: &[(i64, String)], job_id: i64) -> Result<()> {
        self.with(|c| {
            let mut st = c.prepare(
                "INSERT OR IGNORE INTO invoice_imports(invoice_id, code, job_id, applied_by) VALUES (?1, ?2, ?3, 'receipt')",
            )?;
            for (invoice_id, code) in lines {
                st.execute(params![invoice_id, code, job_id])?;
            }
            Ok(())
        })
    }
}
