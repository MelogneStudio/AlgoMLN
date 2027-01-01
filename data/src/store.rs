use crate::catalog::Catalog;
use crate::error::DataError;
use crate::types::{Bar, PartitionMeta, Tf};
use arrow_array::{Array, Float64Array, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use chrono::{DateTime, Utc};
use chrono_tz::Asia::Kolkata;
use parquet::{
    arrow::{arrow_reader::ParquetRecordBatchReaderBuilder, ArrowWriter},
    basic::Compression,
    file::properties::WriterProperties,
};
use rusqlite::params;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn validate_id(id: &str) -> Result<(), DataError> {
        if id.is_empty()
            || id.trim().is_empty()
            || id.contains('/')
            || id.contains('\\')
            || id.contains(':')
            || id.contains("..")
            || id.starts_with('.')
            || id.ends_with('.')
            || id.ends_with(' ')
            || id.chars().any(char::is_control)
        {
            return Err(DataError::Invalid(format!("invalid security_id: {id:?}")));
        }
        let stem = id.split('.').next().unwrap_or(id).to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            return Err(DataError::Invalid(format!(
                "invalid reserved security_id: {id:?}"
            )));
        }
        Ok(())
    }

    fn partition(&self, id: &str, tf: Tf, ts: i64) -> PathBuf {
        let dt = DateTime::<Utc>::from_timestamp(ts, 0)
            .unwrap_or(DateTime::UNIX_EPOCH)
            .with_timezone(&Kolkata);
        let period = if tf == Tf::D1 {
            dt.format("%Y").to_string()
        } else {
            dt.format("%Y-%m").to_string()
        };
        self.root
            .join("candles")
            .join(id)
            .join(tf.as_str())
            .join(format!("{period}.parquet"))
    }

    pub fn write_partitions(
        &self,
        id: &str,
        tf: Tf,
        bars: &[Bar],
    ) -> Result<Vec<PartitionMeta>, DataError> {
        Self::validate_id(id)?;
        let mut groups: BTreeMap<PathBuf, Vec<Bar>> = BTreeMap::new();
        for b in bars {
            groups
                .entry(self.partition(id, tf, b.ts))
                .or_default()
                .push(b.clone());
        }
        let mut out = Vec::new();
        for (path, chunk) in groups {
            let (sum, first, last, n) = self.write_one(&path, &chunk)?;
            out.push(PartitionMeta {
                path,
                checksum: sum,
                first_ts: first,
                last_ts: last,
                rows: n,
            });
        }
        Ok(out)
    }

    pub(crate) fn stage_series_partitions(
        &self,
        id: &str,
        tf: Tf,
        bars: &[Bar],
    ) -> Result<StagedSeries, DataError> {
        Self::validate_id(id)?;
        let mut groups: BTreeMap<PathBuf, BTreeMap<i64, Bar>> = BTreeMap::new();
        for b in bars {
            groups
                .entry(self.partition(id, tf, b.ts))
                .or_default()
                .insert(b.ts, b.clone());
        }
        let mut staged = StagedSeries {
            parts: Vec::with_capacity(groups.len()),
            installed: Vec::new(),
        };
        for (target_path, row_map) in groups {
            if let Some(p) = target_path.parent() {
                fs::create_dir_all(p)?;
            }
            let rows: Vec<Bar> = row_map.into_values().collect();
            let tmp_path = unique_tmp_path(&target_path, "tmp");
            let sum = write_parquet_file(&tmp_path, &rows)?;
            let first_ts = rows.first().unwrap().ts;
            let last_ts = rows.last().unwrap().ts;
            let row_count = rows.len();
            staged.parts.push(StagedPartition {
                tmp_path,
                target_path: target_path.clone(),
                meta: PartitionMeta {
                    path: target_path,
                    checksum: sum,
                    first_ts,
                    last_ts,
                    rows: row_count,
                },
            });
        }
        Ok(staged)
    }

    pub(crate) fn remove_superseded_files(
        &self,
        id: &str,
        tf: Tf,
        old_paths: &[PathBuf],
        keep_paths: &std::collections::HashSet<String>,
    ) {
        let norm = |p: &Path| p.to_string_lossy().replace('\\', "/");
        for old in old_paths {
            if !keep_paths.contains(&norm(old)) {
                let _ = fs::remove_file(old);
            }
        }
        if Self::validate_id(id).is_ok() {
            let dir = self.root.join("candles").join(id).join(tf.as_str());
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && p.extension().and_then(|x| x.to_str()) == Some("parquet")
                        && !keep_paths.contains(&norm(&p))
                    {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
    }

    fn write_one(&self, path: &Path, bars: &[Bar]) -> Result<(String, i64, i64, usize), DataError> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let existing = if path.exists() {
            read_bars(path)?
        } else {
            Vec::new()
        };
        let existing_map: HashMap<i64, &Bar> = existing.iter().map(|b| (b.ts, b)).collect();
        if !existing.is_empty()
            && bars
                .iter()
                .all(|b| existing_map.get(&b.ts).is_some_and(|old| *old == b))
        {
            let sum = checksum(path)?;
            return Ok((
                sum,
                existing.first().unwrap().ts,
                existing.last().unwrap().ts,
                existing.len(),
            ));
        }
        let mut map: BTreeMap<i64, Bar> = existing.into_iter().map(|b| (b.ts, b)).collect();
        for b in bars {
            map.insert(b.ts, b.clone());
        }
        let rows: Vec<_> = map.into_values().collect();
        let tmp = unique_tmp_path(path, "tmp");
        let sum = write_parquet_file(&tmp, &rows)?;
        if let Err(e) = atomic_replace(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok((
            sum,
            rows.first().unwrap().ts,
            rows.last().unwrap().ts,
            rows.len(),
        ))
    }

    pub fn reconcile(&self, cat: &mut Catalog) -> Result<(), DataError> {
        let mut files: HashMap<String, (PathBuf, String)> = HashMap::new();
        let base = self.root.join("candles");
        if base.exists() {
            for p in walk(&base)? {
                if p.extension().and_then(|x| x.to_str()) == Some("parquet") {
                    let rel_norm = normalize_rel_path(&self.root, &p);
                    let sum = checksum(&p)?;
                    files.insert(rel_norm, (p, sum));
                }
            }
        }
        // IMMEDIATE so the read-before-write (SELECT partitions, then DELETE/UPDATE)
        // takes the write lock up front: under a concurrent bulk run this avoids a
        // stale-snapshot SQLITE_BUSY between workers; serially it is unchanged.
        let tx = cat
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut q = tx.prepare(
            "SELECT p.series_id,p.path,p.checksum,p.first_ts,p.last_ts FROM partitions p",
        )?;
        let entries = q
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(q);
        let mut healthy_keys = std::collections::HashSet::new();
        for (sid, rel, hash, _, _) in &entries {
            let rel_norm = rel.replace('\\', "/");
            if files.get(&rel_norm).is_some_and(|(_, found)| found == hash) {
                healthy_keys.insert((*sid, rel_norm));
            }
        }
        let mut matched_files = std::collections::HashSet::new();
        let mut affected = std::collections::HashSet::new();
        for (sid, rel, hash, first_ts, last_ts) in entries {
            let rel_norm = rel.replace('\\', "/");
            match files.get(&rel_norm) {
                Some((_, found)) if found == &hash => {
                    matched_files.insert(rel_norm.clone());
                    if rel != rel_norm {
                        tx.execute(
                            "UPDATE OR IGNORE partitions SET path=?1 WHERE series_id=?2 AND path=?3",
                            params![rel_norm, sid, rel],
                        )?;
                    }
                }
                Some(_) | None => {
                    affected.insert(sid);
                    tx.execute(
                        "DELETE FROM partitions WHERE series_id=?1 AND path=?2",
                        params![sid, rel],
                    )?;
                    if !healthy_keys.contains(&(sid, rel_norm)) {
                        tx.execute(
                            "DELETE FROM coverage WHERE series_id=?1 AND end_ts >= ?2 AND start_ts <= ?3",
                            params![sid, first_ts, last_ts],
                        )?;
                        tx.execute(
                            "DELETE FROM sessions WHERE series_id=?1 AND last_ts >= ?2 AND first_ts <= ?3",
                            params![sid, first_ts, last_ts],
                        )?;
                        tx.execute("INSERT INTO quality(series_id,kind,detail) SELECT ?1,'reconcile_missing_or_checksum','partition removed from catalog coverage' WHERE NOT EXISTS(SELECT 1 FROM quality WHERE series_id=?1 AND kind='reconcile_missing_or_checksum')",[sid])?;
                    }
                }
            }
        }
        for sid in affected {
            tx.execute(
                "UPDATE series SET \
                 first_ts=(SELECT MIN(first_ts) FROM partitions WHERE series_id=?1), \
                 last_ts=(SELECT MAX(last_ts) FROM partitions WHERE series_id=?1), \
                 rows=(SELECT COALESCE(SUM(rows),0) FROM partitions WHERE series_id=?1) \
                 WHERE id=?1",
                [sid],
            )?;
        }
        for (rel_norm, (orphan, _)) in files {
            if !matched_files.contains(&rel_norm) {
                let detail = orphan.to_string_lossy().replace('\\', "/");
                tx.execute("INSERT INTO quality(kind,detail) SELECT 'reconcile_orphan_file',?1 WHERE NOT EXISTS(SELECT 1 FROM quality WHERE kind='reconcile_orphan_file' AND detail=?1)",[detail])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_series_files(&self, id: &str, tf: Tf) -> Result<(), DataError> {
        Self::validate_id(id)?;
        let dir = self.root.join("candles").join(id).join(tf.as_str());
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
}

pub(crate) fn normalize_rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(windows)]
pub(crate) fn atomic_replace(from: &Path, to: &Path) -> Result<(), DataError> {
    use std::os::windows::ffi::OsStrExt;
    let src: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut attempts = 0;
    loop {
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
                    | windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        let code = err.raw_os_error().unwrap_or(0) as u32;
        // ERROR_ACCESS_DENIED (5) or ERROR_SHARING_VIOLATION (32)
        if (code == 5 || code == 32) && attempts < 10 {
            attempts += 1;
            std::thread::sleep(std::time::Duration::from_millis(15 * attempts as u64));
            continue;
        }
        return Err(err.into());
    }
}

#[cfg(not(windows))]
pub(crate) fn atomic_replace(from: &Path, to: &Path) -> Result<(), DataError> {
    fs::rename(from, to)?;
    Ok(())
}

pub(crate) struct StagedPartition {
    pub(crate) tmp_path: PathBuf,
    pub(crate) target_path: PathBuf,
    pub(crate) meta: PartitionMeta,
}

struct InstalledBackup {
    target_path: PathBuf,
    backup_path: Option<PathBuf>,
}

/// Holds staged Parquet temp files and backups of overwritten partitions.
/// Dropping without calling `finalize()` rolls back any installed replacements
/// and removes unconsumed temp files.
pub(crate) struct StagedSeries {
    pub(crate) parts: Vec<StagedPartition>,
    installed: Vec<InstalledBackup>,
}

impl StagedSeries {
    pub(crate) fn install_all(&mut self) -> Result<(), DataError> {
        for part in &self.parts {
            let backup_path = if part.target_path.exists() {
                let bak = unique_tmp_path(&part.target_path, "bak");
                if fs::hard_link(&part.target_path, &bak).is_err() {
                    if let Err(e) = fs::copy(&part.target_path, &bak) {
                        let _ = fs::remove_file(&bak);
                        self.rollback();
                        return Err(e.into());
                    }
                }
                Some(bak)
            } else {
                None
            };
            if let Err(e) = atomic_replace(&part.tmp_path, &part.target_path) {
                if let Some(bak) = backup_path {
                    let _ = fs::remove_file(&bak);
                }
                self.rollback();
                return Err(e);
            }
            self.installed.push(InstalledBackup {
                target_path: part.target_path.clone(),
                backup_path,
            });
        }
        Ok(())
    }

    pub(crate) fn rollback(&mut self) {
        for entry in self.installed.drain(..).rev() {
            if let Some(bak) = entry.backup_path {
                let _ = atomic_replace(&bak, &entry.target_path);
            } else {
                let _ = fs::remove_file(&entry.target_path);
            }
        }
    }

    pub(crate) fn finalize(mut self) {
        for entry in self.installed.drain(..) {
            if let Some(bak) = entry.backup_path {
                let _ = fs::remove_file(&bak);
            }
        }
        self.parts.clear();
    }
}

impl Drop for StagedSeries {
    fn drop(&mut self) {
        self.rollback();
        for part in &self.parts {
            let _ = fs::remove_file(&part.tmp_path);
        }
    }
}

pub(crate) fn unique_tmp_path(target: &Path, tag: &str) -> PathBuf {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .unwrap_or("tmp");
    target.with_extension(format!(
        "{ext}.{tag}-{}-{}-{}",
        std::process::id(),
        seq,
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ))
}

/// Atomically writes `bytes` to `path` using a unique temp file in the same
/// directory, `sync_all()`, bounded Windows sharing-violation retry, and
/// cleanup on any error.
pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = unique_tmp_path(path, "tmp");
    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = atomic_replace(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(match e {
            DataError::Io(io_err) => io_err,
            other => std::io::Error::new(std::io::ErrorKind::Other, other.to_string()),
        });
    }
    Ok(())
}

fn write_parquet_file(tmp: &Path, rows: &[Bar]) -> Result<String, DataError> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Int64, false),
        Field::new("open", DataType::Float64, false),
        Field::new("high", DataType::Float64, false),
        Field::new("low", DataType::Float64, false),
        Field::new("close", DataType::Float64, false),
        Field::new("volume", DataType::Float64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(
                rows.iter().map(|x| x.ts).collect::<Vec<_>>(),
            )),
            Arc::new(Float64Array::from(
                rows.iter().map(|x| x.open).collect::<Vec<_>>(),
            )),
            Arc::new(Float64Array::from(
                rows.iter().map(|x| x.high).collect::<Vec<_>>(),
            )),
            Arc::new(Float64Array::from(
                rows.iter().map(|x| x.low).collect::<Vec<_>>(),
            )),
            Arc::new(Float64Array::from(
                rows.iter().map(|x| x.close).collect::<Vec<_>>(),
            )),
            Arc::new(Float64Array::from(
                rows.iter().map(|x| x.volume).collect::<Vec<_>>(),
            )),
        ],
    )
    .map_err(|e| DataError::Invalid(e.to_string()))?;
    let res = (|| -> Result<String, DataError> {
        let file = File::create(tmp)?;
        let sync_file = file.try_clone()?;
        let mut hasher = Sha256::new();
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .build();
        {
            let hw = HashingWriter {
                inner: file,
                hasher: &mut hasher,
            };
            let mut writer = ArrowWriter::try_new(hw, schema, Some(props))
                .map_err(|e| DataError::Invalid(e.to_string()))?;
            writer
                .write(&batch)
                .map_err(|e| DataError::Invalid(e.to_string()))?;
            writer
                .close()
                .map_err(|e| DataError::Invalid(e.to_string()))?;
        }
        sync_file.sync_all()?;
        Ok(format!("{:x}", hasher.finalize()))
    })();
    if res.is_err() {
        let _ = fs::remove_file(tmp);
    }
    res
}

struct HashingWriter<'a, W> {
    inner: W,
    hasher: &'a mut Sha256,
}

impl<'a, W: std::io::Write> std::io::Write for HashingWriter<'a, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.inner.write_all(buf)?;
        self.hasher.update(buf);
        Ok(())
    }
}

fn checksum(p: &Path) -> Result<String, DataError> {
    let bytes = fs::read(p)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn walk(root: &Path) -> Result<Vec<PathBuf>, DataError> {
    let mut v = Vec::new();
    for e in fs::read_dir(root)? {
        let p = e?.path();
        if p.is_dir() {
            v.extend(walk(&p)?)
        } else {
            v.push(p)
        }
    }
    Ok(v)
}

pub(crate) fn decode_bars_into(b: &RecordBatch, out: &mut Vec<Bar>) -> Result<(), DataError> {
    const EXPECTED: [&str; 6] = ["ts", "open", "high", "low", "close", "volume"];
    if b.num_columns() < EXPECTED.len() {
        return Err(DataError::Invalid(format!(
            "expected {} parquet columns, got {}",
            EXPECTED.len(),
            b.num_columns()
        )));
    }
    let schema = b.schema();
    for (i, name) in EXPECTED.iter().enumerate() {
        let actual = schema.field(i).name();
        if actual != name {
            return Err(DataError::Invalid(format!(
                "parquet column {i} expected '{name}', got '{actual}'"
            )));
        }
    }
    let ts = b
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or_else(|| DataError::Invalid("ts schema".into()))?;
    if ts.null_count() > 0 {
        return Err(DataError::Invalid("parquet ts column contains nulls".into()));
    }
    let cols: Vec<_> = (1..6)
        .map(|i| {
            let arr = b
                .column(i)
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or_else(|| DataError::Invalid("OHLCV schema".into()))?;
            if arr.null_count() > 0 {
                return Err(DataError::Invalid(format!(
                    "parquet column '{}' contains nulls",
                    EXPECTED[i]
                )));
            }
            Ok(arr)
        })
        .collect::<Result<_, DataError>>()?;
    out.reserve(b.num_rows());
    for i in 0..b.num_rows() {
        out.push(Bar {
            ts: ts.value(i),
            open: cols[0].value(i),
            high: cols[1].value(i),
            low: cols[2].value(i),
            close: cols[3].value(i),
            volume: cols[4].value(i),
        });
    }
    Ok(())
}

pub fn read_bars(path: &Path) -> Result<Vec<Bar>, DataError> {
    let f = File::open(path)?;
    let r = ParquetRecordBatchReaderBuilder::try_new(f)
        .map_err(|e| DataError::Invalid(e.to_string()))?
        .build()
        .map_err(|e| DataError::Invalid(e.to_string()))?;
    let mut v = Vec::new();
    for batch in r {
        let b = batch.map_err(|e| DataError::Invalid(e.to_string()))?;
        decode_bars_into(&b, &mut v)?;
    }
    Ok(v)
}

pub fn read_partition(path: &Path) -> Result<Vec<Bar>, DataError> {
    read_bars(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_custom_parquet(path: &Path, batch: &RecordBatch) {
        let f = File::create(path).unwrap();
        let mut w = ArrowWriter::try_new(f, batch.schema(), None).unwrap();
        w.write(batch).unwrap();
        w.close().unwrap();
    }

    #[test]
    fn read_bars_and_verified_reject_bad_schema_and_nulls() {
        let dir = std::env::temp_dir().join(format!(
            "algomln_parquet_schema_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        // 1. Fewer than 6 columns (previously panicked).
        let p_short = dir.join("short.parquet");
        let s_short = Arc::new(Schema::new(vec![Field::new("ts", DataType::Int64, false)]));
        let b_short = RecordBatch::try_new(s_short, vec![Arc::new(Int64Array::from(vec![60i64]))])
            .unwrap();
        write_custom_parquet(&p_short, &b_short);
        assert!(read_bars(&p_short).is_err());
        let sum_short = checksum(&p_short).unwrap();
        assert!(crate::source::read_partition_verified(&p_short, &sum_short).is_err());

        // 2. Wrong column name.
        let p_name = dir.join("badname.parquet");
        let s_name = Arc::new(Schema::new(vec![
            Field::new("ts", DataType::Int64, false),
            Field::new("bad_open", DataType::Float64, false),
            Field::new("high", DataType::Float64, false),
            Field::new("low", DataType::Float64, false),
            Field::new("close", DataType::Float64, false),
            Field::new("volume", DataType::Float64, false),
        ]));
        let b_name = RecordBatch::try_new(
            s_name,
            vec![
                Arc::new(Int64Array::from(vec![60i64])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(Float64Array::from(vec![1.0])),
            ],
        )
        .unwrap();
        write_custom_parquet(&p_name, &b_name);
        assert!(read_bars(&p_name).is_err());
        let sum_name = checksum(&p_name).unwrap();
        assert!(crate::source::read_partition_verified(&p_name, &sum_name).is_err());

        // 3. NULL value in nullable column.
        let p_null = dir.join("nulls.parquet");
        let s_null = Arc::new(Schema::new(vec![
            Field::new("ts", DataType::Int64, false),
            Field::new("open", DataType::Float64, true),
            Field::new("high", DataType::Float64, false),
            Field::new("low", DataType::Float64, false),
            Field::new("close", DataType::Float64, false),
            Field::new("volume", DataType::Float64, false),
        ]));
        let b_null = RecordBatch::try_new(
            s_null,
            vec![
                Arc::new(Int64Array::from(vec![60i64])),
                Arc::new(Float64Array::from(vec![None])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(Float64Array::from(vec![1.0])),
            ],
        )
        .unwrap();
        write_custom_parquet(&p_null, &b_null);
        assert!(read_bars(&p_null).is_err());
        let sum_null = checksum(&p_null).unwrap();
        assert!(crate::source::read_partition_verified(&p_null, &sum_null).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    fn seed_two_month_series(name: &str) -> (PathBuf, PathBuf, Catalog, i64, Vec<PartitionMeta>, chrono::NaiveDate, chrono::NaiveDate, i64, i64) {
        let dir = std::env::temp_dir().join(format!(
            "algomln_reconcile_{name}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.sqlite");
        let store = Store::new(&dir);
        let d1 = chrono::NaiveDate::from_ymd_opt(2026, 1, 30).unwrap();
        let d2 = chrono::NaiveDate::from_ymd_opt(2026, 2, 2).unwrap();
        let ts1 = d1
            .and_hms_opt(9, 15, 0)
            .unwrap()
            .and_local_timezone(Kolkata)
            .single()
            .unwrap()
            .timestamp();
        let ts2 = d2
            .and_hms_opt(9, 15, 0)
            .unwrap()
            .and_local_timezone(Kolkata)
            .single()
            .unwrap()
            .timestamp();
        let bars = vec![
            Bar {
                ts: ts1,
                open: 10.0,
                high: 11.0,
                low: 9.0,
                close: 10.5,
                volume: 100.0,
            },
            Bar {
                ts: ts1 + 60,
                open: 10.5,
                high: 11.5,
                low: 10.0,
                close: 11.0,
                volume: 100.0,
            },
            Bar {
                ts: ts2,
                open: 20.0,
                high: 21.0,
                low: 19.0,
                close: 20.5,
                volume: 200.0,
            },
        ];
        let parts = store.write_partitions("1", Tf::M1, &bars).unwrap();
        assert_eq!(parts.len(), 2);

        let mut cat = Catalog::open(&db).unwrap();
        cat.refresh_instruments(
            &[dhan_api::Scrip {
                security_id: "1".into(),
                symbol: "ABC".into(),
                lot_size: 1,
                tick_size_paise: 5,
                instrument: "EQUITY".into(),
                is_fno: false,
            }],
            0,
        )
        .unwrap();
        let sid = cat.series_for_import("1", Tf::M1).unwrap();
        for p in &parts {
            cat.record_partition(sid, &store, p).unwrap();
        }
        cat.record_session(sid, d1, ts1, ts1 + 60, 2).unwrap();
        cat.record_session(sid, d2, ts2, ts2, 1).unwrap();
        (dir, db, cat, sid, parts, d1, d2, ts1, ts2)
    }

    #[test]
    fn reconcile_preserves_healthy_partition_when_one_is_removed() {
        let (dir, _db, mut cat, sid, parts, _d1, _d2, ts1, ts2) = seed_two_month_series("removed");
        let store = Store::new(&dir);

        // Remove Jan partition; Feb partition must remain intact.
        fs::remove_file(&parts[0].path).unwrap();
        store.reconcile(&mut cat).unwrap();

        assert!(!cat.has_coverage("1", Tf::M1, ts1, ts1).unwrap());
        assert!(cat.has_coverage("1", Tf::M1, ts2, ts2).unwrap());

        let part_count: i64 = cat
            .conn
            .query_row("SELECT COUNT(*) FROM partitions WHERE series_id=?1", [sid], |r| r.get(0))
            .unwrap();
        assert_eq!(part_count, 1);

        let (first_ts, last_ts, rows): (Option<i64>, Option<i64>, i64) = cat
            .conn
            .query_row("SELECT first_ts, last_ts, rows FROM series WHERE id=?1", [sid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(first_ts, Some(ts2));
        assert_eq!(last_ts, Some(ts2));
        assert_eq!(rows, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_preserves_healthy_partition_when_one_is_corrupted() {
        let (dir, _db, mut cat, sid, parts, _d1, _d2, ts1, ts2) = seed_two_month_series("corrupt");
        let store = Store::new(&dir);

        // Corrupt Feb partition; Jan partition must remain intact.
        fs::write(&parts[1].path, b"corrupted parquet bytes").unwrap();
        store.reconcile(&mut cat).unwrap();

        assert!(cat.has_coverage("1", Tf::M1, ts1, ts1).unwrap());
        assert!(!cat.has_coverage("1", Tf::M1, ts2, ts2).unwrap());

        let (first_ts, last_ts, rows): (Option<i64>, Option<i64>, i64) = cat
            .conn
            .query_row("SELECT first_ts, last_ts, rows FROM series WHERE id=?1", [sid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(first_ts, Some(ts1));
        assert_eq!(last_ts, Some(ts1 + 60));
        assert_eq!(rows, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_normalizes_backslash_partition_paths() {
        let (dir, _db, mut cat, sid, parts, _d1, _d2, ts1, ts2) = seed_two_month_series("slashes");
        let store = Store::new(&dir);

        // Force stored paths to use Windows backslashes.
        let win_path_0 = normalize_rel_path(&dir, &parts[0].path).replace('/', "\\");
        let norm_path_0 = normalize_rel_path(&dir, &parts[0].path);
        cat.conn
            .execute(
                "UPDATE partitions SET path=?1 WHERE series_id=?2 AND path=?3",
                params![win_path_0, sid, norm_path_0],
            )
            .unwrap();

        store.reconcile(&mut cat).unwrap();

        assert!(cat.has_coverage("1", Tf::M1, ts1, ts1).unwrap());
        assert!(cat.has_coverage("1", Tf::M1, ts2, ts2).unwrap());
        assert_eq!(cat.quality("reconcile_orphan_file").unwrap(), 0);
        assert_eq!(cat.quality("reconcile_missing_or_checksum").unwrap(), 0);

        let stored_paths: Vec<String> = {
            let mut q = cat
                .conn
                .prepare("SELECT path FROM partitions WHERE series_id=?1 ORDER BY first_ts")
                .unwrap();
            q.query_map([sid], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(stored_paths.iter().all(|p| !p.contains('\\')));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_dedups_stale_slash_duplicate_without_wiping_healthy_row() {
        let (dir, _db, mut cat, sid, parts, _d1, _d2, ts1, ts2) = seed_two_month_series("dup_slash");
        let store = Store::new(&dir);

        // Simulate legacy mixed-separator DB state: normalized row holds stale checksum,
        // backslash row holds the actual healthy checksum on disk.
        let norm_path_0 = normalize_rel_path(&dir, &parts[0].path);
        let win_path_0 = norm_path_0.replace('/', "\\");
        cat.conn
            .execute(
                "UPDATE partitions SET checksum='stale-checksum' WHERE series_id=?1 AND path=?2",
                params![sid, norm_path_0],
            )
            .unwrap();
        cat.conn
            .execute(
                "INSERT INTO partitions(series_id,path,first_ts,last_ts,rows,checksum) VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    sid,
                    win_path_0,
                    parts[0].first_ts,
                    parts[0].last_ts,
                    parts[0].rows as i64,
                    parts[0].checksum
                ],
            )
            .unwrap();

        store.reconcile(&mut cat).unwrap();

        // Stale row removed; healthy partition, coverage, sessions, and series stats preserved.
        assert!(cat.has_coverage("1", Tf::M1, ts1, ts1).unwrap());
        assert!(cat.has_coverage("1", Tf::M1, ts2, ts2).unwrap());
        assert_eq!(cat.quality("reconcile_missing_or_checksum").unwrap(), 0);
        assert_eq!(cat.quality("reconcile_orphan_file").unwrap(), 0);
        let part_count: i64 = cat
            .conn
            .query_row("SELECT COUNT(*) FROM partitions WHERE series_id=?1", [sid], |r| r.get(0))
            .unwrap();
        assert_eq!(part_count, 2);
        let rows: i64 = cat
            .conn
            .query_row("SELECT rows FROM series WHERE id=?1", [sid], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 3);

        // Second reconcile normalizes the surviving backslash row to '/'.
        store.reconcile(&mut cat).unwrap();
        let stored_paths: Vec<String> = {
            let mut q = cat
                .conn
                .prepare("SELECT path FROM partitions WHERE series_id=?1 ORDER BY first_ts")
                .unwrap();
            q.query_map([sid], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(stored_paths.len(), 2);
        assert!(stored_paths.iter().all(|p| !p.contains('\\')));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_id_rejects_windows_colons_control_and_reserved_names() {
        assert!(Store::validate_id("2885").is_ok());
        assert!(Store::validate_id("RELIANCE").is_ok());
        for bad in [
            "",
            "   ",
            ".hidden",
            "trailing.",
            "trailing ",
            "../x",
            "a/b",
            "a\\b",
            "C:evil",
            "123:stream",
            "123\0evil",
            "123\nevil",
            "CON",
            "nul",
            "prn.txt",
            "AUX",
            "COM1",
            "lpt9",
        ] {
            assert!(
                Store::validate_id(bad).is_err(),
                "expected validate_id to reject {bad:?}"
            );
        }
    }
}
