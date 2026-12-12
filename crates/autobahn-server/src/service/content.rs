//! zstd compression of `attempts.trajectory` and `attempts.diff` (AB-184).
//!
//! Both columns are declared TEXT. A value written since AB-184 is a BLOB
//! holding one zstd frame of the UTF-8 text; a value written before it is
//! TEXT until [`Service::compress_attempt_content`] rewrites it. SQLite keeps
//! a BLOB as a BLOB in a TEXT-affinity column, so no schema change is needed
//! and a table can hold both forms at once. [`decode`] reads either.
//!
//! The form is told apart by the first four bytes: a zstd frame starts with
//! 28 B5 2F FD, and no UTF-8 string does, because B5 is a continuation byte
//! and cannot follow the ASCII byte 28.
//!
//! The size limits (`MAX_TRAJECTORY_BYTES`, `MAX_DIFF_BYTES`) apply to the
//! uncompressed text, which is what a reader gets back.

use std::time::Instant;

use super::Service;
use crate::error::{Error, Result};

/// zstd level for stored content. On a copy of the production database
/// (1,408 trajectories, 1,384 MB), level 3 stored them in 279 MB, level 9 in
/// 260 MB at three times the CPU, and level 19 in 251 MB at 80 times.
pub const LEVEL: i32 = 3;

/// The zstd frame magic number, little-endian, as it appears on disk.
const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Rows rewritten per write transaction by
/// [`Service::compress_attempt_content`]. With trajectories up to 16 MiB,
/// one batch holds at most about 300 MiB of text in memory; the median
/// trajectory is under 1 MB, so a batch is usually a few MB and its write
/// transaction a few milliseconds.
pub const COMPRESS_BATCH: i64 = 16;

/// Compress `text` for storage.
pub fn encode(text: &str) -> Vec<u8> {
    compress(text.as_bytes())
}

fn compress(bytes: &[u8]) -> Vec<u8> {
    // zstd's in-memory compression fails only on allocation failure or an
    // invalid level, and LEVEL is valid.
    zstd::bulk::compress(bytes, LEVEL).expect("zstd compression of an in-memory buffer")
}

/// The text of a stored value, compressed or not.
pub fn decode(stored: Vec<u8>) -> Result<String> {
    let bytes = if is_compressed(&stored) {
        zstd::stream::decode_all(stored.as_slice())
            .map_err(|e| Error::Other(anyhow::anyhow!("stored content: zstd: {e}")))?
    } else {
        stored
    };
    String::from_utf8(bytes)
        .map_err(|e| Error::Other(anyhow::anyhow!("stored content is not UTF-8: {e}")))
}

/// [`decode`] for a nullable column.
pub fn decode_opt(stored: Option<Vec<u8>>) -> Result<Option<String>> {
    stored.map(decode).transpose()
}

/// Whether a stored value is a zstd frame.
pub fn is_compressed(stored: &[u8]) -> bool {
    stored.starts_with(&MAGIC)
}

/// rowid, id, and the trajectory and diff when they are still TEXT.
type TextRow = (i64, String, Option<Vec<u8>>, Option<Vec<u8>>);

/// What one run of [`Service::compress_attempt_content`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CompressStats {
    /// Attempts with at least one column rewritten.
    pub rows: u64,
    /// Bytes of TEXT rewritten.
    pub bytes_before: u64,
    /// Bytes of the BLOBs that replaced them.
    pub bytes_after: u64,
}

impl Service {
    /// Rewrite every TEXT `trajectory` and `diff` in `attempts` as a zstd
    /// BLOB, [`COMPRESS_BATCH`] rows per write transaction, and return what
    /// was done. Readers see the same text throughout, since [`decode`]
    /// reads both forms. Compression runs outside the write lock, on a
    /// blocking thread. Safe to run while the server serves requests and
    /// safe to interrupt: each batch commits on its own, and a later run
    /// continues with the rows still TEXT. The file does not shrink until
    /// `VACUUM`.
    pub async fn compress_attempt_content(&self) -> Result<CompressStats> {
        let started = Instant::now();
        let mut stats = CompressStats::default();
        let mut after_rowid: i64 = 0;
        loop {
            // typeof() reads the type from the record header, so the scan
            // does not load the text of rows already compressed.
            let batch: Vec<TextRow> = sqlx::query_as(
                "SELECT rowid, id, \
                 CASE WHEN typeof(trajectory) = 'text' THEN trajectory END, \
                 CASE WHEN typeof(diff) = 'text' THEN diff END \
                 FROM attempts WHERE rowid > ? \
                 AND (typeof(trajectory) = 'text' OR typeof(diff) = 'text') \
                 ORDER BY rowid LIMIT ?",
            )
            .bind(after_rowid)
            .bind(COMPRESS_BATCH)
            .fetch_all(&self.pool)
            .await?;
            let Some(last) = batch.last() else {
                break;
            };
            after_rowid = last.0;
            let compressed = tokio::task::spawn_blocking(move || {
                batch
                    .into_iter()
                    .map(|(_, id, t, d)| {
                        let enc = |v: Option<Vec<u8>>| v.map(|v| (v.len() as u64, compress(&v)));
                        (id, enc(t), enc(d))
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(anyhow::Error::from)?;
            let mut tx = self.write_tx().await?;
            for (id, t, d) in &compressed {
                let mut changed = false;
                // The column is rewritten only while it is still TEXT, so a
                // concurrent run cannot compress a value twice. Nothing else
                // updates either column after the attempt is recorded.
                for (col, v) in [("trajectory", t), ("diff", d)] {
                    let Some((before, c)) = v else { continue };
                    let done = sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE attempts SET {col} = ? WHERE id = ? AND typeof({col}) = 'text'"
                    )))
                    .bind(c.as_slice())
                    .bind(id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if done == 1 {
                        changed = true;
                        stats.bytes_before += before;
                        stats.bytes_after += c.len() as u64;
                    }
                }
                stats.rows += u64::from(changed);
            }
            tx.commit().await?;
        }
        tracing::info!(
            rows = stats.rows,
            bytes_before = stats.bytes_before,
            bytes_after = stats.bytes_after,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "compressed stored attempt content"
        );
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_reads_text_and_compressed_values() {
        let text = "{\"a\":\"é ✓\"}\n";
        assert_eq!(decode(text.as_bytes().to_vec()).unwrap(), text);
        let stored = encode(text);
        assert!(is_compressed(&stored));
        assert_eq!(decode(stored).unwrap(), text);
        assert_eq!(decode(encode("")).unwrap(), "");
    }

    #[test]
    fn a_damaged_frame_is_an_error() {
        let mut stored = encode(&"x".repeat(1000));
        stored.truncate(stored.len() - 3);
        assert!(decode(stored).is_err());
    }

    /// No UTF-8 text starts with the frame magic, so a TEXT value is never
    /// taken for a compressed one: after `(`, the next byte starts a
    /// character, and B5 never does.
    #[test]
    fn text_never_looks_compressed() {
        for d in (0..=char::MAX as u32).filter_map(char::from_u32) {
            let s = format!("({d}/\u{fd}");
            assert!(!is_compressed(s.as_bytes()), "{s:?}");
        }
    }
}
