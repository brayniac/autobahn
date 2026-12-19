//! `fetch`'s writes (docs/design-serve-writes.md, task 5): papers, harvest
//! rows, the stored set list and stream cursors, through `serve` under the
//! retry rule, or directly when no `serve` listens or the one listening
//! cannot take them.
//!
//! Unless the target is [`Target::Direct`] (`RESEARCHER_WRITES=direct`), a
//! write of rows is split into requests of at most [`write::SPLIT_ROWS`]
//! rows or [`write::SPLIT_BYTES`] of JSON ([`write::split`]), each written
//! in its own transaction: through `serve`, or directly when no `serve`
//! listens or it cannot take them. Each caller writes its completion record
//! after its rows, as before: a page's `harvests` row after its papers, and
//! a stream page's cursor only with its last request. A run that stops
//! between requests leaves papers with no harvest row or cursor, which the
//! next fetch writes again. With [`Target::Direct`] nothing is split: each
//! call is one transaction.

use anyhow::{Result, bail};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Value, json};

use crate::db::{Db, PaperUpsert, Slot};
use crate::oai::Record;
use crate::stream::{self, End, Paper};
use crate::write::{
    self, Client, Counts, HarvestPutArgs, MAX_ROWS, NotAttemptedArgs, OaiSetsArgs, PaperRow,
    RecordRow, Retry, StreamRow, Target,
};

/// One fetch run's writes. Each call is decided on its own, as
/// [`Client`] decides; nothing but the counts is kept between them.
pub struct FetchWriter {
    client: Client,
}

/// A time as the client sends it: RFC 3339 with every digit, so `serve`
/// stores what the direct path stores.
fn at(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// Read `written` from a reply and check it is `n`.
fn written(r: Value, n: usize) -> Result<()> {
    match r["written"].as_u64() {
        Some(w) if w as usize == n => Ok(()),
        _ => bail!("serve answered {r} for {n} rows"),
    }
}

impl FetchWriter {
    pub fn new(target: Target) -> Self {
        Self {
            client: Client::new(target),
        }
    }

    /// The counts a run prints at its end.
    pub fn counts(&self) -> Counts {
        self.client.counts()
    }

    /// `r`, after logging the run's write counts if it is an error. A run
    /// that succeeds has its counts printed by its caller.
    pub fn log_counts_on_error<T>(&self, r: Result<T>) -> Result<T> {
        if r.is_err() {
            tracing::info!("{}", self.counts().summary());
        }
        r
    }

    /// Whether a write of this run was retried until its `retry_for`
    /// passed. `serve` is then taken as stalled: the OAI-PMH and Atom walks
    /// stop, and every later write of the run has one attempt.
    pub fn retries_used_up(&self) -> bool {
        self.client.retries_used_up
    }

    /// The timings of the next write through `serve`: one attempt once a
    /// write has used up its retries, else the target's.
    fn retry(&self) -> Option<Retry> {
        match self.client.target() {
            Target::Serve(s) if self.client.retries_used_up => Some(s.retry.once()),
            _ => None,
        }
    }

    /// `rows` as the requests they go in: whole for [`Target::Direct`],
    /// otherwise split, also when each request is then written directly
    /// because no `serve` listens.
    fn runs<'a, T: Serialize>(&self, rows: &'a [T]) -> Vec<&'a [T]> {
        match self.client.target() {
            Target::Direct => vec![rows],
            Target::Serve(_) => write::split(rows),
        }
    }

    /// `papers.upsert_records`, or [`Db::upsert_records`] directly.
    pub fn upsert_records(
        &mut self,
        db: &mut Db,
        records: &[Record],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let rows: Vec<RecordRow> = records.iter().map(RecordRow::from).collect();
        for run in self.runs(&rows) {
            if run.is_empty() {
                continue;
            }
            let retry = self.retry();
            self.client.write(
                "papers.upsert_records",
                json!({"records": run, "at": at(now)}),
                retry,
                || db.upsert_record_rows(run, now),
                |r| written(r, run.len()),
            )?;
        }
        Ok(())
    }

    /// `papers.upsert`, or [`Db::upsert_papers`] directly.
    pub fn upsert_papers(
        &mut self,
        db: &mut Db,
        papers: &[PaperUpsert],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let rows: Vec<PaperRow> = papers.iter().map(PaperRow::from).collect();
        for run in self.runs(&rows) {
            if run.is_empty() {
                continue;
            }
            let retry = self.retry();
            self.client.write(
                "papers.upsert",
                json!({"papers": run, "at": at(now)}),
                retry,
                || db.upsert_paper_rows(run, now),
                |r| written(r, run.len()),
            )?;
        }
        Ok(())
    }

    /// `harvests.put`, or [`Db::put_harvest`] directly.
    #[allow(clippy::too_many_arguments)]
    pub fn put_harvest(
        &mut self,
        db: &Db,
        slot: Slot,
        day: NaiveDate,
        records: usize,
        skipped: usize,
        as_of: Option<DateTime<Utc>>,
        error: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let (set, subset) = match slot {
            Slot::Set(set) => (set, None),
            Slot::Subset { set, subset } => (set, Some(subset)),
        };
        let args = HarvestPutArgs {
            set: set.to_string(),
            subset: subset.map(str::to_string),
            day: day.to_string(),
            records: records as u64,
            skipped: skipped as u64,
            as_of: as_of.map(at),
            error: error.map(str::to_string),
            at: at(now),
        };
        let retry = self.retry();
        self.client.write(
            "harvests.put",
            args,
            retry,
            || db.put_harvest(slot, day, records, skipped, as_of, error, now),
            |r| match r["attempts"].as_i64() {
                Some(_) => Ok(()),
                None => bail!("no attempts in {r}"),
            },
        )
    }

    /// `harvests.not_attempted`, or [`Db::record_not_attempted`] directly.
    /// Unless the target is [`Target::Direct`], split by set days, so that
    /// no request names more than [`MAX_ROWS`] of them: at most `MAX_ROWS`
    /// sets a request, and as many days as keep sets times days within it.
    /// With [`Target::Direct`], one transaction.
    pub fn record_not_attempted(
        &mut self,
        db: &mut Db,
        sets: &[String],
        days: &[NaiveDate],
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if let Target::Direct = self.client.target() {
            let retry = self.retry();
            return self.client.write(
                "harvests.not_attempted",
                (),
                retry,
                || db.record_not_attempted(sets, days, error, now),
                |_| Ok(()),
            );
        }
        for sets in sets.chunks(MAX_ROWS) {
            for days in days.chunks((MAX_ROWS / sets.len()).max(1)) {
                let args = NotAttemptedArgs {
                    sets: sets.to_vec(),
                    days: days.iter().map(NaiveDate::to_string).collect(),
                    error: error.to_string(),
                    at: at(now),
                };
                let retry = self.retry();
                self.client.write(
                    "harvests.not_attempted",
                    args,
                    retry,
                    || db.record_not_attempted(sets, days, error, now),
                    |r| match r["inserted"].as_u64() {
                        Some(_) => Ok(()),
                        None => bail!("no inserted in {r}"),
                    },
                )?;
            }
        }
        Ok(())
    }

    /// `oai_sets.replace`, or [`Db::store_listed_sets`] directly. Never
    /// split: the old list goes and the new one comes in one transaction.
    pub fn store_listed_sets(
        &mut self,
        db: &mut Db,
        base_url: &str,
        sets: &[String],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let args = OaiSetsArgs {
            base_url: base_url.to_string(),
            sets: sets.to_vec(),
            at: at(now),
        };
        let retry = self.retry();
        self.client.write(
            "oai_sets.replace",
            args,
            retry,
            || db.store_listed_sets(base_url, sets, now),
            |r| written(r, sets.len()),
        )
    }

    /// `stream.apply` for one page: its papers and the cursor `end` moves
    /// to, or [`stream::apply_rows`] directly. The papers may go in several
    /// requests ([`FetchWriter::runs`]), and only the last carries the
    /// cursor, so the cursor moves after every paper of the page is written.
    pub fn stream_apply(
        &mut self,
        db: &mut Db,
        source: &str,
        papers: &[Paper],
        end: &End,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let rows: Vec<StreamRow> = papers.iter().map(StreamRow::from).collect();
        let runs = self.runs(&rows);
        let last = runs.len() - 1;
        for (i, run) in runs.into_iter().enumerate() {
            let end = (i == last).then(|| stream::cursor_of(end));
            let retry = self.retry();
            self.client.write(
                "stream.apply",
                json!({"source": source, "papers": run, "end": end, "at": at(now)}),
                retry,
                || stream::apply_rows(db, source, run, end.as_ref(), now),
                |r| written(r, run.len()),
            )?;
        }
        Ok(())
    }

    /// `stream.forget`, or [`stream::forget_cursor`] directly: whether a
    /// cursor was stored.
    pub fn stream_forget(&mut self, db: &Db, source: &str) -> Result<bool> {
        let retry = self.retry();
        self.client.write(
            "stream.forget",
            json!({ "source": source }),
            retry,
            || stream::forget_cursor(db, source),
            |r| match r["removed"].as_bool() {
                Some(b) => Ok(b),
                None => bail!("no removed in {r}"),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_split_keeps_every_row_in_order_within_both_limits() {
        // 2,500 small rows: three requests of 1,000, 1,000 and 500.
        let small: Vec<u32> = (0..2500).collect();
        let runs = write::split(&small);
        assert_eq!(
            runs.iter().map(|r| r.len()).collect::<Vec<_>>(),
            [1000, 1000, 500]
        );
        assert_eq!(runs.concat(), small);
        // Rows of 400 KiB: two to a request under 1 MiB, and a row over
        // the limit alone in its own.
        let big = |n: usize| "x".repeat(n);
        let rows = vec![
            big(400 << 10),
            big(400 << 10),
            big(400 << 10),
            big(2 << 20),
            big(10),
        ];
        let runs = write::split(&rows);
        assert_eq!(
            runs.iter().map(|r| r.len()).collect::<Vec<_>>(),
            [2, 1, 1, 1]
        );
        for run in &runs {
            let bytes = serde_json::to_vec(run).unwrap().len();
            assert!(run.len() == 1 || bytes <= write::SPLIT_BYTES, "{bytes}");
        }
        // No rows: one empty request, so a cursor still moves.
        let none: Vec<u32> = Vec::new();
        assert_eq!(write::split(&none), vec![&none[..]]);
    }
}
