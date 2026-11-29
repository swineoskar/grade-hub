"""Smartschool -> Grade Hub scraper. Runs as a Render cron job.

Logs in with the `smartschool` package, reads results + planner, normalises the
special cases (letter marks S/O/V/G/U, rubric projects with per-goal marks) and
POSTs everything to the Rust service, which de-duplicates against earlier copies.

Env vars:
  SMARTSCHOOL_USERNAME / _PASSWORD / _MAIN_URL / _MFA   (smartschool EnvCredentials)
  INGEST_URL     e.g. https://grade-hub.onrender.com/ingest
  INGEST_TOKEN   shared secret, same value as on the Rust service
  LETTER_SCALE   optional, e.g. "S=20,O=40,V=60,G=80,U=100" (letter -> percent)
  PLANNER_DAYS_BACK / PLANNER_DAYS_AHEAD  optional, default 1 / 45

Use `python scraper.py --dry-run` to print the payload instead of sending it.
"""
from __future__ import annotations

import json
import logging
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta
from zoneinfo import ZoneInfo

import requests
from requests.adapters import HTTPAdapter
from urllib3.util.retry import Retry
from smartschool import EnvCredentials, PlannedElements, ResultType, Results, Smartschool

log = logging.getLogger("scraper")
TZ = ZoneInfo("Europe/Brussels")

# Letter marks (see the "Sterk onvoldoende / Onvoldoende / Voldoende / Goed / Uitmuntend"
# overview) are mapped onto 0-100 so they can share one average and median with point-based marks.
DEFAULT_SCALE = {"S": 20.0, "O": 40.0, "V": 60.0, "G": 80.0, "U": 100.0}


def load_scale() -> dict[str, float]:
    raw = os.getenv("LETTER_SCALE", "").strip()
    if not raw:
        return DEFAULT_SCALE
    scale = {}
    for part in raw.split(","):
        k, _, v = part.partition("=")
        scale[k.strip().upper()] = float(v)
    return scale


SCALE = load_scale()


def read_graphic(g) -> dict:
    """Turn any Smartschool result graphic into {kind,label,description,score_pct,points,total}."""
    kind = getattr(g, "type", None)
    desc = str(getattr(g, "description", "") or "")
    value = getattr(g, "value", None)

    if kind == "percentage":  # e.g. 7/10
        points = total = None
        try:
            points, total = g.achieved_points, g.total_points
        except Exception:  # description not in "a/b" form
            pass
        return dict(kind="points", label=desc or f"{value}%", description=desc,
                    score_pct=float(value), points=points, total=total)

    if kind == "text":  # e.g. "G." = Goed
        letter = str(value or "").strip().rstrip(".").upper()
        if letter in SCALE:
            return dict(kind="letter", label=f"{letter}.", description=desc,
                        score_pct=SCALE[letter], points=None, total=None)
        return dict(kind="text", label=str(value or ""), description=desc,
                    score_pct=None, points=None, total=None)

    return dict(kind="icon", label=str(value or "-"), description=desc,
                score_pct=None, points=None, total=None)  # icon graphics carry no score


def result_to_grades(r) -> list[dict]:
    if r.deleted or not r.is_published:
        return []
    base = dict(course=r.courses[0].name if r.courses else "Onbekend",
                date=r.date.isoformat(), counts=bool(r.does_count))
    own = read_graphic(r.graphic)
    out = [{**base, "id": r.identifier, "name": r.name, **own}]

    if r.type != ResultType.NORMAL:  # projects: one extra mark per goal
        goals = r.details.project_goals if r.details else []  # lazy-loads details (1 request)
        for i, pg in enumerate(goals, 1):
            g = read_graphic(pg.graphic)
            out.append({**base, "id": f"{r.identifier}:{pg.goal.goal_id}",
                        "name": f"{r.name} (doel {i})", **g,
                        # if the project already has an overall mark, don't count goals twice
                        "counts": base["counts"] and own["score_pct"] is None})
    return out


def collect_grades(session) -> list[dict]:
    results = list(Results(session))
    with ThreadPoolExecutor(max_workers=6) as pool:  # only projects do extra requests
        batches = pool.map(result_to_grades, results)
        return [g for batch in batches for g in batch]


def collect_planner(session, start: datetime, end: datetime) -> list[dict]:
    items = []
    for el in PlannedElements(session, from_date=start, till_date=end):
        items.append(dict(
            id=str(el.id),
            name=el.name or (el.courses[0].name if el.courses else "Zonder titel"),
            course=el.courses[0].name if el.courses else "",
            kind=(el.assignment_type.name if el.assignment_type else el.planned_element_type),
            start=el.period.date_time_from.isoformat(),
            end=el.period.date_time_to.isoformat(),
            deadline=bool(el.period.deadline),
            whole_day=bool(el.period.whole_day),
        ))
    return items


def post(payload: dict) -> dict:
    http = requests.Session()
    # Free Render web services sleep; retries cover the cold start.
    http.mount("https://", HTTPAdapter(max_retries=Retry(
        total=5, backoff_factor=3, status_forcelist=(502, 503, 504), allowed_methods=None)))
    r = http.post(os.environ["INGEST_URL"], json=payload, timeout=60,
                  headers={"Authorization": f"Bearer {os.environ['INGEST_TOKEN']}"})
    r.raise_for_status()
    return r.json()


def main() -> int:
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
    now = datetime.now(TZ).replace(hour=0, minute=0, second=0, microsecond=0)
    start = now - timedelta(days=int(os.getenv("PLANNER_DAYS_BACK", "1")))
    end = now + timedelta(days=int(os.getenv("PLANNER_DAYS_AHEAD", "45")))

    session = Smartschool(EnvCredentials())
    grades = collect_grades(session)
    planner = collect_planner(session, start, end)
    log.info("fetched %d grades, %d planner items", len(grades), len(planner))

    payload = {"grades": grades, "planner": planner,
               "window": {"from": start.date().isoformat(), "to": end.date().isoformat()}}
    if "--dry-run" in sys.argv:
        print(json.dumps(payload, indent=2, ensure_ascii=False))
        return 0
    log.info("hub replied: %s", post(payload))
    return 0


if __name__ == "__main__":
    sys.exit(main())
