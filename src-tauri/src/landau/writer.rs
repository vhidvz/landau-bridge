//! The one module that writes a seller's shelf (plan 130 R-l). Every path that sets a row's cost
//! or quantity — IMPORT's attach, attach → 409 → patch, 409 → restore → patch and plain patch, and
//! REFRESH's patch (fact 17) — runs here, and only from a [`ProvenWrite`]. The client's write
//! methods are visible to this module alone, so a new path cannot bypass the proof and compile.
//!
//! Right before each write the links the proof rests on are read again: one changed since it was
//! proven refuses the write (`LinkChanged`). A 404 on an attach means the product is gone, so its
//! links turn `STALE`; a 404 on a patch or a restore means the row is gone (`RowChanged`).
//!
//! Task 10 (R-g, R-o, R-p): before a write the row is read again (the fresh read) and the write is
//! planned from what it holds now, never from the job's earlier read; the write is recorded as an
//! intent — that row as the snapshot, the absolute values it sets as the target — and closed only
//! when its outcome is known. An answer after an attempt Landau may have applied unseen (no reply,
//! a 5xx, a 408) leaves the intent open, and the next job reads the row before planning anything
//! ([`crate::jobs::reconcile`]). A row whose earlier write is unsettled is not written again.

use std::time::Duration;

use serde_json::{json, Value};

use super::receipts::{self, ReceiptBody, ReceiptRetry, ReceiptSend, ReceiptSource};
use super::{AttachBody, LandauClient, Narrow, PatchBody, ShelfRow};
use crate::db::intents::{place, status, IntentRow, NewIntent, RowState};
use crate::db::matches::{actor, state};
use crate::db::Db;
use crate::domain::{Authenticity, ImportMode};
use crate::errors::{BridgeError, Result};
use crate::jobs::planner::{find_row, plan_write, PlannedReceipt, WriteAction};
use crate::jobs::pricing;
use crate::jobs::proof::{ProvenWrite, Target};

/// What one import write left behind, for the item's report columns.
#[derive(Debug, Clone, PartialEq)]
pub struct Written {
    pub stock_id: String,
    pub qty_before: Option<i64>,
    pub qty_after: Option<i64>,
    pub price_before: Option<i64>,
    /// The row's cost before this write (plan 130 R-i); `None` for an attach.
    pub cost_before: Option<i64>,
    /// The price Landau answered on the write (plan 107); the REPRICE phase confirms it.
    pub price_after: Option<i64>,
    pub verb: &'static str,
    /// Units of a negative transfer the shelf could not absorb (0 unless the floor bit) — Landau's
    /// own `shortfall` from each receipt (plan 140 Q-4), never the bridge's arithmetic.
    pub shortfall: i64,
    /// The cost written, after the unavailable-only-raises hold (§14 d); `held` when it bit.
    pub cost: i64,
    pub held: bool,
    /// A soft-deleted row was put back to take this write.
    pub restored: bool,
    /// The row had changed since the job read the shelf: the write was planned from the fresh
    /// read (R-p), never from the earlier figures.
    pub replanned: bool,
    /// Every receipt this write sent, with its reply — the audit's key record (plan 140 task 3).
    pub receipts: Vec<ReceiptRecorded>,
}

/// One receipt's outcome, stored on the job item and in the write event.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptRecorded {
    pub key: String,
    pub applied: i64,
    pub shortfall: i64,
    /// What the `POST` answer said. A key-read settlement answered no replay, so it is `false` here;
    /// [`Self::by`] says the transfer was already on record.
    pub replayed: bool,
    /// How the outcome was settled: `"reply"` or `"key read"` (plan 140 R-7). The audit keeps both
    /// facts apart, so a key-read settlement is never read as a server-answered replay.
    pub by: &'static str,
}

/// The row a quantity write ends up on, and how it got there (plan 140).
struct EnsuredRow {
    row: ShelfRow,
    restored: bool,
    replanned: bool,
}

/// What a refresh write did.
#[derive(Debug, Clone, PartialEq)]
pub enum Refreshed {
    /// The row already holds this cost: nothing sent.
    Unchanged { cost: i64, held: bool },
    Patched {
        cost: i64,
        held: bool,
        /// The cost the fresh read found, which this write replaced (plan 130 R-i's report).
        before: Option<i64>,
        price_after: Option<i64>,
        /// The row had changed since the job read the shelf (R-p).
        replanned: bool,
    },
}

/// What an import write needs beyond its proof.
#[derive(Debug, Clone, Copy)]
pub struct ImportWrite<'a> {
    pub store: &'a str,
    pub mode: ImportMode,
    pub available: bool,
    pub min_margin_percent: f64,
    /// The product's registry name — the fresh read's term.
    pub term: &'a str,
    /// The invoice lines this write transfers (quantity mode), marked with its landing.
    pub lines: &'a [(i64, String)],
    /// The receipts this write sends in quantity mode, one per supplier invoice line (plan 140
    /// Q-1): each carries its own stable key and signed units.
    pub receipts: &'a [PlannedReceipt],
}

/// A lost attach reply is looked for this many times, this far apart: the shelf is read from a
/// mirror about a second behind the write.
const LOST_REPLY_READS: usize = 3;
const LOST_REPLY_GAP: Duration = Duration::from_secs(1);

pub struct ShelfWriter<'a> {
    client: &'a LandauClient,
    db: &'a Db,
    supplier: &'a str,
    lost_reply_gap: Duration,
    receipt_retry: ReceiptRetry,
}

/// A 404 from Landau.
fn not_found(e: &BridgeError) -> bool {
    matches!(e, BridgeError::LandauRejected { status: 404, .. })
}

/// Landau's own words when an attach names a product its registry does not hold
/// (lnd-backend `StocksService.assertApprovedProduct`: "there is no such part in Landau’s
/// registry"). Only that 404 is the product gone: the same route answers 404 "store not found",
/// and a gateway or proxy answers 404 for a route it lacks — neither says anything of the link.
pub const NO_SUCH_PART: &str = "no such part in Landau";

fn product_gone(e: &BridgeError) -> bool {
    matches!(e, BridgeError::LandauRejected { status: 404, body } if body.contains(NO_SUCH_PART))
}

/// A row-level 404 (a patch or a restore): the row is gone, whatever the link says.
fn row_gone(e: BridgeError) -> BridgeError {
    if not_found(&e) {
        BridgeError::RowChanged("Landau no longer has this row (404)".into())
    } else {
        e
    }
}

/// Does `row` hold what a write set? Its cost always; its inventory when the write set one.
pub fn holds(row: &ShelfRow, target_inventory: Option<i64>, target_cost: i64) -> bool {
    row.cost == Some(target_cost) && target_inventory.is_none_or(|t| row.inventory == t)
}

/// Has a row changed between two reads of it (R-p)?
fn differs(before: &ShelfRow, now: &ShelfRow) -> bool {
    before.inventory != now.inventory
        || before.cost != now.cost
        || before.updated_at != now.updated_at
}

/// The import row's identity: `(product, NEW, authenticity)`, the whole unique tuple.
fn is_tuple(row: &ShelfRow, product: &str, authenticity: &str) -> bool {
    row.product == product
        && row.condition.as_deref() == Some("NEW")
        && row.authenticity.as_deref() == Some(authenticity)
}

/// The row a write is about to touch, as the hold check sees it.
struct RowKey<'a> {
    store: &'a str,
    product: &'a str,
    authenticity: &'a str,
    condition: Option<&'a str>,
    stock_id: Option<&'a str>,
}

/// Is the intent's row the one a write is about to touch?
fn same_row(i: &IntentRow, key: &RowKey<'_>) -> bool {
    let by_id = key.stock_id.is_some() && i.snapshot.stock_id.as_deref() == key.stock_id;
    // an import intent names its row by the whole tuple, always NEW; a refresh intent by its id
    let by_tuple = i.kind == "IMPORT"
        && key.condition == Some("NEW")
        && i.product == key.product
        && i.authenticity == key.authenticity;
    i.store == key.store && (by_id || by_tuple)
}

/// An unsettled intent on the row (or on these invoice lines) that a new write must not cross:
/// one superseded by an external change and not yet settled by the seller, or one still open from
/// an earlier job (reconciliation runs first, so this is the guard behind it).
fn blocks(i: &IntentRow, job: i64, key: &RowKey<'_>, lines: &[(i64, String)]) -> bool {
    let superseded = i.status == status::SUPERSEDED && i.resolved_at.is_none();
    let open_before = i.status == status::OPEN && i.job_id != job;
    if !(superseded || open_before) {
        return false;
    }
    let same_row = same_row(i, key);
    // An open intent's lines are held in its own store only: one left on a store the key no
    // longer reaches holds nothing here. A superseded one's lines wherever they would go, until
    // the seller settles it — they may already be on that other shelf.
    let same_lines =
        (superseded || i.store == key.store) && lines.iter().any(|l| i.lines.contains(l));
    same_row || same_lines
}

impl<'a> ShelfWriter<'a> {
    pub fn new(client: &'a LandauClient, db: &'a Db, supplier: &'a str) -> Self {
        ShelfWriter {
            client,
            db,
            supplier,
            lost_reply_gap: LOST_REPLY_GAP,
            receipt_retry: ReceiptRetry::default(),
        }
    }

    /// Shorter waits for a lost reply (the tests' stub has no mirror lag).
    #[cfg(test)]
    pub fn with_lost_reply_gap(mut self, gap: Duration) -> Self {
        self.lost_reply_gap = gap;
        self
    }

    /// The receipt resend/key-read budget (tests shrink it).
    #[cfg(test)]
    pub fn with_receipt_retry(mut self, retry: ReceiptRetry) -> Self {
        self.receipt_retry = retry;
        self
    }

    /// Every link the write rests on is still the one this job proved, at its version (R-b, R-l).
    fn still_proven(&self, w: &ProvenWrite) -> Result<()> {
        for (key, version) in w.links() {
            let ok = self
                .db
                .link_by_key(self.supplier, key)?
                .is_some_and(|l| l.writable_for(w.job(), *version, w.product()));
            if !ok {
                return Err(BridgeError::LinkChanged);
            }
        }
        Ok(())
    }

    /// Refuse a write onto a row, or of invoice lines, whose earlier write is not settled (R-o).
    fn unsettled(&self, job: i64, key: &RowKey<'_>, lines: &[(i64, String)]) -> Result<()> {
        let mut pending = self.db.open_intents()?;
        pending.extend(self.db.unresolved_superseded()?);
        match pending.iter().find(|i| blocks(i, job, key, lines)) {
            Some(i) if i.status == status::OPEN => Err(BridgeError::RowChanged(format!(
                "write #{} of job #{} on this row has an unknown outcome — the next job reads \
                 the row and settles it before anything more is written here",
                i.id, i.job_id
            ))),
            Some(i) => Err(BridgeError::RowChanged(format!(
                "write #{} of job #{} on this row was overtaken by a change outside the bridge — \
                 the seller settles it before anything more is written here",
                i.id, i.job_id
            ))),
            None => Ok(()),
        }
    }

    /// PI-23: a quantity write onto a row, or of invoice lines, whose earlier write reconciliation
    /// judged never landed. That judgement rests on reads a mirror lagging past the settle can
    /// still fool, and this write's fresh read is a later look at the row:
    /// - still the snapshot — it truly never landed, and this write goes on;
    /// - the earlier target — it landed late: settled `LANDED` after all (its lines marked) and
    ///   this write held, since its quantity counts those units again;
    /// - anything else, or the lines bound for another row — superseded, held for the seller.
    ///
    /// The ones still at their snapshot are returned, not yet settled: they are settled
    /// `NOT_LANDED` once this write lands, and an attach that answers 409 checks the row it then
    /// finds against them ([`Self::recheck_found`]) — Landau's 409 is a later look than any read.
    ///
    /// `adds_units` is false for a cost-only write (ZERO import, REFRESH): it settles what it meets
    /// the same way, so its own move of the row never reads later as a change from outside, but a
    /// landing found late does not hold it — an absolute cost counts nothing twice (PI-23's review).
    /// The fresh read sees live rows only: a never-landed restore whose row is still in the trash
    /// is not judged on that absence, and waits for the restore path's own check.
    fn recheck(
        &self,
        job: i64,
        key: &RowKey<'_>,
        fresh: Option<&ShelfRow>,
        lines: &[(i64, String)],
        adds_units: bool,
    ) -> Result<Vec<IntentRow>> {
        use crate::jobs::reconcile::{judge, Verdict};
        let mut pending = Vec::new();
        for i in self.db.rechecks()? {
            let on_row = same_row(&i, key);
            if !on_row && !lines.iter().any(|l| i.lines.contains(l)) {
                continue;
            }
            if on_row && fresh.is_none() && i.snapshot.place == place::TRASH {
                pending.push(i);
                continue;
            }
            let now = match fresh {
                Some(r) if on_row => RowState::of(r, place::LIVE),
                _ => RowState::absent(),
            };
            let verdict = if on_row {
                judge(&i, &now)
            } else {
                Verdict::Superseded
            };
            self.settle_rechecked(job, &i, &now, verdict, on_row, adds_units)?;
            if verdict == Verdict::NotLanded {
                pending.push(i);
            }
        }
        Ok(pending)
    }

    /// An attach answered 409 at its first attempt, and `found` is the row Landau holds: checked
    /// against the never-landed writes [`Self::recheck`] let through on this row.
    fn recheck_found(&self, job: i64, pending: &[IntentRow], found: &RowState) -> Result<()> {
        use crate::jobs::reconcile::judge;
        for i in pending {
            self.settle_rechecked(job, i, found, judge(i, found), true, true)?;
        }
        Ok(())
    }

    /// One recheck's verdict: a landing or a move holds this write; "still the snapshot" waits.
    fn settle_rechecked(
        &self,
        job: i64,
        i: &IntentRow,
        now: &RowState,
        verdict: crate::jobs::reconcile::Verdict,
        on_row: bool,
        adds_units: bool,
    ) -> Result<()> {
        use crate::jobs::reconcile::Verdict;
        let how = json!({"by_job": job, "row": now, "on_row": on_row});
        {
            match verdict {
                Verdict::NotLanded => {}
                Verdict::Landed => {
                    if self.db.settle_recheck(i.id, status::LANDED, &how)? && adds_units {
                        return Err(BridgeError::RowChanged(format!(
                            "write #{} of job #{} landed after all — the shelf showed it only \
                             after this job's reconciliation — so its units are on the row and \
                             this write, which counts them again, is held; the next job transfers \
                             what remains",
                            i.id, i.job_id
                        )));
                    }
                }
                Verdict::Superseded => {
                    if self.db.settle_recheck(i.id, status::SUPERSEDED, &how)? {
                        return Err(BridgeError::RowChanged(format!(
                            "write #{} of job #{} was read as never landed, but its row has moved \
                             since (or its lines now go to another row) — the seller settles it \
                             before anything more is written here",
                            i.id, i.job_id
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// This write landed, planned from a row that still held each `pending` write's snapshot:
    /// those truly never landed, and are read again by no later write.
    fn rechecked_never_landed(&self, job: i64, pending: &[IntentRow]) {
        for i in pending {
            let how = json!({"by_job": job, "written": true});
            if let Err(e) = self.db.settle_recheck(i.id, status::NOT_LANDED, &how) {
                tracing::warn!(intent = i.id, error = %e, "recheck not settled; read again next write");
            }
        }
    }

    /// An attach's 404 naming the product gone from Landau's registry: the links turn `STALE`
    /// (R-h). Any other failure stays a transfer failure.
    fn stale_links(&self, w: &ProvenWrite, product: &str, e: BridgeError) -> BridgeError {
        if !product_gone(&e) {
            return e;
        }
        for (key, _) in w.links() {
            if let Err(err) = self.db.set_link_state(
                self.supplier,
                key,
                state::STALE,
                Some(
                    json!({"why": "Landau answered 404 to the attach", "product": product})
                        .to_string(),
                ),
                Some(w.job()),
                actor::WRITE,
            ) {
                tracing::warn!(key, error = %err, "link not marked stale");
            }
        }
        BridgeError::StaleLink {
            product: product.to_string(),
        }
    }

    /// The write landed: its intent closes, and its invoice lines are marked in the same
    /// transaction. A failure here fails the item — never reported written with its lines
    /// unmarked — and leaves the intent open, which the next job settles.
    fn landed(&self, intent: i64, how: Value) -> Result<()> {
        self.db.close_intent(intent, status::LANDED, &how)?;
        Ok(())
    }

    /// The outcome is unknown: the intent stays open, stamped with when the write was last tried,
    /// so reconciliation waits out the mirror's lag before it believes "never landed".
    fn unknown(&self, intent: i64, e: &BridgeError) {
        tracing::warn!(intent, error = %e, "write outcome unknown; reconciled next job");
        if let Err(err) = self.db.intent_attempted(intent) {
            tracing::warn!(intent, error = %err, "write attempt not stamped");
        }
    }

    /// The write failed. Refused outright, nothing landed: the intent closes `NOT_LANDED`. After
    /// an attempt Landau may have applied unseen, the outcome is unknown: the intent stays open.
    fn unlanded(&self, intent: i64, uncertain: bool, e: &BridgeError) {
        if uncertain {
            self.unknown(intent, e);
            return;
        }
        let outcome = json!({"refused": e.kind(), "detail": e.to_string()});
        if let Err(err) = self.db.close_intent(intent, status::NOT_LANDED, &outcome) {
            tracing::warn!(intent, error = %err, "refused write left open");
        }
    }

    /// The links once more, right before a send (PI-25): a seller's edit in Matches can land while
    /// the writer reads the row, and a re-pointed link must not write the old link's cost. Refused,
    /// nothing of this write was sent: its intent closes `NOT_LANDED`.
    fn about_to_send(&self, w: &ProvenWrite, intent: i64) -> Result<()> {
        if let Err(e) = self.still_proven(w) {
            self.unlanded(intent, false, &e);
            return Err(e);
        }
        Ok(())
    }

    /// One cost-only patch of an intent's target onto `stock_id` — **never an inventory** (plan 140
    /// Q-3: a quantity travels as a receipt, relative to what the row holds).
    async fn send_patch(
        &self,
        w: &ProvenWrite,
        intent: i64,
        stock_id: &str,
        cost: i64,
    ) -> Result<ShelfRow> {
        self.about_to_send(w, intent)?;
        let sent = self
            .client
            .patch(stock_id, &PatchBody { cost: Some(cost) })
            .await;
        match sent.result {
            Ok(reply) => {
                self.landed(intent, json!({"by": "reply", "stock_id": stock_id}))?;
                Ok(reply)
            }
            Err(e) => {
                self.unlanded(intent, sent.uncertain, &e);
                Err(row_gone(e))
            }
        }
    }

    /// IMPORT: the proven cost — and in quantity mode the signed units, as one receipt per supplier
    /// invoice line (plan 140, [decision 196]) — onto the row for `(product, authenticity)` in the
    /// store, attaching it empty first when the shelf lacks one. `shelf` is the job's local mirror
    /// and is kept current with what was read and written.
    pub async fn import(
        &self,
        w: &ProvenWrite,
        req: &ImportWrite<'_>,
        shelf: &mut Vec<ShelfRow>,
    ) -> Result<Written> {
        let Target::Row {
            product,
            authenticity,
            qty: _,
        } = w.target()
        else {
            return Err(BridgeError::Other(
                "a refresh write is not an import".into(),
            ));
        };
        let auth = authenticity.as_str();
        let lines: &[(i64, String)] = if req.mode == ImportMode::Quantity {
            req.lines
        } else {
            &[]
        };
        self.still_proven(w)?;
        let planned = find_row(shelf, product, auth).cloned();
        self.unsettled(
            w.job(),
            &RowKey {
                store: req.store,
                product,
                authenticity: auth,
                condition: Some("NEW"),
                stock_id: planned.as_ref().map(|r| r.id.as_str()),
            },
            lines,
        )?;
        // R-p: the row as it is now, not as the job read it at the start of WRITE
        let fresh = self
            .client
            .shelf_find(
                req.store,
                &Narrow {
                    term: req.term,
                    condition: Some("NEW"),
                    authenticity: Some(auth),
                },
                &|r| is_tuple(r, product, auth),
            )
            .await?;
        let (existing, replanned) = match (&planned, fresh) {
            (Some(p), None) => {
                return Err(BridgeError::RowChanged(format!(
                    "row {} left the shelf during the run",
                    p.id
                )))
            }
            (Some(p), Some(f)) if f.id != p.id => {
                return Err(BridgeError::RowChanged(format!(
                    "row {} was replaced by {} during the run",
                    p.id, f.id
                )))
            }
            (Some(p), Some(f)) => {
                let changed = differs(p, &f);
                merge_row(shelf, f.clone());
                (Some(f), changed)
            }
            (None, Some(f)) => {
                merge_row(shelf, f.clone());
                (Some(f), true)
            }
            (None, None) => (None, false),
        };
        // PI-23: an earlier quantity write onto this row or these lines, read as never landed, is
        // read again now — before this write counts its units a second time
        let pending = self.recheck(
            w.job(),
            &RowKey {
                store: req.store,
                product,
                authenticity: auth,
                condition: Some("NEW"),
                stock_id: existing.as_ref().map(|r| r.id.as_str()),
            },
            existing.as_ref(),
            lines,
            req.mode == ImportMode::Quantity,
        )?;
        // A line already transferred is never sent again: the job aggregated it before a recheck
        // above, or one of this job's earlier writes, found it landed after all (PI-23's review).
        if let Some((invoice, code)) = self.db.first_imported(lines)? {
            return Err(BridgeError::RowChanged(format!(
                "invoice line {invoice}/{code} of this write is already on the shelf — an earlier \
                 write, read as never landed, landed after all — so this write is held; the next \
                 job transfers what remains"
            )));
        }
        // §14 d: an unavailable quote never lowers a row's cost.
        let (cost, held) = pricing::effective_cost(
            w.cost(),
            req.available,
            existing.as_ref().and_then(|r| r.cost),
        );
        if req.mode == ImportMode::Quantity {
            // No count is computed here any more: the row is attached empty when missing, then
            // each invoice line moves it by its signed units (plan 140).
            let ensured = match plan_write(existing.as_ref(), req.mode) {
                WriteAction::Attach { inventory } => {
                    self.ensure_row(w, req, *authenticity, inventory, cost, shelf, &pending)
                        .await?
                }
                WriteAction::Receipts { .. } => EnsuredRow {
                    row: existing
                        .clone()
                        .ok_or_else(|| BridgeError::Other("a receipts plan has a row".into()))?,
                    restored: false,
                    replanned: false,
                },
                _ => {
                    return Err(BridgeError::Other(
                        "a quantity import planned an absolute write".into(),
                    ))
                }
            };
            return self
                .receipts_write(w, req, ensured, cost, held, shelf, replanned, &pending)
                .await;
        }
        let mut written = match plan_write(existing.as_ref(), req.mode) {
            WriteAction::Attach { inventory } => {
                self.attach_zero(
                    w,
                    req,
                    *authenticity,
                    inventory,
                    cost,
                    held,
                    shelf,
                    &pending,
                )
                .await?
            }
            WriteAction::Patch {
                stock_id,
                qty_before,
            } => {
                let row = existing.as_ref().ok_or_else(|| {
                    BridgeError::Other("a patch is planned only onto a row".into())
                })?;
                let snapshot = RowState::of(row, place::LIVE);
                let intent = self.db.open_intent(&NewIntent {
                    job_id: w.job(),
                    kind: "IMPORT",
                    store: req.store,
                    product,
                    authenticity: auth,
                    verb: "PATCH",
                    snapshot: &snapshot,
                    target_inventory: None,
                    target_cost: cost,
                    items: w.items(),
                    lines,
                    receipt_key: None,
                })?;
                let reply = self.send_patch(w, intent, &stock_id, cost).await?;
                Written {
                    stock_id: stock_id.clone(),
                    qty_before: Some(qty_before),
                    qty_after: Some(qty_before),
                    price_before: row.price,
                    cost_before: row.cost,
                    price_after: reply.price,
                    verb: "PATCH",
                    shortfall: 0,
                    cost,
                    held,
                    restored: false,
                    replanned: false,
                    receipts: Vec::new(),
                }
            }
            _ => {
                return Err(BridgeError::Other(
                    "a zero import planned a quantity write".into(),
                ))
            }
        };
        written.replanned |= replanned;
        self.rechecked_never_landed(w.job(), &pending);
        // keep the local mirror current with what was written
        if let Some(pos) = shelf.iter().position(|r| r.id == written.stock_id) {
            if let Some(q) = written.qty_after {
                shelf[pos].inventory = q;
            }
            shelf[pos].cost = Some(written.cost);
        }
        Ok(written)
    }

    /// A quantity import onto a row that does not exist yet: the attach states an empty opening
    /// count and the proven cost, and the receipts carry the units (plan 140 R-6). A 409 means the
    /// row pre-existed (or sits in the trash): the attach closes `NOT_LANDED` — it moved nothing —
    /// and the write continues on that row.
    #[allow(clippy::too_many_arguments)]
    async fn ensure_row(
        &self,
        w: &ProvenWrite,
        req: &ImportWrite<'_>,
        authenticity: Authenticity,
        inventory: i64,
        cost: i64,
        shelf: &mut Vec<ShelfRow>,
        pending: &[IntentRow],
    ) -> Result<EnsuredRow> {
        let Target::Row { product, .. } = w.target() else {
            return Err(BridgeError::Other(
                "a refresh write is not an import".into(),
            ));
        };
        let body = AttachBody {
            product: product.clone(),
            store: req.store.to_string(),
            inventory,
            cost,
            price: pricing::floor_price(cost, req.min_margin_percent),
            authenticity,
        };
        let snapshot = RowState::absent();
        let intent = self.db.open_intent(&NewIntent {
            job_id: w.job(),
            kind: "IMPORT",
            store: req.store,
            product,
            authenticity: authenticity.as_str(),
            verb: "ATTACH",
            snapshot: &snapshot,
            target_inventory: Some(inventory),
            target_cost: cost,
            items: w.items(),
            // the attach moves no units: each receipt marks its own line (plan 140)
            lines: &[],
            receipt_key: None,
        })?;
        self.about_to_send(w, intent)?;
        let sent = self.client.attach(&body).await;
        match sent.result {
            Ok(row) => {
                if let Err(e) = self.db.set_intent_stock(intent, &row.id) {
                    tracing::warn!(intent, error = %e, "attach's row id not recorded");
                }
                self.landed(intent, json!({"by": "reply", "stock_id": row.id}))?;
                shelf.push(row.clone());
                Ok(EnsuredRow {
                    row,
                    restored: false,
                    replanned: false,
                })
            }
            // PI-8: an earlier attempt may have created the row and lost its reply. The row at
            // the target is this attach; nothing more is sent, so nothing is added twice.
            Err(BridgeError::DuplicateRow) if sent.uncertain => {
                if let Err(e) = self.db.intent_attempted(intent) {
                    tracing::warn!(intent, error = %e, "write attempt not stamped");
                }
                for n in 0..LOST_REPLY_READS {
                    if n > 0 {
                        tokio::time::sleep(self.lost_reply_gap).await;
                    }
                    let live = self.client.shelf(req.store).await?;
                    let Some(row) = find_row(&live, product, authenticity.as_str()).cloned() else {
                        continue;
                    };
                    if holds(&row, Some(inventory), cost) {
                        if let Err(e) = self.db.set_intent_stock(intent, &row.id) {
                            tracing::warn!(intent, error = %e, "attach's row id not recorded");
                        }
                        self.landed(
                            intent,
                            json!({"by": "lost reply: the row holds the target", "stock_id": row.id}),
                        )?;
                        merge_row(shelf, row.clone());
                        return Ok(EnsuredRow {
                            row,
                            restored: false,
                            replanned: false,
                        });
                    }
                    let now = RowState::of(&row, place::LIVE);
                    self.db.set_intent_stock(intent, &row.id)?;
                    self.db.close_intent(
                        intent,
                        status::SUPERSEDED,
                        &json!({"why": "after a lost attach reply the row holds other values", "row": now}),
                    )?;
                    merge_row(shelf, row.clone());
                    return Err(BridgeError::RowChanged(format!(
                        "after a lost reply row {} holds inventory {} and cost {:?}, not the {} \
                         and {} this attach set",
                        row.id, row.inventory, row.cost, inventory, cost
                    )));
                }
                // A tuple in the trash is what answered 409: the index still holds a removed row,
                // so this attach cannot have landed. The restore path takes it from there.
                let trash = self.client.shelf_deleted(req.store).await?;
                if find_row(&trash, product, authenticity.as_str()).is_some() {
                    self.unlanded(intent, false, &BridgeError::DuplicateRow);
                    return self
                        .existing_row_quantity(w, req, authenticity, shelf, pending)
                        .await;
                }
                let e = BridgeError::WriteUnconfirmed(
                    "Landau answered 409 after a lost attach reply and the row is not on the \
                     shelf yet"
                        .into(),
                );
                self.unknown(intent, &e);
                Err(e)
            }
            // The first attempt answered 409: the row existed before this write. The attach moved
            // nothing; the quantity continues on that row.
            Err(BridgeError::DuplicateRow) => {
                self.unlanded(intent, false, &BridgeError::DuplicateRow);
                self.existing_row_quantity(w, req, authenticity, shelf, pending)
                    .await
            }
            Err(e) => {
                self.unlanded(intent, sent.uncertain, &e);
                Err(self.stale_links(w, product, e))
            }
        }
    }

    /// The row a 409 named: live, or in the trash. A live row takes the receipts; a trashed one is
    /// restored first, keeping the count it was removed with — a relative transfer never resets a
    /// count (plan 140 R-5).
    async fn existing_row_quantity(
        &self,
        w: &ProvenWrite,
        req: &ImportWrite<'_>,
        authenticity: Authenticity,
        shelf: &mut Vec<ShelfRow>,
        pending: &[IntentRow],
    ) -> Result<EnsuredRow> {
        let Target::Row { product, .. } = w.target() else {
            return Err(BridgeError::Other(
                "a refresh write is not an import".into(),
            ));
        };
        let auth = authenticity.as_str();
        let fresh = self.client.shelf(req.store).await?;
        if let Some(row) = find_row(&fresh, product, auth).cloned() {
            // Only the row found is merged into the local shelf — replacing the whole mirror
            // would drop the figures this run has already written to sibling rows the lagging
            // read does not show yet.
            merge_row(shelf, row.clone());
            // the row the reads missed may be an earlier attach read as never landed (PI-23)
            self.recheck_found(w.job(), pending, &RowState::of(&row, place::LIVE))?;
            return Ok(EnsuredRow {
                row,
                restored: false,
                replanned: true,
            });
        }
        let trash = self.client.shelf_deleted(req.store).await?;
        let Some(removed) = find_row(&trash, product, auth).cloned() else {
            return Err(BridgeError::DuplicateRow);
        };
        self.recheck_found(w.job(), pending, &RowState::of(&removed, place::TRASH))?;
        self.restore_row(w, req, removed, shelf).await
    }

    /// Put a trashed row back, with its own intent so a lost reply is settled by the row's place.
    async fn restore_row(
        &self,
        w: &ProvenWrite,
        req: &ImportWrite<'_>,
        removed: ShelfRow,
        shelf: &mut Vec<ShelfRow>,
    ) -> Result<EnsuredRow> {
        let Target::Row {
            product,
            authenticity,
            ..
        } = w.target()
        else {
            return Err(BridgeError::Other(
                "a refresh write is not an import".into(),
            ));
        };
        let snapshot = RowState::of(&removed, place::TRASH);
        let intent = self.db.open_intent(&NewIntent {
            job_id: w.job(),
            kind: "IMPORT",
            store: req.store,
            product,
            authenticity: authenticity.as_str(),
            verb: "RESTORE",
            snapshot: &snapshot,
            // a restore changes no value: the target is the count it was removed with (R-5)
            target_inventory: Some(removed.inventory),
            target_cost: removed.cost.unwrap_or(0),
            items: w.items(),
            lines: &[],
            receipt_key: None,
        })?;
        self.about_to_send(w, intent)?;
        let sent = self.client.restore(&removed.id).await;
        if let Err(e) = sent.result {
            self.unlanded(intent, sent.uncertain, &e);
            return Err(row_gone(e));
        }
        self.landed(
            intent,
            json!({"by": "reply", "stock_id": removed.id, "restored": true}),
        )?;
        merge_row(shelf, removed.clone());
        Ok(EnsuredRow {
            row: removed,
            restored: true,
            replanned: false,
        })
    }

    /// A quantity import's units: one receipt per supplier invoice line, each relative to the row
    /// as it stands. One intent per receipt, so an unknown outcome is settled by that receipt's key
    /// alone (plan 140 R-7, R-8).
    #[allow(clippy::too_many_arguments)]
    async fn receipts_write(
        &self,
        w: &ProvenWrite,
        req: &ImportWrite<'_>,
        ensured: EnsuredRow,
        cost: i64,
        held: bool,
        shelf: &mut Vec<ShelfRow>,
        replanned: bool,
        pending: &[IntentRow],
    ) -> Result<Written> {
        let Target::Row {
            product,
            authenticity,
            qty,
        } = w.target()
        else {
            return Err(BridgeError::Other(
                "a refresh write is not an import".into(),
            ));
        };
        // the link is checked before anything else about this write: a seller's edit during the
        // fresh read refuses it even when there is no receipt to send
        self.still_proven(w)?;
        if req.receipts.is_empty() {
            return Err(BridgeError::RowChanged(
                "the invoice lines of this row changed during the run; the next run reads them \
                 again before writing anything"
                    .into(),
            ));
        }
        let got: i64 = req.receipts.iter().map(|r| r.qty).sum();
        if got != *qty {
            tracing::warn!(
                planned = *qty,
                receipts = got,
                "a quantity write's receipts do not sum to the planned quantity"
            );
        }
        let mut row = ensured.row;
        let before = row.inventory;
        let price_before = row.price;
        let cost_before = row.cost;
        let mut shortfall = 0i64;
        let mut recorded = Vec::new();
        // A receipt held for the seller stops that receipt, not its pair: a split pair's other
        // lines are independent transfers and must still be sent (fresh review, MEDIUM). The
        // first hold is returned once the pair's receipts have all been attempted. The base-key
        // hold is the exception — the base record says the whole pair was applied in another
        // shape, so sending the rest of it would apply those units again.
        let mut pair_held: Option<BridgeError> = None;
        for (idx, r) in req.receipts.iter().enumerate() {
            let snapshot = RowState::of(&row, place::LIVE);
            // Plan 140's review (M-2, then the fresh review's HIGH): a `:<line>` key exists only
            // while one invoice carries the code on several lines. A supplier who reissues the
            // invoice in another shape derives a new key, and a second install would apply the
            // units again — so a suffixed key is sent only when its base key is **known** empty.
            // A base record holds the item for the seller; a base read that failed proves neither
            // (an error is not an absence) and nothing is sent at all.
            if r.line.is_some() {
                if let Some(base) = receipts::receipt_key(self.supplier, &r.number, &r.code, None) {
                    match receipts::get(self.client, &base, req.store).await {
                        Ok(Some(found)) => {
                            let e = BridgeError::RowChanged(format!(
                                "receipt {base} is already on record against row {}; this \
                                 invoice's line shape changed after it was applied, so this row \
                                 is held for the seller",
                                found.stock
                            ));
                            // The pair's line is recorded even when this is not the pair's last
                            // receipt: the seller's «روی قفسه هست» then marks the pair, so the
                            // hold is a decision, not a sentence repeated on every run.
                            let held = vec![(r.invoice_id, r.code.clone())];
                            let intent = self.db.open_intent(&NewIntent {
                                job_id: w.job(),
                                kind: "IMPORT",
                                store: req.store,
                                product,
                                authenticity: authenticity.as_str(),
                                verb: "RECEIPT",
                                snapshot: &snapshot,
                                target_inventory: Some(r.qty),
                                target_cost: cost,
                                items: w.items(),
                                lines: &held,
                                receipt_key: Some(&base),
                            })?;
                            self.about_to_send(w, intent)?;
                            for item in w.items() {
                                if let Err(err) = self.db.add_item_note(
                                    *item,
                                    &format!(
                                        "رسید این فاکتور با شکل دیگری از قبل روی ردیف {row} ثبت شده است؛ «روی قفسه هست» را بزنید تا دوباره فرستاده نشود.",
                                        row = found.stock
                                    ),
                                ) {
                                    tracing::warn!(item, error = %err, "shape-change note not added");
                                }
                            }
                            self.db.close_intent(
                                intent,
                                status::SUPERSEDED,
                                &json!({
                                    "by": "key read: base record", "key": base,
                                    "stock_id": found.stock, "receipt_stock": found.stock,
                                    "why": e.to_string(),
                                }),
                            )?;
                            return Err(e);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            // Nothing is sent on an unread base key: the suffixed receipt would be
                            // a new transfer, and the pair may already be on the shelf in another
                            // shape. A fatal kind (Landau unreachable) stops the run through the
                            // item's error; any other leaves the item held, retried next run.
                            for item in w.items() {
                                if let Err(err) = self.db.add_item_note(
                                    *item,
                                    &format!(
                                        "رسید پایهٔ این فاکتور خوانده نشد ({e})؛ برای اینکه دوباره اضافه نشود، این ردیف فرستاده نشد و اجرای بعدی دوباره بررسی می‌کند.",
                                    ),
                                ) {
                                    tracing::warn!(item, error = %err, "base-read note not added");
                                }
                            }
                            return Err(e);
                        }
                    }
                }
            }
            // The transfer guard (`invoice_imports`) is one `(invoice, code)` pair. When one
            // invoice carries that code on several lines, each line is its own receipt under a
            // `:<line>` key (Q-1); only the pair's **last** receipt may mark it, or an earlier
            // line's landing followed by a later line's failure would leave the pair marked and
            // its remaining units never aggregated again.
            let pair_continues = req
                .receipts
                .get(idx + 1)
                .is_some_and(|n| n.invoice_id == r.invoice_id && n.code == r.code);
            let lines: Vec<(i64, String)> = if pair_continues {
                Vec::new()
            } else {
                vec![(r.invoice_id, r.code.clone())]
            };
            let intent = self.db.open_intent(&NewIntent {
                job_id: w.job(),
                kind: "IMPORT",
                store: req.store,
                product,
                authenticity: authenticity.as_str(),
                verb: "RECEIPT",
                snapshot: &snapshot,
                // the sent quantity and cost, so the next job's key read can tell this transfer
                // from another record under the same key (reconcile's LANDED judgement)
                target_inventory: Some(r.qty),
                target_cost: cost,
                items: w.items(),
                lines: &lines,
                receipt_key: Some(&r.key),
            })?;
            self.about_to_send(w, intent)?;
            let body = ReceiptBody {
                key: r.key.clone(),
                quantity: r.qty,
                // a return states no cost (R-20): a row's cost is what its latest purchase cost
                cost: (r.qty > 0).then_some(cost),
                source: ReceiptSource {
                    supplier: self.supplier.to_string(),
                    invoice: r.number.clone(),
                    code: r.code.clone(),
                    line: r.line.clone(),
                },
            };
            match receipts::send(self.client, req.store, &row.id, &body, &self.receipt_retry).await
            {
                ReceiptSend::Applied(reply) => {
                    let applied = reply.receipt.applied;
                    let short = reply.receipt.shortfall;
                    self.landed(
                        intent,
                        json!({
                            "by": "reply", "key": r.key, "replayed": reply.replayed,
                            "applied": applied, "shortfall": short,
                            "stock_id": reply.receipt.stock,
                        }),
                    )?;
                    row.inventory = reply
                        .stock
                        .as_ref()
                        .map(|s| s.inventory)
                        .unwrap_or(reply.receipt.after);
                    if let Some(c) = reply
                        .stock
                        .as_ref()
                        .and_then(|s| s.cost)
                        .or(reply.receipt.cost)
                    {
                        row.cost = Some(c);
                    }
                    if let Some(p) = reply.stock.as_ref().and_then(|s| s.price) {
                        row.price = Some(p);
                    }
                    shortfall += short;
                    recorded.push(ReceiptRecorded {
                        key: r.key.clone(),
                        applied,
                        shortfall: short,
                        replayed: reply.replayed,
                        by: "reply",
                    });
                }
                ReceiptSend::Reconciled(found) => {
                    // The key is `(store, supplier, invoice, code)` — one transfer per store, not
                    // per row. A record found against another row is another install's (or a
                    // re-pointed link's) application: this row did not move, so the seller decides
                    // rather than a landed intent claiming units this row never took (R-8).
                    if found.stock != row.id {
                        let e = BridgeError::RowChanged(format!(
                            "the receipt {key} of this row is on record against row {other}; \
                             another install or a re-pointed link applied it there, so this row \
                             did not move — the seller settles it before this row is written",
                            key = r.key,
                            other = found.stock
                        ));
                        // The pair's line, so «روی قفسه هست» resolves this hold even when this
                        // receipt was not the pair's last (the earlier ones carry no line).
                        if lines.is_empty() {
                            if let Err(err) = self
                                .db
                                .set_intent_lines(intent, &[(r.invoice_id, r.code.clone())])
                            {
                                tracing::warn!(intent, error = %err, "held receipt's pair not recorded");
                            }
                        }
                        self.db.close_intent(
                            intent,
                            status::SUPERSEDED,
                            &json!({
                                "by": "key read: another row", "key": r.key,
                                "stock_id": found.stock, "expected_stock": row.id,
                                "receipt_stock": found.stock, "why": e.to_string(),
                            }),
                        )?;
                        for item in w.items() {
                            if let Err(err) = self
                                .db
                                .add_item_note(*item, &format!("رسید روی ردیف دیگری نشست: {e}"))
                            {
                                tracing::warn!(item, error = %err, "wrong-row receipt note not added");
                            }
                        }
                        // this receipt is held; the pair's other lines are independent transfers
                        // and are still sent, so its units are not stranded by one wrong row
                        if pair_continues {
                            pair_held = Some(e);
                            continue;
                        }
                        return Err(e);
                    }
                    // Plan 140's review (M-1, then the fresh review's MEDIUM): a key read whose
                    // record differs from what this run sent is a *different* transfer under the
                    // key — a correction, or a return reissued under one invoice number. Closing
                    // it LANDED would mark the pair and leave this run's units unretryable, so it
                    // is held for the seller instead. The same payload is this transfer: it lands.
                    let sent_cost = (r.qty > 0).then_some(cost);
                    if found.quantity != r.qty || found.cost != sent_cost {
                        let e = BridgeError::RowChanged(format!(
                            "the key {key} already carries another transfer (quantity {q}, cost \
                             {c}); this run's units did not move and are held for the seller",
                            key = r.key,
                            q = found.quantity,
                            c = found
                                .cost
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "—".into()),
                        ));
                        if lines.is_empty() {
                            if let Err(err) = self
                                .db
                                .set_intent_lines(intent, &[(r.invoice_id, r.code.clone())])
                            {
                                tracing::warn!(intent, error = %err, "held receipt's pair not recorded");
                            }
                        }
                        for item in w.items() {
                            let note = format!(
                                "رسید «{key}» از قبل با تعداد {q} و هزینهٔ {c} ثبت شده بود، نه آنچه این اجرا فرستاد؛ همان ثبت پیشین روی قفسه است و واحدهای این اجرا منتقل نشدند. «روی قفسه هست» را بزنید تا دوباره فرستاده نشود.",
                                key = r.key,
                                q = found.quantity,
                                c = found
                                    .cost
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "—".into()),
                            );
                            if let Err(err) = self.db.add_item_note(*item, &note) {
                                tracing::warn!(item, error = %err, "receipt-correction note not added");
                            }
                        }
                        // Closed with `?`: if this transaction fails the intent would stay OPEN
                        // under a key whose record is another transfer, and the next job's key
                        // read settles it — the payload check in reconcile (the sent quantity in
                        // `target_inventory`) keeps that settlement SUPERSEDED, never LANDED.
                        self.db.close_intent(
                            intent,
                            status::SUPERSEDED,
                            &json!({
                                "by": "key read: another transfer", "key": r.key,
                                "stock_id": found.stock, "receipt_stock": found.stock,
                                "applied": found.applied, "shortfall": found.shortfall,
                                "why": e.to_string(),
                            }),
                        )?;
                        if pair_continues {
                            pair_held = Some(e);
                            continue;
                        }
                        return Err(e);
                    }
                    self.landed(
                        intent,
                        json!({
                            "by": "key read", "key": r.key, "applied": found.applied,
                            "shortfall": found.shortfall, "stock_id": found.stock,
                        }),
                    )?;
                    row.inventory = found.after;
                    if let Some(c) = found.cost {
                        row.cost = Some(c);
                    }
                    shortfall += found.shortfall;
                    recorded.push(ReceiptRecorded {
                        key: r.key.clone(),
                        applied: found.applied,
                        shortfall: found.shortfall,
                        // no POST answer survived to say "replayed"; the key read found it applied
                        replayed: false,
                        by: "key read",
                    });
                }
                ReceiptSend::Refused(e) => {
                    // Nothing moved, settled: the lines of this receipt stay unmarked, and the
                    // next run sends them again under the same key. The refusal's code
                    // (`idempotency_conflict`, `cost_changed`, …) lives only in the error's body;
                    // leave it on the item, or the seller reads only «رد شد (کد 409)» and never
                    // learns which transfer collided (Q-1's loud correction).
                    for item in w.items() {
                        if let Err(err) = self.db.add_item_note(*item, &format!("رسید رد شد: {e}"))
                        {
                            tracing::warn!(item, error = %err, "receipt refusal note not added");
                        }
                    }
                    self.unlanded(intent, false, &e);
                    return Err(e);
                }
                ReceiptSend::Unknown(e) => {
                    // the intent stays OPEN; the next job reads this key back before anything
                    // else. A fatal kind (Landau unreachable, unauthorized) stops the whole run,
                    // as the old PATCH path did — otherwise every remaining item spends its retry
                    // budget against a gateway that is down (fresh review, LOW).
                    self.unknown(intent, &e);
                    if crate::jobs::fatal(&e) {
                        return Err(e);
                    }
                    return Err(BridgeError::WriteUnconfirmed(format!(
                        "the receipt {key} of this row may have applied and its reply never \
                         arrived; the next job reads the key back before anything else: {e}",
                        key = r.key
                    )));
                }
            }
            merge_row(shelf, row.clone());
        }
        // A held receipt of a split pair: the pair's other lines were still sent (above), and the
        // item is held for the seller with the first reason.
        if let Some(e) = pair_held {
            return Err(e);
        }
        self.rechecked_never_landed(w.job(), pending);
        Ok(Written {
            stock_id: row.id.clone(),
            qty_before: Some(before),
            qty_after: Some(row.inventory),
            price_before,
            cost_before,
            price_after: row.price,
            verb: "RECEIPT",
            shortfall,
            cost,
            held,
            restored: ensured.restored,
            replanned: replanned || ensured.replanned,
            receipts: recorded,
        })
    }

    /// A zero-mode IMPORT onto a missing row: the attach states the cost and an empty opening
    /// count; the cost-only patch that follows is skipped because the attach already set it.
    #[allow(clippy::too_many_arguments)]
    async fn attach_zero(
        &self,
        w: &ProvenWrite,
        req: &ImportWrite<'_>,
        authenticity: Authenticity,
        inventory: i64,
        cost: i64,
        held: bool,
        shelf: &mut Vec<ShelfRow>,
        pending: &[IntentRow],
    ) -> Result<Written> {
        let Target::Row { product, .. } = w.target() else {
            return Err(BridgeError::Other(
                "a refresh write is not an import".into(),
            ));
        };
        let body = AttachBody {
            product: product.clone(),
            store: req.store.to_string(),
            inventory,
            cost,
            price: pricing::floor_price(cost, req.min_margin_percent),
            authenticity,
        };
        let snapshot = RowState::absent();
        let intent = self.db.open_intent(&NewIntent {
            job_id: w.job(),
            kind: "IMPORT",
            store: req.store,
            product,
            authenticity: authenticity.as_str(),
            verb: "ATTACH",
            snapshot: &snapshot,
            target_inventory: Some(inventory),
            target_cost: cost,
            items: w.items(),
            lines: &[],
            receipt_key: None,
        })?;
        let attached = |row: &ShelfRow| Written {
            stock_id: row.id.clone(),
            qty_before: None,
            qty_after: Some(inventory),
            price_before: None,
            cost_before: None,
            price_after: row.price,
            verb: "ATTACH",
            shortfall: 0,
            cost,
            held,
            restored: false,
            replanned: false,
            receipts: Vec::new(),
        };
        self.about_to_send(w, intent)?;
        let sent = self.client.attach(&body).await;
        match sent.result {
            Ok(row) => {
                if let Err(e) = self.db.set_intent_stock(intent, &row.id) {
                    tracing::warn!(intent, error = %e, "attach's row id not recorded");
                }
                self.landed(intent, json!({"by": "reply", "stock_id": row.id}))?;
                shelf.push(row.clone());
                Ok(attached(&row))
            }
            Err(BridgeError::DuplicateRow) if sent.uncertain => {
                if let Err(e) = self.db.intent_attempted(intent) {
                    tracing::warn!(intent, error = %e, "write attempt not stamped");
                }
                for n in 0..LOST_REPLY_READS {
                    if n > 0 {
                        tokio::time::sleep(self.lost_reply_gap).await;
                    }
                    let live = self.client.shelf(req.store).await?;
                    let Some(row) = find_row(&live, product, authenticity.as_str()).cloned() else {
                        continue;
                    };
                    if holds(&row, Some(inventory), cost) {
                        if let Err(e) = self.db.set_intent_stock(intent, &row.id) {
                            tracing::warn!(intent, error = %e, "attach's row id not recorded");
                        }
                        self.landed(
                            intent,
                            json!({"by": "lost reply: the row holds the target", "stock_id": row.id}),
                        )?;
                        merge_row(shelf, row.clone());
                        return Ok(attached(&row));
                    }
                    let now = RowState::of(&row, place::LIVE);
                    self.db.set_intent_stock(intent, &row.id)?;
                    self.db.close_intent(
                        intent,
                        status::SUPERSEDED,
                        &json!({"why": "after a lost attach reply the row holds other values", "row": now}),
                    )?;
                    merge_row(shelf, row.clone());
                    return Err(BridgeError::RowChanged(format!(
                        "after a lost reply row {} holds inventory {} and cost {:?}, not the {} \
                         and {} this attach set",
                        row.id, row.inventory, row.cost, inventory, cost
                    )));
                }
                let trash = self.client.shelf_deleted(req.store).await?;
                if find_row(&trash, product, authenticity.as_str()).is_some() {
                    return self
                        .existing_row_zero(w, req, intent, authenticity, shelf, pending)
                        .await;
                }
                let e = BridgeError::WriteUnconfirmed(
                    "Landau answered 409 after a lost attach reply and the row is not on the \
                     shelf yet"
                        .into(),
                );
                self.unknown(intent, &e);
                Err(e)
            }
            Err(BridgeError::DuplicateRow) => {
                self.existing_row_zero(w, req, intent, authenticity, shelf, pending)
                    .await
            }
            Err(e) => {
                self.unlanded(intent, sent.uncertain, &e);
                Err(self.stale_links(w, product, e))
            }
        }
    }

    /// A zero-mode 409: the row exists. The live shelf is read again and the cost-only write
    /// re-planned from that row; a row only in the trash is restored first.
    async fn existing_row_zero(
        &self,
        w: &ProvenWrite,
        req: &ImportWrite<'_>,
        intent: i64,
        authenticity: Authenticity,
        shelf: &mut Vec<ShelfRow>,
        pending: &[IntentRow],
    ) -> Result<Written> {
        let Target::Row { product, .. } = w.target() else {
            return Err(BridgeError::Other(
                "a refresh write is not an import".into(),
            ));
        };
        let auth = authenticity.as_str();
        let refused = |e: BridgeError| {
            self.unlanded(intent, false, &e);
            e
        };
        let fresh = self.client.shelf(req.store).await.map_err(refused)?;
        if let Some(row) = find_row(&fresh, product, auth).cloned() {
            merge_row(shelf, row.clone());
            self.recheck_found(w.job(), pending, &RowState::of(&row, place::LIVE))
                .map_err(refused)?;
            let (cost, held) = pricing::effective_cost(w.cost(), req.available, row.cost);
            self.db
                .replan_intent(
                    intent,
                    "PATCH",
                    &RowState::of(&row, place::LIVE),
                    None,
                    cost,
                )
                .map_err(refused)?;
            let reply = self.send_patch(w, intent, &row.id, cost).await?;
            return Ok(Written {
                stock_id: row.id.clone(),
                qty_before: Some(row.inventory),
                qty_after: Some(row.inventory),
                price_before: row.price,
                cost_before: row.cost,
                price_after: reply.price,
                verb: "PATCH",
                shortfall: 0,
                cost,
                held,
                restored: false,
                replanned: true,
                receipts: Vec::new(),
            });
        }
        let trash = self
            .client
            .shelf_deleted(req.store)
            .await
            .map_err(refused)?;
        let Some(removed) = find_row(&trash, product, auth).cloned() else {
            self.unlanded(intent, false, &BridgeError::DuplicateRow);
            return Err(BridgeError::DuplicateRow);
        };
        self.recheck_found(w.job(), pending, &RowState::of(&removed, place::TRASH))
            .map_err(refused)?;
        let (cost, held) = pricing::effective_cost(w.cost(), req.available, None);
        self.db
            .replan_intent(
                intent,
                "RESTORE",
                &RowState::of(&removed, place::TRASH),
                Some(removed.inventory),
                cost,
            )
            .map_err(refused)?;
        // the restore and its patch are one write: the links are checked before the restore only,
        // since a row restored and left unpatched would read as changed outside the bridge
        self.about_to_send(w, intent)?;
        let sent = self.client.restore(&removed.id).await;
        if let Err(e) = sent.result {
            self.unlanded(intent, sent.uncertain, &e);
            return Err(row_gone(e));
        }
        // The row is back on the shelf: from here a failed patch leaves the intent open, since
        // the row now holds neither the snapshot (it was in the trash) nor the target.
        let sent = self
            .client
            .patch(&removed.id, &PatchBody { cost: Some(cost) })
            .await;
        let reply = match sent.result {
            Ok(reply) => reply,
            Err(e) => {
                self.unknown(intent, &e);
                return Err(row_gone(e));
            }
        };
        self.landed(
            intent,
            json!({"by": "reply", "stock_id": removed.id, "restored": true}),
        )?;
        let mut back = removed.clone();
        back.cost = Some(cost);
        merge_row(shelf, back);
        Ok(Written {
            stock_id: removed.id.clone(),
            qty_before: Some(removed.inventory),
            qty_after: Some(removed.inventory),
            price_before: removed.price,
            cost_before: removed.cost,
            price_after: reply.price,
            verb: "PATCH",
            shortfall: 0,
            cost,
            held,
            restored: true,
            replanned: false,
            receipts: Vec::new(),
        })
    }

    /// REFRESH: the proven cost onto the existing row, unless the row already holds it. `row` is
    /// the job's read of it; it is read again right before the write (R-p).
    pub async fn refresh(
        &self,
        w: &ProvenWrite,
        store: &str,
        available: bool,
        row: &ShelfRow,
    ) -> Result<Refreshed> {
        let Target::Stock { stock_id, product } = w.target() else {
            return Err(BridgeError::Other(
                "an import write is not a refresh".into(),
            ));
        };
        let (cost, held) = pricing::effective_cost(w.cost(), available, row.cost);
        if row.cost == Some(cost) {
            return Ok(Refreshed::Unchanged { cost, held });
        }
        self.still_proven(w)?;
        let auth = row.authenticity.as_deref().unwrap_or("");
        self.unsettled(
            w.job(),
            &RowKey {
                store,
                product,
                authenticity: auth,
                condition: row.condition.as_deref(),
                stock_id: Some(stock_id),
            },
            &[],
        )?;
        let term = row.product_name.as_deref().unwrap_or("");
        let Some(fresh) = self
            .client
            .shelf_find(
                store,
                &Narrow {
                    term,
                    condition: row.condition.as_deref(),
                    authenticity: row.authenticity.as_deref(),
                },
                &|r| r.id == *stock_id,
            )
            .await?
        else {
            return Err(BridgeError::RowChanged(format!(
                "row {stock_id} left the shelf during the run"
            )));
        };
        let replanned = differs(row, &fresh);
        let (cost, held) = pricing::effective_cost(w.cost(), available, fresh.cost);
        if fresh.cost == Some(cost) {
            return Ok(Refreshed::Unchanged { cost, held });
        }
        // a quantity write on this row read as never landed is settled from this read (PI-23)
        let pending = self.recheck(
            w.job(),
            &RowKey {
                store,
                product,
                authenticity: auth,
                condition: fresh.condition.as_deref(),
                stock_id: Some(stock_id),
            },
            Some(&fresh),
            &[],
            false,
        )?;
        let snapshot = RowState::of(&fresh, place::LIVE);
        let intent = self.db.open_intent(&NewIntent {
            job_id: w.job(),
            kind: "REFRESH",
            store,
            product,
            authenticity: auth,
            verb: "PATCH",
            snapshot: &snapshot,
            target_inventory: None,
            target_cost: cost,
            items: w.items(),
            lines: &[],
            receipt_key: None,
        })?;
        let reply = self.send_patch(w, intent, stock_id, cost).await?;
        self.rechecked_never_landed(w.job(), &pending);
        Ok(Refreshed::Patched {
            cost,
            held,
            before: fresh.cost,
            price_after: reply.price,
            replanned,
        })
    }
}

/// Put a freshly read row into the local shelf mirror: replace the entry with the same id, or
/// add it. Never replaces the whole mirror (see [`ShelfWriter::import`]'s 409 handling).
pub fn merge_row(shelf: &mut Vec<ShelfRow>, row: ShelfRow) {
    match shelf.iter().position(|r| r.id == row.id) {
        Some(pos) => shelf[pos] = row,
        None => shelf.push(row),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::intents::{resolution, IntentRow};
    use crate::db::matches::LinkProduct;
    use crate::domain::{InvoiceHeader, InvoiceKind};
    use crate::jobs::proof::{plan_import, prove_refresh, ImportCandidate, Planned};
    use crate::landau::stub::{self, page, row_json, Reply, Req};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const SUP: &str = "barezpakhsh";

    fn shelf_row(id: &str, product: &str, inventory: i64, cost: i64) -> ShelfRow {
        ShelfRow::from_item(&serde_json::from_str(&row_json(id, product, inventory, cost)).unwrap())
            .unwrap()
    }

    /// A job with one link proven for it, and the write the collision check makes from it.
    fn proven_qty(db: &Db, product: &str, qty: i64) -> (i64, ProvenWrite) {
        let job = db
            .create_job("IMPORT", Some("QUANTITY"), None, "store", false)
            .unwrap();
        db.set_match(SUP, "قطعه", "C1", Some((product, "x")), "USER", None)
            .unwrap();
        let p = LinkProduct {
            id: product,
            name: "x",
            brand: Some(""),
            alias: Some(""),
        };
        let v = db
            .validate_link(SUP, "قطعه", 1, p, state::VALID, None, job)
            .unwrap()
            .unwrap();
        let plan = plan_import(
            db,
            SUP,
            job,
            &[ImportCandidate {
                item_id: 1,
                product: product.into(),
                authenticity: Authenticity::Original,
                cost: 5_000,
                qty,
                link_key: "قطعه".into(),
                link_version: v,
            }],
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        let Planned::Write(w) = plan.into_iter().next().unwrap() else {
            panic!("expected a write");
        };
        (job, w)
    }

    fn proven(db: &Db, product: &str) -> (i64, ProvenWrite) {
        proven_qty(db, product, 0)
    }

    fn zero<'a>() -> ImportWrite<'a> {
        ImportWrite {
            store: "store",
            mode: ImportMode::Zero,
            available: true,
            min_margin_percent: 15.0,
            term: "x",
            lines: &[],
            receipts: &[],
        }
    }

    fn quantity<'a>(
        lines: &'a [(i64, String)],
        receipts: &'a [crate::jobs::planner::PlannedReceipt],
    ) -> ImportWrite<'a> {
        ImportWrite {
            mode: ImportMode::Quantity,
            lines,
            receipts,
            ..zero()
        }
    }

    /// The receipts a quantity write of `qty` over `lines` sends (plan 140): one per line, the
    /// units split so their sum is `qty`.
    fn planned(lines: &[(i64, String)], qty: i64) -> Vec<crate::jobs::planner::PlannedReceipt> {
        let n = lines.len().max(1) as i64;
        lines
            .iter()
            .enumerate()
            .map(
                |(i, (invoice_id, code))| crate::jobs::planner::PlannedReceipt {
                    key: format!("barezpakhsh:v{invoice_id}:{code}"),
                    invoice_id: *invoice_id,
                    number: format!("v{invoice_id}"),
                    code: code.clone(),
                    line: None,
                    qty: if n == 1 {
                        qty
                    } else if i as i64 == 0 {
                        qty - (n - 1)
                    } else {
                        1
                    },
                },
            )
            .collect()
    }

    /// A `POST /career/stocks/:id/receipts` reply: the row moves from `before` by `qty`.
    fn receipt_reply(stock: &str, product: &str, before: i64, qty: i64, cost: i64) -> String {
        let after = (before + qty).max(0);
        json!({
            "receipt": {"key": "k", "stock": stock, "quantity": qty,
                        "applied": after - before,
                        "shortfall": (-(before + qty)).max(0),
                        "cost": cost, "before": before, "after": after},
            "stock": {"id": stock, "product": product, "inventory": after, "cost": cost,
                      "price": cost + 100, "condition": "NEW", "authenticity": "ORIGINAL"},
            "replayed": false,
        })
        .to_string()
    }

    fn invoice(db: &Db, number: &str) -> i64 {
        db.upsert_invoice(
            SUP,
            &InvoiceHeader {
                number: number.into(),
                kind: InvoiceKind::Sale,
                date_jalali: "1404/08/18".into(),
                date_iso: "2025-11-09".into(),
                paid: true,
                url: format!("/f/{number}"),
            },
        )
        .unwrap()
    }

    fn only_intent(db: &Db) -> IntentRow {
        let id: i64 = db
            .with(|c| c.query_row("SELECT max(id) FROM write_intents", [], |r| r.get(0)))
            .unwrap();
        db.intent(id).unwrap().unwrap()
    }

    fn empty_shelf(r: &Req) -> bool {
        r.method == "GET" && r.path.starts_with("/career/stocks/shelf")
    }

    fn writer<'a>(client: &'a LandauClient, db: &'a Db) -> ShelfWriter<'a> {
        ShelfWriter::new(client, db, SUP).with_lost_reply_gap(Duration::from_millis(10))
    }

    /// R-h: Landau's 404 to an attach is the product gone — the link turns STALE, by WRITE.
    #[tokio::test]
    async fn a_404_at_attach_turns_the_link_stale() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "gone");
        // the literal Landau answers (lnd-backend `stocks.service.ts`, `assertApprovedProduct`)
        let (url, seen) = stub::serve(|r| {
            if empty_shelf(r) {
                return Reply::Status(200, page(&[]));
            }
            Reply::Status(
                404,
                r#"{"message":"there is no such part in Landau’s registry","statusCode":404}"#
                    .into(),
            )
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap_err();
        assert_eq!(
            e,
            BridgeError::StaleLink {
                product: "gone".into()
            }
        );
        assert!(e.is_identity());
        let link = db.match_for_name(SUP, "قطعه").unwrap().unwrap();
        assert_eq!(link.state, state::STALE);
        assert_eq!(
            db.match_events(SUP, "قطعه").unwrap().last().unwrap().actor,
            actor::WRITE
        );
        let lines = stub::lines(&seen);
        assert!(
            lines[0].starts_with("GET /career/stocks/shelf"),
            "the fresh read first"
        );
        assert_eq!(lines[1], "POST /career/stocks");
        assert_eq!(
            only_intent(&db).status,
            status::NOT_LANDED,
            "refused: closed"
        );
    }

    /// Slice 2's review: a 404 that does not name the product — "store not found", a route the
    /// gateway lacks — is a transfer failure; the link stays proven.
    #[tokio::test]
    async fn a_404_that_is_not_the_product_leaves_the_link_alone() {
        for body in [
            r#"{"message":"store not found","statusCode":404}"#,
            r#"{"message":"Cannot POST /career/stocks","error":"Not Found","statusCode":404}"#,
        ] {
            let db = Db::in_memory().unwrap();
            let (job, w) = proven(&db, "p1");
            let reply = body.to_string();
            let (url, _) = stub::serve(move |r| {
                if empty_shelf(r) {
                    Reply::Status(200, page(&[]))
                } else {
                    Reply::Status(404, reply.clone())
                }
            });
            let client = LandauClient::new(&url, "apt-test").unwrap();
            let e = writer(&client, &db)
                .import(&w, &zero(), &mut Vec::new())
                .await
                .unwrap_err();
            assert!(
                matches!(e, BridgeError::LandauRejected { status: 404, .. }),
                "{body}: {e:?}"
            );
            assert!(!e.is_identity());
            let link = db.match_for_name(SUP, "قطعه").unwrap().unwrap();
            assert!(link.writable_for(job, link.link_version, "p1"), "{body}");
        }
    }

    /// R-h: a 404 to a patch is the row gone; the link is left alone.
    #[tokio::test]
    async fn a_404_at_patch_is_a_changed_row_and_leaves_the_link() {
        let db = Db::in_memory().unwrap();
        let (job, w) = proven(&db, "p1");
        let (url, _) = stub::serve(|r| {
            if empty_shelf(r) {
                Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)]))
            } else {
                Reply::Status(404, r#"{"message":"stock not found"}"#.into())
            }
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 3, 900)];
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut shelf)
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        let link = db.match_for_name(SUP, "قطعه").unwrap().unwrap();
        assert!(link.writable_for(job, link.link_version, "p1"));
        assert_eq!(only_intent(&db).status, status::NOT_LANDED);
    }

    /// R-l, task 8: a link edited after the proof refuses the write before anything is sent.
    #[tokio::test]
    async fn a_link_changed_since_its_proof_is_not_written() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "p1");
        db.set_match(SUP, "قطعه", "C1", Some(("p2", "y")), "USER", None)
            .unwrap();
        let (url, seen) = stub::serve(|_| Reply::Status(200, row_json("s1", "p1", 0, 900)));
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap_err();
        assert_eq!(e, BridgeError::LinkChanged);
        assert!(seen.lock().unwrap().is_empty(), "nothing reached Landau");
    }

    /// PI-25 (DoD 24's review, finding 4): the seller re-points the link in Matches while the
    /// writer reads the row. The links are checked again right before the send — before any
    /// receipt intent is recorded; nothing is sent, the item is held `LinkChanged`.
    #[tokio::test]
    async fn a_link_edited_during_the_fresh_read_is_not_sent() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let seller = db.clone();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" => {
                seller
                    .set_match(SUP, "قطعه", "C1", Some(("p2", "y")), "USER", None)
                    .unwrap();
                Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)]))
            }
            _ => Reply::Status(200, row_json("s1", "p1", 5, 5_000)),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 3, 900)];
        let e = writer(&client, &db)
            .import(&w, &quantity(&[], &[]), &mut shelf)
            .await
            .unwrap_err();
        assert_eq!(e, BridgeError::LinkChanged);
        assert!(stub::writes(&seen).is_empty(), "{:?}", stub::lines(&seen));
        let intents: i64 = db
            .with(|c| c.query_row("SELECT count(*) FROM write_intents", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(
            intents, 0,
            "nothing was recorded, so nothing can be replayed"
        );
    }

    /// PI-25 on the 409 fallback: the attach answered 409, and the link is re-pointed while the
    /// writer reads the row the 409 names. No patch follows.
    #[tokio::test]
    async fn a_link_edited_before_the_409_fallback_is_not_patched() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "p1");
        let seller = db.clone();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.contains("term=") => Reply::Status(200, page(&[])),
            "GET" => {
                seller
                    .set_match(SUP, "قطعه", "C1", Some(("p2", "y")), "USER", None)
                    .unwrap();
                Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)]))
            }
            "POST" => Reply::Status(409, "{}".into()),
            _ => Reply::Status(200, row_json("s1", "p1", 3, 5_000)),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap_err();
        assert_eq!(e, BridgeError::LinkChanged);
        assert!(
            stub::writes(&seen).iter().all(|r| r.method == "POST"),
            "{:?}",
            stub::lines(&seen)
        );
        assert_eq!(only_intent(&db).status, status::NOT_LANDED);
    }

    /// PI-25 in REFRESH: the same edit during the refresh's fresh read; no patch.
    #[tokio::test]
    async fn a_link_edited_during_a_refresh_read_is_not_sent() {
        let db = Db::in_memory().unwrap();
        let (job, _) = proven(&db, "p1");
        let link = db.match_for_name(SUP, "قطعه").unwrap().unwrap();
        let Planned::Write(w) =
            prove_refresh(&db, SUP, job, 1, "s1", "p1", &[(link, Some(5_000))]).unwrap()
        else {
            panic!()
        };
        let seller = db.clone();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" => {
                seller
                    .set_match(SUP, "قطعه", "C1", Some(("p2", "y")), "USER", None)
                    .unwrap();
                Reply::Status(200, page(&[row_json("s1", "p1", 3, 4_000)]))
            }
            _ => Reply::Status(200, row_json("s1", "p1", 3, 5_000)),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .refresh(&w, "store", true, &shelf_row("s1", "p1", 3, 4_000))
            .await
            .unwrap_err();
        assert_eq!(e, BridgeError::LinkChanged);
        assert!(stub::writes(&seen).is_empty(), "{:?}", stub::lines(&seen));
        assert_eq!(only_intent(&db).status, status::NOT_LANDED);
    }

    /// The preserved 409 path: a row the reads did not show is re-read and patched from its own
    /// values — and the intent is re-planned onto it.
    #[tokio::test]
    async fn a_409_on_attach_patches_the_live_row() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "p1");
        let (url, seen) = stub::serve(|r| match r.method.as_str() {
            "POST" => Reply::Status(409, r#"{"message":"exists"}"#.into()),
            "GET" if r.path.contains("term=") => Reply::Status(200, page(&[])),
            "GET" => Reply::Status(200, page(&[row_json("s9", "p1", 4, 900)])),
            "PATCH" => Reply::Status(200, row_json("s9", "p1", 4, 5_000)),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = Vec::new();
        let done = writer(&client, &db)
            .import(&w, &zero(), &mut shelf)
            .await
            .unwrap();
        assert_eq!((done.stock_id.as_str(), done.verb), ("s9", "PATCH"));
        assert!(done.replanned);
        assert_eq!(shelf.len(), 1);
        let lines = stub::lines(&seen);
        assert!(lines[0].contains("term="), "{lines:?}");
        assert_eq!(lines[1], "POST /career/stocks");
        assert!(lines[2].starts_with("GET /career/stocks/shelf") && !lines[2].contains("term="));
        assert_eq!(lines[3], "PATCH /career/stocks/s9");
        let intent = only_intent(&db);
        assert_eq!(
            (intent.verb.as_str(), intent.status.as_str()),
            ("PATCH", status::LANDED)
        );
        assert_eq!(intent.snapshot.stock_id.as_deref(), Some("s9"));
    }

    /// A transient 5xx stays a transfer failure: retried, then reported, the link untouched — and
    /// the outcome unknown, so the intent stays open for the next job.
    #[tokio::test]
    async fn a_transient_5xx_stays_a_transfer_error_and_its_intent_open() {
        let db = Db::in_memory().unwrap();
        let (job, w) = proven(&db, "p1");
        let (url, seen) = stub::serve(|r| {
            if empty_shelf(r) {
                Reply::Status(200, page(&[]))
            } else {
                Reply::Status(503, r#"{"message":"busy"}"#.into())
            }
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(e, BridgeError::LandauRejected { status: 503, .. }),
            "{e:?}"
        );
        assert!(!e.is_identity());
        assert_eq!(stub::writes(&seen).len(), 3, "three attempts");
        let link = db.match_for_name(SUP, "قطعه").unwrap().unwrap();
        assert!(link.writable_for(job, link.link_version, "p1"));
        assert_eq!(only_intent(&db).status, status::OPEN);
    }

    /// PI-8 with plan 140's attach: the attach (empty, at 0) landed and lost its reply; the retry
    /// answered 409; the row at the target is this attach. Then the quantity arrives as one
    /// receipt — the unit count moves once, and only through the receipt.
    #[tokio::test]
    async fn a_lost_attach_reply_never_doubles_the_quantity() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 3);
        let inv = invoice(&db, "9001");
        let lines = vec![(inv, "C1".to_string())];
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.contains("term=") => Reply::Status(200, page(&[])),
            "GET" => Reply::Status(200, page(&[row_json("new", "p1", 0, 5_000)])),
            "POST" if r.path.ends_with("/receipts") => {
                Reply::Status(201, receipt_reply("new", "p1", 0, 3, 5_000))
            }
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Drop,
            "POST" => Reply::Status(409, r#"{"message":"exists"}"#.into()),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = Vec::new();
        let receipts = planned(&lines, 3);
        let done = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut shelf)
            .await
            .unwrap();
        assert_eq!((done.verb, done.stock_id.as_str()), ("RECEIPT", "new"));
        assert_eq!(done.qty_after, Some(3));
        assert_eq!(done.receipts.len(), 1);
        assert_eq!(done.receipts[0].applied, 3);
        let writes = stub::writes(&seen);
        assert!(
            writes
                .iter()
                .all(|r| r.method == "POST" && !r.path.contains("restore")),
            "no patch on top of the landed attach: {:?}",
            stub::lines(&seen)
        );
        assert!(
            writes.iter().any(|r| r.path.ends_with("/receipts")),
            "the units travel as a receipt: {:?}",
            stub::lines(&seen)
        );
        let intent = only_intent(&db);
        assert_eq!(
            (intent.verb.as_str(), intent.status.as_str()),
            ("RECEIPT", status::LANDED)
        );
        assert_eq!(intent.snapshot.stock_id.as_deref(), Some("new"));
        assert!(db.imported_lines().unwrap().contains(&(inv, "C1".into())));
    }

    /// The same lost reply, but the row holds other values: not ours to judge — held, the
    /// intent superseded, nothing written, the lines unmarked.
    #[tokio::test]
    async fn a_lost_attach_reply_onto_other_values_is_held() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 3);
        let inv = invoice(&db, "9002");
        let lines = vec![(inv, "C1".to_string())];
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.contains("term=") => Reply::Status(200, page(&[])),
            "GET" => Reply::Status(200, page(&[row_json("new", "p1", 7, 5_000)])),
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Drop,
            "POST" => Reply::Status(409, "{}".into()),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &quantity(&lines, &[]), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        assert!(stub::writes(&seen).iter().all(|r| r.method == "POST"));
        assert_eq!(only_intent(&db).status, status::SUPERSEDED);
        assert!(db.imported_lines().unwrap().is_empty());
    }

    /// The lost reply's row is not visible yet (the mirror lags): the intent stays open for the
    /// next job; the item fails as a transfer error, nothing is retried on a guess.
    #[tokio::test]
    async fn a_lost_attach_reply_not_yet_visible_stays_open() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 3);
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[])),
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Drop,
            "POST" => Reply::Status(409, "{}".into()),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &quantity(&[], &[]), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::WriteUnconfirmed(_)), "{e:?}");
        assert!(!e.is_identity());
        assert!(
            !crate::jobs::fatal(&e),
            "the job goes on with its other rows"
        );
        let reads = stub::lines(&seen);
        let live_reads = reads
            .iter()
            .filter(|l| l.starts_with("GET") && !l.contains("term=") && !l.contains("deleted=true"))
            .count();
        assert_eq!(live_reads, LOST_REPLY_READS);
        assert!(
            reads.iter().any(|l| l.contains("deleted=true")),
            "the trash is read before the outcome is called unknown"
        );
        assert_eq!(only_intent(&db).status, status::OPEN);
    }

    /// PI-23: after a lost attach reply, a shelf read that fails leaves the intent open — stamped
    /// with this attempt, so reconciliation's settle counts from it and not from the intent's
    /// opening, retries earlier.
    #[tokio::test]
    async fn a_failed_read_after_a_lost_reply_still_stamps_the_attempt() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 3);
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, _seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.contains("term=") => Reply::Status(200, page(&[])),
            "GET" => Reply::Status(403, r#"{"message":"forbidden"}"#.into()),
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Drop,
            "POST" => Reply::Status(409, "{}".into()),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        writer(&client, &db)
            .import(&w, &quantity(&[], &[]), &mut Vec::new())
            .await
            .unwrap_err();
        let intent = only_intent(&db);
        assert_eq!(intent.status, status::OPEN);
        assert!(intent.attempted_at.is_some(), "{intent:?}");
    }

    /// R-p: a POS sale between the job's read and the write. The receipt is relative to the fresh
    /// row — 3 + 2, never the 5 + 2 the earlier read would have set — and the report reads the
    /// row Landau answers.
    #[tokio::test]
    async fn a_row_changed_between_planning_and_writing_is_replanned() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let (url, seen) = stub::serve(|r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)])),
            "POST" if r.path.ends_with("/receipts") => {
                Reply::Status(201, receipt_reply("s1", "p1", 3, 2, 5_000))
            }
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 5, 900)];
        let inv = invoice(&db, "9302");
        let lines = vec![(inv, "C1".to_string())];
        let receipts = planned(&lines, 2);
        let done = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut shelf)
            .await
            .unwrap();
        assert!(done.replanned);
        assert_eq!((done.qty_before, done.qty_after), (Some(3), Some(5)));
        let receipt = stub::writes(&seen).pop().unwrap();
        assert!(receipt.path.ends_with("/receipts"), "{}", receipt.path);
        assert_eq!(receipt.json()["quantity"], 2, "{}", receipt.body);
        assert!(
            receipt.json().get("inventory").is_none(),
            "a receipt carries a relative quantity, never a count: {}",
            receipt.body
        );
        let intent = only_intent(&db);
        assert_eq!(
            intent.snapshot.inventory,
            Some(3),
            "the snapshot is the fresh row"
        );
        assert_eq!(
            intent.target_inventory,
            Some(2),
            "a RECEIPT intent stores the quantity it sent: the next job's key read compares it"
        );
        assert_eq!(shelf[0].inventory, 5);
    }

    /// R-p: the seller removed the row during the run. Restoring it would overwrite that: held.
    #[tokio::test]
    async fn a_row_removed_during_the_run_is_held_and_not_restored() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let (url, seen) = stub::serve(|_| Reply::Status(200, page(&[])));
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 5, 900)];
        let e = writer(&client, &db)
            .import(&w, &quantity(&[], &[]), &mut shelf)
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        assert!(stub::writes(&seen).is_empty());
        let count: i64 = db
            .with(|c| c.query_row("SELECT count(*) FROM write_intents", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(count, 0, "nothing was about to be written");
    }

    /// R-o: a row whose earlier write was superseded by an external change is not written —
    /// not even read — until the seller settles it; then it is.
    #[tokio::test]
    async fn a_superseded_row_waits_for_the_seller() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "p1");
        let snapshot = RowState::absent();
        let old = db
            .open_intent(&NewIntent {
                job_id: 99,
                kind: "IMPORT",
                store: "store",
                product: "p1",
                authenticity: "ORIGINAL",
                verb: "ATTACH",
                snapshot: &snapshot,
                target_inventory: Some(1),
                target_cost: 4_000,
                items: &[5],
                lines: &[],
                receipt_key: None,
            })
            .unwrap();
        db.close_intent(old, status::SUPERSEDED, &json!({}))
            .unwrap();
        let (url, seen) = stub::serve(|r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[])),
            _ => Reply::Status(201, row_json("s1", "p1", 0, 5_000)),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(e, BridgeError::RowChanged(ref m) if m.contains(&format!("#{old}"))),
            "{e:?}"
        );
        assert!(seen.lock().unwrap().is_empty());
        db.set_job_status(w.job(), "DONE", "REPORT").unwrap();
        assert!(db.resolve_intent(old, resolution::TRANSFER_AGAIN).unwrap());
        let done = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(done.verb, "ATTACH");
    }

    /// The same hold reaches an item through its invoice lines, whatever row it now maps to:
    /// those lines may already be on the shelf the superseded write targeted.
    #[tokio::test]
    async fn superseded_invoice_lines_are_held_on_any_row() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 1);
        let inv = invoice(&db, "9100");
        let lines = vec![(inv, "C1".to_string())];
        let snapshot = RowState::absent();
        let old = db
            .open_intent(&NewIntent {
                job_id: 98,
                kind: "IMPORT",
                store: "store",
                product: "another",
                authenticity: "ORIGINAL",
                verb: "ATTACH",
                snapshot: &snapshot,
                target_inventory: Some(1),
                target_cost: 4_000,
                items: &[5],
                lines: &lines,
                receipt_key: None,
            })
            .unwrap();
        db.close_intent(old, status::SUPERSEDED, &json!({}))
            .unwrap();
        let (url, seen) = stub::serve(|_| Reply::Status(200, page(&[])));
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &quantity(&lines, &[]), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        assert!(seen.lock().unwrap().is_empty());
    }

    /// An intent an earlier job left open holds its row too: the guard behind reconciliation.
    #[tokio::test]
    async fn an_open_intent_of_an_earlier_job_holds_its_row() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "p1");
        let snapshot = RowState::absent();
        db.open_intent(&NewIntent {
            job_id: w.job() - 1,
            kind: "IMPORT",
            store: "store",
            product: "p1",
            authenticity: "ORIGINAL",
            verb: "ATTACH",
            snapshot: &snapshot,
            target_inventory: Some(0),
            target_cost: 4_000,
            items: &[5],
            lines: &[],
            receipt_key: None,
        })
        .unwrap();
        let (url, seen) = stub::serve(|_| Reply::Status(200, page(&[])));
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        assert!(seen.lock().unwrap().is_empty());
    }

    /// REFRESH: an unchanged cost sends nothing; a changed one is read fresh and patched; a
    /// 404 is RowChanged; a row gone from the fresh read is held.
    #[tokio::test]
    async fn a_refresh_write_patches_only_a_changed_cost() {
        let db = Db::in_memory().unwrap();
        let (job, _) = proven(&db, "p1");
        let link = db.match_for_name(SUP, "قطعه").unwrap().unwrap();
        let Planned::Write(w) =
            prove_refresh(&db, SUP, job, 1, "s1", "p1", &[(link, Some(5_000))]).unwrap()
        else {
            panic!("expected a write");
        };
        let (url, seen) = stub::serve(|r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 4_000)])),
            _ => Reply::Status(200, row_json("s1", "p1", 3, 5_000)),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let writer = writer(&client, &db);
        assert_eq!(
            writer
                .refresh(&w, "store", true, &shelf_row("s1", "p1", 3, 5_000))
                .await
                .unwrap(),
            Refreshed::Unchanged {
                cost: 5_000,
                held: false
            }
        );
        assert!(seen.lock().unwrap().is_empty());
        assert!(matches!(
            writer
                .refresh(&w, "store", true, &shelf_row("s1", "p1", 3, 4_000))
                .await
                .unwrap(),
            Refreshed::Patched {
                cost: 5_000,
                before: Some(4_000),
                replanned: false,
                ..
            }
        ));
        let intent = only_intent(&db);
        assert_eq!(
            (intent.kind.as_str(), intent.status.as_str()),
            ("REFRESH", status::LANDED)
        );
        assert_eq!(intent.target_inventory, None, "a cost-only write");
        // unavailable never lowers (§14 d)
        assert_eq!(
            writer
                .refresh(&w, "store", false, &shelf_row("s1", "p1", 3, 6_000))
                .await
                .unwrap(),
            Refreshed::Unchanged {
                cost: 6_000,
                held: true
            }
        );
        let (url, _) = stub::serve(|r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 4_000)])),
            _ => Reply::Status(404, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let writer = ShelfWriter::new(&client, &db, SUP);
        assert!(matches!(
            writer
                .refresh(&w, "store", true, &shelf_row("s1", "p1", 3, 4_000))
                .await,
            Err(BridgeError::RowChanged(_))
        ));
        let (url, _) = stub::serve(|_| Reply::Status(200, page(&[])));
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let writer = ShelfWriter::new(&client, &db, SUP);
        assert!(matches!(
            writer
                .refresh(&w, "store", true, &shelf_row("s1", "p1", 3, 4_000))
                .await,
            Err(BridgeError::RowChanged(_))
        ));
    }

    /// R-p in REFRESH: the seller set the cost by hand meanwhile, to what the supplier says
    /// now — nothing is sent.
    #[tokio::test]
    async fn a_refresh_whose_row_already_moved_to_the_cost_sends_nothing() {
        let db = Db::in_memory().unwrap();
        let (job, _) = proven(&db, "p1");
        let link = db.match_for_name(SUP, "قطعه").unwrap().unwrap();
        let Planned::Write(w) =
            prove_refresh(&db, SUP, job, 1, "s1", "p1", &[(link, Some(5_000))]).unwrap()
        else {
            panic!("expected a write");
        };
        let (url, seen) =
            stub::serve(|_| Reply::Status(200, page(&[row_json("s1", "p1", 3, 5_000)])));
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let out = writer(&client, &db)
            .refresh(&w, "store", true, &shelf_row("s1", "p1", 3, 4_000))
            .await
            .unwrap();
        assert_eq!(
            out,
            Refreshed::Unchanged {
                cost: 5_000,
                held: false
            }
        );
        assert!(stub::writes(&seen).is_empty());
    }

    /// Slice 3's review (#4), under plan 140: the tuple is in the trash, the attach's first attempt
    /// answered 503 unapplied, its retry 409 from the trashed row's index. Nothing of the attach can
    /// have landed: the row is restored with its own count, and the units then travel as a receipt —
    /// a relative transfer never resets a count (R-5).
    #[tokio::test]
    async fn a_lost_reply_whose_409_came_from_the_trash_restores_the_row() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let inv = invoice(&db, "9200");
        let lines = vec![(inv, "C1".to_string())];
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.contains("deleted=true") => {
                Reply::Status(200, page(&[row_json("s7", "p1", 9, 700)]))
            }
            "GET" => Reply::Status(200, page(&[])),
            "POST" if r.path.ends_with("/receipts") => {
                Reply::Status(201, receipt_reply("s7", "p1", 9, 2, 5_000))
            }
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Status(503, "{}".into()),
            "POST" => Reply::Status(409, "{}".into()),
            "PUT" => Reply::Status(200, row_json("s7", "p1", 9, 700)),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let receipts = planned(&lines, 2);
        let done = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut Vec::new())
            .await
            .unwrap();
        assert!(done.restored);
        assert_eq!(
            (done.stock_id.as_str(), done.qty_after),
            ("s7", Some(11)),
            "the restored row keeps its 9; the receipt adds 2"
        );
        let receipt = stub::writes(&seen).pop().unwrap();
        assert!(receipt.path.ends_with("/receipts"), "{}", receipt.path);
        assert_eq!(receipt.json()["quantity"], 2);
        let receipt_intent = only_intent(&db);
        assert_eq!(
            (receipt_intent.verb.as_str(), receipt_intent.status.as_str()),
            ("RECEIPT", status::LANDED)
        );
        let restore_intent = db.intent(receipt_intent.id - 1).unwrap().unwrap();
        assert_eq!(
            (restore_intent.verb.as_str(), restore_intent.status.as_str()),
            ("RESTORE", status::LANDED)
        );
        assert_eq!(restore_intent.snapshot.place, place::TRASH);
        assert!(db.imported_lines().unwrap().contains(&(inv, "C1".into())));
    }

    /// Plan 140's review (M-2): a `:<line>` key whose base key is already on record means the
    /// invoice was applied in another line shape (another install, a fresh database, a corrected
    /// invoice). Sending the suffixed key would add its units again, so the item is held and
    /// nothing is sent.
    #[tokio::test]
    async fn a_split_line_whose_base_key_is_on_record_is_held() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 3);
        let inv = invoice(&db, "9400");
        let lines = vec![(inv, "C1".to_string())];
        let receipts = vec![crate::jobs::planner::PlannedReceipt {
            key: "barezpakhsh:9400:C1:1".into(),
            invoice_id: inv,
            number: "9400".into(),
            code: "C1".into(),
            line: Some("1".into()),
            qty: 3,
        }];
        let (url, seen) = stub::serve(|r| {
            if r.method == "GET" && r.path.starts_with("/career/stocks/receipts/") {
                Reply::Status(
                    200,
                    json!({"key": "barezpakhsh:9400:C1", "stock": "s1", "quantity": 3,
                           "applied": 3, "shortfall": 0, "before": 0, "after": 3})
                    .to_string(),
                )
            } else if r.method == "GET" {
                Reply::Status(200, page(&[row_json("s1", "p1", 0, 5_000)]))
            } else {
                Reply::Status(500, "{}".into())
            }
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(
                &w,
                &quantity(&lines, &receipts),
                &mut vec![shelf_row("s1", "p1", 0, 5_000)],
            )
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        assert!(
            stub::writes(&seen).is_empty(),
            "nothing sent: {:?}",
            stub::lines(&seen)
        );
        // Held for the seller, with the pair's line recorded so «روی قفسه هست» marks it: a
        // NOT_LANDED close had no card and repeated on every run (fresh review, MEDIUM).
        let held = only_intent(&db);
        assert_eq!(
            (held.verb.as_str(), held.status.as_str()),
            ("RECEIPT", status::SUPERSEDED)
        );
        assert_eq!(held.lines, vec![(inv, "C1".to_string())]);
        assert_eq!(held.receipt_key.as_deref(), Some("barezpakhsh:9400:C1"));
        assert!(db.imported_lines().unwrap().is_empty());
    }

    /// Plan 140's fresh review (HIGH): a base-key read that **failed** proves neither that the
    /// base record exists nor that it does not. Sending the suffixed receipt on it would be a new
    /// transfer into a pair possibly already on the shelf in another shape; so nothing is sent,
    /// no intent is left, and the item is held for the next run to ask again. A `404 store not
    /// found` is such an answer too: it is about the store, not the key.
    #[tokio::test]
    async fn a_split_line_whose_base_key_cannot_be_read_is_not_sent() {
        for (status, reply) in [
            (503, r#"{"message":"slow down"}"#),
            (
                404,
                r#"{"name":"HttpException","message":"store not found"}"#,
            ),
        ] {
            let db = Db::in_memory().unwrap();
            let (_, w) = proven_qty(&db, "p1", 3);
            let inv = invoice(&db, "9401");
            let lines = vec![(inv, "C1".to_string())];
            let receipts = vec![crate::jobs::planner::PlannedReceipt {
                key: "barezpakhsh:9401:C1:1".into(),
                invoice_id: inv,
                number: "9401".into(),
                code: "C1".into(),
                line: Some("1".into()),
                qty: 3,
            }];
            let (url, seen) = stub::serve(move |r| {
                if r.method == "GET" && r.path.starts_with("/career/stocks/receipts/") {
                    Reply::Status(status, reply.into())
                } else if r.method == "GET" {
                    Reply::Status(200, page(&[row_json("s1", "p1", 0, 5_000)]))
                } else {
                    Reply::Status(500, "{}".into())
                }
            });
            let client = LandauClient::new(&url, "apt-test").unwrap();
            let e = writer(&client, &db)
                .import(
                    &w,
                    &quantity(&lines, &receipts),
                    &mut vec![shelf_row("s1", "p1", 0, 5_000)],
                )
                .await
                .unwrap_err();
            assert!(
                matches!(e, BridgeError::LandauRejected { status: s, .. } if s == status),
                "{status}: {e:?}"
            );
            assert!(
                stub::writes(&seen).is_empty(),
                "{status}: nothing sent: {:?}",
                stub::lines(&seen)
            );
            assert!(
                db.open_intents().unwrap().is_empty(),
                "{status}: no intent to settle"
            );
            assert!(db.imported_lines().unwrap().is_empty());
        }
    }

    /// A key that already carries another transfer (a correction, or a return reissued under one
    /// invoice number) is not this run's transfer: closing it LANDED marked the pair and made the
    /// seller's units unretryable (fresh review, MEDIUM). It is held `SUPERSEDED` instead, its
    /// pair recorded, and the row does not move.
    #[tokio::test]
    async fn a_settled_record_with_another_payload_holds_the_item() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let inv = invoice(&db, "9210");
        let lines = vec![(inv, "C1".to_string())];
        let record = json!({"key": format!("barezpakhsh:v{inv}:C1"), "stock": "s1",
                            "quantity": 5, "applied": 5, "shortfall": 0, "cost": 5_000,
                            "before": 0, "after": 5})
        .to_string();
        let (url, _) = stub::serve(move |r| {
            if r.method == "GET" && r.path.starts_with("/career/stocks/receipts/") {
                Reply::Status(200, record.clone())
            } else if r.method == "GET" {
                Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)]))
            } else if r.method == "POST" && r.path.ends_with("/receipts") {
                Reply::Status(
                    409,
                    r#"{"name":"idempotency_conflict","message":"this key carries another transfer"}"#
                        .into(),
                )
            } else {
                Reply::Status(500, "{}".into())
            }
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 3, 900)];
        let receipts = planned(&lines, 2);
        let e = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut shelf)
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        let held = only_intent(&db);
        assert_eq!(
            (held.verb.as_str(), held.status.as_str()),
            ("RECEIPT", status::SUPERSEDED)
        );
        assert_eq!(held.lines, vec![(inv, "C1".to_string())]);
        assert!(
            !db.imported_lines().unwrap().contains(&(inv, "C1".into())),
            "the pair stays retryable until the seller decides"
        );
        assert_eq!(shelf[0].inventory, 3, "the row did not move");
    }

    /// A refused receipt is settled: nothing moved, its intent closes `NOT_LANDED`, the lines
    /// stay unmarked for the next run — which sends the same key again. The restore before it
    /// stays landed.
    #[tokio::test]
    async fn a_refused_receipt_closes_not_landed_after_the_restore() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let inv = invoice(&db, "9201");
        let lines = vec![(inv, "C1".to_string())];
        let (url, _) = stub::serve(|r| match r.method.as_str() {
            "GET" if r.path.contains("deleted=true") => {
                Reply::Status(200, page(&[row_json("s7", "p1", 9, 700)]))
            }
            "GET" => Reply::Status(200, page(&[])),
            "POST" if r.path.ends_with("/receipts") => Reply::Status(
                400,
                r#"{"name":"key_mismatch","message":"the key is not the join of source"}"#.into(),
            ),
            "POST" => Reply::Status(409, "{}".into()),
            "PUT" => Reply::Status(200, row_json("s7", "p1", 9, 700)),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let receipts = planned(&lines, 2);
        let e = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(e, BridgeError::LandauRejected { status: 400, .. }),
            "{e:?}"
        );
        let receipt_intent = only_intent(&db);
        assert_eq!(
            (receipt_intent.verb.as_str(), receipt_intent.status.as_str()),
            ("RECEIPT", status::NOT_LANDED)
        );
        let restore_intent = db.intent(receipt_intent.id - 1).unwrap().unwrap();
        assert_eq!(restore_intent.status, status::LANDED);
        assert!(db.imported_lines().unwrap().is_empty());
    }

    /// An ordinary receipt lands through the writer and marks its line with it.
    #[tokio::test]
    async fn a_landed_receipt_marks_its_lines() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let inv = invoice(&db, "9202");
        let lines = vec![(inv, "C1".to_string())];
        let (url, _) = stub::serve(|r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)])),
            "POST" if r.path.ends_with("/receipts") => {
                Reply::Status(201, receipt_reply("s1", "p1", 3, 2, 5_000))
            }
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 3, 900)];
        let receipts = planned(&lines, 2);
        let done = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut shelf)
            .await
            .unwrap();
        assert_eq!((done.verb, done.qty_after), ("RECEIPT", Some(5)));
        assert_eq!(done.shortfall, 0);
        let intent = only_intent(&db);
        assert_eq!(
            (intent.verb.as_str(), intent.status.as_str()),
            ("RECEIPT", status::LANDED)
        );
        assert!(db.imported_lines().unwrap().contains(&(inv, "C1".into())));
        assert_eq!(shelf[0].inventory, 5);
    }

    /// Plan 140 Q-1: one invoice carrying the same code on two lines is two receipts under
    /// `:<line>` keys; the transfer guard, one `(invoice, code)` pair, is marked once — after the
    /// **last** of them lands, so an earlier line's success can never release the pair while a
    /// later line is still unsent.
    #[tokio::test]
    async fn a_split_pair_is_marked_only_by_its_last_receipt() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 5);
        let inv = invoice(&db, "9300");
        let lines = vec![(inv, "C1".to_string())];
        let receipt = |line: &str, qty: i64| crate::jobs::planner::PlannedReceipt {
            key: format!("barezpakhsh:9300:C1:{line}"),
            invoice_id: inv,
            number: "9300".into(),
            code: "C1".into(),
            line: Some(line.into()),
            qty,
        };
        let receipts = vec![receipt("1", 3), receipt("2", 2)];
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, _seen) = stub::serve(move |r| match r.method.as_str() {
            // Each `:<line>` key's base receipt is read before it is sent (M-2): absent on a
            // first application.
            "GET" if r.path.starts_with("/career/stocks/receipts/") => Reply::Status(
                404,
                r#"{"message":"no receipt carries this key in this store"}"#.into(),
            ),
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)])),
            "POST" if r.path.ends_with("/receipts") => {
                if n.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::Status(201, receipt_reply("s1", "p1", 3, 3, 5_000))
                } else {
                    Reply::Status(
                        400,
                        r#"{"name":"key_mismatch","message":"the key is not the join of source"}"#
                            .into(),
                    )
                }
            }
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(e, BridgeError::LandauRejected { status: 400, .. }),
            "{e:?}"
        );
        assert!(
            db.imported_lines().unwrap().is_empty(),
            "the pair stays unmarked while its second line is unsent"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 2);
        // the first receipt landed (carrying no line), the second closed NOT_LANDED
        let statuses: Vec<String> = db
            .with(|c| {
                let mut st = c.prepare("SELECT status FROM write_intents ORDER BY id")?;
                let rows: Vec<String> = st
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })
            .unwrap();
        assert_eq!(
            statuses,
            vec!["LANDED".to_string(), "NOT_LANDED".to_string()]
        );
    }

    /// The other half of Q-1's pair rule: once the pair's last receipt lands, the pair is marked,
    /// so a completed split pair is never aggregated twice.
    #[tokio::test]
    async fn a_split_pair_is_marked_when_its_last_receipt_lands() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 5);
        let inv = invoice(&db, "9301");
        let lines = vec![(inv, "C1".to_string())];
        let receipt = |line: &str, qty: i64| crate::jobs::planner::PlannedReceipt {
            key: format!("barezpakhsh:9301:C1:{line}"),
            invoice_id: inv,
            number: "9301".into(),
            code: "C1".into(),
            line: Some(line.into()),
            qty,
        };
        let receipts = vec![receipt("1", 3), receipt("2", 2)];
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, _seen) = stub::serve(move |r| match r.method.as_str() {
            // Each `:<line>` key's base receipt is read before it is sent (M-2): absent on a
            // first application.
            "GET" if r.path.starts_with("/career/stocks/receipts/") => Reply::Status(
                404,
                r#"{"message":"no receipt carries this key in this store"}"#.into(),
            ),
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)])),
            "POST" if r.path.ends_with("/receipts") => {
                let qty = r.json()["quantity"].as_i64().unwrap_or(0);
                let before = if n.fetch_add(1, Ordering::SeqCst) == 0 {
                    3
                } else {
                    6
                };
                Reply::Status(201, receipt_reply("s1", "p1", before, qty, 5_000))
            }
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let done = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut Vec::new())
            .await
            .unwrap();
        assert_eq!((done.qty_after, done.receipts.len()), (Some(8), 2));
        assert!(db.imported_lines().unwrap().contains(&(inv, "C1".into())));
    }

    /// Plan 140's fresh review (MEDIUM): a hold on a receipt that is **not** the pair's last does
    /// not stop the pair's other lines — its keys are independent transfers. The held line is
    /// `SUPERSEDED`; the last line lands and marks the pair; the item is held with the first
    /// reason, and no units are stranded.
    #[tokio::test]
    async fn a_held_non_last_pair_receipt_does_not_strand_the_pair() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 5);
        let inv = invoice(&db, "9302");
        let lines = vec![(inv, "C1".to_string())];
        let receipt = |line: &str, qty: i64| crate::jobs::planner::PlannedReceipt {
            key: format!("barezpakhsh:9302:C1:{line}"),
            invoice_id: inv,
            number: "9302".into(),
            code: "C1".into(),
            line: Some(line.into()),
            qty,
        };
        let receipts = vec![receipt("1", 3), receipt("2", 2)];
        let posts = Arc::new(AtomicUsize::new(0));
        let n = posts.clone();
        let (url, _seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.starts_with("/career/stocks/receipts/") => {
                if r.path.contains(":C1:") {
                    // the first line's key already carries another transfer on this row
                    Reply::Status(
                        200,
                        json!({"key": "barezpakhsh:9302:C1:1", "stock": "s1", "quantity": 1,
                               "applied": 1, "shortfall": 0, "cost": 5_000,
                               "before": 3, "after": 4})
                        .to_string(),
                    )
                } else {
                    // the base key is absent: the pair was never applied in another shape
                    Reply::Status(
                        404,
                        r#"{"message":"no receipt carries this key in this store"}"#.into(),
                    )
                }
            }
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)])),
            "POST" if r.path.ends_with("/receipts") => {
                if n.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::Status(
                        409,
                        r#"{"name":"idempotency_conflict","message":"this key carries another transfer"}"#
                            .into(),
                    )
                } else {
                    Reply::Status(201, receipt_reply("s1", "p1", 3, 2, 5_000))
                }
            }
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 3, 900)];
        let e = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut shelf)
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        assert_eq!(
            posts.load(Ordering::SeqCst),
            2,
            "the pair's second line was sent despite the first line's hold"
        );
        let last = only_intent(&db);
        assert_eq!(
            (last.status.as_str(), last.receipt_key.as_deref()),
            (status::LANDED, Some("barezpakhsh:9302:C1:2"))
        );
        let held = db.intent(last.id - 1).unwrap().unwrap();
        assert_eq!(
            (held.status.as_str(), held.receipt_key.as_deref()),
            (status::SUPERSEDED, Some("barezpakhsh:9302:C1:1"))
        );
        assert!(
            db.imported_lines().unwrap().contains(&(inv, "C1".into())),
            "the pair is marked by its last receipt's landing"
        );
        assert_eq!(shelf[0].inventory, 5);
    }

    /// Plan 140 R-7, DoD: a reply that never arrived is settled by reading the key back — the item
    /// records how (`by: "key read"`), never a server-answered replay, and the row moves by the
    /// units the record says it did. No second key is invented.
    #[tokio::test]
    async fn a_lost_reply_is_settled_by_the_key_read_and_recorded_as_such() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let inv = invoice(&db, "9204");
        let lines = vec![(inv, "C1".to_string())];
        // the record of *this* transfer: the same quantity and cost the writer sent (a record
        // with another payload is held instead, fresh review MEDIUM).
        let record = json!({"key": "k", "stock": "s1", "quantity": 2, "applied": 2,
                            "shortfall": 0, "cost": 5_000, "before": 3, "after": 5})
        .to_string();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.starts_with("/career/stocks/receipts/") => {
                Reply::Status(200, record.clone())
            }
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)])),
            "POST" => Reply::Drop,
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let retry = ReceiptRetry {
            attempts: 1,
            delays: Vec::new(),
            key_reads: 1,
            key_read_gap: Duration::from_millis(1),
        };
        let done = writer(&client, &db)
            .with_receipt_retry(retry)
            .import(&w, &quantity(&lines, &planned(&lines, 2)), &mut Vec::new())
            .await
            .unwrap();
        assert_eq!((done.qty_after, done.shortfall), (Some(5), 0));
        assert_eq!(done.receipts.len(), 1);
        assert_eq!(
            (
                done.receipts[0].applied,
                done.receipts[0].by,
                done.receipts[0].replayed
            ),
            (2, "key read", false),
            "the audit says how the outcome was settled"
        );
        let posts = stub::writes(&seen);
        assert_eq!(posts.len(), 1, "one POST, then the key read");
        assert_eq!(posts[0].json()["key"], planned(&lines, 2)[0].key);
        let intent = only_intent(&db);
        assert_eq!(intent.status, status::LANDED);
        assert_eq!(
            intent.receipt_key.as_deref(),
            Some(posts[0].json()["key"].as_str().unwrap())
        );
    }

    /// Plan 140 R-8's review: a lost reply whose key reads back on **another** row is another
    /// install's (or a re-pointed link's) application — this row did not move. The write is held
    /// (never landed here), its pair stays unmarked, and the error names the other row.
    #[tokio::test]
    async fn a_key_read_on_another_row_holds_the_write() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 2);
        let inv = invoice(&db, "9302");
        let lines = vec![(inv, "C1".to_string())];
        let record = json!({"key": "k", "stock": "s2", "quantity": 2, "applied": 2,
                            "shortfall": 0, "before": 3, "after": 5})
        .to_string();
        let (url, _seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" if r.path.starts_with("/career/stocks/receipts/") => {
                Reply::Status(200, record.clone())
            }
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 3, 900)])),
            "POST" => Reply::Drop,
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let retry = ReceiptRetry {
            attempts: 1,
            delays: Vec::new(),
            key_reads: 1,
            key_read_gap: Duration::from_millis(1),
        };
        let e = writer(&client, &db)
            .with_receipt_retry(retry)
            .import(&w, &quantity(&lines, &planned(&lines, 2)), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(e, BridgeError::RowChanged(_)), "{e:?}");
        assert!(
            db.imported_lines().unwrap().is_empty(),
            "nothing moved on this row: its pair stays unmarked"
        );
        let intent = only_intent(&db);
        assert_eq!(intent.status, status::SUPERSEDED);
        assert_eq!(intent.snapshot.stock_id.as_deref(), Some("s1"));
    }

    /// Plan 140 Q-4, DoD: a negative line is Landau's own floored receipt — the bridge sends the
    /// signed units and no cost, and the report carries the `shortfall` Landau answered, summed
    /// over the item's receipts. It never computes `floored`/`shortfall` itself.
    #[tokio::test]
    async fn a_negative_receipt_reports_landaus_shortfall() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", -2);
        let inv = invoice(&db, "9203");
        let lines = vec![(inv, "C1".to_string())];
        let reply = json!({
            "receipt": {"key": "k", "stock": "s1", "quantity": -2, "applied": -1,
                        "shortfall": 1, "before": 1, "after": 0},
            "stock": {"id": "s1", "product": "p1", "inventory": 0, "cost": 900,
                      "price": 1_000, "condition": "NEW", "authenticity": "ORIGINAL"},
            "replayed": false,
        })
        .to_string();
        let (url, seen) = stub::serve(move |r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[row_json("s1", "p1", 1, 900)])),
            "POST" if r.path.ends_with("/receipts") => Reply::Status(201, reply.clone()),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let mut shelf = vec![shelf_row("s1", "p1", 1, 900)];
        let receipts = planned(&lines, -2);
        let done = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut shelf)
            .await
            .unwrap();
        assert_eq!((done.verb, done.shortfall), ("RECEIPT", 1));
        assert_eq!(done.qty_after, Some(0), "Landau floored the row");
        assert_eq!(done.receipts.len(), 1);
        assert_eq!(
            (done.receipts[0].applied, done.receipts[0].shortfall),
            (-1, 1),
            "the report keeps Landau's own figures"
        );
        let sent = stub::writes(&seen).pop().unwrap();
        assert!(sent.path.ends_with("/receipts"), "{}", sent.path);
        assert_eq!(sent.json()["quantity"], -2, "the units stay signed");
        assert!(
            sent.json().get("cost").is_none(),
            "a return states no cost (R-20): {}",
            sent.body
        );
    }

    /// #5: after a first-attempt 409 nothing of the attach landed, so a failed re-read closes the
    /// intent — no later job reads the existing row as a change made outside the bridge.
    #[tokio::test]
    async fn a_failed_reread_after_a_409_closes_the_intent() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "p1");
        let (url, _) = stub::serve(|r| match r.method.as_str() {
            "GET" if r.path.contains("term=") => Reply::Status(200, page(&[])),
            "GET" => Reply::Status(400, r#"{"message":"bad query"}"#.into()),
            "POST" => Reply::Status(409, "{}".into()),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let e = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(e, BridgeError::LandauRejected { status: 400, .. }),
            "{e:?}"
        );
        assert_eq!(only_intent(&db).status, status::NOT_LANDED);
    }

    fn intent_on(db: &Db, n: &NewIntent<'_>, close: Option<&str>) -> i64 {
        let id = db.open_intent(n).unwrap();
        if let Some(to) = close {
            db.close_intent(id, to, &json!({})).unwrap();
        }
        id
    }

    /// #3: an open intent left on another store holds nothing here, its lines included; a
    /// superseded one's lines are held wherever they would go.
    #[tokio::test]
    async fn an_open_intent_elsewhere_holds_nothing_here() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven_qty(&db, "p1", 1);
        let inv = invoice(&db, "9300");
        let lines = vec![(inv, "C1".to_string())];
        let absent = RowState::absent();
        let elsewhere = NewIntent {
            job_id: w.job() - 1,
            kind: "IMPORT",
            store: "old-store",
            product: "p1",
            authenticity: "ORIGINAL",
            verb: "ATTACH",
            snapshot: &absent,
            target_inventory: Some(1),
            target_cost: 4_000,
            items: &[5],
            lines: &lines,
            receipt_key: None,
        };
        intent_on(&db, &elsewhere, None);
        let (url, _) = stub::serve(|r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[])),
            "POST" if r.path.ends_with("/receipts") => {
                Reply::Status(201, receipt_reply("s1", "p1", 0, 1, 5_000))
            }
            _ => Reply::Status(201, row_json("s1", "p1", 0, 5_000)),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let receipts = planned(&lines, 1);
        let done = writer(&client, &db)
            .import(&w, &quantity(&lines, &receipts), &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(done.verb, "RECEIPT", "the attach moves no units");
        // the same lines under a superseded intent of that store are held here
        db.set_job_status(w.job(), "DONE", "REPORT").unwrap();
        let (_, w2) = proven_qty(&db, "p1", 1);
        let inv2 = invoice(&db, "9301");
        let lines2 = vec![(inv2, "C1".to_string())];
        intent_on(
            &db,
            &NewIntent {
                lines: &lines2,
                ..elsewhere
            },
            Some(status::SUPERSEDED),
        );
        let e = writer(&client, &db)
            .import(&w2, &quantity(&lines2, &[]), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(
            matches!(e, BridgeError::RowChanged(ref m) if m.contains("overtaken")),
            "{e:?}"
        );
    }

    /// #7: a refresh intent names its row by id: one superseded on the product's USED row does
    /// not hold the NEW row an import writes.
    #[tokio::test]
    async fn a_refresh_intent_holds_its_own_row_only() {
        let db = Db::in_memory().unwrap();
        let (_, w) = proven(&db, "p1");
        let used = RowState {
            place: place::LIVE.into(),
            stock_id: Some("s-used".into()),
            inventory: Some(1),
            cost: Some(800),
            updated_at: None,
        };
        intent_on(
            &db,
            &NewIntent {
                job_id: 50,
                kind: "REFRESH",
                store: "store",
                product: "p1",
                authenticity: "ORIGINAL",
                verb: "PATCH",
                snapshot: &used,
                target_inventory: None,
                target_cost: 900,
                items: &[5],
                lines: &[],
                receipt_key: None,
            },
            Some(status::SUPERSEDED),
        );
        let (url, _) = stub::serve(|r| match r.method.as_str() {
            "GET" => Reply::Status(200, page(&[])),
            _ => Reply::Status(201, row_json("s-new", "p1", 0, 5_000)),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let done = writer(&client, &db)
            .import(&w, &zero(), &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(done.stock_id, "s-new");
    }

    #[test]
    fn a_row_holds_a_target_by_cost_and_any_inventory_it_set() {
        let row = shelf_row("s1", "p1", 3, 900);
        assert!(holds(&row, Some(3), 900));
        assert!(holds(&row, None, 900));
        assert!(!holds(&row, Some(4), 900));
        assert!(!holds(&row, None, 901));
    }
}
