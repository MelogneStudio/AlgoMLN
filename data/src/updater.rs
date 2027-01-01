use crate::catalog::Catalog;
use crate::error::DataError;
use crate::history::HistoryApi;
use crate::session::{
    check_overlap, chunk_dates, chunk_dates_limited, complete_intraday, local_midnight,
    missing_date_ranges, session_regime_changes, session_shapes,
};
use crate::store::{read_bars, Store};
use crate::types::{Bar, Quality, Tf};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use chrono_tz::Asia::Kolkata;
use rusqlite::params;
use std::collections::HashMap;

pub const DEFAULT_BUDGET_CAP: u64 = 90_000;

pub(crate) fn instrument_interval(tf: Tf) -> &'static str {
    match tf {
        Tf::M1 => "1",
        Tf::M5 => "5",
        Tf::M15 => "15",
        Tf::M25 => "25",
        Tf::M60 => "60",
        Tf::D1 => "day",
    }
}

fn has_session_bars(
    cat: &Catalog,
    security_id: &str,
    tf: Tf,
    date: NaiveDate,
) -> Result<bool, DataError> {
    let sid = match cat.series(security_id, tf) {
        Ok(id) => id,
        Err(DataError::Uncovered(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    let exists: bool = cat.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE series_id=?1 AND date=?2 AND bars>0)",
        params![sid, date.to_string()],
        |r| r.get(0),
    )?;
    Ok(exists)
}

fn filter_completed_d1(bars: Vec<Bar>, now: i64) -> Vec<Bar> {
    let current_local = DateTime::<Utc>::from_timestamp(now, 0)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .with_timezone(&Kolkata);
    bars.into_iter()
        .filter(|b| {
            let session_date = DateTime::<Utc>::from_timestamp(b.ts, 0)
                .unwrap_or(DateTime::UNIX_EPOCH)
                .with_timezone(&Kolkata)
                .date_naive();
            let ready_at = session_date
                .and_hms_opt(16, 0, 0)
                .unwrap()
                .and_local_timezone(Kolkata)
                .single()
                .unwrap()
                .timestamp();
            now >= ready_at || session_date < current_local.date_naive()
        })
        .collect()
}

pub struct Updater {
    pub client: Box<dyn HistoryApi>,
    pub catalog: Catalog,
    pub store: Store,
    pub max_retries: u32,
    pub margin_seconds: i64,
    pub reference_symbol_id: Option<String>,
    /// Soft cap on requests per IST day. When `budget_used >= budget_cap` the
    /// updater stops with `DataError::BudgetExhausted`. Defaults to 90,000.
    pub budget_cap: u64,
}

impl Updater {
    #[allow(clippy::too_many_arguments)]
    fn fetch_with_d1_fallback(
        &mut self,
        security_id: &str,
        tf: Tf,
        instrument: &str,
        request_from: NaiveDate,
        request_to: NaiveDate,
        today: &str,
        requests: &mut u64,
        requests_out: &mut u64,
    ) -> Result<Vec<Bar>, DataError> {
        self.budget_guard(today)?;
        let fetch = if tf == Tf::D1 {
            self.client
                .daily(security_id, instrument, request_from, request_to)
        } else {
            self.client.intraday(
                security_id,
                instrument,
                instrument_interval(tf),
                request_from,
                request_to,
            )
        };
        *requests += 1;
        *requests_out += 1;
        self.catalog.budget_add(today, 1)?;
        match fetch {
            Ok(rows) => Ok(rows),
            Err(error)
                if tf == Tf::D1
                    && !matches!(
                        error,
                        DataError::Api(dhan_api::ApiError::DataUnavailable(_))
                    )
                    && (request_to - request_from).num_days() + 1 > 1825 =>
            {
                eprintln!("daily request failed for {request_from}..={request_to}; retrying in 5-year fallback chunks: {error}");
                let mut rows = Vec::new();
                for (fallback_from, fallback_to) in
                    chunk_dates_limited(request_from, request_to, 1825)
                {
                    self.budget_guard(today)?;
                    let part =
                        self.client
                            .daily(security_id, instrument, fallback_from, fallback_to);
                    *requests += 1;
                    *requests_out += 1;
                    self.catalog.budget_add(today, 1)?;
                    rows.extend(part?);
                }
                Ok(rows)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn budget_guard(&self, today: &str) -> Result<(), DataError> {
        let used = self.catalog.budget_used(today)?;
        if used >= self.budget_cap {
            return Err(DataError::BudgetExhausted {
                used,
                cap: self.budget_cap,
            });
        }
        Ok(())
    }

    pub fn update(
        &mut self,
        security_id: &str,
        tf: Tf,
        instrument: &str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<bool, DataError> {
        let mut requests = 0;
        self.update_internal(security_id, tf, instrument, from, to, true, &mut requests)
    }

    pub fn update_without_reconcile(
        &mut self,
        security_id: &str,
        tf: Tf,
        instrument: &str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<bool, DataError> {
        let mut requests = 0;
        self.update_internal(security_id, tf, instrument, from, to, false, &mut requests)
    }

    /// Same as [`Self::update_without_reconcile`], but accumulates into `requests_out`
    /// the number of `HistoryApi` calls made (including retries and fallbacks),
    /// matching `Catalog::budget_add` one-for-one even if an error is returned mid-run.
    pub(crate) fn update_without_reconcile_counting(
        &mut self,
        security_id: &str,
        tf: Tf,
        instrument: &str,
        from: NaiveDate,
        to: NaiveDate,
        requests_out: &mut u64,
    ) -> Result<bool, DataError> {
        self.update_internal(security_id, tf, instrument, from, to, false, requests_out)
    }

    #[allow(clippy::too_many_arguments)]
    fn update_internal(
        &mut self,
        security_id: &str,
        tf: Tf,
        instrument: &str,
        from: NaiveDate,
        to: NaiveDate,
        do_reconcile: bool,
        requests_out: &mut u64,
    ) -> Result<bool, DataError> {
        let today = chrono::Utc::now()
            .with_timezone(&Kolkata)
            .date_naive()
            .to_string();
        self.budget_guard(&today)?;
        let run = self.catalog.runs_start()?;
        let mut requests = 0;
        let result = (|| {
            if do_reconcile {
                self.store.reconcile(&mut self.catalog)?;
            }
            let gaps = missing_date_ranges(&self.catalog, security_id, tf, from, to)?;
            let chunks = if let (Some((first, _)), Some((_, last))) = (gaps.first(), gaps.last()) {
                if tf == Tf::D1 {
                    vec![(*first, *last)]
                } else {
                    chunk_dates(*first, *last)
                }
            } else {
                Vec::new()
            };
            for (a, b) in chunks.iter().copied() {
                let pending = missing_date_ranges(&self.catalog, security_id, tf, a, b)?;
                if pending.is_empty() {
                    continue;
                }
                for (request_from, request_to) in pending {
                    self.budget_guard(&today)?;
                    eprintln!(
                        "request {} {} {}..={}",
                        security_id,
                        tf.as_str(),
                        request_from,
                        request_to
                    );
                    let bars: Vec<Bar> = self.fetch_with_d1_fallback(
                        security_id,
                        tf,
                        instrument,
                        request_from,
                        request_to,
                        &today,
                        &mut requests,
                        requests_out,
                    )?;
                    if bars.is_empty() {
                        if self.reference_symbol_id.as_deref() == Some(security_id) {
                            for n in 0..=((request_to - request_from).num_days().max(0) as u64) {
                                let d = request_from + chrono::Days::new(n);
                                if has_session_bars(&self.catalog, security_id, tf, d)? {
                                    continue;
                                }
                                if matches!(
                                    d.weekday(),
                                    chrono::Weekday::Sat | chrono::Weekday::Sun
                                ) {
                                    self.catalog.record_calendar(d, false, "weekend")?;
                                } else {
                                    self.catalog.record_calendar(d, false, "reference-empty")?;
                                }
                            }
                        }
                        continue;
                    }
                    let now = chrono::Utc::now().timestamp();
                    let saved: Vec<Bar> = if tf == Tf::D1 {
                        filter_completed_d1(bars, now)
                    } else {
                        complete_intraday(bars, now, tf, &HashMap::new(), self.margin_seconds)
                    };
                    if saved.is_empty() {
                        continue;
                    }
                    let existing_all: Vec<Bar> = if let Ok(sid) =
                        self.catalog.series(security_id, tf)
                    {
                        let min_ts = saved.iter().map(|b| b.ts).min().unwrap_or(0);
                        let max_ts = saved.iter().map(|b| b.ts).max().unwrap_or(0);
                        let mut q = self
                            .catalog
                            .conn
                            .prepare("SELECT path FROM partitions WHERE series_id=?1 AND last_ts >= ?2 AND first_ts <= ?3")?;
                        let paths = q
                            .query_map(rusqlite::params![sid, min_ts, max_ts], |r| {
                                r.get::<_, String>(0)
                            })?
                            .collect::<Result<Vec<_>, _>>()?;
                        let mut all = Vec::new();
                        for rel in paths {
                            all.extend(read_bars(&self.store.root.join(rel))?)
                        }
                        all
                    } else {
                        Vec::new()
                    };
                    let (kind, diffs) = check_overlap(&existing_all, &saved);
                    if kind == "corporate_action" {
                        let sid = self.catalog.series(security_id, tf)?;
                        // Compute union of existing series range and requested range before purging.
                        let (existing_first, existing_last): (Option<i64>, Option<i64>) =
                            self.catalog.conn.query_row(
                                "SELECT first_ts, last_ts FROM series WHERE id=?1",
                                [sid],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )?;
                        let mut rebuild_from = from;
                        let mut rebuild_to = to;
                        if let Some(ft) = existing_first {
                            rebuild_from = rebuild_from.min(crate::session::ts_to_ist_date(ft));
                        }
                        if let Some(lt) = existing_last {
                            rebuild_to = rebuild_to.max(crate::session::ts_to_ist_date(lt));
                        }
                        let rebuild_chunks = if tf == Tf::D1 {
                            vec![(rebuild_from, rebuild_to)]
                        } else {
                            chunk_dates(rebuild_from, rebuild_to)
                        };

                        // Stage all downloads into memory first to guarantee API success before deleting existing data
                        let mut staged = Vec::new();
                        let rebuild_now = chrono::Utc::now().timestamp();
                        for (full_from, full_to) in rebuild_chunks {
                            let full = self.fetch_with_d1_fallback(
                                security_id,
                                tf,
                                instrument,
                                full_from,
                                full_to,
                                &today,
                                &mut requests,
                                requests_out,
                            )?;
                            let complete = if tf == Tf::D1 {
                                filter_completed_d1(full, rebuild_now)
                            } else {
                                complete_intraday(
                                    full,
                                    rebuild_now,
                                    tf,
                                    &HashMap::new(),
                                    self.margin_seconds,
                                )
                            };
                            staged.extend(complete);
                        }

                        // Stage new partition files to temp files before modifying DB or deleting
                        // any existing historical Parquet files.
                        let mut staged_series = self
                            .store
                            .stage_series_partitions(security_id, tf, &staged)?;
                        let keep_paths: std::collections::HashSet<String> = staged_series
                            .parts
                            .iter()
                            .map(|sp| sp.target_path.to_string_lossy().replace('\\', "/"))
                            .collect();
                        let tx = self
                            .catalog
                            .conn
                            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                        let old_paths: Vec<std::path::PathBuf> = {
                            let mut q =
                                tx.prepare("SELECT path FROM partitions WHERE series_id=?1")?;
                            let rows = q
                                .query_map([sid], |r| r.get::<_, String>(0))?
                                .collect::<Result<Vec<_>, _>>()?;
                            rows.into_iter()
                                .map(|rel| self.store.root.join(rel))
                                .collect()
                        };
                        tx.execute("DELETE FROM partitions WHERE series_id=?1", [sid])?;
                        tx.execute("DELETE FROM coverage WHERE series_id=?1", [sid])?;
                        tx.execute("DELETE FROM sessions WHERE series_id=?1", [sid])?;
                        for sp in &staged_series.parts {
                            let part = &sp.meta;
                            let rel = crate::store::normalize_rel_path(&self.store.root, &part.path);
                            tx.execute(
                                "INSERT INTO partitions VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(series_id,path) DO UPDATE SET first_ts=excluded.first_ts,last_ts=excluded.last_ts,rows=excluded.rows,checksum=excluded.checksum",
                                params![sid, rel, part.first_ts, part.last_ts, part.rows, part.checksum],
                            )?;
                        }
                        if staged.is_empty() {
                            tx.execute(
                                "UPDATE series SET first_ts=NULL,last_ts=NULL,rows=0,needs_refresh=0 WHERE id=?1",
                                [sid],
                            )?;
                        } else {
                            let first = staged.iter().map(|x| x.ts).min().unwrap();
                            let last = staged.iter().map(|x| x.ts).max().unwrap();
                            let shapes = session_shapes(&staged);
                            for (d, (f, l, n)) in shapes {
                                tx.execute(
                                    "INSERT OR IGNORE INTO coverage VALUES(?1,?2,?3,'data')",
                                    params![
                                        sid,
                                        local_midnight(d),
                                        local_midnight(d + chrono::Days::new(1)) - 1
                                    ],
                                )?;
                                tx.execute(
                                    "INSERT INTO sessions VALUES(?1,?2,?3,?4,?5) ON CONFLICT(series_id,date) DO UPDATE SET first_ts=excluded.first_ts,last_ts=excluded.last_ts,bars=excluded.bars",
                                    params![sid, d.to_string(), f, l, n],
                                )?;
                            }
                            tx.execute(
                                "UPDATE series SET first_ts=?2,last_ts=?3,rows=(SELECT COALESCE(SUM(rows),0) FROM partitions WHERE series_id=?1),needs_refresh=0 WHERE id=?1",
                                params![sid, first, last],
                            )?;
                        }
                        // Install staged temp files (with backups for rollback) only after all DB
                        // statements succeeded, then commit; delete superseded files only after commit.
                        staged_series.install_all()?;
                        if let Err(e) = tx.commit() {
                            staged_series.rollback();
                            return Err(e.into());
                        }
                        staged_series.finalize();
                        self.store
                            .remove_superseded_files(security_id, tf, &old_paths, &keep_paths);
                        return Ok(());
                    }
                    if kind == "revised" && !diffs.is_empty() {
                        self.catalog.mark_quality(
                            security_id,
                            tf,
                            &Quality {
                                kind: "revised".into(),
                                ts: diffs.first().copied(),
                                detail: format!("{} revised bars in overlap", diffs.len()),
                            },
                        )?;
                    }
                    let partitions = self.store.write_partitions(security_id, tf, &saved)?;
                    let sid = self.catalog.ensure_series(security_id, tf)?;
                    let tx = self
                        .catalog
                        .conn
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    for part in &partitions {
                        let rel = crate::store::normalize_rel_path(&self.store.root, &part.path);
                        tx.execute("INSERT INTO partitions VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(series_id,path) DO UPDATE SET first_ts=excluded.first_ts,last_ts=excluded.last_ts,rows=excluded.rows,checksum=excluded.checksum",params![sid,rel,part.first_ts,part.last_ts,part.rows,part.checksum])?;
                    }
                    let first = saved.iter().map(|x| x.ts).min().unwrap();
                    let last = saved.iter().map(|x| x.ts).max().unwrap();
                    let shapes = session_shapes(&saved);
                    for day in session_regime_changes(&shapes) {
                        tx.execute("INSERT INTO quality(series_id,kind,ts,detail) SELECT ?1,'session_regime_change',?2,'derived session end mode changed' WHERE NOT EXISTS (SELECT 1 FROM quality WHERE series_id=?1 AND kind='session_regime_change' AND ts=?2)",params![sid,local_midnight(day)])?;
                    }
                    for (d, (f, l, n)) in shapes {
                        tx.execute(
                            "INSERT OR IGNORE INTO coverage VALUES(?1,?2,?3,'data')",
                            params![
                                sid,
                                local_midnight(d),
                                local_midnight(d + chrono::Days::new(1)) - 1
                            ],
                        )?;
                        if self.reference_symbol_id.as_deref() == Some(security_id) {
                            tx.execute("INSERT INTO trading_calendar VALUES(?1,1,'reference-bars') ON CONFLICT(date) DO UPDATE SET is_trading=1,source='reference-bars'",[d.to_string()])?;
                            tx.execute(
                                "DELETE FROM trading_calendar WHERE date=?1 AND is_trading=0",
                                [d.to_string()],
                            )?;
                            tx.execute("DELETE FROM coverage WHERE series_id=?1 AND kind='confirmed_empty' AND start_ts>=?2 AND start_ts<?3",params![sid,local_midnight(d),local_midnight(d+chrono::Days::new(1))])?;
                            tx.execute(
                                "DELETE FROM sessions WHERE series_id=?1 AND date=?2 AND bars=0",
                                params![sid, d.to_string()],
                            )?;
                        }
                        tx.execute("INSERT INTO sessions VALUES(?1,?2,?3,?4,?5) ON CONFLICT(series_id,date) DO UPDATE SET first_ts=excluded.first_ts,last_ts=excluded.last_ts,bars=excluded.bars",params![sid,d.to_string(),f,l,n])?;
                    }
                    tx.execute("UPDATE series SET first_ts=CASE WHEN first_ts IS NULL THEN ?2 ELSE MIN(first_ts,?2) END,last_ts=CASE WHEN last_ts IS NULL THEN ?3 ELSE MAX(last_ts,?3) END,rows=(SELECT COALESCE(SUM(rows),0) FROM partitions WHERE series_id=?1) WHERE id=?1",params![sid,first,last])?;
                    tx.commit()?;
                    if !security_id.is_empty() {
                        for day in self.catalog.missing_dates(security_id, tf, a, b)? {
                            let is_open:bool=self.catalog.conn.query_row("SELECT COALESCE((SELECT is_trading=1 FROM trading_calendar WHERE date=?1),1)",[day.to_string()],|r|r.get(0))?;
                            if !is_open {
                                self.catalog.mark_session_empty(security_id, tf, day)?;
                                continue;
                            }
                            let mut recovered = false;
                            for _ in 0..self.max_retries {
                                self.budget_guard(&today)?;
                                let retry = if tf == Tf::D1 {
                                    self.client.daily(security_id, instrument, day, day)?
                                } else {
                                    self.client.intraday(
                                        security_id,
                                        instrument,
                                        instrument_interval(tf),
                                        day,
                                        day,
                                    )?
                                };
                                requests += 1;
                                *requests_out += 1;
                                self.catalog.budget_add(&today, 1)?;
                                if !retry.is_empty() {
                                    let retry_bars: Vec<Bar> = retry;
                                    let completed = if tf == Tf::D1 {
                                        filter_completed_d1(
                                            retry_bars,
                                            chrono::Utc::now().timestamp(),
                                        )
                                    } else {
                                        complete_intraday(
                                            retry_bars,
                                            chrono::Utc::now().timestamp(),
                                            tf,
                                            &HashMap::new(),
                                            self.margin_seconds,
                                        )
                                    };
                                    if !completed.is_empty() {
                                        let pieces = self.store.write_partitions(
                                            security_id,
                                            tf,
                                            &completed,
                                        )?;
                                        let sid = self.catalog.ensure_series(security_id, tf)?;
                                        for part in pieces {
                                            self.catalog.record_partition_with_bars(
                                                sid,
                                                &self.store,
                                                &part,
                                                &completed,
                                            )?;
                                        }
                                        recovered = true;
                                        break;
                                    }
                                }
                            }
                            if !recovered {
                                if self.reference_symbol_id.as_deref() == Some(security_id) {
                                    self.catalog
                                        .record_calendar(day, false, "reference-empty")?;
                                }
                                self.catalog.mark_session_empty(security_id, tf, day)?;
                                self.catalog.mark_quality(security_id,tf,&Quality{kind:"missing_symbol_session".into(),ts:Some(local_midnight(day)),detail:"no bars after bounded per-symbol retry; marked confirmed_empty".into()})?;
                            }
                        }
                    }
                }
            }
            Ok::<(), DataError>(())
        })();
        self.catalog.runs_finish(
            run,
            requests,
            if result.is_ok() { "complete" } else { "failed" },
        )?;
        let changed = requests > 0;
        result?;
        Ok(changed)
    }
}

/// Number of Dhan requests the planner will issue for `id`/`tf` over
/// `from..=to`, given current catalog coverage. Mirrors the chunking in
/// [`Updater::update`]: a daily series is a single request (5-year fallback
/// chunks only happen after a data error), an intraday series is one request
/// per 89-calendar-day chunk over the merged missing range. Returns zero when
/// the range is already covered, which is what makes `--dry-run` after an
/// interrupted run report only the remaining work (spec 7).
pub fn plan_requests(
    cat: &Catalog,
    id: &str,
    tf: Tf,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<usize, DataError> {
    let gaps = missing_date_ranges(cat, id, tf, from, to)?;
    Ok(match (gaps.first(), gaps.last()) {
        (Some((first, _)), Some((_, last))) => {
            if tf == Tf::D1 {
                1
            } else {
                chunk_dates(*first, *last).len()
            }
        }
        _ => 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockCorpActionApi {
        calls: std::sync::Arc<std::sync::Mutex<Vec<(NaiveDate, NaiveDate)>>>,
        all_dates: Vec<NaiveDate>,
        scale: f64,
    }

    impl HistoryApi for MockCorpActionApi {
        fn intraday(
            &self,
            _id: &str,
            _instrument: &str,
            _interval: &str,
            from: NaiveDate,
            to: NaiveDate,
        ) -> Result<Vec<Bar>, DataError> {
            self.calls.lock().unwrap().push((from, to));
            Ok(self
                .all_dates
                .iter()
                .filter(|d| **d >= from && **d <= to)
                .map(|d| Bar {
                    ts: d
                        .and_hms_opt(9, 15, 0)
                        .unwrap()
                        .and_local_timezone(Kolkata)
                        .single()
                        .unwrap()
                        .timestamp(),
                    open: 100.0 * self.scale,
                    high: 105.0 * self.scale,
                    low: 95.0 * self.scale,
                    close: 102.0 * self.scale,
                    volume: 1000.0,
                })
                .collect())
        }
        fn daily(
            &self,
            id: &str,
            instrument: &str,
            from: NaiveDate,
            to: NaiveDate,
        ) -> Result<Vec<Bar>, DataError> {
            self.intraday(id, instrument, "day", from, to)
        }
    }

    #[test]
    fn corporate_action_rebuild_refetches_full_history_and_records_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_corp_action_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.sqlite");
        let d0 = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(); // Fri (outside incremental range)
        let d1 = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(); // Mon
        let d2 = NaiveDate::from_ymd_opt(2026, 1, 6).unwrap(); // Tue
        let d3 = NaiveDate::from_ymd_opt(2026, 1, 7).unwrap(); // Wed
        let d4 = NaiveDate::from_ymd_opt(2026, 1, 8).unwrap(); // Thu

        // Initial load: d0, d2, d3 at scale 1.0 (d1 left missing so d1..=d4 overlaps d2..=d3).
        {
            let mut u = Updater {
                client: Box::new(MockCorpActionApi {
                    calls: Default::default(),
                    all_dates: vec![d0, d2, d3],
                    scale: 1.0,
                }),
                catalog: Catalog::open(&db).unwrap(),
                store: Store::new(&dir),
                max_retries: 0,
                margin_seconds: 0,
                reference_symbol_id: None,
                budget_cap: DEFAULT_BUDGET_CAP,
            };
            u.update("1001", Tf::D1, "EQUITY", d0, d0).unwrap();
            u.update("1001", Tf::D1, "EQUITY", d2, d3).unwrap();
        }

        // Incremental update over d1..=d4 with split (scale 0.5) overlapping d2..=d3; d0 is NOT in chunks.
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let mut u = Updater {
                client: Box::new(MockCorpActionApi {
                    calls: std::sync::Arc::clone(&calls),
                    all_dates: vec![d0, d1, d2, d3, d4],
                    scale: 0.5,
                }),
                catalog: Catalog::open(&db).unwrap(),
                store: Store::new(&dir),
                max_retries: 0,
                margin_seconds: 0,
                reference_symbol_id: None,
                budget_cap: DEFAULT_BUDGET_CAP,
            };
            u.update("1001", Tf::D1, "EQUITY", d1, d4).unwrap();

            // Must still cover d0..=d4 with split-adjusted prices AND have sessions recorded.
            assert!(
                u.catalog.missing_dates("1001", Tf::D1, d0, d4).unwrap().is_empty(),
                "expected d0..=d4 covered after corporate action rebuild"
            );
            let sid = u.catalog.series("1001", Tf::D1).unwrap();
            let path: String = u
                .catalog
                .conn
                .query_row("SELECT path FROM partitions WHERE series_id=?1", [sid], |r| {
                    r.get(0)
                })
                .unwrap();
            let bars = read_bars(&dir.join(path)).unwrap();
            assert_eq!(bars.len(), 5, "d0 must not be deleted by corporate action rebuild");
            assert!(bars.iter().all(|b| (b.close - 51.0).abs() < 1e-6));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corporate_action_rebuild_preserves_existing_files_on_db_commit_failure() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_corp_action_fail_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.sqlite");
        let d0 = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        let d1 = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 1, 6).unwrap();
        let d3 = NaiveDate::from_ymd_opt(2026, 1, 7).unwrap();
        let d4 = NaiveDate::from_ymd_opt(2026, 1, 8).unwrap();

        let (part_path, orig_bytes, orig_checksum) = {
            let mut u = Updater {
                client: Box::new(MockCorpActionApi {
                    calls: Default::default(),
                    all_dates: vec![d0, d2, d3],
                    scale: 1.0,
                }),
                catalog: Catalog::open(&db).unwrap(),
                store: Store::new(&dir),
                max_retries: 0,
                margin_seconds: 0,
                reference_symbol_id: None,
                budget_cap: DEFAULT_BUDGET_CAP,
            };
            u.update("1001", Tf::D1, "EQUITY", d0, d0).unwrap();
            u.update("1001", Tf::D1, "EQUITY", d2, d3).unwrap();
            let sid = u.catalog.series("1001", Tf::D1).unwrap();
            let (rel, sum): (String, String) = u
                .catalog
                .conn
                .query_row(
                    "SELECT path, checksum FROM partitions WHERE series_id=?1",
                    [sid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let full = dir.join(rel);
            let bytes = std::fs::read(&full).unwrap();
            (full, bytes, sum)
        };

        // Simulate DB failure when replacing partitions during corporate-action rebuild.
        let cat = Catalog::open(&db).unwrap();
        cat.conn
            .execute_batch(
                "CREATE TRIGGER fail_part_insert BEFORE INSERT ON partitions \
                 BEGIN SELECT RAISE(ABORT, 'simulated db failure'); END;",
            )
            .unwrap();
        let mut u = Updater {
            client: Box::new(MockCorpActionApi {
                calls: Default::default(),
                all_dates: vec![d0, d1, d2, d3, d4],
                scale: 0.5,
            }),
            catalog: cat,
            store: Store::new(&dir),
            max_retries: 0,
            margin_seconds: 0,
            reference_symbol_id: None,
            budget_cap: DEFAULT_BUDGET_CAP,
        };
        let res = u.update("1001", Tf::D1, "EQUITY", d1, d4);
        assert!(res.is_err(), "rebuild must fail when DB trigger aborts");

        // Existing Parquet file and catalog row must remain intact with no temp/backup leftovers.
        assert!(part_path.exists(), "existing parquet file must survive failed rebuild");
        assert_eq!(std::fs::read(&part_path).unwrap(), orig_bytes);
        let sid = u.catalog.series("1001", Tf::D1).unwrap();
        let (rows, sum, needs_refresh): (i64, String, i64) = u
            .catalog
            .conn
            .query_row(
                "SELECT p.rows, p.checksum, s.needs_refresh FROM partitions p \
                 JOIN series s ON s.id=p.series_id WHERE p.series_id=?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(rows, 3);
        assert_eq!(sum, orig_checksum);
        assert_eq!(needs_refresh, 0);

        let leftovers: Vec<_> = std::fs::read_dir(part_path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-") || n.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "expected no leftover tmp/bak files, got {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corporate_action_rebuild_removes_superseded_partition_only_after_commit() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_corp_action_superseded_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.sqlite");
        let old_yr = NaiveDate::from_ymd_opt(2025, 12, 31).unwrap();
        let d1 = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 1, 6).unwrap();
        let d3 = NaiveDate::from_ymd_opt(2026, 1, 7).unwrap();
        let d4 = NaiveDate::from_ymd_opt(2026, 1, 8).unwrap();

        // Initial load spans 2025 and 2026 partitions.
        let old_2025_path = {
            let mut u = Updater {
                client: Box::new(MockCorpActionApi {
                    calls: Default::default(),
                    all_dates: vec![old_yr, d2, d3],
                    scale: 1.0,
                }),
                catalog: Catalog::open(&db).unwrap(),
                store: Store::new(&dir),
                max_retries: 0,
                margin_seconds: 0,
                reference_symbol_id: None,
                budget_cap: DEFAULT_BUDGET_CAP,
            };
            u.update("1001", Tf::D1, "EQUITY", old_yr, old_yr).unwrap();
            u.update("1001", Tf::D1, "EQUITY", d2, d3).unwrap();
            dir.join("candles").join("1001").join("1d").join("2025.parquet")
        };
        assert!(old_2025_path.exists());

        // Rebuild returns only 2026 bars (2025 is superseded) -> commit succeeds and deletes 2025.parquet.
        let mut u = Updater {
            client: Box::new(MockCorpActionApi {
                calls: Default::default(),
                all_dates: vec![d1, d2, d3, d4],
                scale: 0.5,
            }),
            catalog: Catalog::open(&db).unwrap(),
            store: Store::new(&dir),
            max_retries: 0,
            margin_seconds: 0,
            reference_symbol_id: None,
            budget_cap: DEFAULT_BUDGET_CAP,
        };
        u.update("1001", Tf::D1, "EQUITY", d1, d4).unwrap();
        assert!(!old_2025_path.exists(), "superseded 2025 partition must be deleted after commit");
        let new_2026_path = dir.join("candles").join("1001").join("1d").join("2026.parquet");
        let bars = read_bars(&new_2026_path).unwrap();
        assert_eq!(bars.len(), 4);
        assert!(bars.iter().all(|b| (b.close - 51.0).abs() < 1e-6));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corporate_action_rebuild_preserves_old_file_when_stage_write_fails() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_corp_action_stage_fail_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::new(&dir);
        // Block the target directory with a regular file so stage_series_partitions fails cleanly.
        let blocker = dir.join("candles").join("1001").join("1d");
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, b"sentinel").unwrap();
        let ts = NaiveDate::from_ymd_opt(2026, 1, 5)
            .unwrap()
            .and_hms_opt(9, 15, 0)
            .unwrap()
            .and_local_timezone(Kolkata)
            .single()
            .unwrap()
            .timestamp();
        let bar = Bar {
            ts,
            open: 10.0,
            high: 11.0,
            low: 9.0,
            close: 10.5,
            volume: 100.0,
        };
        assert!(store.stage_series_partitions("1001", Tf::D1, &[bar]).is_err());
        assert_eq!(std::fs::read(&blocker).unwrap(), b"sentinel");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_reference_response_does_not_poison_existing_trading_days() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_ref_empty_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.sqlite");
        let mon = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let tue = NaiveDate::from_ymd_opt(2026, 1, 6).unwrap();
        let wed = NaiveDate::from_ymd_opt(2026, 1, 7).unwrap();

        // Seed Tuesday with real trading bars for reference symbol "REF".
        {
            let mut u = Updater {
                client: Box::new(MockCorpActionApi {
                    calls: Default::default(),
                    all_dates: vec![tue],
                    scale: 1.0,
                }),
                catalog: Catalog::open(&db).unwrap(),
                store: Store::new(&dir),
                max_retries: 0,
                margin_seconds: 0,
                reference_symbol_id: Some("REF".into()),
                budget_cap: DEFAULT_BUDGET_CAP,
            };
            u.update("REF", Tf::D1, "EQUITY", tue, tue).unwrap();
        }

        // Empty response spanning Mon..=Wed must mark Mon and Wed non-trading, NOT Tue.
        let mut u = Updater {
            client: Box::new(MockCorpActionApi {
                calls: Default::default(),
                all_dates: vec![],
                scale: 1.0,
            }),
            catalog: Catalog::open(&db).unwrap(),
            store: Store::new(&dir),
            max_retries: 0,
            margin_seconds: 0,
            reference_symbol_id: Some("REF".into()),
            budget_cap: DEFAULT_BUDGET_CAP,
        };
        u.update("REF", Tf::D1, "EQUITY", mon, wed).unwrap();

        assert!(u.catalog.is_holiday(mon).unwrap(), "Mon should be marked reference-empty");
        assert!(!u.catalog.is_holiday(tue).unwrap(), "Tue with real session bars must NOT be poisoned");
        assert!(u.catalog.is_holiday(wed).unwrap(), "Wed should be marked reference-empty");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reference_missing_day_is_retried_before_marking_holiday() {
        struct FlakyRefApi {
            day_to_recover: NaiveDate,
            calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl HistoryApi for FlakyRefApi {
            fn intraday(
                &self,
                _id: &str,
                _instrument: &str,
                _interval: &str,
                _from: NaiveDate,
                _to: NaiveDate,
            ) -> Result<Vec<Bar>, DataError> {
                Ok(Vec::new())
            }
            fn daily(
                &self,
                _id: &str,
                _instrument: &str,
                from: NaiveDate,
                to: NaiveDate,
            ) -> Result<Vec<Bar>, DataError> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    // Initial chunk returns only `from` (missing `to` = day_to_recover).
                    let ts = from
                        .and_hms_opt(9, 15, 0)
                        .unwrap()
                        .and_local_timezone(Kolkata)
                        .single()
                        .unwrap()
                        .timestamp();
                    Ok(vec![Bar {
                        ts,
                        open: 100.0,
                        high: 101.0,
                        low: 99.0,
                        close: 100.5,
                        volume: 100.0,
                    }])
                } else if from == self.day_to_recover && to == self.day_to_recover {
                    // Per-day retry recovers the missing trading day.
                    let ts = from
                        .and_hms_opt(9, 15, 0)
                        .unwrap()
                        .and_local_timezone(Kolkata)
                        .single()
                        .unwrap()
                        .timestamp();
                    Ok(vec![Bar {
                        ts,
                        open: 101.0,
                        high: 102.0,
                        low: 100.0,
                        close: 101.5,
                        volume: 150.0,
                    }])
                } else {
                    Ok(Vec::new())
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "algomln_ref_retry_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.sqlite");
        let mon = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let tue = NaiveDate::from_ymd_opt(2026, 1, 6).unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut u = Updater {
            client: Box::new(FlakyRefApi {
                day_to_recover: tue,
                calls: std::sync::Arc::clone(&calls),
            }),
            catalog: Catalog::open(&db).unwrap(),
            store: Store::new(&dir),
            max_retries: 2,
            margin_seconds: 0,
            reference_symbol_id: Some("REF".into()),
            budget_cap: DEFAULT_BUDGET_CAP,
        };
        u.update("REF", Tf::D1, "EQUITY", mon, tue).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "must retry missing day on reference symbol");
        assert!(!u.catalog.is_holiday(tue).unwrap(), "recovered trading day must not be marked holiday");
        assert!(u.catalog.missing_dates("REF", Tf::D1, mon, tue).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_d1_filters_incomplete_same_day_bar() {
        let now = chrono::Utc::now().with_timezone(&Kolkata);
        let today = now.date_naive();
        let future_date = today + chrono::Days::new(1);
        let future_ts = future_date
            .and_hms_opt(9, 15, 0)
            .unwrap()
            .and_local_timezone(Kolkata)
            .single()
            .unwrap()
            .timestamp();
        let bar = Bar {
            ts: future_ts,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            volume: 10.0,
        };
        assert!(filter_completed_d1(vec![bar], now.timestamp()).is_empty());
    }
}
