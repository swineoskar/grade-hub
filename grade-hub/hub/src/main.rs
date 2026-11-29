//! Grade Hub: receives results + planner from the Python scraper, merges them with
//! everything seen before (no duplicates), and serves a blue dashboard with
//! averages and medians. State lives in memory; stats are precomputed on ingest so
//! every page view is a single cached JSON clone.

use std::{
    collections::BTreeMap,
    env,
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::RwLock;
use tower_http::compression::CompressionLayer;

const INDEX: &str = include_str!("../static/index.html");
const LETTERS: [(&str, &str); 5] = [
    ("S", "Sterk onvoldoende"),
    ("O", "Onvoldoende"),
    ("V", "Voldoende"),
    ("G", "Goed"),
    ("U", "Uitmuntend"),
];

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Grade {
    id: String,
    course: String,
    name: String,
    date: String,
    kind: String, // points | letter | text | icon
    label: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    score_pct: Option<f64>,
    #[serde(default)]
    points: Option<f64>,
    #[serde(default)]
    total: Option<f64>,
    #[serde(default = "yes")]
    counts: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Plan {
    id: String,
    name: String,
    #[serde(default)]
    course: String,
    #[serde(default)]
    kind: String,
    start: String,
    end: String,
    #[serde(default)]
    deadline: bool,
    #[serde(default)]
    whole_day: bool,
}

#[derive(Deserialize)]
struct Window {
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct Ingest {
    #[serde(default)]
    grades: Vec<Grade>,
    #[serde(default)]
    planner: Vec<Plan>,
    window: Option<Window>,
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    grades: BTreeMap<String, Grade>,
    planner: BTreeMap<String, Plan>,
}

struct Inner {
    store: Store,
    cache: Arc<String>,
}

struct App {
    inner: RwLock<Inner>,
    path: PathBuf,
    ingest_token: String,
    dash_password: String,
}

#[derive(Serialize, Default)]
struct Report {
    grades_new: usize,
    grades_updated: usize,
    grades_duplicate: usize,
    planner_new: usize,
    planner_updated: usize,
    planner_duplicate: usize,
    planner_removed: usize,
}

// ---------- statistics ----------

fn median_sorted(v: &[f64]) -> Option<f64> {
    let n = v.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(v[n / 2]),
        _ => Some((v[n / 2 - 1] + v[n / 2]) / 2.0),
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn stat(mut v: Vec<f64>) -> serde_json::Value {
    v.sort_by(|a, b| a.total_cmp(b));
    let avg = if v.is_empty() { None } else { Some(v.iter().sum::<f64>() / v.len() as f64) };
    json!({ "n": v.len(), "avg": avg.map(round1), "median": median_sorted(&v).map(round1) })
}

fn build_view(s: &Store) -> String {
    let mut scored: Vec<&Grade> = s
        .grades
        .values()
        .filter(|g| g.counts && g.score_pct.is_some())
        .collect();
    scored.sort_by(|a, b| a.date.cmp(&b.date));

    // running average + median over time (sorted insert keeps the median O(n) per step)
    let mut run: Vec<f64> = Vec::with_capacity(scored.len());
    let mut sum = 0.0;
    let mut timeline = Vec::with_capacity(scored.len());
    let mut by_course: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for g in &scored {
        let v = g.score_pct.unwrap_or(0.0);
        let pos = run.partition_point(|x| *x < v);
        run.insert(pos, v);
        sum += v;
        timeline.push(json!({
            "date": g.date, "course": g.course, "name": g.name, "score": round1(v),
            "avg": round1(sum / run.len() as f64),
            "median": median_sorted(&run).map(round1),
        }));
        by_course.entry(g.course.as_str()).or_default().push(v);
    }
    let overall = stat(scored.iter().filter_map(|g| g.score_pct).collect());
    let courses: Vec<_> = by_course
        .into_iter()
        .map(|(name, v)| {
            let mut st = stat(v);
            st["course"] = json!(name);
            st
        })
        .collect();

    // letter marks (S/O/V/G/U), counted whether or not they count towards the average
    let letters: Vec<_> = LETTERS
        .iter()
        .map(|(l, name)| {
            let label = format!("{l}.");
            let n = s.grades.values().filter(|g| g.kind == "letter" && g.label == label).count();
            json!({ "letter": label, "name": name, "n": n })
        })
        .collect();

    let mut grades: Vec<&Grade> = s.grades.values().collect();
    grades.sort_by(|a, b| b.date.cmp(&a.date));
    let mut plan: Vec<&Plan> = s.planner.values().collect();
    plan.sort_by(|a, b| a.start.cmp(&b.start));

    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    json!({
        "updated": now, "overall": overall, "courses": courses, "letters": letters,
        "timeline": timeline, "grades": grades, "planner": plan,
    })
    .to_string()
}

// ---------- auth ----------

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bearer_ok(h: &HeaderMap, token: &str) -> bool {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| ct_eq(t, token))
        .unwrap_or(false)
}

fn basic_ok(h: &HeaderMap, password: &str) -> bool {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b| STANDARD.decode(b).ok())
        .and_then(|d| String::from_utf8(d).ok())
        .and_then(|s| s.split_once(':').map(|(_, p)| ct_eq(p, password)))
        .unwrap_or(false)
}

fn challenge() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, r#"Basic realm="grades""#)],
        "Login required",
    )
        .into_response()
}

// ---------- handlers ----------

async fn index(State(app): State<Arc<App>>, h: HeaderMap) -> Response {
    if !basic_ok(&h, &app.dash_password) {
        return challenge();
    }
    Html(INDEX).into_response()
}

async fn data(State(app): State<Arc<App>>, h: HeaderMap) -> Response {
    if !basic_ok(&h, &app.dash_password) {
        return challenge();
    }
    let body = app.inner.read().await.cache.clone();
    (
        [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")],
        body.as_str().to_owned(),
    )
        .into_response()
}

async fn ingest(State(app): State<Arc<App>>, h: HeaderMap, Json(p): Json<Ingest>) -> Response {
    if !bearer_ok(&h, &app.ingest_token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut rep = Report::default();
    let snapshot: String;
    {
        let mut g = app.inner.write().await;

        for gr in p.grades {
            // 0 = identical copy already stored, 1 = changed, 2 = never seen
            let state = match g.store.grades.get(&gr.id) {
                Some(old) if *old == gr => 0,
                Some(_) => 1,
                None => 2,
            };
            match state {
                0 => rep.grades_duplicate += 1,
                1 => {
                    rep.grades_updated += 1;
                    g.store.grades.insert(gr.id.clone(), gr);
                }
                _ => {
                    rep.grades_new += 1;
                    g.store.grades.insert(gr.id.clone(), gr);
                }
            }
        }

        // Drop planner items that disappeared from the fetched window (moved/deleted),
        // but only when the scraper actually sent items, so a glitchy empty fetch can't wipe it.
        if let (Some(w), false) = (&p.window, p.planner.is_empty()) {
            let keep: std::collections::HashSet<&str> = p.planner.iter().map(|i| i.id.as_str()).collect();
            let before = g.store.planner.len();
            g.store.planner.retain(|id, it| {
                let day = it.start.get(..10).unwrap_or("");
                keep.contains(id.as_str()) || day < w.from.as_str() || day > w.to.as_str()
            });
            rep.planner_removed = before - g.store.planner.len();
        }

        for it in p.planner {
            let state = match g.store.planner.get(&it.id) {
                Some(old) if *old == it => 0,
                Some(_) => 1,
                None => 2,
            };
            match state {
                0 => rep.planner_duplicate += 1,
                1 => {
                    rep.planner_updated += 1;
                    g.store.planner.insert(it.id.clone(), it);
                }
                _ => {
                    rep.planner_new += 1;
                    g.store.planner.insert(it.id.clone(), it);
                }
            }
        }

        g.cache = Arc::new(build_view(&g.store));
        snapshot = serde_json::to_string(&g.store).unwrap_or_default();
    }

    // persist outside the lock; write-then-rename so a crash never leaves a half file
    let tmp = app.path.with_extension("tmp");
    if tokio::fs::write(&tmp, snapshot).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, &app.path).await;
    }
    Json(rep).into_response()
}

#[tokio::main]
async fn main() {
    let dir = PathBuf::from(env::var("DATA_DIR").unwrap_or_else(|_| "./data".into()));
    std::fs::create_dir_all(&dir).expect("cannot create DATA_DIR");
    let path = dir.join("store.json");
    let store: Store = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();

    let app = Arc::new(App {
        inner: RwLock::new(Inner { cache: Arc::new(build_view(&store)), store }),
        path,
        ingest_token: env::var("INGEST_TOKEN").expect("set INGEST_TOKEN"),
        dash_password: env::var("DASH_PASSWORD").expect("set DASH_PASSWORD"),
    });

    let router = Router::new()
        .route("/", get(index))
        .route("/api/data", get(data))
        .route("/ingest", post(ingest))
        .route("/healthz", get(|| async { "ok" }))
        .layer(CompressionLayer::new())
        .with_state(app);

    let port = env::var("PORT").unwrap_or_else(|_| "10000".into());
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await.expect("bind");
    println!("grade-hub listening on :{port}");
    axum::serve(listener, router).await.expect("server");
}
