//! Landau client gateway calls (spec §2.1, §5). Every reply is read through [`peel`] so a
//! `{data: …}` envelope and a flat body are the same thing to the rest of the app.

use std::time::Duration;

use reqwest::{Client as Http, Method, StatusCode, Url};
use serde::Serialize;
use serde_json::{json, Value};

use crate::domain::Authenticity;
use crate::errors::{BridgeError, Result};

#[cfg(test)]
pub mod fake;
pub mod receipts;
#[cfg(test)]
pub mod stub;
pub mod writer;

const SHELF_PAGE: usize = 100;

/// Up to 3 attempts total, sleeping 1s then 3s between them; see [`retryable`] for what qualifies.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// Retry policy for the transport layer: a transport error (`None`) and statuses 408, 429 and any
/// 5xx are retried — the picker is called thousands of times per import run, so a transient
/// backend blip (seen live: a 500 from the registry search) must not fail the whole request.
/// Every other 4xx and every 2xx/3xx is returned as-is; retrying would not change the outcome.
pub(crate) fn retryable(status: Option<u16>) -> bool {
    match status {
        None => true,
        Some(408) | Some(429) => true,
        Some(s) => (500..600).contains(&s),
    }
}

/// An attempt the server may have applied without the bridge learning it (plan 130 R-g): no
/// answer at all, a 408 or a 5xx. A 429 is a refusal — the limiter answered before the service.
pub(crate) fn may_have_applied(status: Option<u16>) -> bool {
    match status {
        None | Some(408) => true,
        Some(s) => (500..600).contains(&s),
    }
}

/// A write's answer, and whether any attempt of it may have been applied unseen — the
/// difference between "refused" and "unknown" that decides whether its intent closes.
#[derive(Debug)]
pub(in crate::landau) struct Sent<T> {
    pub result: Result<T>,
    pub uncertain: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Store {
    pub id: String,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub state: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Membership {
    pub business: String,
    pub name: Option<String>,
    pub principal: String,
    pub approved: bool,
    pub stores: Vec<Store>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShelfRow {
    pub id: String,
    pub product: String,
    pub product_name: Option<String>,
    /// The registry definition's brand, from the shelf projection's `product` object.
    pub brand: Option<String>,
    pub store: Option<String>,
    pub inventory: i64,
    pub price: Option<i64>,
    pub cost: Option<i64>,
    pub condition: Option<String>,
    pub authenticity: Option<String>,
    /// `MANUAL` | `RULE` | absent — from `priced.source`.
    pub price_source: Option<String>,
    /// The row's last change (`updated_at`, else `created_at`), compared by the fresh read
    /// before a write (plan 130 R-p).
    pub updated_at: Option<String>,
}

/// What narrows a shelf read: a product name (≤ 100 characters, see [`shelf_term`]) and, when
/// known, the variant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Narrow<'a> {
    pub term: &'a str,
    pub condition: Option<&'a str>,
    pub authenticity: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Candidate {
    pub id: String,
    pub name: String,
    pub alias: Option<String>,
    pub brand: Option<String>,
    /// Kept for a search that ranks; the registry picker ranks nothing, so it is `0.0` there.
    pub score: f64,
}

/// One page of the seller's picker (`GET /career/stocks/registry`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RegistryPage {
    pub total: usize,
    pub items: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PricingRule {
    pub id: String,
    pub active: bool,
    pub scope: Option<String>,
    pub basis: Option<String>,
    pub value: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepricedRow {
    pub stock: String,
    pub product: String,
    pub price: Option<i64>,
    pub next: Option<i64>,
    pub cost: Option<i64>,
    pub rule: Option<String>,
    pub skipped: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttachBody {
    pub product: String,
    pub store: String,
    pub inventory: i64,
    pub cost: i64,
    /// The provisional price (spec §14 e): cost plus the minimum margin. A price sent on create
    /// is not stamped MANUAL, and Landau's rule overrides it on the write (plan 107).
    pub price: i64,
    pub authenticity: Authenticity,
}

impl AttachBody {
    pub fn to_json(&self) -> Value {
        json!({
            "product": self.product,
            "store": self.store,
            "type": "NORMAL",
            "inventory": self.inventory,
            "price": self.price,
            "cost": self.cost,
            "condition": "NEW",
            "authenticity": self.authenticity.as_str(),
        })
    }
}

/// A `PATCH` body. **Cost only** since plan 140: a quantity never travels here — it moves a row
/// relatively through [`receipts`], so a sale or a receipt landing between the read and the write
/// is never erased ([decision 196](f)). The compiler is the guarantee: no `inventory` field exists.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PatchBody {
    pub cost: Option<i64>,
}

impl PatchBody {
    /// Never `price` — a PATCHed price is stamped MANUAL and Landau's rules skip the row for good.
    pub fn to_json(&self) -> Value {
        let mut v = serde_json::Map::new();
        if let Some(c) = self.cost {
            v.insert("cost".into(), json!(c));
        }
        Value::Object(v)
    }
}

pub fn peel(v: &Value) -> &Value {
    match v.get("data") {
        Some(inner) if inner.is_object() || inner.is_array() => inner,
        _ => v,
    }
}

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(str::to_string)
}

fn n(v: &Value, key: &str) -> Option<i64> {
    v.get(key)
        .and_then(|x| x.as_f64())
        .map(|f| f.round() as i64)
}

/// The seller-facing text of an error reply: `message` when the body is a JSON object, the raw
/// string when the body is plain text (not JSON-quoted), else the value's own JSON text.
fn message_of(value: &Value) -> String {
    value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

impl ShelfRow {
    pub fn from_item(item: &Value) -> Option<ShelfRow> {
        let stock = item.get("stock").unwrap_or(item);
        Some(ShelfRow {
            id: s(stock, "id")?,
            product: s(stock, "product")?,
            product_name: item.get("product").and_then(|p| s(p, "name")),
            brand: item.get("product").and_then(|p| s(p, "brand")),
            store: s(stock, "store"),
            inventory: n(stock, "inventory").unwrap_or(0),
            price: n(stock, "price"),
            cost: n(stock, "cost"),
            condition: s(stock, "condition"),
            authenticity: s(stock, "authenticity"),
            price_source: stock.get("priced").and_then(|p| s(p, "source")),
            updated_at: s(stock, "updated_at").or_else(|| s(stock, "created_at")),
        })
    }
}

pub struct LandauClient {
    http: Http,
    base: Url,
    token: String,
}

impl LandauClient {
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        let http = Http::builder()
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| BridgeError::LandauUnreachable(e.to_string()))?;
        let base = Url::parse(&format!("{}/", base_url.trim_end_matches('/')))
            .map_err(|e| BridgeError::SettingsIncomplete(format!("نشانی لاندا نامعتبر است: {e}")))?;
        Ok(LandauClient {
            http,
            base,
            token: token.to_string(),
        })
    }

    fn url(&self, path: &str) -> Result<Url> {
        self.base
            .join(path.trim_start_matches('/'))
            .map_err(|e| BridgeError::Other(format!("url {path}: {e}")))
    }

    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = self.url(path)?;
        self.call_url(method, url, body).await
    }

    /// Sends a request built fresh on each attempt (so a JSON body can be resent), retrying per
    /// [`retryable`]. Never logs the token — only the path, method, attempt and status/error.
    async fn send_with_retry(
        &self,
        method: &Method,
        url: &Url,
        path: &str,
        body: Option<&Value>,
        uncertain: &mut bool,
    ) -> Result<reqwest::Response> {
        let mut attempt: usize = 0;
        loop {
            attempt += 1;
            let mut req = self
                .http
                .request(method.clone(), url.clone())
                .bearer_auth(&self.token);
            if let Some(b) = body {
                req = req.json(b);
            }
            let outcome = req.send().await;
            let status = outcome.as_ref().ok().map(|r| r.status().as_u16());
            if may_have_applied(status) {
                *uncertain = true;
            }
            if attempt <= RETRY_DELAYS.len() && retryable(status) {
                match &outcome {
                    Ok(res) => tracing::warn!(
                        %method,
                        path,
                        attempt,
                        status = res.status().as_u16(),
                        "landau retrying"
                    ),
                    Err(e) => tracing::warn!(%method, path, attempt, error = %e, "landau retrying"),
                }
                tokio::time::sleep(RETRY_DELAYS[attempt - 1]).await;
                continue;
            }
            return outcome
                .map_err(|e| BridgeError::LandauUnreachable(e.without_url().to_string()));
        }
    }

    async fn call_url(&self, method: Method, url: Url, body: Option<&Value>) -> Result<Value> {
        self.call_url_tracked(method, url, body, &mut false).await
    }

    /// [`Self::call_url`], recording in `uncertain` whether any attempt may have been applied
    /// unseen — a body cut off after a success status counts, since the write landed.
    async fn call_url_tracked(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
        uncertain: &mut bool,
    ) -> Result<Value> {
        let path = url.path().to_string();
        let res = self
            .send_with_retry(&method, &url, &path, body, uncertain)
            .await?;
        let status = res.status();
        let text = res.text().await.map_err(|e| {
            *uncertain = true;
            BridgeError::LandauUnreachable(e.to_string())
        })?;
        tracing::debug!(%method, path, %status, "landau");
        let value: Value =
            serde_json::from_str(&text).unwrap_or(Value::String(text.chars().take(300).collect()));
        if status.is_success() {
            return Ok(value);
        }
        let message = message_of(&value);
        Err(match status {
            StatusCode::UNAUTHORIZED => BridgeError::LandauUnauthorized,
            StatusCode::FORBIDDEN => BridgeError::LandauForbidden(message),
            StatusCode::CONFLICT => BridgeError::DuplicateRow,
            _ => BridgeError::LandauRejected {
                status: status.as_u16(),
                body: message.chars().take(300).collect(),
            },
        })
    }

    /// One write, sent with the usual retries, answering whether any attempt may have landed.
    async fn write(&self, method: Method, path: &str, body: &Value) -> Sent<Value> {
        let mut uncertain = false;
        let result = match self.url(path) {
            Ok(url) => {
                self.call_url_tracked(method, url, Some(body), &mut uncertain)
                    .await
            }
            Err(e) => Err(e),
        };
        Sent { result, uncertain }
    }

    /// `GET /career/staff/memberships` — what the key's owner acts for.
    pub async fn memberships(&self) -> Result<Vec<Membership>> {
        let v = self
            .call(Method::GET, "/career/staff/memberships", None)
            .await?;
        let items = peel(&v)
            .get("items")
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|m| {
                Some(Membership {
                    business: s(m, "business")?,
                    name: s(m, "name"),
                    principal: s(m, "principal").unwrap_or_default(),
                    approved: m.get("approved").and_then(|a| a.as_bool()).unwrap_or(false),
                    stores: m
                        .get("stores")
                        .and_then(|st| st.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|st| {
                                    Some(Store {
                                        id: s(st, "id")?,
                                        name: s(st, "name"),
                                        kind: s(st, "type"),
                                        state: s(st, "state"),
                                        status: s(st, "status"),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                })
            })
            .collect())
    }

    /// `GET /career/stocks/shelf?store=&limit=100&skip=` (`deleted=true` for the trash view),
    /// paged to `total`.
    async fn shelf_paged(&self, store: &str, deleted: bool) -> Result<Vec<ShelfRow>> {
        self.shelf_query(store, deleted, None, &|_| false).await
    }

    /// The shelf paged to `total`, or until a page holds a row `until` accepts.
    async fn shelf_query(
        &self,
        store: &str,
        deleted: bool,
        narrow: Option<&Narrow<'_>>,
        until: &(dyn Fn(&ShelfRow) -> bool + Sync),
    ) -> Result<Vec<ShelfRow>> {
        let mut rows = Vec::new();
        let mut skip = 0usize;
        loop {
            let mut url = self.url("career/stocks/shelf")?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("store", store)
                    .append_pair("limit", &SHELF_PAGE.to_string())
                    .append_pair("skip", &skip.to_string());
                if deleted {
                    q.append_pair("deleted", "true");
                }
                if let Some(n) = narrow {
                    let term = shelf_term(n.term);
                    if !term.is_empty() {
                        q.append_pair("term", &term);
                    }
                    if let Some(c) = n.condition {
                        q.append_pair("condition", c);
                    }
                    if let Some(a) = n.authenticity {
                        q.append_pair("authenticity", a);
                    }
                }
            }
            let v = self.call_url(Method::GET, url, None).await?;
            let page = peel(&v);
            let items = page
                .get("items")
                .and_then(|i| i.as_array())
                .cloned()
                .unwrap_or_default();
            let total = page.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;
            rows.extend(items.iter().filter_map(ShelfRow::from_item));
            skip += SHELF_PAGE;
            if items.is_empty() || skip >= total || rows.iter().any(until) {
                break;
            }
        }
        Ok(rows)
    }

    pub async fn shelf(&self, store: &str) -> Result<Vec<ShelfRow>> {
        self.shelf_paged(store, false).await
    }

    /// The live row of `store` that `pick` accepts, read narrowed by a product name and the
    /// variant — the fresh read right before a write (plan 130 R-p). Landau matches `term` over
    /// the product's name, alias and brand, so `pick` still decides the row by id or product.
    /// Paging stops at the first page holding it.
    pub async fn shelf_find(
        &self,
        store: &str,
        narrow: &Narrow<'_>,
        pick: &(dyn Fn(&ShelfRow) -> bool + Sync),
    ) -> Result<Option<ShelfRow>> {
        let rows = self.shelf_query(store, false, Some(narrow), pick).await?;
        Ok(rows.into_iter().find(|r| pick(r)))
    }

    /// The seller's own trash — rows soft-deleted from this store (plan 26's "restore" side).
    /// Landau's uniqueness index on `(product, store, …)` still holds a removed row, so a second
    /// `attach` of the same tuple answers [`BridgeError::DuplicateRow`] until the row here is
    /// [`LandauClient::restore`]d — see the WRITE phase's 409 handling in `jobs::import::commit`.
    pub async fn shelf_deleted(&self, store: &str) -> Result<Vec<ShelfRow>> {
        self.shelf_paged(store, true).await
    }

    /// `PUT /career/stocks/:id/restore` — puts a soft-deleted row back on the shelf. The reply
    /// (the restored row) is ignored: the caller already has the row's fields from the trash read
    /// that found it, and a following `patch` sets what changed.
    pub(in crate::landau) async fn restore(&self, id: &str) -> Sent<()> {
        let sent = self
            .write(
                Method::PUT,
                &format!("/career/stocks/{id}/restore"),
                &json!({}),
            )
            .await;
        Sent {
            result: sent.result.map(|_| ()),
            uncertain: sent.uncertain,
        }
    }

    /// The seller's picker (spec §13): a case-insensitive substring match over `name`/`alias`/
    /// `brand` of every APPROVED definition, alphabetical, `limit` ≤ 100, with `total`.
    pub async fn registry_search(
        &self,
        term: &str,
        limit: usize,
        skip: usize,
    ) -> Result<RegistryPage> {
        let mut url = self.url("career/stocks/registry")?;
        url.query_pairs_mut()
            .append_pair("term", term)
            .append_pair("limit", &limit.clamp(1, 100).to_string())
            .append_pair("skip", &skip.to_string());
        let v = self.call_url(Method::GET, url, None).await?;
        let page = peel(&v);
        let total = page.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;
        let items = page
            .get("items")
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(RegistryPage {
            total,
            items: items
                .iter()
                .filter_map(|it| {
                    let p = it.get("product").unwrap_or(it);
                    Some(Candidate {
                        id: s(p, "id")?,
                        name: s(p, "name")?,
                        alias: s(p, "alias"),
                        brand: s(p, "brand"),
                        score: 0.0,
                    })
                })
                .collect(),
        })
    }

    /// `POST /career/stocks` — reply is the row, flat or enveloped. Only [`writer`] calls it
    /// (plan 130 R-l).
    pub(in crate::landau) async fn attach(&self, body: &AttachBody) -> Sent<ShelfRow> {
        let sent = self
            .write(Method::POST, "/career/stocks", &body.to_json())
            .await;
        row_reply(sent, 201)
    }

    /// `PATCH /career/stocks/:id` — the reply is the row, priced by Landau's rule when the body
    /// carried `cost` (plan 107); never send `price` here (it would stamp the row MANUAL). Only
    /// [`writer`] calls it (plan 130 R-l).
    pub(in crate::landau) async fn patch(&self, id: &str, body: &PatchBody) -> Sent<ShelfRow> {
        let sent = self
            .write(
                Method::PATCH,
                &format!("/career/stocks/{id}"),
                &body.to_json(),
            )
            .await;
        row_reply(sent, 200)
    }

    pub async fn pricing_rules(&self) -> Result<Vec<PricingRule>> {
        let v = self
            .call(Method::GET, "/career/pricing-rules", None)
            .await?;
        let items = peel(&v)
            .get("items")
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|r| {
                let props = r.get("props").unwrap_or(r);
                Some(PricingRule {
                    id: s(r, "id")?,
                    active: props
                        .get("active")
                        .or_else(|| r.get("active"))
                        .and_then(|a| a.as_bool())
                        .unwrap_or(false),
                    scope: s(props, "scope").or_else(|| s(r, "scope")),
                    basis: s(props, "basis").or_else(|| s(r, "basis")),
                    value: props
                        .get("value")
                        .or_else(|| r.get("value"))
                        .and_then(|x| x.as_f64()),
                })
            })
            .collect())
    }

    /// `POST /career/pricing-rules/reprice {stocks, commit: true, overwrite}` in chunks of fifty,
    /// priced from the authoritative store — no mirror wait (spec §14 f). Every existing id comes
    /// back; a deleted one is absent.
    pub async fn reprice_stocks(
        &self,
        ids: &[String],
        overwrite: bool,
    ) -> Result<Vec<RepricedRow>> {
        let mut rows = Vec::new();
        for chunk in reprice_chunks(ids) {
            let body = json!({"stocks": chunk, "commit": true, "overwrite": overwrite});
            let v = self
                .call(Method::POST, "/career/pricing-rules/reprice", Some(&body))
                .await?;
            let page = peel(&v);
            let items = page
                .get("rows")
                .and_then(|r| r.as_array())
                .cloned()
                .unwrap_or_default();
            rows.extend(items.iter().filter_map(|r| {
                Some(RepricedRow {
                    stock: s(r, "stock")?,
                    product: s(r, "product").unwrap_or_default(),
                    price: n(r, "price"),
                    next: n(r, "next"),
                    cost: n(r, "cost"),
                    rule: s(r, "rule"),
                    skipped: s(r, "skipped"),
                })
            }));
        }
        Ok(rows)
    }
}

/// A write's reply read as the row it wrote. A success without a readable row still landed, so
/// it is reported as uncertain: the intent stays open for the row to be read.
fn row_reply(sent: Sent<Value>, status: u16) -> Sent<ShelfRow> {
    let Sent { result, uncertain } = sent;
    match result {
        Ok(v) => match ShelfRow::from_item(peel(&v)) {
            Some(row) => Sent {
                result: Ok(row),
                uncertain,
            },
            None => Sent {
                result: Err(BridgeError::LandauRejected {
                    status,
                    body: "reply without id".into(),
                }),
                uncertain: true,
            },
        },
        Err(e) => Sent {
            result: Err(e),
            uncertain,
        },
    }
}

/// A shelf `term` within Landau's 100-character cap. A prefix of a name still matches that name
/// (the match is a substring), so a long name is cut, never dropped.
pub fn shelf_term(name: &str) -> String {
    name.trim()
        .chars()
        .take(100)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Raw shelf writes for the live suites' fixtures and clean-up, compiled only with the `live`
/// feature — never in a build a seller runs, where [`writer`] is the only way to a shelf.
#[cfg(feature = "live")]
pub mod fixture {
    use super::*;

    pub async fn attach(client: &LandauClient, body: &AttachBody) -> Result<ShelfRow> {
        client.attach(body).await.result
    }

    pub async fn patch(client: &LandauClient, id: &str, body: &PatchBody) -> Result<ShelfRow> {
        client.patch(id, body).await.result
    }

    /// An absolute count, for a fixture or clean-up only — the path a seller's hand edit takes.
    /// A build a seller runs has no way to send this (plan 140: `PatchBody` carries no inventory).
    pub async fn set_inventory(
        client: &LandauClient,
        id: &str,
        inventory: i64,
    ) -> Result<ShelfRow> {
        let sent = client
            .write(
                Method::PATCH,
                &format!("/career/stocks/{id}"),
                &json!({"inventory": inventory}),
            )
            .await;
        let v = sent.result?;
        ShelfRow::from_item(peel(&v)).ok_or_else(|| BridgeError::LandauRejected {
            status: 200,
            body: "reply without id".into(),
        })
    }

    /// A row out of the trash (a staged row an earlier run removed: Landau's index still holds it).
    pub async fn restore(client: &LandauClient, id: &str) -> Result<()> {
        client.restore(id).await.result
    }

    pub async fn delete(client: &LandauClient, id: &str) -> Result<()> {
        client
            .call(Method::DELETE, &format!("/career/stocks/{id}"), None)
            .await
            .map(|_| ())
    }
}

pub const REPRICE_STOCKS_MAX: usize = 50;

/// `reprice {stocks}` takes at most fifty ids (plan 107).
pub fn reprice_chunks(ids: &[String]) -> Vec<Vec<String>> {
    ids.chunks(REPRICE_STOCKS_MAX).map(|c| c.to_vec()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_policy_covers_transport_errors_408_429_and_5xx_only() {
        assert!(retryable(None));
        assert!(retryable(Some(408)));
        assert!(retryable(Some(429)));
        assert!(retryable(Some(500)));
        assert!(retryable(Some(502)));
        assert!(!retryable(Some(200)));
        assert!(!retryable(Some(400)));
        assert!(!retryable(Some(401)));
        assert!(!retryable(Some(403)));
        assert!(!retryable(Some(404)));
    }

    #[test]
    fn peels_the_data_envelope_only_when_present() {
        let enveloped = serde_json::json!({"data": {"id": "1"}});
        let flat = serde_json::json!({"id": "2"});
        assert_eq!(peel(&enveloped)["id"], "1");
        assert_eq!(peel(&flat)["id"], "2");
    }

    #[test]
    fn shelf_rows_read_price_source_and_variant() {
        let item = serde_json::json!({
            "stock": {"id": "s1", "product": "p1", "store": "st", "inventory": 3, "price": 173000.0, "cost": 150000,
                      "condition": "NEW", "authenticity": "ORIGINAL", "priced": {"source": "RULE", "rule": "r1"}},
            "product": {"id": "p1", "name": "لنت جلو"}
        });
        let row = ShelfRow::from_item(&item).unwrap();
        assert_eq!(row.id, "s1");
        assert_eq!(row.price, Some(173000));
        assert_eq!(row.cost, Some(150000));
        assert_eq!(row.price_source.as_deref(), Some("RULE"));
        assert_eq!(row.product_name.as_deref(), Some("لنت جلو"));
        assert_eq!(row.authenticity.as_deref(), Some("ORIGINAL"));
    }

    #[test]
    fn attach_body_is_what_landau_expects() {
        let body = AttachBody {
            product: "p".into(),
            store: "s".into(),
            inventory: 2,
            cost: 1100,
            price: 2000,
            authenticity: Authenticity::Fake,
        };
        let v = serde_json::to_value(body.to_json()).unwrap();
        assert_eq!(v["type"], "NORMAL");
        assert_eq!(v["condition"], "NEW");
        assert_eq!(v["authenticity"], "FAKE");
        assert_eq!(v["price"], 2000, "the provisional price, not the cost");
        assert_eq!(v["cost"], 1100);
        assert_eq!(v["inventory"], 2);
    }

    #[test]
    fn registry_page_reads_the_picker_shape() {
        let v = serde_json::json!({"items": [{"product": {"id": "p1", "name": "سیبک فرمان پراید", "alias": "سیبک | جعبه فرمان", "brand": "امیرنیا"}, "held": []}], "total": 14, "limit": 100, "skip": 0});
        let page = peel(&v);
        let total = page.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;
        assert_eq!(total, 14);
        let p = page["items"][0].get("product").unwrap();
        assert_eq!(s(p, "id").as_deref(), Some("p1"));
        assert_eq!(s(p, "brand").as_deref(), Some("امیرنیا"));
    }

    #[test]
    fn message_of_reads_plain_text_bodies_without_json_quoting_and_json_message_field() {
        let plain = Value::String("Service Unavailable".into());
        assert_eq!(message_of(&plain), "Service Unavailable");

        let enveloped = serde_json::json!({"message": "limit must not be greater than 100"});
        assert_eq!(message_of(&enveloped), "limit must not be greater than 100");
    }

    #[test]
    fn patch_body_never_carries_price_or_inventory() {
        let v = PatchBody { cost: Some(1200) }.to_json();
        assert!(v.get("price").is_none());
        assert!(
            v.get("inventory").is_none(),
            "plan 140: a quantity never travels in a PATCH"
        );
        assert_eq!(v["cost"], 1200);
        assert!(PatchBody { cost: None }
            .to_json()
            .as_object()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_write_reply_carries_the_rule_price_and_provenance() {
        // the PATCH reply measured live on 2026-09-15 (plan 107)
        let reply: Value = serde_json::from_str(
            r#"{"id":"6aa9","product":"6aa1","store":"6aa6","inventory":0,"price":2300000,"cost":2000000,
            "priced":{"cost":2000000,"cost_source":"SELLER","cost_at":"2026-09-15T18:01:25.469Z","source":"RULE","rule":"6aa7","at":"2026-09-15T18:01:25.478Z"},
            "condition":"NEW","authenticity":"ORIGINAL","type":"NORMAL"}"#,
        )
        .unwrap();
        let row = ShelfRow::from_item(&reply).unwrap();
        assert_eq!((row.price, row.cost), (Some(2_300_000), Some(2_000_000)));
        assert_eq!(row.price_source.as_deref(), Some("RULE"));
        assert!(row.brand.is_none(), "a raw row has no product object");
        let shelf_item: Value = serde_json::from_str(
            r#"{"stock":{"id":"s","product":"p","price":1,"cost":1},"product":{"id":"p","name":"سیبک","brand":"امیرنیا"}}"#,
        )
        .unwrap();
        let row = ShelfRow::from_item(&shelf_item).unwrap();
        assert_eq!(row.brand.as_deref(), Some("امیرنیا"));
        assert_eq!(row.product_name.as_deref(), Some("سیبک"));
    }

    #[test]
    fn attach_sends_the_provisional_price_and_reprice_bodies_are_chunked_by_fifty() {
        let body = AttachBody {
            product: "p".into(),
            store: "s".into(),
            inventory: 3,
            cost: 1_000_000,
            price: 1_150_000,
            authenticity: Authenticity::Original,
        };
        assert_eq!(body.to_json()["price"], 1_150_000);
        assert_eq!(body.to_json()["cost"], 1_000_000);
        let ids: Vec<String> = (0..120).map(|i| format!("id{i}")).collect();
        let chunks = reprice_chunks(&ids);
        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            [50, 50, 20]
        );
    }
}
