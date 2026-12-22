//! A Landau that keeps state, for the offline end-to-end tests (plan 130 task 12): the registry,
//! one store's live shelf and trash, and every route a job calls — memberships, pricing rules, the
//! picker, the shelf read, attach, patch, restore and reprice. It is served over loopback by
//! [`super::stub::serve`], so every request goes through the real client, retries and envelope
//! reading included. Its rules are the ones the bridge depends on: a tuple `(product, store, NEW,
//! authenticity)` is unique across the live shelf and the trash (409), an unknown product answers
//! Landau's own 404 sentence, and the rule prices a written cost at +15 % to the nearest 1 000.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::stub::{self, Reply, Req, Seen};
use super::Candidate;

pub const BUSINESS: &str = "b-fake";

/// One shelf row as the fake holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: String,
    pub product: String,
    pub inventory: i64,
    pub cost: Option<i64>,
    pub price: Option<i64>,
    pub authenticity: String,
    pub deleted: bool,
    /// Bumped on every change, so a fresh read sees a row move.
    pub updated: u64,
}

/// One stock receipt as the fake holds it (plan 140): applied at most once per key, relative to the
/// row as it stood.
#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    pub key: String,
    pub stock: String,
    pub quantity: i64,
    pub applied: i64,
    pub shortfall: i64,
    pub cost: Option<i64>,
    pub before: i64,
    pub after: i64,
    pub source: serde_json::Value,
}

struct State {
    store: String,
    registry: Vec<Candidate>,
    rows: Vec<Row>,
    receipts: Vec<Receipt>,
    next_id: u64,
    clock: u64,
}

pub struct FakeLandau {
    pub url: String,
    pub seen: Seen,
    state: Arc<Mutex<State>>,
}

/// The rule's price for a cost: +15 %, to the nearest 1 000 (the deck's rule, PI-14).
pub fn rule_price(cost: i64) -> i64 {
    ((cost as f64 * 1.15 / 1000.0).round() as i64) * 1000
}

impl FakeLandau {
    pub fn start(store: &str, registry: Vec<Candidate>, rows: Vec<Row>) -> FakeLandau {
        let state = Arc::new(Mutex::new(State {
            store: store.to_string(),
            registry,
            rows,
            receipts: Vec::new(),
            next_id: 1,
            clock: 1,
        }));
        let shared = state.clone();
        let (url, seen) = stub::serve(move |r| answer(&shared, r));
        FakeLandau { url, seen, state }
    }

    /// A row as it stands now (live or in the trash).
    pub fn row(&self, id: &str) -> Option<Row> {
        let s = self.state.lock().unwrap();
        s.rows.iter().find(|r| r.id == id).cloned()
    }

    /// The live row for a product, if any.
    pub fn row_of(&self, product: &str) -> Option<Row> {
        let s = self.state.lock().unwrap();
        s.rows
            .iter()
            .find(|r| r.product == product && !r.deleted)
            .cloned()
    }

    /// Every receipt the fake holds, in the order it applied them.
    pub fn receipts(&self) -> Vec<Receipt> {
        self.state.lock().unwrap().receipts.clone()
    }

    /// The receipt a key names, if any.
    pub fn receipt(&self, key: &str) -> Option<Receipt> {
        self.state
            .lock()
            .unwrap()
            .receipts
            .iter()
            .find(|r| r.key == key)
            .cloned()
    }

    /// Every request but a read: `(METHOD path, body)`.
    pub fn writes(&self) -> Vec<Req> {
        stub::writes(&self.seen)
            .into_iter()
            .filter(|r| r.path != "/career/pricing-rules/reprice")
            .collect()
    }

    pub fn forget_requests(&self) {
        self.seen.lock().unwrap().clear();
    }
}

fn query(path: &str) -> (String, Vec<(String, String)>) {
    let (p, q) = path.split_once('?').unwrap_or((path, ""));
    let pairs = url::form_urlencoded::parse(q.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    (p.to_string(), pairs)
}

fn param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn ok(v: Value) -> Reply {
    Reply::Status(200, v.to_string())
}

fn status(code: u16, message: &str) -> Reply {
    Reply::Status(code, json!({ "message": message }).to_string())
}

/// A refusal as production emits it (`all-exceptions.filter.ts`): the code is the error's `name`
/// and rides beside the message — the bridge's transport rules key on it (plan 140 review, L-1).
fn refusal(code: &str, http: u16, message: &str) -> Reply {
    Reply::Status(
        http,
        json!({ "name": code, "message": message }).to_string(),
    )
}

fn stock_json(r: &Row, store: &str) -> Value {
    json!({
        "id": r.id,
        "product": r.product,
        "store": store,
        "inventory": r.inventory,
        "cost": r.cost,
        "price": r.price,
        "condition": "NEW",
        "authenticity": r.authenticity,
        "updated_at": format!("2026-11-09T09:00:{:02}.{:03}Z", r.updated / 1000 % 60, r.updated % 1000),
    })
}

fn receipt_value(r: &Receipt) -> Value {
    json!({
        "key": r.key,
        "stock": r.stock,
        "store": "",
        "business": BUSINESS,
        "quantity": r.quantity,
        "applied": r.applied,
        "shortfall": r.shortfall,
        "cost": r.cost,
        "before": r.before,
        "after": r.after,
        "source": r.source,
        "by": "fake",
        "at": "2026-11-09T09:00:00.000Z",
    })
}

fn contains(hay: &Option<String>, needle: &str) -> bool {
    hay.as_deref()
        .is_some_and(|h| h.to_lowercase().contains(&needle.to_lowercase()))
}

/// A path segment as the request carried it, percent-decoded: `receipts::get` builds the key with
/// `path_segments_mut().push`, which encodes every byte a URL path cannot carry (Persian text, a
/// space) and leaves `:` alone.
fn decoded_segment(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn answer(state: &Arc<Mutex<State>>, req: &Req) -> Reply {
    let mut s = state.lock().unwrap();
    let (path, pairs) = query(&req.path);
    let store = s.store.clone();
    match (req.method.as_str(), path.as_str()) {
        ("GET", "/career/staff/memberships") => ok(json!({"items": [{
            "business": BUSINESS, "name": "فروشگاه آزمایشی", "principal": "p", "approved": true,
            "stores": [{"id": store, "name": "فروشگاه", "type": "RETAIL", "state": "APPROVED"}],
        }]})),
        ("GET", "/career/pricing-rules") => ok(json!({"items": [{
            "id": "rule-1", "active": true, "scope": "SHELF", "basis": "MARKUP_PERCENT", "value": 15,
        }]})),
        ("GET", "/career/stocks/registry") => {
            let term = param(&pairs, "term").unwrap_or("").to_string();
            let limit: usize = param(&pairs, "limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100);
            let skip: usize = param(&pairs, "skip")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut hits: Vec<&Candidate> = s
                .registry
                .iter()
                .filter(|c| {
                    term.is_empty()
                        || contains(&Some(c.name.clone()), &term)
                        || contains(&c.alias, &term)
                        || contains(&c.brand, &term)
                })
                .collect();
            hits.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
            let total = hits.len();
            let items: Vec<Value> = hits
                .into_iter()
                .skip(skip)
                .take(limit)
                .map(|c| json!({"id": c.id, "name": c.name, "alias": c.alias, "brand": c.brand}))
                .collect();
            ok(json!({"data": {"items": items, "total": total}}))
        }
        ("GET", "/career/stocks/shelf") => {
            let deleted = param(&pairs, "deleted") == Some("true");
            let term = param(&pairs, "term").map(str::to_string);
            let authenticity = param(&pairs, "authenticity").map(str::to_string);
            let limit: usize = param(&pairs, "limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(100);
            let skip: usize = param(&pairs, "skip")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let hits: Vec<Value> = s
                .rows
                .iter()
                .filter(|r| r.deleted == deleted)
                .filter(|r| authenticity.as_deref().is_none_or(|a| r.authenticity == a))
                .filter_map(|r| {
                    let p = s.registry.iter().find(|c| c.id == r.product);
                    if let Some(t) = &term {
                        let named = p.is_some_and(|p| {
                            contains(&Some(p.name.clone()), t)
                                || contains(&p.alias, t)
                                || contains(&p.brand, t)
                        });
                        if !named {
                            return None;
                        }
                    }
                    Some(json!({
                        "stock": stock_json(r, &store),
                        "product": {"id": r.product, "name": p.map(|p| p.name.clone()), "brand": p.and_then(|p| p.brand.clone())},
                    }))
                })
                .collect();
            let total = hits.len();
            let items: Vec<Value> = hits.into_iter().skip(skip).take(limit).collect();
            ok(json!({"items": items, "total": total}))
        }
        ("POST", "/career/stocks") => {
            let b = req.json();
            let product = b["product"].as_str().unwrap_or("").to_string();
            let authenticity = b["authenticity"].as_str().unwrap_or("ORIGINAL").to_string();
            if !s.registry.iter().any(|c| c.id == product) {
                return status(404, "there is no such part in Landau’s registry");
            }
            if s.rows
                .iter()
                .any(|r| r.product == product && r.authenticity == authenticity)
            {
                return status(409, "this part is already on the shelf");
            }
            s.next_id += 1;
            s.clock += 1;
            let cost = b["cost"].as_i64();
            let row = Row {
                id: format!("new-{}", s.next_id),
                product,
                inventory: b["inventory"].as_i64().unwrap_or(0),
                cost,
                price: cost.map(rule_price),
                authenticity,
                deleted: false,
                updated: s.clock,
            };
            let reply = stock_json(&row, &store);
            s.rows.push(row);
            Reply::Status(201, reply.to_string())
        }
        ("POST", "/career/pricing-rules/reprice") => {
            let b = req.json();
            let ids: Vec<String> = b["stocks"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let mut rows = Vec::new();
            for id in ids {
                if let Some(r) = s.rows.iter_mut().find(|r| r.id == id && !r.deleted) {
                    let next = r.cost.map(rule_price);
                    let changed = next != r.price;
                    r.price = next.or(r.price);
                    rows.push(json!({
                        "stock": r.id, "product": r.product, "price": r.price,
                        "next": if changed { next } else { None }, "cost": r.cost, "rule": "rule-1",
                        "skipped": if changed { None } else { Some("UNCHANGED") },
                    }));
                }
            }
            ok(json!({"rows": rows}))
        }
        ("GET", p) if p.starts_with("/career/stocks/receipts/") => {
            let rest = &p["/career/stocks/receipts/".len()..];
            let key = decoded_segment(rest.split('?').next().unwrap_or(rest));
            match s.receipts.iter().find(|r| r.key == key) {
                Some(r) => ok(receipt_value(r)),
                None => refusal(
                    crate::landau::receipts::RECEIPT_NOT_FOUND,
                    404,
                    crate::landau::receipts::NO_RECEIPT,
                ),
            }
        }
        ("POST", p) if p.starts_with("/career/stocks/") && p.ends_with("/receipts") => {
            let b = req.json();
            let id = &p["/career/stocks/".len()..p.len() - "/receipts".len()];
            let source = b.get("source").cloned().unwrap_or(Value::Null);
            let part = |name: &str| {
                source
                    .get(name)
                    .and_then(Value::as_str)
                    .map(super::receipts::receipt_part)
                    .unwrap_or_default()
            };
            let (supplier, invoice, code) = (part("supplier"), part("invoice"), part("code"));
            let line = source
                .get("line")
                .and_then(Value::as_str)
                .map(super::receipts::receipt_part);
            let wanted = super::receipts::receipt_key(&supplier, &invoice, &code, line.as_deref());
            let sent = b["key"].as_str().unwrap_or("");
            if wanted.as_deref() != Some(sent) {
                return refusal("key_mismatch", 400, "the key is not the join of source");
            }
            let quantity = b["quantity"].as_i64().unwrap_or(0);
            let cost = b["cost"].as_i64();
            if quantity == 0 && cost.is_none() {
                return status(400, "a zero receipt must carry a cost");
            }
            if quantity < 0 && cost.is_some() {
                return status(400, "a return states no cost");
            }
            let Some(idx) = s.rows.iter().position(|r| r.id == id && !r.deleted) else {
                return status(404, "stock not found");
            };
            let normalized_source = json!({
                "supplier": supplier, "invoice": invoice, "code": code,
                "line": line,
            });
            if let Some(stored) = s.receipts.iter().find(|r| r.key == sent) {
                let same = stored.quantity == quantity
                    && stored.cost == cost
                    && stored.source == normalized_source;
                if !same {
                    return refusal(
                        "idempotency_conflict",
                        409,
                        "this key carries another transfer",
                    );
                }
                let stock = stock_json(&s.rows[idx], &store);
                return ok(json!({
                    "receipt": receipt_value(stored),
                    "stock": stock,
                    "replayed": true,
                }));
            }
            s.clock += 1;
            let clock = s.clock;
            let row = &mut s.rows[idx];
            let before = row.inventory;
            let after = (before + quantity).max(0);
            let applied = after - before;
            let shortfall = (-(before + quantity)).max(0);
            if let Some(c) = cost {
                row.cost = Some(c);
                row.price = Some(rule_price(c));
            }
            row.inventory = after;
            row.updated = clock;
            let receipt = Receipt {
                key: sent.to_string(),
                stock: id.to_string(),
                quantity,
                applied,
                shortfall,
                cost,
                before,
                after,
                source: normalized_source,
            };
            let reply = json!({
                "receipt": receipt_value(&receipt),
                "stock": stock_json(row, &store),
                "replayed": false,
            });
            s.receipts.push(receipt);
            Reply::Status(201, reply.to_string())
        }
        (method, p) if p.starts_with("/career/stocks/") => {
            let rest = &p["/career/stocks/".len()..];
            let (id, restore) = match rest.strip_suffix("/restore") {
                Some(id) => (id.to_string(), true),
                None => (rest.to_string(), false),
            };
            s.clock += 1;
            let clock = s.clock;
            let Some(row) = s.rows.iter_mut().find(|r| r.id == id) else {
                return status(404, "stock not found");
            };
            match (method, restore) {
                ("PUT", true) if row.deleted => {
                    row.deleted = false;
                    row.updated = clock;
                }
                ("PATCH", false) if !row.deleted => {
                    let b = req.json();
                    if let Some(i) = b["inventory"].as_i64() {
                        row.inventory = i;
                    }
                    if let Some(c) = b["cost"].as_i64() {
                        row.cost = Some(c);
                        row.price = Some(rule_price(c));
                    }
                    row.updated = clock;
                }
                _ => return status(404, "stock not found"),
            }
            let reply = stock_json(row, &store);
            ok(reply)
        }
        _ => status(404, &format!("Cannot {} {}", req.method, req.path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::landau::receipts::{self, ReceiptBody, ReceiptRetry, ReceiptSend, ReceiptSource};
    use crate::landau::LandauClient;
    use std::time::Duration;

    fn fake() -> FakeLandau {
        FakeLandau::start(
            "store",
            vec![Candidate {
                id: "p1".into(),
                name: "قطعه".into(),
                alias: None,
                brand: None,
                score: 0.0,
            }],
            vec![Row {
                id: "s1".into(),
                product: "p1".into(),
                inventory: 3,
                cost: Some(900),
                price: Some(1_035),
                authenticity: "ORIGINAL".into(),
                deleted: false,
                updated: 1,
            }],
        )
    }

    fn body(quantity: i64) -> ReceiptBody {
        ReceiptBody {
            key: "barezpakhsh:9001:C1".into(),
            quantity,
            cost: (quantity > 0).then_some(5_000),
            source: ReceiptSource {
                supplier: "barezpakhsh".into(),
                invoice: "9001".into(),
                code: "C1".into(),
                line: None,
            },
        }
    }

    fn retry() -> ReceiptRetry {
        ReceiptRetry {
            attempts: 2,
            delays: vec![Duration::from_millis(1)],
            key_reads: 2,
            key_read_gap: Duration::from_millis(1),
        }
    }

    /// Plan 140 DoD: the same invoice line imported twice applies once — the second send is a
    /// replay, the row moved by exactly the units once, and one receipt is on record.
    #[tokio::test]
    async fn the_same_receipt_applied_twice_moves_the_row_once() {
        let fake = fake();
        let client = LandauClient::new(&fake.url, "apt-test").unwrap();
        let first = receipts::send(&client, "store", "s1", &body(2), &retry()).await;
        let ReceiptSend::Applied(reply) = first else {
            panic!("{first:?}")
        };
        assert!(!reply.replayed);
        assert_eq!(reply.receipt.applied, 2);
        let second = receipts::send(&client, "store", "s1", &body(2), &retry()).await;
        let ReceiptSend::Applied(reply) = second else {
            panic!("{second:?}")
        };
        assert!(reply.replayed, "the same key and payload is a replay");
        assert_eq!(fake.row("s1").unwrap().inventory, 5, "the units moved once");
        assert_eq!(fake.receipts().len(), 1);
        assert_eq!(fake.receipts()[0].applied, 2);
        assert_eq!(fake.row("s1").unwrap().cost, Some(5_000));
    }

    /// A changed quantity under the same key is an `idempotency_conflict`, never a second
    /// application (decision 196(c)) — and the bridge settles it by the record the key names
    /// (plan 140 review, L-1: production's refusal carries its `name`).
    #[tokio::test]
    async fn a_changed_quantity_under_one_key_applies_nothing_and_is_settled_by_its_record() {
        let fake = fake();
        let client = LandauClient::new(&fake.url, "apt-test").unwrap();
        assert!(matches!(
            receipts::send(&client, "store", "s1", &body(2), &retry()).await,
            ReceiptSend::Applied(_)
        ));
        match receipts::send(&client, "store", "s1", &body(3), &retry()).await {
            ReceiptSend::Reconciled(found) => {
                assert_eq!(
                    (found.quantity, found.applied),
                    (2, 2),
                    "the record of the transfer that exists"
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fake.row("s1").unwrap().inventory, 5, "nothing moved again");
        assert_eq!(fake.receipts().len(), 1);
    }

    /// A key carrying Persian text is percent-encoded into the key-read URL by
    /// `path_segments_mut().push`; the fake decodes it and finds the receipt (the route the
    /// reconcile tests' stub never exercised).
    #[tokio::test]
    async fn a_persian_keys_read_finds_its_receipt() {
        let fake = fake();
        let client = LandauClient::new(&fake.url, "apt-test").unwrap();
        let mut b = body(2);
        b.key = "barezpakhsh:9001:سیب".into();
        b.source.code = "سیب".into();
        assert!(matches!(
            receipts::send(&client, "store", "s1", &b, &retry()).await,
            ReceiptSend::Applied(_)
        ));
        let found = receipts::get(&client, &b.key, "store")
            .await
            .unwrap()
            .expect("the receipt reads back by its decoded key");
        assert_eq!(found.key, b.key);
    }

    /// A return beyond the shelf is floored by Landau, which reports the shortfall — the bridge
    /// neither clamps nor computes it (plan 140 Q-4, R-15).
    #[tokio::test]
    async fn a_negative_receipt_reports_landaus_shortfall() {
        let fake = fake();
        let client = LandauClient::new(&fake.url, "apt-test").unwrap();
        let mut b = body(-5);
        b.cost = None;
        let ReceiptSend::Applied(reply) =
            receipts::send(&client, "store", "s1", &b, &retry()).await
        else {
            panic!("a return applies")
        };
        assert_eq!((reply.receipt.applied, reply.receipt.shortfall), (-3, 2));
        assert_eq!(fake.row("s1").unwrap().inventory, 0);
    }
}
