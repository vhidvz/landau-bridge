//! Landau's stock receipt on the bridge side (plan 140, [decision 196](a)): a quantity transfer is
//! a signed receipt under a stable key, applied at most once, never an absolute `PATCH`.
//!
//! The bridge is Rust and cannot use `lnd-sdk`, so this module re-implements plan 129.2's Rulings
//! C, D and I on top of the same route:
//! - **C** — `stock_busy` is resent: the server says nothing moved, so it is not a transport
//!   failure (outcome unknown) and not a business refusal.
//! - **D** — what transport covers: no reply at all, `408`, `429`, an uncoded `5xx` (and a `2xx`
//!   that is not the route's answer) leave the outcome unknown and are resent; every other `4xx`
//!   is a refusal, never resent.
//! - **I** — once a reply was lost, an answer decided only after the key's lookup (a receipt code)
//!   or by the body alone (a `400`) is reported as itself; anything else (`401`, `403`, `404`, an
//!   uncoded `409`, a final `stock_busy`) settles nothing about the lost send, so the outcome
//!   stays unknown and is settled by reading the key back. `idempotency_conflict` is the one code
//!   read instead of reported: it says a record under this key exists, and that record is the
//!   transfer — settled by its row like any key-read outcome, never retried into a loop.
//!
//! The key is `<supplier>:<invoice>:<code>[:<line>]`, built from parts normalized exactly as
//! Landau's R-9 does (plan 140 Q-1).

use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use super::{peel, LandauClient, ShelfRow};
use crate::errors::{BridgeError, Result};

/// R-9's key separator. A part holding it would make one key name two transfers, so the caller
/// refuses before any request (the server answers `400 key_mismatch` for the same reason).
pub const KEY_SEPARATOR: char = ':';

/// A key is bounded so the stored ref stays an index entry; the longest legal join is well below.
pub const KEY_MAX: usize = 256;

/// One part of a key as every install writes it (R-9): invisible format characters dropped,
/// trimmed, Arabic ي/ك as Persian ی/ک, Persian and Arabic-Indic digits as Latin. Latin case is
/// kept — it is the supplier's data.
pub fn receipt_part(value: &str) -> String {
    // `\p{Cf}` is the same set Landau drops (a ZWNJ, the bidi marks a number pasted out of RTL
    // text carries). The regex is built once per call: a key is built a handful of times per run.
    let format = Regex::new(r"\p{Cf}").expect("a fixed Unicode class");
    let cleaned = format.replace_all(value, "");
    cleaned
        .trim()
        .chars()
        .map(|c| match c {
            'ي' => 'ی',
            'ك' => 'ک',
            '\u{06F0}'..='\u{06F9}' => char::from(b'0' + (c as u32 - 0x06F0) as u8),
            '\u{0660}'..='\u{0669}' => char::from(b'0' + (c as u32 - 0x0660) as u8),
            other => other,
        })
        .collect()
}

/// `<supplier>:<invoice>:<code>[:<line>]` from normalized parts — `None` when a part is empty or
/// carries the separator, because such a key would be ambiguous.
pub fn receipt_key(
    supplier: &str,
    invoice: &str,
    code: &str,
    line: Option<&str>,
) -> Option<String> {
    let mut parts = vec![
        receipt_part(supplier),
        receipt_part(invoice),
        receipt_part(code),
    ];
    if let Some(line) = line {
        parts.push(receipt_part(line));
    }
    if parts
        .iter()
        .any(|p| p.is_empty() || p.contains(KEY_SEPARATOR))
    {
        return None;
    }
    let key = parts.join(":");
    (key.chars().count() <= KEY_MAX).then_some(key)
}

/// The invoice line a receipt carries in — `lnd-backend`'s `StockReceiptSourceDto`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReceiptSource {
    pub supplier: String,
    pub invoice: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

/// One transfer to send: `POST /career/stocks/:id/receipts`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptBody {
    pub key: String,
    pub quantity: i64,
    pub cost: Option<i64>,
    pub source: ReceiptSource,
}

impl ReceiptBody {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "key": self.key,
            "quantity": self.quantity,
            "source": self.source,
        });
        if let Some(cost) = self.cost {
            v.as_object_mut()
                .expect("a JSON object")
                .insert("cost".into(), json!(cost));
        }
        v
    }
}

/// One stored receipt — what the key read answers and every reply carries.
#[derive(Debug, Clone, PartialEq)]
pub struct StockReceiptRecord {
    pub key: String,
    pub stock: String,
    pub quantity: i64,
    pub applied: i64,
    pub shortfall: i64,
    pub cost: Option<i64>,
    pub before: i64,
    pub after: i64,
}

impl StockReceiptRecord {
    fn from_value(v: &Value) -> Option<StockReceiptRecord> {
        Some(StockReceiptRecord {
            key: v.get("key")?.as_str()?.to_string(),
            stock: v.get("stock")?.as_str()?.to_string(),
            quantity: v.get("quantity").and_then(Value::as_i64)?,
            applied: v.get("applied").and_then(Value::as_i64).unwrap_or(0),
            shortfall: v.get("shortfall").and_then(Value::as_i64).unwrap_or(0),
            cost: v.get("cost").and_then(Value::as_i64),
            before: v.get("before").and_then(Value::as_i64).unwrap_or(0),
            after: v.get("after").and_then(Value::as_i64).unwrap_or(0),
        })
    }
}

/// A receipt's `POST` answer — `{receipt, stock, replayed}`, bare.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptReply {
    pub receipt: StockReceiptRecord,
    /// The row after the receipt, as Landau answers it (`None` when the reply omitted it).
    pub stock: Option<ShelfRow>,
    pub replayed: bool,
}

/// What one logical send ended as (plan 140 R-7). Short-lived per attempt.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum ReceiptSend {
    /// A `POST` answered applied or replayed.
    Applied(ReceiptReply),
    /// Every `POST` lost its reply, and the key read found the transfer: it applied.
    Reconciled(StockReceiptRecord),
    /// Nothing moved, settled: a refusal, or a final `stock_busy` when no earlier reply was lost.
    Refused(BridgeError),
    /// Whether it applied is still unknown — the intent stays open for the next job's key read.
    Unknown(BridgeError),
}

/// The caller's retry budget (plan 129.2 Ruling F's shape): 4 attempts, 0.5/1/2 s apart; a lost
/// reply is settled by up to 3 key reads. Tests shrink the waits.
#[derive(Debug, Clone)]
pub struct ReceiptRetry {
    pub attempts: usize,
    pub delays: Vec<Duration>,
    pub key_reads: usize,
    pub key_read_gap: Duration,
}

impl Default for ReceiptRetry {
    fn default() -> Self {
        ReceiptRetry {
            attempts: 4,
            delays: vec![
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
            ],
            key_reads: 3,
            // The platform's read cache may answer the state before a write for ~3 s (129.1 R-11).
            key_read_gap: Duration::from_millis(1500),
        }
    }
}

/// One `POST` attempt, classified by Ruling D. The enums here are short-lived per attempt, so a
/// boxed variant would only add an allocation.
#[allow(clippy::large_enum_variant)]
enum Attempt {
    Applied(ReceiptReply),
    /// `503 stock_busy`: nothing moved, resend (Ruling C).
    Busy(BridgeError),
    Refused {
        error: BridgeError,
        code: Option<String>,
        status: u16,
    },
    /// No settled answer: whether it applied is unknown.
    Transport(BridgeError),
}

fn receipt_message(value: &Value) -> String {
    value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

fn receipt_code(value: &Value) -> Option<String> {
    value
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn rejected(status: u16, code: Option<&str>, message: &str) -> BridgeError {
    match status {
        401 => BridgeError::LandauUnauthorized,
        403 => BridgeError::LandauForbidden(message.to_string()),
        _ => BridgeError::LandauRejected {
            status,
            body: match code {
                Some(code) => format!("{code}: {message}"),
                None => message.to_string(),
            },
        },
    }
}

/// An answer the server decides only **after** the key's lookup, or by the body alone, settles the
/// transfer even when an earlier send's reply was lost (Ruling I). Anything else does not.
fn settles_after_lookup(code: Option<&str>, status: u16) -> bool {
    status == 400
        || matches!(
            code,
            Some("idempotency_conflict")
                | Some("cost_changed")
                | Some("already_reversed")
                | Some("reversal_mismatch")
        )
}

/// `POST /career/stocks/:id/receipts` — one attempt, classified.
async fn post(client: &LandauClient, stock: &str, body: &ReceiptBody) -> Attempt {
    let url = match client.url(&format!("/career/stocks/{stock}/receipts")) {
        Ok(url) => url,
        Err(e) => {
            return Attempt::Refused {
                error: e,
                code: None,
                status: 0,
            }
        }
    };
    let sent = client
        .http
        .post(url)
        .bearer_auth(&client.token)
        .json(&body.to_json())
        .send()
        .await;
    let res = match sent {
        Ok(res) => res,
        Err(e) => {
            return Attempt::Transport(BridgeError::LandauUnreachable(e.without_url().to_string()))
        }
    };
    let status = res.status().as_u16();
    let text = match res.text().await {
        Ok(text) => text,
        Err(e) => return Attempt::Transport(BridgeError::LandauUnreachable(e.to_string())),
    };
    let value: Value =
        serde_json::from_str(&text).unwrap_or(Value::String(text.chars().take(300).collect()));
    let code = receipt_code(&value);
    let message = receipt_message(&value);
    if (200..300).contains(&status) {
        let page = peel(&value);
        if let (Some(receipt), Some(replayed)) = (
            page.get("receipt").and_then(StockReceiptRecord::from_value),
            page.get("replayed").and_then(Value::as_bool),
        ) {
            return Attempt::Applied(ReceiptReply {
                receipt,
                stock: page.get("stock").and_then(ShelfRow::from_item),
                replayed,
            });
        }
        return Attempt::Transport(BridgeError::LandauRejected {
            status,
            body: "not a stock receipt reply".into(),
        });
    }
    if status == 408 || status == 429 {
        return Attempt::Transport(rejected(status, code.as_deref(), &message));
    }
    if status == 503 && code.as_deref() == Some("stock_busy") {
        return Attempt::Busy(rejected(status, code.as_deref(), &message));
    }
    if (500..600).contains(&status) {
        return Attempt::Transport(rejected(status, code.as_deref(), &message));
    }
    if (400..500).contains(&status) {
        return Attempt::Refused {
            error: rejected(status, code.as_deref(), &message),
            code,
            status,
        };
    }
    Attempt::Transport(BridgeError::LandauRejected {
        status,
        body: message.chars().take(300).collect(),
    })
}

/// `send`, resent on a transport failure or `stock_busy`; once a reply is lost, only an answer
/// decided after the key's lookup settles it. Out of attempts, the key is read back — never a new
/// key, never a `PATCH` (plan 140 R-7).
pub async fn send(
    client: &LandauClient,
    store: &str,
    stock: &str,
    body: &ReceiptBody,
    retry: &ReceiptRetry,
) -> ReceiptSend {
    let attempts = retry.attempts.max(1);
    let mut unknown = false;
    for attempt in 1..=attempts {
        match post(client, stock, body).await {
            Attempt::Applied(reply) => return ReceiptSend::Applied(reply),
            Attempt::Busy(e) => {
                if attempt >= attempts {
                    return if unknown {
                        settle_by_key(client, store, &body.key, e, retry).await
                    } else {
                        ReceiptSend::Refused(e)
                    };
                }
                wait(retry, attempt).await;
            }
            Attempt::Transport(e) => {
                unknown = true;
                if attempt >= attempts {
                    return settle_by_key(client, store, &body.key, e, retry).await;
                }
                wait(retry, attempt).await;
            }
            Attempt::Refused {
                error,
                code,
                status,
            } => {
                if code.as_deref() == Some("idempotency_conflict") {
                    // The key is already used with another payload — a settled answer, but its
                    // record names the transfer that exists. Read it once: a record on this row is
                    // that transfer (the caller settles it and records its units), another row's is
                    // the seller's to decide. Refusing `NOT_LANDED` instead would retry the same
                    // conflict on every run and never let anyone settle it (plan 140 R-7).
                    if let Ok(Some(record)) = get(client, &body.key, store).await {
                        return ReceiptSend::Reconciled(record);
                    }
                }
                if !unknown || settles_after_lookup(code.as_deref(), status) {
                    return ReceiptSend::Refused(error);
                }
                return settle_by_key(client, store, &body.key, error, retry).await;
            }
        }
    }
    ReceiptSend::Unknown(BridgeError::WriteUnconfirmed(
        "the receipt send ran out of attempts".into(),
    ))
}

async fn wait(retry: &ReceiptRetry, attempt: usize) {
    if let Some(delay) = retry.delays.get(attempt - 1) {
        tokio::time::sleep(*delay).await;
    }
}

/// Read the key back after a lost reply: found means applied, absent after the reads leaves the
/// outcome unknown for the next job's reconciliation (which waits out the platform's read cache).
async fn settle_by_key(
    client: &LandauClient,
    store: &str,
    key: &str,
    last: BridgeError,
    retry: &ReceiptRetry,
) -> ReceiptSend {
    for read in 0..retry.key_reads.max(1) {
        if read > 0 {
            tokio::time::sleep(retry.key_read_gap).await;
        }
        match get(client, key, store).await {
            Ok(Some(record)) => return ReceiptSend::Reconciled(record),
            Ok(None) | Err(_) => continue,
        }
    }
    ReceiptSend::Unknown(last)
}

/// The code Landau's key read gives its absence (R-8: `StockReceiptRefusal.RECEIPT_NOT_FOUND`).
pub const RECEIPT_NOT_FOUND: &str = "receipt_not_found";
/// The absence's sentence. A Landau from before the code answers it as a plain assertion.
pub const NO_RECEIPT: &str = "no receipt carries this key in this store";

/// `GET /career/stocks/receipts/:key?store=` — the transfer a key names in one store. `Ok(None)` is
/// the route's own "no receipt carries this key in this store"; any other failure is an error.
pub async fn get(
    client: &LandauClient,
    key: &str,
    store: &str,
) -> Result<Option<StockReceiptRecord>> {
    let mut url = client.url("career/stocks/receipts")?;
    url.path_segments_mut()
        .map_err(|_| BridgeError::Other("receipt url is not a base".into()))?
        .push(key);
    url.query_pairs_mut().append_pair("store", store);
    let sent = client
        .http
        .get(url)
        .bearer_auth(&client.token)
        .send()
        .await
        .map_err(|e| BridgeError::LandauUnreachable(e.without_url().to_string()))?;
    let status = sent.status().as_u16();
    let text = sent
        .text()
        .await
        .map_err(|e| BridgeError::LandauUnreachable(e.to_string()))?;
    let value: Value =
        serde_json::from_str(&text).unwrap_or(Value::String(text.chars().take(300).collect()));
    let code = receipt_code(&value);
    let message = receipt_message(&value);
    if (200..300).contains(&status) {
        return StockReceiptRecord::from_value(peel(&value))
            .map(Some)
            .ok_or_else(|| BridgeError::LandauRejected {
                status,
                body: "not a stock receipt record".into(),
            });
    }
    // Only the route's own absence says the key is free. The same route checks the store first
    // and answers `404 store not found` for a store it does not hold, and a gateway or proxy
    // answers 404 for a route it lacks; neither says anything about the key. Reading them as
    // absence would settle an intent as not landed, or clear a split pair's base key, on an
    // answer about something else, so they stay errors. The code is the contract; the sentence
    // is the answer of a Landau from before it.
    if status == 404 && (code.as_deref() == Some(RECEIPT_NOT_FOUND) || message.contains(NO_RECEIPT))
    {
        return Ok(None);
    }
    Err(rejected(status, code.as_deref(), &message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::landau::stub::{self, Reply, Req};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn body(key: &str, quantity: i64, cost: Option<i64>) -> ReceiptBody {
        ReceiptBody {
            key: key.into(),
            quantity,
            cost,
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

    fn applied(key: &str, applied: i64, replayed: bool) -> String {
        json!({
            "receipt": {"key": key, "stock": "s1", "quantity": applied, "applied": applied,
                        "shortfall": 0, "before": 3, "after": 3 + applied},
            "stock": {"id": "s1", "product": "p1", "inventory": 3 + applied, "cost": 5000,
                      "condition": "NEW", "authenticity": "ORIGINAL"},
            "replayed": replayed,
        })
        .to_string()
    }

    fn record(key: &str) -> String {
        json!({"key": key, "stock": "s1", "quantity": 2, "applied": 2, "shortfall": 0,
               "before": 1, "after": 3})
        .to_string()
    }

    fn posts(seen: &stub::Seen) -> Vec<Req> {
        stub::writes(seen)
    }

    #[test]
    fn the_key_is_built_from_landau_normalized_parts() {
        assert_eq!(receipt_part("  بارزپخش "), "بارزپخش");
        assert_eq!(receipt_part("۱۲۳٤٥"), "12345");
        assert_eq!(receipt_part("علي"), "علی");
        assert_eq!(receipt_part("كارت"), "کارت");
        assert_eq!(receipt_part("A\u{200f}B\u{200c}C"), "ABC");
        assert_eq!(
            receipt_key("barezpakhsh", "9001", "C1", None).as_deref(),
            Some("barezpakhsh:9001:C1")
        );
        assert_eq!(
            receipt_key("barezpakhsh", "۹۰۰۱", "C1", Some("2")).as_deref(),
            Some("barezpakhsh:9001:C1:2")
        );
        assert_eq!(receipt_key("", "1", "C", None), None);
        assert_eq!(receipt_key("s", "1:2", "C", None), None);
        assert_eq!(receipt_key("s", "1", "C", Some(" ")), None);
    }

    #[tokio::test]
    async fn a_dropped_reply_is_resent_with_the_same_key() {
        let posts_n = Arc::new(AtomicUsize::new(0));
        let n = posts_n.clone();
        let (url, seen) = stub::serve(move |r: &Req| match r.method.as_str() {
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Drop,
            "POST" => Reply::Status(200, applied("s:1:C1", 2, true)),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let b = body("s:1:C1", 2, Some(5000));
        match send(&client, "store", "s1", &b, &retry()).await {
            ReceiptSend::Applied(reply) => assert!(reply.replayed),
            other => panic!("{other:?}"),
        }
        let sent = posts(&seen);
        assert_eq!(sent.len(), 2, "one drop, one resend");
        assert_eq!(sent[0].json()["key"], sent[1].json()["key"]);
        assert_eq!(sent[1].json()["quantity"], 2);
    }

    #[tokio::test]
    async fn a_408_a_429_and_stock_busy_are_resent() {
        for first in [
            (408, r#"{"message":"timeout"}"#),
            (429, r#"{"message":"slow down"}"#),
            (
                503,
                r#"{"name":"stock_busy","message":"nothing moved; resend it"}"#,
            ),
        ] {
            let posts_n = Arc::new(AtomicUsize::new(0));
            let n = posts_n.clone();
            let (url, seen) = stub::serve(move |r: &Req| match r.method.as_str() {
                "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => {
                    Reply::Status(first.0, first.1.into())
                }
                "POST" => Reply::Status(201, applied("s:1:C1", 2, false)),
                _ => Reply::Status(500, "{}".into()),
            });
            let client = LandauClient::new(&url, "apt-test").unwrap();
            let b = body("s:1:C1", 2, Some(5000));
            assert!(
                matches!(
                    send(&client, "store", "s1", &b, &retry()).await,
                    ReceiptSend::Applied(_)
                ),
                "{first:?}"
            );
            assert_eq!(posts(&seen).len(), 2, "{first:?}");
            assert_eq!(
                posts(&seen)[0].json()["key"],
                posts(&seen)[1].json()["key"],
                "{first:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_lost_reply_is_settled_by_reading_the_key_back() {
        let (url, seen) = stub::serve(|r: &Req| match r.method.as_str() {
            "POST" => Reply::Drop,
            "GET" if r.path.starts_with("/career/stocks/receipts/") => {
                Reply::Status(200, record("s:1:C1"))
            }
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let b = body("s:1:C1", 2, Some(5000));
        match send(&client, "store", "s1", &b, &retry()).await {
            ReceiptSend::Reconciled(found) => {
                assert_eq!((found.applied, found.after), (2, 3));
            }
            other => panic!("{other:?}"),
        }
        let sent = posts(&seen);
        assert_eq!(sent.len(), 2, "both POSTs lost; no new key was invented");
        assert_eq!(sent[0].json()["key"], sent[1].json()["key"]);
        let gets = stub::lines(&seen)
            .into_iter()
            .filter(|l| l.starts_with("GET /career/stocks/receipts/"))
            .count();
        assert!(gets >= 1, "{:?}", stub::lines(&seen));
    }

    /// Plan 140's review: a definite `idempotency_conflict` names a record that exists. It is read
    /// once and settled by that record (the caller checks its row), not refused `NOT_LANDED` into
    /// the same conflict on every run.
    #[tokio::test]
    async fn an_idempotency_conflict_is_settled_by_its_record() {
        let (url, seen) = stub::serve(|r| match r.method.as_str() {
            "POST" => Reply::Status(
                409,
                r#"{"name":"idempotency_conflict","message":"this key carries another transfer"}"#
                    .into(),
            ),
            "GET" if r.path.starts_with("/career/stocks/receipts/") => {
                Reply::Status(200, record("s:1:C1"))
            }
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let b = body("s:1:C1", 2, Some(5000));
        match send(&client, "store", "s1", &b, &retry()).await {
            ReceiptSend::Reconciled(found) => assert_eq!((found.applied, found.after), (2, 3)),
            other => panic!("{other:?}"),
        }
        assert_eq!(posts(&seen).len(), 1, "one POST, then the record read");
        let gets = stub::lines(&seen)
            .into_iter()
            .filter(|l| l.starts_with("GET /career/stocks/receipts/"))
            .count();
        assert_eq!(gets, 1);
    }

    /// The key read has more than one 404: Landau checks the store before the key
    /// (`assertCoversStore`'s `store not found`), and a gateway or proxy answers one for a route
    /// it lacks. Neither says anything about the key, so neither may read as "no receipt here".
    #[tokio::test]
    async fn a_404_that_is_not_the_absence_is_an_error() {
        for reply in [
            r#"{"name":"HttpException","message":"store not found"}"#,
            r#"{"message":"store not found","statusCode":404}"#,
            r#"{"message":"Cannot GET /career/stocks/receipts/s%3A1%3AC1","error":"Not Found","statusCode":404}"#,
            "<html>404 Not Found</html>",
        ] {
            let (url, _seen) = stub::serve(move |_: &Req| Reply::Status(404, reply.into()));
            let client = LandauClient::new(&url, "apt-test").unwrap();
            match get(&client, "s:1:C1", "store").await {
                Err(BridgeError::LandauRejected { status: 404, .. }) => {}
                other => panic!("{reply}: {other:?}"),
            }
        }
    }

    /// Landau's absence carries its own code (R-8), and the code decides whatever the sentence
    /// beside it says.
    #[tokio::test]
    async fn the_absence_code_is_no_receipt() {
        let (url, _seen) = stub::serve(|_: &Req| {
            Reply::Status(
                404,
                r#"{"name":"receipt_not_found","message":"reworded"}"#.into(),
            )
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        assert_eq!(get(&client, "s:1:C1", "store").await.unwrap(), None);
    }

    /// A Landau from before that code answers the absence as a plain assertion, so its sentence
    /// is the absence there. The literal is pinned here because it is restated between two repos.
    #[tokio::test]
    async fn the_absence_sentence_without_its_code_is_no_receipt() {
        let (url, _seen) = stub::serve(|_: &Req| {
            Reply::Status(
                404,
                r#"{"name":"HttpException","message":"no receipt carries this key in this store"}"#
                    .into(),
            )
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        assert_eq!(get(&client, "s:1:C1", "store").await.unwrap(), None);
        assert_eq!(NO_RECEIPT, "no receipt carries this key in this store");
    }

    /// A conflict whose key has no record stays a refusal — it is not a lost reply, and nothing
    /// moved.
    #[tokio::test]
    async fn a_conflict_with_no_record_stays_a_refusal() {
        let (url, _seen) = stub::serve(|r| match r.method.as_str() {
            "POST" => Reply::Status(
                409,
                r#"{"name":"idempotency_conflict","message":"this key carries another transfer"}"#
                    .into(),
            ),
            "GET" if r.path.starts_with("/career/stocks/receipts/") => Reply::Status(
                404,
                r#"{"message":"no receipt carries this key in this store"}"#.into(),
            ),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let b = body("s:1:C1", 2, Some(5000));
        assert!(matches!(
            send(&client, "store", "s1", &b, &retry()).await,
            ReceiptSend::Refused(_)
        ));
    }

    #[tokio::test]
    async fn a_refusal_is_not_resent() {
        let (url, seen) = stub::serve(|r: &Req| match r.method.as_str() {
            "POST" => Reply::Status(
                409,
                r#"{"name":"idempotency_conflict","message":"this key carries another transfer"}"#
                    .into(),
            ),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let b = body("s:1:C1", 2, Some(5000));
        match send(&client, "store", "s1", &b, &retry()).await {
            ReceiptSend::Refused(e) => assert_eq!(e.kind(), "LandauRejected"),
            other => panic!("{other:?}"),
        }
        assert_eq!(posts(&seen).len(), 1);
    }

    #[tokio::test]
    async fn after_a_lost_reply_a_lookupless_answer_stays_unknown() {
        // attempt 1 drops, attempt 2 answers 404 — decided before the key's lookup; the key read
        // says no receipt carries it; the outcome stays unknown and no second POST invents a key.
        let posts_n = Arc::new(AtomicUsize::new(0));
        let n = posts_n.clone();
        let (url, seen) = stub::serve(move |r: &Req| match r.method.as_str() {
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Drop,
            "POST" => Reply::Status(404, r#"{"message":"stock not found"}"#.into()),
            _ => Reply::Status(
                404,
                r#"{"message":"no receipt carries this key in this store"}"#.into(),
            ),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let b = body("s:1:C1", 2, Some(5000));
        assert!(matches!(
            send(&client, "store", "s1", &b, &retry()).await,
            ReceiptSend::Unknown(_)
        ));
        assert_eq!(posts(&seen).len(), 2);
        assert_eq!(posts(&seen)[0].json()["key"], posts(&seen)[1].json()["key"]);
    }

    #[tokio::test]
    async fn a_settled_refusal_after_a_lost_reply_is_reported_as_itself() {
        let posts_n = Arc::new(AtomicUsize::new(0));
        let n = posts_n.clone();
        let (url, _) = stub::serve(move |r: &Req| match r.method.as_str() {
            "POST" if n.fetch_add(1, Ordering::SeqCst) == 0 => Reply::Drop,
            "POST" => Reply::Status(
                409,
                r#"{"name":"cost_changed","message":"the row's cost is 9000"}"#.into(),
            ),
            _ => Reply::Status(500, "{}".into()),
        });
        let client = LandauClient::new(&url, "apt-test").unwrap();
        let b = body("s:1:C1", 2, Some(5000));
        match send(&client, "store", "s1", &b, &retry()).await {
            ReceiptSend::Refused(e) => {
                assert!(e.to_string().contains("cost_changed"), "{e:?}")
            }
            other => panic!("{other:?}"),
        }
    }
}
