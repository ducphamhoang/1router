//! Offline prune of dataset-log JSONL files (`telemetry::dataset_log`).
//!
//! Agent clients resend the whole conversation every turn, so request N+1's
//! `messages` start with request N's. A day's file therefore stores the same
//! prompt prefix hundreds of times. The prune keeps only the last request of
//! each such chain (it holds the full conversation) and tags it with the ids it
//! replaced (`pruned_request_ids`).
//!
//! This is a separate step from logging: the writer is untouched, so raw logs
//! stay available (e.g. to measure cache hits) until the scheduled prune runs
//! over a finished day. Only files of past days that nothing has written to
//! recently are touched, and a file is replaced atomically via a temp file.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::core::settings::{get_bool, get_string, set_bool, set_string};
use crate::core::state::AppState;

const K_ENABLED: &str = "dataset_prune_enabled";
const K_INTERVAL: &str = "dataset_prune_interval_hours";
const K_MIN_AGE: &str = "dataset_prune_min_age_days";
const K_KEEP: &str = "dataset_prune_keep_original";
const K_LAST_RUN: &str = "dataset_prune_last_run";
const K_LAST_RESULT: &str = "dataset_prune_last_result";

const PRUNED_FIELD: &str = "pruned_request_ids";
/// A file written to within this window may still be appended to.
const QUIET_PERIOD: Duration = Duration::from_secs(10 * 60);
const SCHEDULER_TICK: Duration = Duration::from_secs(10 * 60);
const SCHEDULER_FIRST_DELAY: Duration = Duration::from_secs(60);

pub const MAX_INTERVAL_HOURS: u32 = 24 * 30;
pub const MAX_MIN_AGE_DAYS: u32 = 365;

static RUNNING: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------- settings

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneSettings {
    pub enabled: bool,
    pub interval_hours: u32,
    /// Only days at least this old are pruned; 1 = everything before today (UTC).
    pub min_age_days: u32,
    /// Write `<day>.pruned.jsonl` next to the raw file instead of replacing it.
    pub keep_original: bool,
}

impl Default for PruneSettings {
    fn default() -> Self {
        Self { enabled: true, interval_hours: 24, min_age_days: 1, keep_original: false }
    }
}

pub async fn load_settings(db: &SqlitePool) -> anyhow::Result<PruneSettings> {
    let d = PruneSettings::default();
    let num = |v: Option<String>, default: u32, max: u32| {
        v.and_then(|s| s.parse::<u32>().ok()).filter(|n| (1..=max).contains(n)).unwrap_or(default)
    };
    Ok(PruneSettings {
        enabled: get_bool(db, K_ENABLED).await?.unwrap_or(d.enabled),
        interval_hours: num(get_string(db, K_INTERVAL).await?, d.interval_hours, MAX_INTERVAL_HOURS),
        min_age_days: num(get_string(db, K_MIN_AGE).await?, d.min_age_days, MAX_MIN_AGE_DAYS),
        keep_original: get_bool(db, K_KEEP).await?.unwrap_or(d.keep_original),
    })
}

pub async fn save_settings(db: &SqlitePool, s: &PruneSettings) -> anyhow::Result<()> {
    set_bool(db, K_ENABLED, s.enabled).await?;
    set_string(db, K_INTERVAL, &s.interval_hours.to_string()).await?;
    set_string(db, K_MIN_AGE, &s.min_age_days.to_string()).await?;
    set_bool(db, K_KEEP, s.keep_original).await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PruneSummary {
    pub files_pruned: u32,
    pub files_skipped: u32,
    pub files_failed: u32,
    pub records_before: u64,
    pub records_after: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Rows written to `dataset_cache_stats` (ignored duplicates included).
    #[serde(default)]
    pub stats_saved: u64,
}

#[derive(Debug, Serialize)]
pub struct PruneStatus {
    #[serde(flatten)]
    pub settings: PruneSettings,
    pub running: bool,
    pub last_run: Option<String>,
    pub last_result: Option<PruneSummary>,
}

pub async fn status(db: &SqlitePool) -> anyhow::Result<PruneStatus> {
    Ok(PruneStatus {
        settings: load_settings(db).await?,
        running: RUNNING.load(Ordering::Relaxed),
        last_run: get_string(db, K_LAST_RUN).await?,
        last_result: get_string(db, K_LAST_RESULT)
            .await?
            .and_then(|s| serde_json::from_str(&s).ok()),
    })
}

// ------------------------------------------------------------- prune core

/// One request's place in the file, enough to decide chain membership.
struct Chain {
    /// Per-message hashes of the latest request in the chain.
    hashes: Vec<[u8; 16]>,
    last_idx: usize,
    ids: Vec<String>,
    /// First request of the conversation; the chain's id in the stats table.
    first_id: String,
}

/// A prompt's messages: one hash and one serialized size each.
struct Messages {
    hashes: Vec<[u8; 16]>,
    sizes: Vec<u64>,
}

/// Messages of a chat-shaped request body; `None` when the body isn't a JSON
/// object with a non-empty `messages` / `input` array.
fn message_hashes(input_body: &str) -> Option<Messages> {
    let v: Value = serde_json::from_str(input_body).ok()?;
    let msgs = v.get("messages").or_else(|| v.get("input"))?.as_array()?;
    if msgs.is_empty() {
        return None;
    }
    let (mut hashes, mut sizes) = (Vec::new(), Vec::new());
    for m in msgs {
        let bytes = serde_json::to_vec(m).unwrap_or_default();
        let d = Sha256::digest(&bytes);
        let mut h = [0u8; 16];
        h.copy_from_slice(&d[..16]);
        hashes.push(h);
        sizes.push(bytes.len() as u64);
    }
    Some(Messages { hashes, sizes })
}

fn common_prefix(a: &[[u8; 16]], b: &[[u8; 16]]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// One row of `dataset_cache_stats`, taken from a raw record before it is pruned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatsRow {
    pub request_id: String,
    pub created_at: String,
    pub provider_id: Option<String>,
    pub pool_id: Option<String>,
    pub model: Option<String>,
    pub user_id: Option<String>,
    pub wire_format: Option<String>,
    pub stream: bool,
    pub complete: bool,
    pub input_bytes: u64,
    pub n_messages: u64,
    pub prefix_messages: u64,
    pub prefix_bytes: u64,
    pub chain_id: Option<String>,
    pub input_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub ttfb_ms: Option<i64>,
    pub total_ms: Option<i64>,
}

fn stats_row(v: &Value, msgs: Option<&Messages>, prefix: usize, chain_id: &str) -> StatsRow {
    let s = |k: &str| v[k].as_str().map(str::to_string);
    let input = v["input_body"].as_str().unwrap_or_default();
    let mut sc = super::usage::Scanner::default();
    sc.feed(v["output_body"].as_str().unwrap_or_default().as_bytes());
    let u = sc.finish();
    StatsRow {
        request_id: s("request_id").unwrap_or_default(),
        created_at: s("timestamp").unwrap_or_default(),
        provider_id: s("provider_id"),
        pool_id: s("pool_id"),
        model: s("model"),
        user_id: s("user_id"),
        wire_format: s("wire_format"),
        stream: v["stream"].as_bool().unwrap_or(false),
        complete: v["complete"].as_bool().unwrap_or(true),
        input_bytes: input.len() as u64,
        n_messages: msgs.map_or(0, |m| m.hashes.len() as u64),
        prefix_messages: prefix as u64,
        prefix_bytes: msgs.map_or(0, |m| m.sizes[..prefix].iter().sum()),
        chain_id: msgs.map(|_| chain_id.to_string()),
        input_tokens: (!u.is_empty()).then_some(u.input),
        cached_tokens: (!u.is_empty()).then_some(u.cached.min(u.input)),
        output_tokens: (!u.is_empty()).then_some(u.output),
        ttfb_ms: v["latency_ms"]["ttfb_ms"].as_i64(),
        total_ms: v["latency_ms"]["total_ms"].as_i64(),
    }
}

/// Receives each file's stats rows; the file is only replaced once this returns Ok.
type StatsSink<'a> = &'a dyn Fn(&[StatsRow]) -> anyhow::Result<()>;

async fn insert_stats(db: &SqlitePool, rows: &[StatsRow]) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    for r in rows {
        sqlx::query(
            "INSERT OR IGNORE INTO dataset_cache_stats (request_id, created_at, provider_id, pool_id, model, user_id,
               wire_format, stream, complete, input_bytes, n_messages, prefix_messages, prefix_bytes, chain_id,
               input_tokens, cached_tokens, output_tokens, ttfb_ms, total_ms)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&r.request_id)
        .bind(&r.created_at)
        .bind(&r.provider_id)
        .bind(&r.pool_id)
        .bind(&r.model)
        .bind(&r.user_id)
        .bind(&r.wire_format)
        .bind(r.stream)
        .bind(r.complete)
        .bind(r.input_bytes as i64)
        .bind(r.n_messages as i64)
        .bind(r.prefix_messages as i64)
        .bind(r.prefix_bytes as i64)
        .bind(&r.chain_id)
        .bind(r.input_tokens)
        .bind(r.cached_tokens)
        .bind(r.output_tokens)
        .bind(r.ttfb_ms)
        .bind(r.total_ms)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Splice `"pruned_request_ids":[..]` into a JSON-object line without parsing it.
fn annotate(line: &[u8], ids: &[String]) -> Option<Vec<u8>> {
    let end = line.iter().rposition(|b| !b.is_ascii_whitespace())?;
    if line[end] != b'}' {
        return None;
    }
    let mut out = Vec::with_capacity(line.len() + 64);
    out.extend_from_slice(&line[..end]);
    out.extend_from_slice(format!(",\"{PRUNED_FIELD}\":").as_bytes());
    out.extend_from_slice(&serde_json::to_vec(ids).ok()?);
    out.extend_from_slice(b"}\n");
    Some(out)
}

#[derive(Debug, PartialEq, Eq)]
struct FileStat {
    records_before: u64,
    records_after: u64,
    bytes_before: u64,
    bytes_after: u64,
    stats_saved: u64,
}

fn already_pruned(path: &Path) -> std::io::Result<bool> {
    let mut first = Vec::new();
    BufReader::new(std::fs::File::open(path)?).read_until(b'\n', &mut first)?;
    let needle = format!("\"{PRUNED_FIELD}\"");
    Ok(first.windows(needle.len()).rev().take(4096).any(|w| w == needle.as_bytes()))
}

/// Prune one `<day>.jsonl`. Returns `None` when it was already pruned.
/// The result goes to a temp file first and is renamed into place, so a crash
/// never leaves a half-written log. With `keep_original` it lands in
/// `<day>.pruned.jsonl` and the raw file stays.
fn prune_file(path: &Path, keep_original: bool, sink: StatsSink) -> std::io::Result<Option<FileStat>> {
    let target = if keep_original { path.with_extension("pruned.jsonl") } else { path.to_path_buf() };
    if keep_original && target.exists() {
        return Ok(None);
    }
    if !keep_original && already_pruned(path)? {
        return Ok(None);
    }

    // Pass 1: work out the chains from per-message hashes only (small).
    let mut chains: Vec<Chain> = Vec::new();
    let mut by_key: HashMap<(Value, Value, Value), Vec<usize>> = HashMap::new();
    let mut annotatable = BTreeMap::<usize, ()>::new(); // lines that parsed
    let mut stats: Vec<StatsRow> = Vec::new();
    let mut records = 0u64;
    let mut rd = BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    let mut idx = 0usize;
    loop {
        line.clear();
        if rd.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        records += 1;
        let parsed: Option<Value> = serde_json::from_slice(&line).ok();
        if let Some(v) = parsed {
            annotatable.insert(idx, ());
            let id = v["request_id"].as_str().unwrap_or_default().to_string();
            let msgs = v["input_body"].as_str().and_then(message_hashes);
            match msgs {
                Some(msgs) => {
                    let key = (v["user_id"].clone(), v["provider_id"].clone(), v["model"].clone());
                    let slot = by_key.entry(key).or_default();
                    let hit = slot.iter().copied().find(|&c| {
                        let p = &chains[c].hashes;
                        msgs.hashes.len() >= p.len() && msgs.hashes[..p.len()] == p[..]
                    });
                    match hit {
                        Some(c) => {
                            let ch = &mut chains[c];
                            stats.push(stats_row(&v, Some(&msgs), ch.hashes.len(), &ch.first_id));
                            ch.hashes = msgs.hashes;
                            ch.last_idx = idx;
                            ch.ids.push(id);
                        }
                        None => {
                            // Not an extension of any chain, but a prefix cache
                            // does not care: count what it still shares.
                            let shared = slot
                                .iter()
                                .map(|&c| common_prefix(&chains[c].hashes, &msgs.hashes))
                                .max()
                                .unwrap_or(0);
                            stats.push(stats_row(&v, Some(&msgs), shared, &id));
                            slot.push(chains.len());
                            chains.push(Chain {
                                hashes: msgs.hashes,
                                last_idx: idx,
                                ids: vec![id.clone()],
                                first_id: id,
                            });
                        }
                    }
                }
                // Not chat-shaped: keep as its own record.
                None => {
                    stats.push(stats_row(&v, None, 0, &id));
                    chains.push(Chain { hashes: Vec::new(), last_idx: idx, ids: vec![id.clone()], first_id: id });
                }
            }
        } else {
            // Unparseable line: keep verbatim.
            chains.push(Chain { hashes: Vec::new(), last_idx: idx, ids: Vec::new(), first_id: String::new() });
        }
        idx += 1;
    }
    // The facts are safe in the DB before any raw line can be dropped.
    sink(&stats).map_err(std::io::Error::other)?;
    let keep: HashMap<usize, Vec<String>> = chains
        .into_iter()
        .map(|c| {
            let mut ids = c.ids;
            ids.pop();
            (c.last_idx, ids)
        })
        .collect();

    // Pass 2: write the kept lines, in original order.
    let tmp = path.with_extension("jsonl.pruning");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let out_file = opts.open(&tmp)?;
    // Full prompts live here: owner-only (SEC-13). Windows needs an ACL.
    crate::core::fsperm::restrict_to_owner(&tmp);
    let mut out = BufWriter::new(out_file);
    let mut written = 0u64;
    let result: std::io::Result<()> = (|| {
        let mut rd = BufReader::new(std::fs::File::open(path)?);
        let mut idx = 0usize;
        loop {
            line.clear();
            if rd.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if let Some(ids) = keep.get(&idx) {
                let bytes = if annotatable.contains_key(&idx) {
                    annotate(&line, ids)
                } else {
                    None
                };
                match bytes {
                    Some(b) => out.write_all(&b)?,
                    None => {
                        out.write_all(&line)?;
                        if !line.ends_with(b"\n") {
                            out.write_all(b"\n")?;
                        }
                    }
                }
                written += 1;
            }
            idx += 1;
        }
        out.flush()?;
        out.get_ref().sync_all()
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(out);

    let bytes_before = std::fs::metadata(path)?.len();
    let bytes_after = std::fs::metadata(&tmp)?.len();
    std::fs::rename(&tmp, &target)?;
    Ok(Some(FileStat {
        records_before: records,
        records_after: written,
        bytes_before,
        bytes_after,
        stats_saved: stats.len() as u64,
    }))
}

/// `YYYY-MM-DD.jsonl` -> its date; anything else (`.gz`, `.pruned.jsonl`,
/// temp files) is not a raw daily log.
fn day_of(path: &Path) -> Option<NaiveDate> {
    let name = path.file_name()?.to_str()?;
    NaiveDate::parse_from_str(name.strip_suffix(".jsonl")?, "%Y-%m-%d").ok()
}

/// Prune every eligible daily file under `dir/<provider>/`.
fn prune_dir(
    dir: &Path,
    today: NaiveDate,
    settings: &PruneSettings,
    now: SystemTime,
    quiet: Duration,
    sink: StatsSink,
) -> PruneSummary {
    let mut sum = PruneSummary::default();
    let cutoff = today - chrono::Duration::days(settings.min_age_days as i64);
    let Ok(providers) = std::fs::read_dir(dir) else { return sum };
    let mut files: Vec<PathBuf> = Vec::new();
    for p in providers.flatten().filter(|e| e.path().is_dir()) {
        if let Ok(rd) = std::fs::read_dir(p.path()) {
            files.extend(rd.flatten().map(|e| e.path()));
        }
    }
    files.sort();
    for f in files {
        let Some(day) = day_of(&f) else { continue };
        let recently_written = std::fs::metadata(&f)
            .and_then(|m| m.modified())
            .map(|t| now.duration_since(t).map(|d| d < quiet).unwrap_or(true))
            .unwrap_or(true);
        if day > cutoff || recently_written {
            sum.files_skipped += 1;
            continue;
        }
        match prune_file(&f, settings.keep_original, sink) {
            Ok(Some(s)) => {
                sum.files_pruned += 1;
                sum.records_before += s.records_before;
                sum.records_after += s.records_after;
                sum.bytes_before += s.bytes_before;
                sum.bytes_after += s.bytes_after;
                sum.stats_saved += s.stats_saved;
                tracing::info!(
                    file = %f.display(),
                    records = format!("{}->{}", s.records_before, s.records_after),
                    mb = format!("{}->{}", s.bytes_before / 1_000_000, s.bytes_after / 1_000_000),
                    "dataset prune: file pruned"
                );
            }
            Ok(None) => sum.files_skipped += 1,
            Err(e) => {
                sum.files_failed += 1;
                tracing::warn!(file = %f.display(), error = %e, "dataset prune: file failed");
            }
        }
    }
    sum
}

// -------------------------------------------------------------- scheduler

/// Run one prune pass now and record it. `None` when a pass is already running.
pub async fn run_once(state: &AppState) -> anyhow::Result<Option<PruneSummary>> {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Ok(None);
    }
    let result = async {
        let settings = load_settings(&state.db).await?;
        let dir = state.config.dataset_log_dir.clone();
        let db = state.db.clone();
        let rt = tokio::runtime::Handle::current();
        let sum = tokio::task::spawn_blocking(move || {
            let sink = |rows: &[StatsRow]| rt.block_on(insert_stats(&db, rows));
            prune_dir(&dir, Utc::now().date_naive(), &settings, SystemTime::now(), QUIET_PERIOD, &sink)
        })
        .await?;
        set_string(&state.db, K_LAST_RUN, &Utc::now().to_rfc3339()).await?;
        set_string(&state.db, K_LAST_RESULT, &serde_json::to_string(&sum)?).await?;
        Ok(Some(sum))
    }
    .await;
    RUNNING.store(false, Ordering::SeqCst);
    result
}

async fn is_due(db: &SqlitePool, s: &PruneSettings) -> anyhow::Result<bool> {
    let last = get_string(db, K_LAST_RUN)
        .await?
        .and_then(|v| DateTime::parse_from_rfc3339(&v).ok())
        .map(|t| t.with_timezone(&Utc));
    Ok(match last {
        None => true,
        Some(t) => Utc::now() - t >= chrono::Duration::hours(s.interval_hours as i64),
    })
}

/// Settings are re-read from the DB on every tick, so dashboard changes apply
/// without a restart, and `last_run` is persisted so restarts don't skip or
/// repeat a day.
pub fn spawn_scheduler(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + SCHEDULER_FIRST_DELAY, SCHEDULER_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let due = match load_settings(&state.db).await {
                Ok(s) if s.enabled => is_due(&state.db, &s).await.unwrap_or(false),
                Ok(_) => false,
                Err(e) => {
                    tracing::warn!(error = %e, "dataset prune: settings load failed");
                    false
                }
            };
            if due {
                if let Err(e) = run_once(&state).await {
                    tracing::warn!(error = %e, "dataset prune: run failed");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn noop(_: &[StatsRow]) -> anyhow::Result<()> {
        Ok(())
    }

    fn rec(id: &str, user: &str, msgs: &[&str]) -> String {
        let body = json!({"messages": msgs.iter().map(|m| json!({"role":"user","content":m})).collect::<Vec<_>>()});
        json!({
            "request_id": id, "provider_id": "p", "model": "m", "user_id": user,
            "input_body": body.to_string(), "output_body": "{}"
        })
        .to_string()
    }

    fn write(path: &Path, lines: &[String]) {
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    fn read(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn keeps_only_the_last_request_of_a_growing_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        write(&f, &[
            rec("a1", "u", &["x"]),
            rec("a2", "u", &["x", "y"]),
            rec("a3", "u", &["x", "y", "z"]),
        ]);
        let s = prune_file(&f, false, &noop).unwrap().unwrap();
        assert_eq!((s.records_before, s.records_after), (3, 1));
        let out = read(&f);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["request_id"], "a3");
        assert_eq!(out[0][PRUNED_FIELD], json!(["a1", "a2"]));
    }

    #[test]
    fn separate_conversations_and_users_stay_separate() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        write(&f, &[
            rec("a1", "u", &["x"]),
            rec("b1", "u", &["other"]),
            rec("c1", "v", &["x"]), // same prompt, different user
            rec("a2", "u", &["x", "y"]),
        ]);
        prune_file(&f, false, &noop).unwrap().unwrap();
        let ids: Vec<_> = read(&f).iter().map(|r| r["request_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids, ["b1", "c1", "a2"]);
    }

    #[test]
    fn edited_history_is_not_a_prefix_so_both_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        write(&f, &[rec("a1", "u", &["x", "y"]), rec("a2", "u", &["x", "CHANGED", "z"])]);
        let s = prune_file(&f, false, &noop).unwrap().unwrap();
        assert_eq!(s.records_after, 2);
    }

    #[test]
    fn non_chat_and_corrupt_lines_survive_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        let img = json!({"request_id":"i1","provider_id":"p","model":"m","user_id":null,"input_body":"{\"prompt\":\"cat\"}"}).to_string();
        write(&f, &[img, "not json at all".into(), rec("a1", "u", &["x"])]);
        let s = prune_file(&f, false, &noop).unwrap().unwrap();
        assert_eq!(s.records_after, 3);
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("not json at all"));
    }

    #[test]
    fn second_run_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        write(&f, &[rec("a1", "u", &["x"]), rec("a2", "u", &["x", "y"])]);
        assert!(prune_file(&f, false, &noop).unwrap().is_some());
        assert!(prune_file(&f, false, &noop).unwrap().is_none());
    }

    #[test]
    fn keep_original_writes_a_sibling_and_leaves_the_raw_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        write(&f, &[rec("a1", "u", &["x"]), rec("a2", "u", &["x", "y"])]);
        let raw = std::fs::read(&f).unwrap();
        assert!(prune_file(&f, true, &noop).unwrap().is_some());
        assert_eq!(std::fs::read(&f).unwrap(), raw);
        assert_eq!(read(&dir.path().join("2026-10-01.pruned.jsonl")).len(), 1);
        assert!(prune_file(&f, true, &noop).unwrap().is_none());
        assert!(!dir.path().join("2026-10-01.jsonl.pruning").exists());
    }

    fn settings(min_age_days: u32) -> PruneSettings {
        PruneSettings { min_age_days, ..PruneSettings::default() }
    }

    #[test]
    fn only_finished_quiet_daily_files_are_pruned() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("prov");
        std::fs::create_dir_all(&p).unwrap();
        let lines = [rec("a1", "u", &["x"]), rec("a2", "u", &["x", "y"])];
        for name in ["2026-10-01.jsonl", "2026-10-02.jsonl", "2026-10-03.jsonl"] {
            write(&p.join(name), &lines);
        }
        std::fs::write(p.join("2026-09-30.jsonl.gz"), b"gz").unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 10, 3).unwrap();
        let later = SystemTime::now() + Duration::from_secs(3600);

        // today's file (10-03) is out; min_age 2 also excludes yesterday.
        let s = prune_dir(root.path(), today, &settings(2), later, QUIET_PERIOD, &noop);
        assert_eq!((s.files_pruned, s.files_skipped), (1, 2));
        assert_eq!(read(&p.join("2026-10-01.jsonl")).len(), 1);
        assert_eq!(read(&p.join("2026-10-02.jsonl")).len(), 2);

        // A file written moments ago is left alone even if its day is over.
        write(&p.join("2026-10-02.jsonl"), &lines);
        let s = prune_dir(root.path(), today, &settings(1), SystemTime::now(), QUIET_PERIOD, &noop);
        assert_eq!(s.files_pruned, 0);
        assert_eq!(read(&p.join("2026-10-02.jsonl")).len(), 2);
        assert_eq!(std::fs::read(p.join("2026-09-30.jsonl.gz")).unwrap(), b"gz");
    }

    /// Manual check against a real log: `PRUNE_SAMPLE=<file.jsonl> cargo test
    /// --lib prune_real_sample -- --ignored --nocapture`. Works on a copy.
    #[test]
    #[ignore]
    fn prune_real_sample() {
        let src = std::env::var("PRUNE_SAMPLE").expect("set PRUNE_SAMPLE");
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        std::fs::copy(src, &f).unwrap();
        let agg = std::cell::RefCell::new((0u64, 0u64, 0i64, 0i64, 0i64, 0u64, 0u64));
        let sink = |rows: &[StatsRow]| {
            let mut a = agg.borrow_mut();
            for r in rows {
                a.0 += 1;
                a.1 += r.input_tokens.is_none() as u64;
                a.2 += r.input_tokens.unwrap_or(0);
                a.3 += r.cached_tokens.unwrap_or(0);
                a.4 += r.output_tokens.unwrap_or(0);
                a.5 += r.input_bytes;
                a.6 += r.prefix_bytes;
            }
            Ok(())
        };
        let s = prune_file(&f, false, &sink).unwrap().unwrap();
        println!("{s:?}");
        println!("rows,no_usage,input,cached,output,input_bytes,prefix_bytes = {:?}", agg.borrow());
    }


    fn rec_out(id: &str, user: &str, msgs: &[&str], output: &str) -> String {
        let mut v: Value = serde_json::from_str(&rec(id, user, msgs)).unwrap();
        v["output_body"] = json!(output);
        v["timestamp"] = json!("2026-10-01T00:00:00Z");
        v["latency_ms"] = json!({"ttfb_ms": 5, "total_ms": 9});
        v.to_string()
    }

    #[test]
    fn stats_capture_prefix_usage_and_chain_before_lines_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        let sse = "data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":64}}}

data: [DONE]
";
        write(&f, &[
            rec_out("a1", "u", &["x"], sse),
            rec_out("a2", "u", &["x", "y"], "{\"usage\":{\"input_tokens\":200,\"output_tokens\":3}}"),
            rec_out("a3", "u", &["x", "CHANGED"], "no usage here"),
        ]);
        let rows = std::cell::RefCell::new(Vec::new());
        let sink = |r: &[StatsRow]| {
            rows.borrow_mut().extend_from_slice(r);
            Ok(())
        };
        let s = prune_file(&f, false, &sink).unwrap().unwrap();
        let rows = rows.into_inner();
        assert_eq!(s.stats_saved, 3);
        assert_eq!(rows.len(), 3, "every raw record gets a row, pruned or not");

        let (a1, a2, a3) = (&rows[0], &rows[1], &rows[2]);
        assert_eq!((a1.prefix_messages, a1.n_messages), (0, 1));
        assert_eq!(a1.chain_id.as_deref(), Some("a1"));
        assert_eq!((a1.input_tokens, a1.cached_tokens, a1.output_tokens), (Some(100), Some(64), Some(7)));
        assert_eq!((a1.ttfb_ms, a1.total_ms), (Some(5), Some(9)));
        assert_eq!(a1.created_at, "2026-10-01T00:00:00Z");

        // a2 extends a1: its first message is the shared prefix.
        assert_eq!((a2.prefix_messages, a2.n_messages), (1, 2));
        assert!(a2.prefix_bytes > 0 && a2.prefix_bytes < a2.input_bytes);
        assert_eq!(a2.chain_id.as_deref(), Some("a1"));
        assert_eq!((a2.input_tokens, a2.cached_tokens), (Some(200), Some(0)));

        // a3 edits history: not a chain extension, but still shares message 0.
        assert_eq!((a3.prefix_messages, a3.chain_id.as_deref()), (1, Some("a3")));
        assert_eq!((a3.input_tokens, a3.cached_tokens, a3.output_tokens), (None, None, None));
    }

    #[test]
    fn a_failing_stats_sink_leaves_the_raw_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("2026-10-01.jsonl");
        write(&f, &[rec("a1", "u", &["x"]), rec("a2", "u", &["x", "y"])]);
        let raw = std::fs::read(&f).unwrap();
        let fail = |_: &[StatsRow]| anyhow::bail!("db down");
        assert!(prune_file(&f, false, &fail).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), raw);
        assert!(!dir.path().join("2026-10-01.jsonl.pruning").exists());
    }

    #[tokio::test]
    async fn stats_rows_land_in_the_table_and_reinserting_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::core::db::init_pool(dir.path().join("s.db").to_str().unwrap()).await.unwrap();
        let row = StatsRow {
            request_id: "r1".into(),
            created_at: "2026-10-01T00:00:00Z".into(),
            model: Some("m".into()),
            input_tokens: Some(100),
            cached_tokens: Some(64),
            ..Default::default()
        };
        insert_stats(&db, &[row.clone()]).await.unwrap();
        insert_stats(&db, &[row]).await.unwrap();
        let (n, cached): (i64, i64) =
            sqlx::query_as("SELECT COUNT(*), SUM(cached_tokens) FROM dataset_cache_stats")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!((n, cached), (1, 64));
    }

    #[tokio::test]
    async fn settings_default_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::core::db::init_pool(dir.path().join("s.db").to_str().unwrap()).await.unwrap();
        assert_eq!(load_settings(&db).await.unwrap(), PruneSettings::default());
        assert!(PruneSettings::default().enabled);
        assert_eq!(PruneSettings::default().interval_hours, 24);
        let s = PruneSettings { enabled: false, interval_hours: 6, min_age_days: 3, keep_original: true };
        save_settings(&db, &s).await.unwrap();
        assert_eq!(load_settings(&db).await.unwrap(), s);
    }
}
