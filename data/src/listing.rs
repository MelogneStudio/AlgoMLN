//! NSE `EQUITY_L.csv` listing-date fetcher, parser, cache, ISIN join, and
//! persisted per-symbol first-data-date cache.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime};

use chrono::NaiveDate;

use crate::error::DataError;

pub const EQUITY_L_URL: &str = "https://nsearchives.nseindia.com/content/equities/EQUITY_L.csv";
pub const LISTING_CACHE_TTL_SECS: u64 = 24 * 60 * 60;

/// Minimum sane NSE equity listing date (NSE equities began trading in 1994).
const MIN_LISTING_DATE: NaiveDate = match NaiveDate::from_ymd_opt(1994, 1, 1) {
    Some(d) => d,
    None => unreachable!(),
};

/// Parses NSE's `DD-Mon-YY` listing date with an explicit pivot (`90..=99 -> 1990..=1999`,
/// `00..=89 -> 2000..=2089`), locale-independent month names, and sanity bounds `[1994-01-01, today]`.
pub fn parse_nse_listing_date(raw: &str, today: NaiveDate) -> Option<NaiveDate> {
    let s = raw.trim();
    let mut parts = s.split('-');
    let dd_str = parts.next()?.trim();
    let mon_str = parts.next()?.trim();
    let yy_str = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }

    let day: u32 = dd_str.parse().ok()?;
    let month: u32 = match mon_str.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };

    let year: i32 = if yy_str.len() == 2 {
        let yy: i32 = yy_str.parse().ok()?;
        if !(0..=99).contains(&yy) {
            return None;
        }
        if yy >= 90 {
            1900 + yy
        } else {
            2000 + yy
        }
    } else if yy_str.len() == 4 {
        yy_str.parse().ok()?
    } else {
        return None;
    };

    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    if date < MIN_LISTING_DATE || date > today {
        return None;
    }
    Some(date)
}

/// Parses NSE `EQUITY_L.csv` into an `ISIN -> listing_date` map.
///
/// - Trims leading/trailing spaces in CSV headers (NSE headers have leading spaces).
/// - Uses a full CSV parser to handle quoted company names with commas.
/// - Does not filter by `SERIES` (includes `EQ`, `BE`, etc.).
pub fn parse_equity_l_csv<R: Read>(
    reader: R,
    today: NaiveDate,
) -> Result<HashMap<String, NaiveDate>, DataError> {
    let mut rdr = csv::ReaderBuilder::new().flexible(true).from_reader(reader);
    let headers = rdr
        .headers()
        .map_err(|e| DataError::Invalid(format!("invalid EQUITY_L.csv headers: {e}")))?
        .clone();

    let mut isin_idx = None;
    let mut date_idx = None;
    for (i, h) in headers.iter().enumerate() {
        match h.trim().to_ascii_uppercase().as_str() {
            "ISIN NUMBER" => isin_idx = Some(i),
            "DATE OF LISTING" => date_idx = Some(i),
            _ => {}
        }
    }
    let isin_idx = isin_idx
        .ok_or_else(|| DataError::Invalid("EQUITY_L.csv missing ISIN NUMBER column".into()))?;
    let date_idx = date_idx
        .ok_or_else(|| DataError::Invalid("EQUITY_L.csv missing DATE OF LISTING column".into()))?;

    let mut out = HashMap::new();
    for rec in rdr.records() {
        let rec = rec.map_err(|e| DataError::Invalid(format!("EQUITY_L.csv row error: {e}")))?;
        let Some(isin_raw) = rec.get(isin_idx).map(str::trim) else {
            continue;
        };
        if isin_raw.is_empty() {
            continue;
        }
        let Some(date_raw) = rec.get(date_idx) else {
            continue;
        };
        if let Some(date) = parse_nse_listing_date(date_raw, today) {
            out.insert(isin_raw.to_ascii_uppercase(), date);
        }
    }
    Ok(out)
}

/// Joins Dhan `SECURITY_ID -> ISIN` with `ISIN -> listing_date` by ISIN (survives symbol renames).
pub fn join_listing_dates_by_isin(
    isin_by_id: &HashMap<String, String>,
    listing_by_isin: &HashMap<String, NaiveDate>,
) -> HashMap<String, NaiveDate> {
    let mut out = HashMap::new();
    for (sec_id, isin) in isin_by_id {
        if let Some(&date) = listing_by_isin.get(&isin.to_ascii_uppercase()) {
            out.insert(sec_id.clone(), date);
        }
    }
    out
}

/// Loads `EQUITY_L.csv` from `override_path` if supplied, otherwise from `cache_path` (if fresh
/// within 24h) or by fetching NSE with browser-like headers. Falls back to stale cache with a
/// warning if refresh fails.
pub fn load_listing_dates(
    cache_path: &Path,
    override_path: Option<&Path>,
    today: NaiveDate,
) -> Result<HashMap<String, NaiveDate>, DataError> {
    load_listing_dates_with_fetcher(
        cache_path,
        override_path,
        today,
        Duration::from_secs(LISTING_CACHE_TTL_SECS),
        fetch_equity_l_from_nse,
    )
}

pub(crate) fn load_listing_dates_with_fetcher<F>(
    cache_path: &Path,
    override_path: Option<&Path>,
    today: NaiveDate,
    ttl: Duration,
    fetch_fn: F,
) -> Result<HashMap<String, NaiveDate>, DataError>
where
    F: FnOnce() -> Result<Vec<u8>, DataError>,
{
    if let Some(path) = override_path {
        let bytes = fs::read(path)?;
        return parse_equity_l_csv(bytes.as_slice(), today);
    }

    let is_fresh = fs::metadata(cache_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|age| age < ttl);

    if is_fresh {
        if let Ok(bytes) = fs::read(cache_path) {
            if let Ok(parsed) = parse_equity_l_csv(bytes.as_slice(), today) {
                return Ok(parsed);
            }
        }
    }

    match fetch_fn() {
        Ok(bytes) => match parse_equity_l_csv(bytes.as_slice(), today) {
            Ok(parsed) if !parsed.is_empty() => {
                if let Err(e) = write_bytes_atomic(cache_path, &bytes) {
                    eprintln!(
                        "warning: failed to write listing cache {}: {e}",
                        cache_path.display()
                    );
                }
                Ok(parsed)
            }
            Ok(_) => {
                use_stale_or_empty(cache_path, today, "fetched EQUITY_L.csv had no valid rows")
            }
            Err(e) => use_stale_or_empty(cache_path, today, &e.to_string()),
        },
        Err(e) => use_stale_or_empty(cache_path, today, &e.to_string()),
    }
}

fn use_stale_or_empty(
    cache_path: &Path,
    today: NaiveDate,
    reason: &str,
) -> Result<HashMap<String, NaiveDate>, DataError> {
    if cache_path.exists() {
        match fs::read(cache_path).and_then(|b| {
            parse_equity_l_csv(b.as_slice(), today)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        }) {
            Ok(parsed) => {
                eprintln!(
                    "warning: failed to refresh NSE listing dates ({reason}); using stale cache {}",
                    cache_path.display()
                );
                return Ok(parsed);
            }
            Err(e) => {
                eprintln!(
                    "warning: failed to read stale listing cache {}: {e}",
                    cache_path.display()
                );
            }
        }
    } else {
        eprintln!(
            "warning: failed to fetch NSE listing dates ({reason}); proceeding with bisect fallback"
        );
    }
    Ok(HashMap::new())
}

fn fetch_equity_l_from_nse() -> Result<Vec<u8>, DataError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| DataError::Invalid(format!("http client build failed: {e}")))?;
    let resp = client
        .get(EQUITY_L_URL)
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36",
        )
        .header(
            reqwest::header::ACCEPT,
            "text/csv,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header(reqwest::header::REFERER, "https://www.nseindia.com/")
        .send()
        .map_err(|e| DataError::Invalid(format!("NSE listing fetch failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(DataError::Invalid(format!(
            "NSE listing fetch returned HTTP {}",
            resp.status()
        )));
    }
    resp.bytes()
        .map(|b| b.to_vec())
        .map_err(|e| DataError::Invalid(format!("NSE listing body read failed: {e}")))
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Persisted map of `"{security_id}:{tf}" -> earliest date with data`.
#[derive(Debug, Default, Clone)]
pub struct FirstDataCache {
    entries: BTreeMap<String, NaiveDate>,
}

impl FirstDataCache {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let entries = serde_json::from_str(&raw).unwrap_or_default();
        Self { entries }
    }

    pub fn key(security_id: &str, tf: &str) -> String {
        format!("{security_id}:{tf}")
    }

    pub fn get(&self, security_id: &str, tf: &str) -> Option<NaiveDate> {
        self.entries.get(&Self::key(security_id, tf)).copied()
    }

    pub fn insert(&mut self, security_id: &str, tf: &str, date: NaiveDate) {
        self.entries.insert(Self::key(security_id, tf), date);
    }

    pub fn save(&self, path: &Path) -> Result<(), DataError> {
        let json = serde_json::to_vec_pretty(&self.entries).map_err(|e| {
            DataError::Invalid(format!("failed to serialize first-data cache: {e}"))
        })?;
        write_bytes_atomic(path, &json)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_two_digit_years_with_explicit_pivot_and_bounds() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        assert_eq!(
            parse_nse_listing_date("19-Jul-95", today),
            NaiveDate::from_ymd_opt(1995, 7, 19)
        );
        assert_eq!(
            parse_nse_listing_date("06-Oct-08", today),
            NaiveDate::from_ymd_opt(2008, 10, 6)
        );
        assert_eq!(
            parse_nse_listing_date("20-Apr-26", today),
            NaiveDate::from_ymd_opt(2026, 4, 20)
        );
        // Reject pre-1994 and future dates
        assert_eq!(parse_nse_listing_date("31-Dec-93", today), None);
        assert_eq!(parse_nse_listing_date("04-Dec-26", today), None);
        assert_eq!(parse_nse_listing_date("15-Jan-27", today), None);
    }

    #[test]
    fn trims_headers_handles_quoted_commas_and_does_not_filter_series() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let csv = "\
SYMBOL, NAME OF COMPANY, SERIES, DATE OF LISTING, PAID UP VALUE, MARKET LOT, ISIN NUMBER, FACE VALUE
OLDCO,\"Foo, Bar & Co. Ltd.\",BE,06-Oct-08,10,1,INE001A01011,10
RECENT,\"Recent Corp, Inc.\",EQ,20-Apr-26,10,1,INE002A01022,10
";
        let map = parse_equity_l_csv(csv.as_bytes(), today).unwrap();
        assert_eq!(
            map.get("INE001A01011").copied(),
            NaiveDate::from_ymd_opt(2008, 10, 6)
        );
        assert_eq!(
            map.get("INE002A01022").copied(),
            NaiveDate::from_ymd_opt(2026, 4, 20)
        );
    }

    #[test]
    fn isin_join_survives_symbol_rename() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let dhan_csv = "EXCH_ID,SEGMENT,SECURITY_ID,ISIN,UNDERLYING_SECURITY_ID,UNDERLYING_SYMBOL,INSTRUMENT,INSTRUMENT_TYPE,SERIES,LOT_SIZE,TICK_SIZE\n\
            NSE,E,9999,INE001A01011,9999,NEWNAME,EQUITY,ES,EQ,1,5\n";
        let parsed = dhan_api::parse_scrip_master_detailed(dhan_csv.as_bytes()).unwrap();
        let nse_csv = "SYMBOL, NAME OF COMPANY, SERIES, DATE OF LISTING, PAID UP VALUE, MARKET LOT, ISIN NUMBER, FACE VALUE\n\
            OLDNAME,Old Co Ltd,EQ,19-Jul-95,10,1,INE001A01011,10\n";
        let by_isin = parse_equity_l_csv(nse_csv.as_bytes(), today).unwrap();
        let joined = join_listing_dates_by_isin(&parsed.isin_by_id, &by_isin);
        assert_eq!(
            joined.get("9999").copied(),
            NaiveDate::from_ymd_opt(1995, 7, 19)
        );
    }

    #[test]
    fn stale_cache_is_used_when_nse_fetch_fails() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "algomln-listing-stale-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cache_path = dir.join("equity_l.csv");
        fs::write(
            &cache_path,
            "SYMBOL, NAME OF COMPANY, SERIES, DATE OF LISTING, PAID UP VALUE, MARKET LOT, ISIN NUMBER, FACE VALUE\n\
             STALECO,Stale Co,EQ,06-Oct-08,10,1,INE999A01099,10\n",
        )
        .unwrap();

        let map = load_listing_dates_with_fetcher(&cache_path, None, today, Duration::ZERO, || {
            Err(DataError::Invalid("403 forbidden".into()))
        })
        .unwrap();
        assert_eq!(
            map.get("INE999A01099").copied(),
            NaiveDate::from_ymd_opt(2008, 10, 6)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
