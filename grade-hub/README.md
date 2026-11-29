# Grade Hub

scraper/ (Python, Render cron) -> POST /ingest -> hub/ (Rust, Render web) -> blue dashboard

- **Dedupe:** every result/planner item has a stable id. Identical copy = skipped, changed = updated,
  new = added. Planner items that vanish from the fetched window (moved/deleted) are removed.
- **Special cases:** letter marks S/O/V/G/U (see screenshots) are mapped to 20/40/60/80/100 so they share
  one average + median with point marks; change with `LETTER_SCALE`. Rubric projects get one entry per goal.
- **Speed:** stats are precomputed on ingest, `/api/data` is one cached JSON clone, gzip on, no external
  JS/fonts/CDN in the page.
- **Safety:** `/ingest` needs `INGEST_TOKEN`; dashboard needs `DASH_PASSWORD` (any username).

Local test: `python scraper/scraper.py --dry-run` prints what would be sent.
Run hub: `cd hub && INGEST_TOKEN=x DASH_PASSWORD=y cargo run --release`
