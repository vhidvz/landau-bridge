-- Plan 140 (LND-644): the bridge adopts Landau's stock receipt. A quantity import no longer
-- writes an absolute count; it sends one receipt per supplier invoice line, applied at most once
-- by its key. These columns are what the new paths read and leave behind.

-- How a transferred line got onto the shelf: 'overwrite' (a build before this plan, which wrote an
-- absolute count) or 'receipt' (this build). NULL only between the upgrade and the first open's
-- marking; [`Db::mark_overwrite_imports`] fills every existing row with 'overwrite', and a
-- quantity import refuses to run while any NULL is left.
ALTER TABLE invoice_imports ADD COLUMN applied_by TEXT;

-- A RECEIPT intent is settled by reading this key back from Landau (reconcile.rs), not by
-- comparing the row: a concurrent sale moves the row without touching the receipt.
ALTER TABLE write_intents ADD COLUMN receipt_key TEXT;

-- The transfer keys a quantity item sent, each with the reply it got: [{"key", "applied",
-- "shortfall", "replayed"}] — the audit's record of every receipt (plan 140 task 3).
ALTER TABLE job_items ADD COLUMN receipt_keys_json TEXT;
