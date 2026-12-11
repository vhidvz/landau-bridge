//! Whole-flow test against the real Barezpakhsh and the running Landau (feature `live`).
//! Env: LND_API_URL, LND_APT_TOKEN, LND_STORE, BAREZ_USER, BAREZ_PASS.
#![cfg(feature = "live")]

use landau_bridge_lib::db::Db;
use landau_bridge_lib::domain::ImportMode;
use landau_bridge_lib::inspect;
use landau_bridge_lib::jobs::import::{self, ImportParams, Outcome};
use landau_bridge_lib::jobs::pricing::floor_price;
use landau_bridge_lib::jobs::{refresh, JobCtx, Services};
use landau_bridge_lib::landau::{fixture, LandauClient};
use landau_bridge_lib::matching::gate::Verdict;
use landau_bridge_lib::secrets::SecretStore;
use landau_bridge_lib::settings::{Settings, SettingsPatch, SUPPLIER_ID};
use landau_bridge_lib::supplier;

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// The shelf's projected count for one row — a mirror read, which can trail the write by seconds
/// ([read-after-write](../../../../.claude/rules/real-world-platform.md)).
async fn shelf_inventory(landau: &LandauClient, store: &str, stock: &str) -> i64 {
    landau
        .shelf(store)
        .await
        .expect("shelf")
        .into_iter()
        .find(|r| r.id == stock)
        .unwrap_or_else(|| panic!("row {stock} on the shelf"))
        .inventory
}

/// That count once the projection catches the write, polled rather than slept on; the last value
/// after ~15 s when it never does.
async fn wait_for_inventory(landau: &LandauClient, store: &str, stock: &str, want: i64) -> i64 {
    let mut last = shelf_inventory(landau, store, stock).await;
    for _ in 0..30 {
        if last == want {
            return last;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        last = shelf_inventory(landau, store, stock).await;
    }
    last
}

/// Resolve a paused review the way a seller in a hurry would: the top candidate of the first
/// `picks` items is accepted (a USER decision, persisted), every other item is left in REVIEW so
/// `commit` skips it and the next run asks again.
fn accept_top_candidates(db: &Db, svc: &Services, job_id: i64, picks: usize) {
    let kept = svc
        .snapshot
        .latest()
        .expect("MATCH keeps its registry read");
    let mut accepted = 0usize;
    for item in db
        .job_items(job_id)
        .unwrap()
        .into_iter()
        .filter(|i| i.status == "REVIEW")
    {
        if accepted >= picks {
            break;
        }
        let Some(top) = item
            .candidates
            .as_ref()
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .cloned()
        else {
            continue;
        };
        let id = top["candidate"]["id"].as_str().unwrap().to_string();
        // the review screen's own path (`review_decide`): judged by the core, and a conflict
        // confirmed with exactly the reasons the second confirm shows (R-d)
        let judged = inspect::judge_pick(
            &kept.registry,
            &item.name,
            &item.code,
            &id,
            svc.settings.threshold,
        )
        .unwrap();
        let shown = match &judged.verdict {
            Verdict::Write => None,
            Verdict::ConfirmThenWrite(r) | Verdict::Review(r) => {
                let refused = import::pick(db, &item, &judged, None, None).unwrap_err();
                assert_eq!(refused.kind(), "ConfirmRequired", "{refused:?}");
                eprintln!("  #{}: confirming {} reason(s)", item.id, r.len());
                Some(r.clone())
            }
        };
        import::pick(db, &item, &judged, shown.as_deref(), None).unwrap();
        accepted += 1;
    }
}

#[tokio::test]
async fn zero_import_then_refresh_round_trip() {
    let (Some(url), Some(token), Some(store), Some(user), Some(pass)) = (
        env("LND_API_URL"),
        env("LND_APT_TOKEN"),
        env("LND_STORE"),
        env("BAREZ_USER"),
        env("BAREZ_PASS"),
    ) else {
        eprintln!("skipped: live env not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("bridge.sqlite")).unwrap();
    let secrets = SecretStore::file_only(dir.path());
    Settings::save(
        &db,
        &secrets,
        &SettingsPatch {
            landau_url: Some(url.clone()),
            landau_token: Some(token.clone()),
            store: Some(store.clone()),
            supplier_user: Some(user.clone()),
            supplier_password: Some(pass.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let settings = Settings::load(&db, &secrets).unwrap();
    let services = || Services {
        landau: LandauClient::new(&url, &token).unwrap(),
        supplier: supplier::open(SUPPLIER_ID, settings.require_supplier().unwrap()).unwrap(),
        settings: settings.clone(),
        snapshot: Default::default(),
    };

    // ---- import, zero mode, three invoices
    let job_id = db
        .create_job("IMPORT", Some("ZERO"), None, &store, false)
        .unwrap();
    let ctx = JobCtx {
        db: db.clone(),
        app: None,
        job_id,
        cancel: Default::default(),
    };
    let svc = services();
    let outcome = import::start(
        &ctx,
        &svc,
        &ImportParams {
            mode: ImportMode::Zero,
            since: None,
            fetch_since_only: settings.fetch_since_only,
            fetch_limit: Some(3),
        },
    )
    .await
    .expect("import start");

    if let Outcome::Review(n) = outcome {
        eprintln!(
            "{n} item(s) in review; accepting the top candidate of the first, deferring the rest"
        );
        accept_top_candidates(&db, &svc, job_id, 1);
        import::commit(&ctx, &svc).await.expect("import commit");
    }
    // as the command layer's `spawn` does: one job at a time holds until the job is finished
    ctx.finish(&Ok(()), "REPORT");
    let detail = db.job_detail(job_id).unwrap();
    let done: Vec<_> = detail.items.iter().filter(|i| i.status == "DONE").collect();
    for i in &done {
        eprintln!(
            "DONE code={} cost={:?} price_after={:?} verdict={:?}",
            i.code, i.cost, i.price_after, i.reprice_verdict
        );
    }
    assert!(
        !done.is_empty(),
        "at least one row reached the shelf: {:?}",
        detail
            .items
            .iter()
            .map(|i| (&i.status, &i.error_kind))
            .collect::<Vec<_>>()
    );
    assert!(done
        .iter()
        .all(|i| i.stock_id.is_some() && i.cost.is_some()));
    assert!(
        done.iter()
            .all(|i| i.qty_after == Some(0) || i.action.as_deref() == Some("PATCH")),
        "zero mode"
    );
    assert!(detail.events.iter().any(|e| e.phase == "REPRICE"));
    // Plan 107 / spec §14 e–f: every write is priced by the fixture's 15 % SHELF rule (rounding
    // 1 000). The rule rounds to the *nearest* 1 000 while the bridge's provisional floor rounds
    // up, so a fresh row's final price is the rule's — within half a step of cost × 1.15 — and not
    // necessarily `floor_price(cost, 15)` (plan 130 PI-14: 909 700 → 1 046 000, the floor 1 047 000).
    for i in &done {
        let cost = i.cost.expect("costed");
        let price = i
            .price_after
            .expect("the write reply and the reprice both carry a price");
        assert!(i.available.is_some(), "availability is recorded");
        if i.action.as_deref() == Some("ATTACH") {
            let by_rule = cost as f64 * 1.15;
            assert!(
                (price as f64 - by_rule).abs() <= 500.0 && price <= floor_price(cost, 15.0),
                "code={} cost={cost} price={price}: Landau's rule priced the attach, not the provisional floor",
                i.code
            );
        }
        assert!(
            price % 1000 == 0 && price >= cost,
            "price={price} cost={cost}"
        );
        if let Some(next) = i
            .reprice_verdict
            .as_deref()
            .and_then(|v| v.strip_prefix("REPRICED:"))
            .and_then(|n| n.parse::<i64>().ok())
        {
            assert_eq!(i.price_after, Some(next), "REPRICED price_after == next");
        }
    }
    assert!(
        !detail
            .events
            .iter()
            .any(|e| e.message.contains("زیر حداقل سود")),
        "a 15 % rule against a 15 % minimum never trips the margin audit"
    );

    // ---- refresh
    let job_id = db.create_job("REFRESH", None, None, &store, false).unwrap();
    let ctx = JobCtx {
        db: db.clone(),
        app: None,
        job_id,
        cancel: Default::default(),
    };
    let svc = services();
    refresh::run(&ctx, &svc).await.expect("refresh");
    ctx.finish(&Ok(()), "REPORT");
    let detail = db.job_detail(job_id).unwrap();
    let refreshed: Vec<_> = detail
        .items
        .iter()
        .filter(|i| !i.code.is_empty() && i.status == "DONE")
        .collect();
    assert!(!refreshed.is_empty(), "linked rows were refreshed");
    for i in &refreshed {
        assert!(i.price_after.is_some(), "code={}: a final price", i.code);
        let verdict = i.reprice_verdict.as_deref().unwrap_or("");
        assert!(
            verdict == "UNCHANGED"
                || verdict.starts_with("REPRICED:")
                || verdict == "SKIPPED:MANUAL",
            "code={}: verdict {verdict}",
            i.code
        );
    }

    // ---- cleanup: soft-delete rows this test attached
    let landau = LandauClient::new(&url, &token).unwrap();
    for item in db
        .job_items(job_id - 1)
        .unwrap()
        .iter()
        .filter(|i| i.action.as_deref() == Some("ATTACH"))
    {
        if let Some(id) = &item.stock_id {
            let _ = fixture::delete(&landau, id).await;
        }
    }
}

/// Spec §7.3: quantity addition is guarded per `(invoice, code)` line — a second run over the
/// same invoices must not add the same quantities again.
#[tokio::test]
async fn quantity_import_is_idempotent_across_runs() {
    let (Some(url), Some(token), Some(store), Some(user), Some(pass)) = (
        env("LND_API_URL"),
        env("LND_APT_TOKEN"),
        env("LND_STORE"),
        env("BAREZ_USER"),
        env("BAREZ_PASS"),
    ) else {
        eprintln!("skipped: live env not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("bridge.sqlite")).unwrap();
    let secrets = SecretStore::file_only(dir.path());
    Settings::save(
        &db,
        &secrets,
        &SettingsPatch {
            landau_url: Some(url.clone()),
            landau_token: Some(token.clone()),
            store: Some(store.clone()),
            supplier_user: Some(user.clone()),
            supplier_password: Some(pass.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let settings = Settings::load(&db, &secrets).unwrap();
    let services = || Services {
        landau: LandauClient::new(&url, &token).unwrap(),
        supplier: supplier::open(SUPPLIER_ID, settings.require_supplier().unwrap()).unwrap(),
        settings: settings.clone(),
        snapshot: Default::default(),
    };
    const SINCE: &str = "1390/01/01";
    let run = |fetch_limit: usize, picks: usize| {
        let db = db.clone();
        let store = store.clone();
        let settings = settings.clone();
        let svc = services();
        async move {
            let job_id = db
                .create_job("IMPORT", Some("QUANTITY"), Some(SINCE), &store, false)
                .unwrap();
            let ctx = JobCtx {
                db: db.clone(),
                app: None,
                job_id,
                cancel: Default::default(),
            };
            let outcome = import::start(
                &ctx,
                &svc,
                &ImportParams {
                    mode: ImportMode::Quantity,
                    since: Some(SINCE.into()),
                    fetch_since_only: settings.fetch_since_only,
                    fetch_limit: Some(fetch_limit),
                },
            )
            .await
            .expect("import start");
            if let Outcome::Review(n) = outcome {
                eprintln!(
                    "run #{job_id}: {n} item(s) in review; accepting {picks}, deferring the rest"
                );
                accept_top_candidates(&db, &svc, job_id, picks);
                import::commit(&ctx, &svc).await.expect("import commit");
            }
            ctx.finish(&Ok(()), "REPORT");
            job_id
        }
    };

    // ---- run 1: the two oldest invoices, quantities added to the shelf
    let first = run(2, 3).await;
    let detail1 = db.job_detail(first).unwrap();
    let done1: Vec<_> = detail1
        .items
        .iter()
        .filter(|i| i.status == "DONE")
        .cloned()
        .collect();
    for i in &done1 {
        eprintln!(
            "run 1 DONE code={} qty={} action={:?} qty_before={:?} qty_after={:?} stock={:?}",
            i.code, i.qty, i.action, i.qty_before, i.qty_after, i.stock_id
        );
    }
    assert!(
        done1.iter().any(|i| i.qty_after.unwrap_or(0) > 0),
        "at least one quantity landed on the shelf: {:?}",
        detail1
            .items
            .iter()
            .map(|i| (&i.code, &i.status, &i.error_kind))
            .collect::<Vec<_>>()
    );
    // Plan 140: every quantity write is a receipt, relative to the row as Landau found it —
    // `qty_before` is the receipt's own `before`, so a restored row keeps its count instead of
    // being reset (R-5). A net negative is floored by Landau, not by the bridge. A receipt already
    // on record under its key replays and moves nothing (a second run of this test on one store
    // meets its own keys); one that applied moves the row by Landau's `applied`.
    for i in &done1 {
        assert_eq!(
            i.action.as_deref(),
            Some("RECEIPT"),
            "{}: a quantity write is a receipt",
            i.code
        );
        let keys = i
            .receipt_keys
            .as_ref()
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            !keys.is_empty(),
            "{}: the write records its receipt keys",
            i.code
        );
        let moved: i64 = keys
            .iter()
            .map(|k| {
                if k["replayed"].as_bool().unwrap_or(false) {
                    0
                } else {
                    k["applied"].as_i64().unwrap_or(0)
                }
            })
            .sum();
        assert_eq!(
            i.qty_after,
            Some(i.qty_before.unwrap_or(0) + moved),
            "{}: the row moved by the receipts that applied, and by nothing a replay re-sent",
            i.code
        );
        if keys
            .iter()
            .all(|k| !k["replayed"].as_bool().unwrap_or(false))
        {
            let floored: i64 = keys
                .iter()
                .map(|k| k["shortfall"].as_i64().unwrap_or(0))
                .sum();
            assert_eq!(
                moved,
                i.qty + floored,
                "{}: a transfer that applied moved the bought units, less what Landau floored",
                i.code
            );
        }
    }

    // ---- plan 140's live half: each transfer is on record under its key; the same key replays
    // and moves nothing; and a receipt adds to an external movement (a till sale) rather than
    // erasing it.
    let landau = LandauClient::new(&url, &token).unwrap();
    for i in &done1 {
        let keys = i
            .receipt_keys
            .as_ref()
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            !keys.is_empty(),
            "{}: the write records its receipt keys",
            i.code
        );
        let stock_id = i.stock_id.clone().expect("written");
        for k in keys {
            let key = k["key"].as_str().expect("a key");
            let found = landau_bridge_lib::landau::receipts::get(&landau, key, &store)
                .await
                .expect("the key read answers")
                .unwrap_or_else(|| panic!("{key}: the receipt is on record"));
            assert_eq!(found.stock, stock_id, "{key}: the row it moved");
            assert_eq!(
                Some(found.applied),
                k["applied"].as_i64(),
                "{key}: the reply the item recorded"
            );
            // the row the item's write left, once the projection catches it: the reply's figure is
            // the row, and a replay must not move it
            let before =
                wait_for_inventory(&landau, &store, &stock_id, i.qty_after.unwrap_or(0)).await;
            let parts: Vec<&str> = key.split(':').collect();
            assert!(parts.len() >= 3, "{key}");
            let body = landau_bridge_lib::landau::receipts::ReceiptBody {
                key: key.to_string(),
                quantity: found.quantity,
                cost: found.cost,
                source: landau_bridge_lib::landau::receipts::ReceiptSource {
                    supplier: parts[0].into(),
                    invoice: parts[1].into(),
                    code: parts[2].into(),
                    line: parts.get(3).map(|s| s.to_string()),
                },
            };
            match landau_bridge_lib::landau::receipts::send(
                &landau,
                &store,
                &stock_id,
                &body,
                &landau_bridge_lib::landau::receipts::ReceiptRetry::default(),
            )
            .await
            {
                landau_bridge_lib::landau::receipts::ReceiptSend::Applied(reply) => {
                    assert!(reply.replayed, "{key}: a resend replays");
                    // the reply carries the row after the receipt; the shelf projection can trail it
                    if let Some(stock) = reply.stock.as_ref() {
                        assert_eq!(stock.inventory, before, "{key}: a replay moves nothing");
                    }
                }
                // A lost reply on the resend is settled by the key read (R-7), which is the same
                // answer: the record names this transfer, once, and the row below does not move.
                // The first live drive met this when the platform's saga service died mid-run
                // (2026-12-11), and demanding a POST answer made a correct outcome a failure.
                landau_bridge_lib::landau::receipts::ReceiptSend::Reconciled(again) => {
                    assert_eq!(again.key, key, "{key}: the key read names the transfer");
                    assert_eq!(again.stock, stock_id, "{key}: the row it moved");
                    assert_eq!(
                        again.applied, found.applied,
                        "{key}: the same transfer once"
                    );
                }
                other => panic!("{key}: {other:?}"),
            }
            let after = wait_for_inventory(&landau, &store, &stock_id, before).await;
            assert_eq!(after, before, "{key}: a replay moves nothing");
        }
        // a till sale between receipts (emulated with the fixture's absolute write) is not erased:
        // the next receipt is relative to the row it finds. A per-run key keeps the leg re-runnable
        // on a store this test has already transferred to.
        let row_inventory =
            wait_for_inventory(&landau, &store, &stock_id, i.qty_after.unwrap_or(0)).await;
        if row_inventory > 0 {
            fixture::set_inventory(&landau, &stock_id, row_inventory - 1)
                .await
                .expect("the emulated sale");
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("a clock")
                .as_millis();
            let run = format!("p140live{nonce}");
            let body = landau_bridge_lib::landau::receipts::ReceiptBody {
                key: format!("barezpakhsh:{run}:{}", i.code),
                quantity: 1,
                cost: None,
                source: landau_bridge_lib::landau::receipts::ReceiptSource {
                    supplier: "barezpakhsh".into(),
                    invoice: run,
                    code: i.code.clone(),
                    line: None,
                },
            };
            match landau_bridge_lib::landau::receipts::send(
                &landau,
                &store,
                &stock_id,
                &body,
                &landau_bridge_lib::landau::receipts::ReceiptRetry::default(),
            )
            .await
            {
                landau_bridge_lib::landau::receipts::ReceiptSend::Applied(reply) => {
                    assert_eq!(reply.receipt.applied, 1);
                    // the reply is the row after the receipt: the sale's −1 plus this +1
                    if let Some(stock) = reply.stock.as_ref() {
                        assert_eq!(
                            stock.inventory, row_inventory,
                            "{}: the sale's −1 survives the receipt's +1",
                            i.code
                        );
                    }
                }
                other => panic!("{}: {other:?}", i.code),
            }
            let after = wait_for_inventory(&landau, &store, &stock_id, row_inventory).await;
            assert_eq!(
                after, row_inventory,
                "{}: the sale's −1 survives the receipt's +1",
                i.code
            );
        }
    }

    // ---- run 2: same window, nothing new fetched (a capped fetch would continue with the next
    // invoices, whose lines legitimately add to the same codes); every line of run 1's written
    // items is guarded, so they must not be counted again.
    let second = run(0, 0).await;
    let detail2 = db.job_detail(second).unwrap();
    let guarded = db
        .list_errors(1000)
        .unwrap()
        .into_iter()
        .any(|e| e.job_id == Some(second) && e.kind == "InvoiceAlreadyImported")
        || detail2.events.iter().any(|e| {
            e.level == "WARN"
                && e.detail
                    .as_ref()
                    .and_then(|d| d.get("invoice_ids"))
                    .and_then(|v| v.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
                && e.message.contains("قبلاً منتقل شده")
        });
    assert!(
        guarded,
        "run 2 warns InvoiceAlreadyImported: {:?}",
        detail2
            .events
            .iter()
            .map(|e| (&e.level, &e.message))
            .collect::<Vec<_>>()
    );
    for i in &done1 {
        match detail2.items.iter().find(|j| j.code == i.code) {
            None => {}
            Some(j) => assert!(
                j.status == "SKIPPED" || j.qty_after == i.qty_after,
                "{}: run 2 must not add again (run 1 {:?}, run 2 {:?}/{:?})",
                i.code,
                i.qty_after,
                j.status,
                j.qty_after
            ),
        }
    }
    // the shelf itself, after run 2, still shows run 1's figures
    let landau = LandauClient::new(&url, &token).unwrap();
    let shelf = landau.shelf(&store).await.expect("shelf");
    for i in &done1 {
        let stock_id = i.stock_id.as_deref().unwrap();
        let row = shelf
            .iter()
            .find(|r| r.id == stock_id)
            .unwrap_or_else(|| panic!("{}: row {stock_id} still on the shelf", i.code));
        assert_eq!(
            Some(row.inventory),
            i.qty_after,
            "{}: shelf inventory unchanged by run 2",
            i.code
        );
    }

    // ---- cleanup: put each row's count back to what the receipt found (a receipt is relative),
    // and soft-delete the rows the runs attached or restored, so the fixture store is left where it
    // was found. A quantity write's item action is `RECEIPT` even when its row was attached first,
    // so the attached rows are read from their ATTACH intents rather than the item action.
    for job_id in [first, second] {
        let detail = db.job_detail(job_id).unwrap();
        let restored: Vec<i64> = detail
            .events
            .iter()
            .filter(|e| e.level == "INFO" && e.message.contains("بازیابی"))
            .filter_map(|e| e.detail.as_ref()?.get("item_id")?.as_i64())
            .collect();
        let attached: Vec<String> = db
            .with(|c| {
                let mut st = c.prepare(
                    "SELECT DISTINCT stock_id FROM write_intents
                     WHERE job_id = ?1 AND verb = 'ATTACH' AND status = 'LANDED'
                       AND stock_id IS NOT NULL",
                )?;
                let rows: Vec<String> = st
                    .query_map([job_id], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })
            .unwrap_or_default();
        for item in detail.items.iter().filter(|i| i.status == "DONE") {
            let Some(id) = &item.stock_id else { continue };
            if restored.contains(&item.id) || attached.contains(id) {
                let _ = fixture::delete(&landau, id).await;
                continue;
            }
            let _ = fixture::set_inventory(&landau, id, item.qty_before.unwrap_or(0)).await;
        }
    }
}
