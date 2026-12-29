//! Skipping the dates a new timetable did not change
//! (`SCHEDULE_SKIP_UNCHANGED_DATES`, off by default).
//!
//! `schedule_destination_departures` and `schedule_calling_points_full` are
//! published one service date at a time, and a full publish stages the key
//! of every row of every date and probes the stored copy of each, whatever
//! changed. With the switch on, a date is skipped when BOTH hold:
//!
//! 1. **The rows are the ones last published.** The date's digest
//!    (`ds_store::schedule::DateDigester`) equals the one the last complete
//!    publish of the date stored in `schedule_publish_digests`. It is taken
//!    over the finished rows, every column of them, so whatever they were
//!    derived from is covered: the CIF schedules and their STP overlays, a
//!    train that started the day before, the crosswalks, and this code. A
//!    change that alters any row of a date alters its digest. The final
//!    chunk stores it in the transaction that deletes the rows the date no
//!    longer has, so a failed or killed publish stores none.
//! 2. **The table still holds them.** [`read_table_content`] has Postgres
//!    count and hash the date's rows, and the answer must match the rows
//!    just built. A digest only says what this code last published; a
//!    release that knows nothing of digests, a run with the switch off, a
//!    second publisher whose run lock was lost or a hand edit may have
//!    changed the table since. So nobody has to clear digests or force a
//!    publish after a rollback, and a wrong digest costs one full publish of
//!    its date, never a wrong table.
//!
//! Any doubt (no digest, an unreadable one, a failed read, a row the check
//! can't represent) publishes the date in full. Everything else a delivery
//! publishes, its completion marker included, is written either way, so
//! whatever watches the marker sees a new publish when no date changed.
//!
//! A skipped date still costs building its rows and one read of its part of
//! the table; a changed one costs building its rows twice.

use std::collections::HashMap;

use anyhow::Context;
use chrono::{NaiveDate, NaiveTime, Timelike};
use ds_store::schedule::{
    DateDigest, DateDigester, DigestRow, SCHEDULE_PUBLISH_DATES_METRIC,
    ScheduleCallingPointsFullRow, ScheduleDestinationDeparturesRow,
};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::sink::{DatedProduct, PublishSink, SinkError, StoredDigests};
use crate::{EmptyPublish, publish_row_stream};

/// `schedule_reference_digest_table_mismatches_total{product}`: dates whose
/// digest matched but whose table rows did not, so they were published in
/// full. Expected after a rollback or a run with the switch off; at any
/// other time something else wrote to the table.
const TABLE_MISMATCH_METRIC: &str = "schedule_reference_digest_table_mismatches_total";

const PRODUCTS: [DatedProduct; 2] = [
    DatedProduct::DestinationDepartures,
    DatedProduct::CallingPointsFull,
];

/// Registers [`TABLE_MISMATCH_METRIC`] at 0. (`ds_store` registers
/// [`SCHEDULE_PUBLISH_DATES_METRIC`].)
pub(crate) fn register_metrics() {
    for product in PRODUCTS {
        count(TABLE_MISMATCH_METRIC, product, None, 0);
    }
}

fn count(metric: &'static str, product: DatedProduct, outcome: Option<&'static str>, n: u64) {
    let name = ds_runtime::metrics::metric_name(metric);
    if let Some(outcome) = outcome {
        metrics::counter!(name, "product" => product.table(), "outcome" => outcome)
    } else {
        metrics::counter!(name, "product" => product.table())
    }
    .increment(n);
}

/// Whether a cycle may skip unchanged dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipMode {
    /// Every date is published in full and the digest table is not touched.
    Off,
    /// Unchanged dates are skipped.
    Skip,
    /// Every date is published in full and its digest stored.
    Full,
}

impl SkipMode {
    /// A publish with no earlier completed delivery (`last_delivery`) is a
    /// first publish, or one forced by clearing the completion marker.
    pub(crate) fn of(config: &Config, last_delivery: Option<&str>) -> Self {
        if !config.skip_unchanged_dates {
            Self::Off
        } else if config.force_full_publish || last_delivery.is_none() {
            Self::Full
        } else {
            Self::Skip
        }
    }
}

/// One cycle's view of the digests, and what it did with them.
pub(crate) struct UnchangedDates<'a> {
    /// The indexed UIDs in order. The index iterates in a different order
    /// in every process, and a digest depends on the order of its rows.
    uids: std::rc::Rc<[&'a str]>,
    /// Read once, before the first date.
    stored: HashMap<&'static str, StoredDigests>,
    /// By table.
    tally: HashMap<&'static str, Tally>,
}

/// What a cycle did with one product's dates.
#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    skipped: u64,
    changed: u64,
    unchanged: u64,
    /// Dates whose table no longer held what was published; each was
    /// published in full, so it is in `changed` or `unchanged` too.
    mismatched: u64,
}

impl<'a> UnchangedDates<'a> {
    /// `None` with the switch off: the digest table is then never read.
    /// Digests that can't be read skip nothing.
    pub(crate) async fn load(
        sink: &impl PublishSink,
        mode: SkipMode,
        index: &'a schedule_query::ScheduleIndex,
    ) -> Option<Self> {
        if mode == SkipMode::Off {
            return None;
        }
        let mut stored = HashMap::new();
        if mode == SkipMode::Skip {
            for product in PRODUCTS {
                match sink.stored_digests(product).await {
                    Ok(digests) => {
                        stored.insert(product.table(), digests);
                    }
                    Err(err) => tracing::warn!(
                        error = ?err,
                        product = product.table(),
                        "could not read the stored digests; publishing every date in full"
                    ),
                }
            }
        }
        let mut uids: Vec<&str> = index.uids().collect();
        uids.sort_unstable();
        Some(Self {
            uids: uids.into(),
            stored,
            tally: HashMap::new(),
        })
    }

    pub(crate) fn uids(&self) -> std::rc::Rc<[&'a str]> {
        self.uids.clone()
    }

    /// Publishes `date`'s rows, or skips them (see the module doc). `rows`
    /// is called once for the digest and again for a publish, and must
    /// produce the same rows in the same order in any process.
    pub(crate) async fn publish_or_skip<I: Iterator<Item = serde_json::Value>>(
        &mut self,
        sink: &impl PublishSink,
        product: DatedProduct,
        date: NaiveDate,
        rows: impl Fn() -> I,
        empty: EmptyPublish,
    ) -> anyhow::Result<()> {
        let content = DateContent::of(product, date, rows())?;
        // A window with no trains at all is refused below, never skipped.
        let refused = content.rows == 0 && matches!(empty, EmptyPublish::Refuse);
        if !refused && self.is_current(sink, product, date, &content).await {
            self.tally(product).skipped += 1;
            #[cfg(test)]
            skipped_dates::add();
            count(SCHEDULE_PUBLISH_DATES_METRIC, product, Some("skipped"), 1);
            tracing::debug!(%date, product = product.table(), "unchanged; not published");
            return Ok(());
        }
        let digest = Some((date, content.digest));
        let written = publish_row_stream(sink, product, rows(), empty, digest).await?;
        let outcome = if written > 0 {
            self.tally(product).changed += 1;
            "changed"
        } else {
            self.tally(product).unchanged += 1;
            "unchanged"
        };
        count(SCHEDULE_PUBLISH_DATES_METRIC, product, Some(outcome), 1);
        Ok(())
    }

    async fn is_current(
        &mut self,
        sink: &impl PublishSink,
        product: DatedProduct,
        date: NaiveDate,
        content: &DateContent,
    ) -> bool {
        let stored = self
            .stored
            .get(product.table())
            .and_then(|digests| digests.get(&date));
        if stored.map(Vec::as_slice) != Some(content.digest.as_bytes()) {
            return false;
        }
        let Some(expected) = content.table else {
            return false;
        };
        match sink.table_content(product, date).await {
            Ok(found) if found == expected => true,
            Ok(found) => {
                self.tally(product).mismatched += 1;
                count(TABLE_MISMATCH_METRIC, product, None, 1);
                tracing::warn!(
                    %date,
                    product = product.table(),
                    expected_rows = expected.rows,
                    found_rows = found.rows,
                    "the timetable has not changed but the table no longer holds what was \
                     published; publishing the date in full"
                );
                false
            }
            Err(err) => {
                tracing::warn!(
                    %date,
                    product = product.table(),
                    error = ?err,
                    "could not check what the table holds; publishing the date in full"
                );
                false
            }
        }
    }

    fn tally(&mut self, product: DatedProduct) -> &mut Tally {
        self.tally.entry(product.table()).or_default()
    }

    /// Logs what the cycle did with each product (a `CronJob` run serves no
    /// metrics) and forgets the digests of dates before `today`, best effort.
    pub(crate) async fn finish(mut self, sink: &impl PublishSink, today: NaiveDate) {
        for product in PRODUCTS {
            let tally = *self.tally(product);
            tracing::info!(
                product = product.table(),
                skipped = tally.skipped,
                changed = tally.changed,
                unchanged = tally.unchanged,
                mismatched = tally.mismatched,
                "published a per-date product: dates skipped, dates whose rows changed, dates \
                 published in full with nothing to change, and dates whose table no longer held \
                 what was published"
            );
            if let Err(err) = sink.prune_digests(product, today).await {
                tracing::warn!(
                    error = ?err,
                    product = product.table(),
                    "could not forget past dates' digests; the next publish tries again"
                );
            }
        }
    }
}

/// `by_destination` in an order that is the same in every process: by
/// destination, then time, UID and origin. Rows that tie keep the train's
/// calling order, so of two with one key the same one is stored as in an
/// unsorted publish.
pub(crate) fn sorted_departures(
    by_destination: HashMap<String, Vec<schedule_query::DestinationDeparture>>,
) -> Vec<(String, Vec<schedule_query::DestinationDeparture>)> {
    let mut sorted: Vec<_> = by_destination.into_iter().collect();
    sorted.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    for (_, departures) in &mut sorted {
        departures.sort_by(|a, b| {
            (a.scheduled, &a.uid, &a.origin_crs).cmp(&(b.scheduled, &b.uid, &b.origin_crs))
        });
    }
    sorted
}

/// What a table holds for one date: how many rows, and the sum of the first
/// 60 bits of each row's SHA-256, which no order affects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TableContent {
    pub rows: u64,
    pub hash_sum: u128,
}

/// A date's rows, summed up.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DateContent {
    rows: u64,
    pub digest: DateDigest,
    /// What the table holds once the rows are published. `None` when a value
    /// has no agreed text form (a control character, a fraction of a
    /// second): the date is then never skipped.
    pub table: Option<TableContent>,
}

impl DateContent {
    /// The rows are read as the sink reads them, so what is hashed is what
    /// a publish would store.
    pub(crate) fn of(
        product: DatedProduct,
        date: NaiveDate,
        rows: impl Iterator<Item = serde_json::Value>,
    ) -> Result<Self, SinkError> {
        match product {
            DatedProduct::DestinationDepartures => {
                Self::of_rows::<ScheduleDestinationDeparturesRow>(date, rows)
            }
            DatedProduct::CallingPointsFull => {
                Self::of_rows::<ScheduleCallingPointsFullRow>(date, rows)
            }
        }
    }

    fn of_rows<R: TableRow>(
        date: NaiveDate,
        rows: impl Iterator<Item = serde_json::Value>,
    ) -> Result<Self, SinkError> {
        let mut digester = DateDigester::new(R::PRODUCT, date);
        let mut table = Some(TableContent::default());
        let mut count = 0u64;
        let mut text = RowText::default();
        let mut previous: Option<R> = None;
        for (index, row) in rows.enumerate() {
            let row = R::deserialize(&row).map_err(|err| {
                SinkError::Rejected(anyhow::anyhow!("row {index} does not read: {err}"))
            })?;
            count += 1;
            digester.push(&row);
            // Rows of one key are adjacent, and the table keeps the first.
            let repeated = previous.as_ref().is_some_and(|p| p.same_key(&row));
            if !repeated && let Some(content) = &mut table {
                text.clear();
                row.columns(&mut text);
                if text.unrepresentable {
                    table = None;
                } else {
                    content.rows += 1;
                    content.hash_sum += u128::from(hash60(&text.text));
                }
            }
            previous = Some(row);
        }
        Ok(Self {
            rows: count,
            digest: digester.finish(),
            table,
        })
    }
}

/// The first 60 bits of `text`'s SHA-256, as [`table_content_sql`] takes them.
fn hash60(text: &str) -> u64 {
    let hash = Sha256::digest(text.as_bytes());
    hash.iter()
        .take(8)
        .fold(0u64, |bits, byte| (bits << 8) | u64::from(*byte))
        >> 4
}

/// Between two columns, and in place of a NULL ([`table_content_sql`]).
const SEPARATOR: char = '\u{1f}';
const NULL: char = '\u{1e}';

/// One row's columns as [`table_content_sql`] writes them.
#[derive(Debug, Default)]
pub(crate) struct RowText {
    text: String,
    started: bool,
    unrepresentable: bool,
}

impl RowText {
    fn clear(&mut self) {
        self.text.clear();
        self.started = false;
        self.unrepresentable = false;
    }

    fn column<T>(&mut self, value: Option<T>, write: impl FnOnce(&mut Self, T)) {
        if self.started {
            self.text.push(SEPARATOR);
        }
        self.started = true;
        match value {
            Some(value) => write(self, value),
            None => self.text.push(NULL),
        }
    }

    fn str(&mut self, value: Option<&str>) {
        self.column(value, |out, value| {
            out.unrepresentable |= value.chars().any(char::is_control);
            out.text.push_str(value);
        });
    }

    fn int(&mut self, value: i16) {
        self.column(Some(value), |out, value| {
            out.text.push_str(&value.to_string());
        });
    }

    fn time(&mut self, value: Option<NaiveTime>) {
        use std::fmt::Write as _;
        self.column(value, |out, value| {
            // A fraction, or a leap second (which chrono keeps there).
            out.unrepresentable |= value.nanosecond() != 0;
            let _ = write!(
                out.text,
                "{:02}:{:02}:{:02}",
                value.hour(),
                value.minute(),
                value.second()
            );
        });
    }

    fn bool(&mut self, value: Option<bool>) {
        self.column(value, |out, value| {
            out.text.push_str(if value { "true" } else { "false" });
        });
    }
}

/// A row whose table can be checked against it.
trait TableRow: DigestRow + serde::de::DeserializeOwned {
    /// Every column but `service_date`, in the order [`Self::columns`]
    /// writes them. A test compares it with the migrated table.
    const COLUMNS: &'static [&'static str];

    fn same_key(&self, other: &Self) -> bool;

    /// Destructures `self` exhaustively, so a new field can't be forgotten.
    fn columns(&self, out: &mut RowText);
}

impl TableRow for ScheduleDestinationDeparturesRow {
    const COLUMNS: &'static [&'static str] = &[
        "destination_crs",
        "scheduled",
        "day_offset",
        "train_uid",
        "origin_crs",
        "true_origin_crs",
        "calling_point_arrival",
        "destination_arrival",
        "destination_arrival_day_offset",
        "operator_atoc",
        "headcode",
        "rsid",
        "public_departure",
        "public_calling_point_arrival",
        "public_destination_arrival",
        "can_board",
        "can_alight",
    ];

    fn same_key(&self, other: &Self) -> bool {
        self.destination_crs == other.destination_crs
            && self.scheduled == other.scheduled
            && self.train_uid == other.train_uid
            && self.origin_crs == other.origin_crs
    }

    fn columns(&self, out: &mut RowText) {
        let Self {
            service_date: _,
            destination_crs,
            scheduled,
            day_offset,
            train_uid,
            origin_crs,
            true_origin_crs,
            calling_point_arrival,
            destination_arrival,
            destination_arrival_day_offset,
            operator_atoc,
            headcode,
            rsid,
            public_departure,
            public_calling_point_arrival,
            public_destination_arrival,
            can_board,
            can_alight,
        } = self;
        out.str(Some(destination_crs));
        out.time(Some(*scheduled));
        out.int(*day_offset);
        out.str(Some(train_uid));
        out.str(Some(origin_crs));
        out.str(true_origin_crs.as_deref());
        out.time(*calling_point_arrival);
        out.time(*destination_arrival);
        out.int(*destination_arrival_day_offset);
        out.str(operator_atoc.as_deref());
        out.str(headcode.as_deref());
        out.str(rsid.as_deref());
        out.time(*public_departure);
        out.time(*public_calling_point_arrival);
        out.time(*public_destination_arrival);
        out.bool(*can_board);
        out.bool(*can_alight);
    }
}

impl TableRow for ScheduleCallingPointsFullRow {
    const COLUMNS: &'static [&'static str] = &[
        "uid",
        "seq",
        "tiploc",
        "kind",
        "booked_arrival",
        "booked_departure",
        "day_offset",
        "platform",
        "public_arrival",
        "public_departure",
        "working_arrival",
        "working_departure",
        "working_pass",
        "can_board",
        "can_alight",
        "request_stop",
    ];

    fn same_key(&self, other: &Self) -> bool {
        self.uid == other.uid && self.seq == other.seq
    }

    fn columns(&self, out: &mut RowText) {
        let Self {
            service_date: _,
            uid,
            seq,
            tiploc,
            kind,
            booked_arrival,
            booked_departure,
            day_offset,
            platform,
            public_arrival,
            public_departure,
            working_arrival,
            working_departure,
            working_pass,
            can_board,
            can_alight,
            request_stop,
        } = self;
        out.str(Some(uid));
        out.int(*seq);
        out.str(Some(tiploc));
        out.str(Some(kind));
        out.time(*booked_arrival);
        out.time(*booked_departure);
        out.int(*day_offset);
        out.str(platform.as_deref());
        out.time(*public_arrival);
        out.time(*public_departure);
        out.time(*working_arrival);
        out.time(*working_departure);
        out.time(*working_pass);
        out.bool(*can_board);
        out.bool(*can_alight);
        out.bool(*request_stop);
    }
}

fn table_columns(product: DatedProduct) -> &'static [&'static str] {
    match product {
        DatedProduct::DestinationDepartures => ScheduleDestinationDeparturesRow::COLUMNS,
        DatedProduct::CallingPointsFull => ScheduleCallingPointsFullRow::COLUMNS,
    }
}

/// [`TableContent`] of the date `$1`, worked out by Postgres: one scan, no
/// row sent and nothing written or locked. One hash per row, so the plan can
/// run in parallel.
fn table_content_sql(product: DatedProduct) -> String {
    let columns: Vec<String> = table_columns(product)
        .iter()
        .map(|column| format!("COALESCE({column}::text, chr({}))", u32::from(NULL)))
        .collect();
    format!(
        "SELECT COUNT(*), COALESCE(SUM(('x' || substr(encode(sha256(convert_to(\
             concat_ws(chr({separator}), {columns}), 'UTF8')), 'hex'), 1, 15))::bit(60)::bigint), \
             0)::text \
         FROM {table} WHERE service_date = $1",
        separator = u32::from(SEPARATOR),
        columns = columns.join(", "),
        table = product.table(),
    )
}

/// `statement_timeout` for [`read_table_content`]: a date is under a million
/// rows, a few seconds' work.
const TABLE_CONTENT_STATEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What `product`'s table holds for `date` ([`table_content_sql`]).
pub(crate) async fn read_table_content(
    pool: &sqlx::PgPool,
    product: DatedProduct,
    date: NaiveDate,
) -> anyhow::Result<TableContent> {
    let mut tx = pool.begin().await?;
    ds_runtime::pg::set_local_statement_timeout(&mut tx, TABLE_CONTENT_STATEMENT_TIMEOUT).await?;
    let (rows, hash_sum): (i64, String) = sqlx::query_as(&table_content_sql(product))
        .bind(date)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(TableContent {
        rows: u64::try_from(rows).context("a negative row count")?,
        hash_sum: hash_sum.parse().context("the hash sum is not a number")?,
    })
}

/// Lets a test split its few rows into several chunks.
#[cfg(test)]
pub(crate) mod test_chunk_rows {
    use std::cell::Cell;

    thread_local! {
        static ROWS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub(crate) fn get() -> Option<usize> {
        ROWS.with(Cell::get)
    }

    /// For the rest of this thread's test (each test has its own thread).
    pub(crate) fn set(rows: usize) {
        ROWS.with(|cell| cell.set(Some(rows)));
    }
}

/// How many dates this thread's test skipped.
#[cfg(test)]
pub(crate) mod skipped_dates {
    use std::cell::Cell;

    thread_local! {
        static SKIPPED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn add() {
        SKIPPED.with(|n| n.set(n.get() + 1));
    }

    /// Since the last call.
    pub(crate) fn take() -> usize {
        SKIPPED.with(Cell::take)
    }
}

#[cfg(test)]
mod tests;
