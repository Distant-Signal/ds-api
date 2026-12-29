//! [`DbSink`]: schedule-reference's products written straight to Postgres
//! through `ds_store`, as the `distant_signal_schedule_reference` role
//! (ingest architecture plan 2a.2, spec §9.2).
//!
//! Each method does what the api's matching `/private` route does, with
//! the same `ds_store` functions:
//!
//! | Method | The api's route | `ds_store` |
//! |---|---|---|
//! | `stanox_crs`, `tiploc_crs` | `post_stanox_crs`, `post_tiploc_crs` | `reference::upsert_*`, then `reference::prune_*_not_in` |
//! | `tiploc_locations` | `post_tiploc_locations` (400 on an empty batch) | `reference::replace_tiploc_locations` |
//! | `fixed_links` | `post_fixed_links` | `reference::upsert_fixed_links` |
//! | `line_population` | `post_schedule_line_population` | `schedule::summaries::upsert_population_with_summaries` |
//! | `network_departures` | `post_schedule_network_departures` | `schedule::upsert_schedule_network_departures` |
//! | `publish_part` | the two chunked routes and `ScheduleChunkParams` | `schedule::SchedulePublishPart`, `schedule::upsert_*_publish_part_with_digests`, `schedule::finish_*_without_rows_with_digests` |
//! | `stored_digests`, `table_content`, `prune_digests` | none | `schedule::{load_digests, prune_digests_before}`, and one read of the table ([`crate::unchanged`]) |
//! | `services` | `post_schedule_services` | `schedule::services::replace_for_date`, then `schedule::turnarounds::replace_inferred_for_date` (no api route; best effort) |
//! | `associations` | none | `schedule::associations::replace_for_date` (DS-152; best effort, logged by the caller) |
//! | `record_completed_publish`, `last_completed_publish` | `/schedule-reference-publishes` | `schedule::{insert,last_completed}_schedule_reference_publish` |
//! | `try_lock_run`, `unlock_run`, `ensure_run_lock_held` | none | `schedule::reference_signals::RunLock` (DS-241) |
//! | `record_signal`, `settled_delivery` | none | `schedule::reference_signals::{record, settled_delivery}` (DS-241) |
//!
//! The CIF-derived rows arrive as the JSON values the api's routes take and
//! are read into `ds_store`'s row types with the same `Deserialize`, so
//! both sinks store exactly the same thing. A row that does not read (the
//! api's 422) or a refused publish (its 400) is [`SinkError::Rejected`];
//! database errors go through [`ds_store::writes::classify`].
//!
//! Every write is counted in `db_writes_total{operation, outcome}` and
//! timed in `db_write_seconds{operation}` ([`ds_store::writes`]).

use std::time::Instant;

use ds_store::writes::WriteFailure;
use sqlx::PgPool;

use ds_store::schedule::reference_signals::{self, RunLock};

use super::{
    ChunkPart, DatedProduct, LinePopulation, PublishSink, RunLockLost, Signal, SinkError,
    StoredDigests,
};
use crate::unchanged::{self, TableContent};

/// The `operation` labels this sink records.
pub(crate) const OPERATIONS: [&str; 15] = [
    "stanox_crs",
    "tiploc_crs",
    "tiploc_locations",
    "fixed_links",
    "line_population",
    "network_departures",
    "publish_part",
    "stored_digests",
    "table_content",
    "prune_digests",
    "services",
    "turnarounds",
    "associations",
    "publish_marker",
    "signal",
];

/// Postgres, through `ds_store`. `lines` is the line catalogue the
/// population's train summaries are derived against (the api uses its own
/// copy of the same catalogue).
pub(crate) struct DbSink<'a> {
    pool: PgPool,
    lines: &'a [common::LineDefinition],
    /// The run lock while held ([`PublishSink::try_lock_run`]).
    ///
    /// A `tokio` mutex: [`RunLock::ensure_held`] runs a query on the lock's
    /// own connection while this is held.
    run_lock: tokio::sync::Mutex<Option<RunLock>>,
    /// The run lock's connection went ([`PublishSink::ensure_run_lock_held`]):
    /// every later check fails at once, without another query.
    run_lock_lost: std::sync::atomic::AtomicBool,
}

impl<'a> DbSink<'a> {
    pub(crate) fn new(pool: PgPool, lines: &'a [common::LineDefinition]) -> Self {
        Self {
            pool,
            lines,
            run_lock: tokio::sync::Mutex::new(None),
            run_lock_lost: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// `pg_stat_activity.application_name` of the run lock's connection.
const RUN_LOCK_APPLICATION_NAME: &str = "distant-signal-schedule-reference-lock";

/// Startup telemetry for the db sink: the publish metrics (their `store_`
/// names, spec §14.1) and every `db_writes_total` series at 0.
pub(crate) fn register_metrics() {
    ds_store::schedule::register_schedule_publish_metrics();
    unchanged::register_metrics();
    ds_store::writes::register(&OPERATIONS);
}

/// A database error as a [`SinkError`] (see [`ds_store::writes::classify`]).
fn db_error(err: anyhow::Error) -> SinkError {
    match ds_store::writes::classify(&err) {
        WriteFailure::Busy => SinkError::Busy(err),
        WriteFailure::Timeout => SinkError::Timeout(err),
        WriteFailure::Rejected => SinkError::Rejected(err),
        WriteFailure::Transient => SinkError::Transient(err),
    }
}

/// A publish refused before it reached the database (the api's 400/422).
fn refused(problem: impl std::fmt::Display) -> SinkError {
    SinkError::Rejected(anyhow::anyhow!("{problem}"))
}

const fn failure_of(err: &SinkError) -> WriteFailure {
    match err {
        SinkError::Busy(_) => WriteFailure::Busy,
        SinkError::Timeout(_) => WriteFailure::Timeout,
        SinkError::Rejected(_) => WriteFailure::Rejected,
        SinkError::Transient(_) => WriteFailure::Transient,
    }
}

/// Runs one write and records it under `operation`.
async fn timed<T>(
    operation: &'static str,
    write: impl Future<Output = Result<T, SinkError>>,
) -> Result<T, SinkError> {
    let started = Instant::now();
    let result = write.await;
    ds_store::writes::record(
        operation,
        result.as_ref().err().map(failure_of),
        started.elapsed(),
    );
    result
}

/// Rebuilds `service_date`'s inferred previous-working links
/// (`ds_store::schedule::turnarounds`), recorded as the `turnarounds`
/// operation. A failure is logged and counted, never returned: the links
/// are a derived product, and the date's old ones stay until the next
/// publish.
async fn refresh_turnarounds(pool: &PgPool, service_date: chrono::NaiveDate) {
    let result = timed("turnarounds", async {
        ds_store::schedule::turnarounds::replace_inferred_for_date(pool, service_date)
            .await
            .map_err(db_error)
    })
    .await;
    match result {
        Ok(written) => {
            tracing::info!(%service_date, written, "rebuilt previous-working links");
        }
        Err(err) => {
            tracing::warn!(%service_date, error = %err, "could not rebuild previous-working links");
        }
    }
}

/// Reads JSON rows into `T` with its own `Deserialize`, as the api's `Json`
/// extractor does; a row that does not read is the api's 422.
fn typed<T: serde::de::DeserializeOwned>(rows: &[serde_json::Value]) -> Result<Vec<T>, SinkError> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            T::deserialize(row).map_err(|err| refused(format!("row {index} does not read: {err}")))
        })
        .collect()
}

impl PublishSink for DbSink<'_> {
    async fn stanox_crs(&self, records: &[common::StanoxCrsRecord]) -> Result<(), SinkError> {
        timed("stanox_crs", async {
            ds_store::reference::upsert_stanox_crs(&self.pool, records)
                .await
                .map_err(db_error)?;
            let keep: Vec<String> = records.iter().map(|r| r.stanox.clone()).collect();
            ds_store::reference::prune_stanox_crs_not_in(&self.pool, &keep)
                .await
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    async fn tiploc_crs(&self, records: &[common::TiplocCrsRecord]) -> Result<(), SinkError> {
        timed("tiploc_crs", async {
            ds_store::reference::upsert_tiploc_crs(&self.pool, records)
                .await
                .map_err(db_error)?;
            let keep: Vec<String> = records.iter().map(|r| r.tiploc.clone()).collect();
            ds_store::reference::prune_tiploc_crs_not_in(&self.pool, &keep)
                .await
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    async fn tiploc_locations(
        &self,
        records: &[common::TiplocLocationRecord],
    ) -> Result<(), SinkError> {
        timed("tiploc_locations", async {
            if records.is_empty() {
                return Err(refused(
                    "refusing an empty tiploc_locations batch: it would clear the table",
                ));
            }
            ds_store::reference::replace_tiploc_locations(&self.pool, records)
                .await
                .map(drop)
                .map_err(db_error)
        })
        .await
    }

    async fn fixed_links(&self, records: &[common::FixedLinkRecord]) -> Result<(), SinkError> {
        timed("fixed_links", async {
            ds_store::reference::upsert_fixed_links(&self.pool, records)
                .await
                .map(drop)
                .map_err(db_error)
        })
        .await
    }

    async fn line_population(&self, body: &LinePopulation) -> Result<(), SinkError> {
        timed("line_population", async {
            let line = self.lines.iter().find(|l| l.id == body.line_id);
            let text = serde_json::to_string(&body.population)
                .map_err(|err| refused(format!("population does not serialize: {err}")))?;
            let started = Instant::now();
            let outcome = ds_store::schedule::summaries::upsert_population_with_summaries(
                &self.pool,
                line,
                &body.line_id,
                body.service_date,
                text.into_boxed_str(),
            )
            .await
            .map_err(db_error)?;
            if let Some(rows) = outcome.summaries_written {
                tracing::info!(
                    line_id = %body.line_id,
                    service_date = %body.service_date,
                    population_changed = outcome.population_changed,
                    rows,
                    elapsed_ms = started.elapsed().as_millis(),
                    "line_train_summaries rewritten"
                );
            }
            Ok(())
        })
        .await
    }

    async fn network_departures(&self, rows: &[serde_json::Value]) -> Result<(), SinkError> {
        timed("network_departures", async {
            let rows: Vec<ds_store::schedule::ScheduleNetworkDeparturesRow> = typed(rows)?;
            ds_store::schedule::upsert_schedule_network_departures(&self.pool, &rows)
                .await
                .map(drop)
                .map_err(db_error)
        })
        .await
    }

    async fn publish_part(
        &self,
        product: DatedProduct,
        rows: &[serde_json::Value],
        part: ChunkPart<'_>,
    ) -> Result<u64, SinkError> {
        use ds_store::schedule as store;
        #[cfg(test)]
        let fault = fault::next();
        #[cfg(test)]
        if fault == Some(fault::Fault::Before) {
            return Err(fault::error());
        }
        let written = timed("publish_part", async {
            // Empty unless unchanged dates may be skipped, and then the
            // digest table is not touched.
            let digests: Vec<super::DatedDigest> = part.digest.into_iter().collect();
            let total_rows = part.final_total_rows.map(|n| n as u64);
            let last_chunk = total_rows.is_some();
            let publish_part = store::SchedulePublishPart::new(
                Some(part.publish_id),
                part.first_chunk,
                last_chunk,
                total_rows,
            )
            .map_err(refused)?;
            let written = if rows.is_empty() {
                let service_date = store::SchedulePublishPart::empty_publish_date(
                    last_chunk,
                    total_rows,
                    part.empty_service_date,
                )
                .map_err(refused)?;
                match product {
                    DatedProduct::DestinationDepartures => {
                        store::finish_schedule_destination_departures_publish_without_rows_with_digests(
                            &self.pool,
                            publish_part,
                            service_date,
                            &digests,
                        )
                        .await
                    }
                    DatedProduct::CallingPointsFull => {
                        store::finish_schedule_calling_points_full_publish_without_rows_with_digests(
                            &self.pool,
                            publish_part,
                            service_date,
                            &digests,
                        )
                        .await
                    }
                }
            } else {
                match product {
                    DatedProduct::DestinationDepartures => {
                        let rows: Vec<store::ScheduleDestinationDeparturesRow> = typed(rows)?;
                        store::upsert_schedule_destination_departures_publish_part_with_digests(
                            &self.pool,
                            &rows,
                            publish_part,
                            &digests,
                        )
                        .await
                    }
                    DatedProduct::CallingPointsFull => {
                        let rows: Vec<store::ScheduleCallingPointsFullRow> = typed(rows)?;
                        store::upsert_schedule_calling_points_full_publish_part_with_digests(
                            &self.pool,
                            &rows,
                            publish_part,
                            &digests,
                        )
                        .await
                    }
                }
            };
            written
                .map(|part| part.written + part.deleted)
                .map_err(db_error)
        })
        .await;
        #[cfg(test)]
        if fault == Some(fault::Fault::After) {
            return Err(fault::error());
        }
        written
    }

    async fn stored_digests(&self, product: DatedProduct) -> Result<StoredDigests, SinkError> {
        timed("stored_digests", async {
            ds_store::schedule::load_digests(&self.pool, product.table())
                .await
                .map_err(db_error)
        })
        .await
    }

    async fn table_content(
        &self,
        product: DatedProduct,
        service_date: chrono::NaiveDate,
    ) -> Result<TableContent, SinkError> {
        timed("table_content", async {
            unchanged::read_table_content(&self.pool, product, service_date)
                .await
                .map_err(db_error)
        })
        .await
    }

    async fn prune_digests(
        &self,
        product: DatedProduct,
        before: chrono::NaiveDate,
    ) -> Result<(), SinkError> {
        timed("prune_digests", async {
            ds_store::schedule::prune_digests_before(&self.pool, product.table(), before)
                .await
                .map(drop)
                .map_err(db_error)
        })
        .await
    }

    async fn services(
        &self,
        service_date: chrono::NaiveDate,
        rows: &[serde_json::Value],
    ) -> Result<(), SinkError> {
        timed("services", async {
            let rows: Vec<ds_store::schedule::services::ScheduleServiceRow> = typed(rows)?;
            ds_store::schedule::services::replace_for_date(&self.pool, service_date, &rows)
                .await
                .map(drop)
                .map_err(|err| {
                    if err.is::<ds_store::schedule::services::InvalidPublish>() {
                        SinkError::Rejected(err)
                    } else {
                        db_error(err)
                    }
                })?;
            // The date's calling points (published just before) and
            // services are now in place: rebuild its previous-working
            // links (DS-127). Best effort: a failure keeps the date's old
            // links and never fails the services product.
            refresh_turnarounds(&self.pool, service_date).await;
            Ok(())
        })
        .await
    }

    async fn associations(
        &self,
        service_date: chrono::NaiveDate,
        rows: &[serde_json::Value],
    ) -> Result<(), SinkError> {
        timed("associations", async {
            let rows: Vec<ds_store::schedule::associations::ScheduleAssociationRow> = typed(rows)?;
            ds_store::schedule::associations::replace_for_date(&self.pool, service_date, &rows)
                .await
                .map(drop)
                .map_err(db_error)
        })
        .await
    }

    async fn record_completed_publish(&self, delivery: &str) -> Result<(), SinkError> {
        timed("publish_marker", async {
            ds_store::schedule::insert_schedule_reference_publish(&self.pool, delivery)
                .await
                .map_err(db_error)
        })
        .await
    }

    async fn last_completed_publish(&self) -> Result<Option<String>, SinkError> {
        ds_store::schedule::last_completed_schedule_reference_publish(&self.pool)
            .await
            .map_err(db_error)
    }

    async fn try_lock_run(&self) -> Result<bool, SinkError> {
        let mut held = self.run_lock.lock().await;
        if held.is_some() {
            return Ok(true);
        }
        let Some(lock) = RunLock::try_acquire(&self.pool, RUN_LOCK_APPLICATION_NAME)
            .await
            .map_err(SinkError::Transient)?
        else {
            return Ok(false);
        };
        *held = Some(lock);
        self.run_lock_lost
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(true)
    }

    async fn unlock_run(&self) {
        let lock = self.run_lock.lock().await.take();
        if let Some(lock) = lock {
            lock.release().await;
        }
    }

    async fn ensure_run_lock_held(&self) -> Result<(), RunLockLost> {
        use std::sync::atomic::Ordering;
        if self.run_lock_lost.load(Ordering::Acquire) {
            return Err(RunLockLost);
        }
        let mut held = self.run_lock.lock().await;
        let Some(lock) = held.as_mut() else {
            return Ok(());
        };
        match lock.ensure_held().await {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::error!(error = ?err, "the schedule-reference run lock is gone");
                self.run_lock_lost.store(true, Ordering::Release);
                Err(RunLockLost)
            }
        }
    }

    async fn record_signal(
        &self,
        signal: Signal,
        product: &str,
        delivery: Option<&str>,
    ) -> Result<(), SinkError> {
        timed("signal", async {
            reference_signals::record(&self.pool, signal, product, delivery)
                .await
                .map_err(db_error)
        })
        .await
    }

    async fn settled_delivery(&self) -> Result<Option<String>, SinkError> {
        reference_signals::settled_delivery(&self.pool)
            .await
            .map_err(db_error)
    }
}

/// Lets a test stop a publish at any chunk, before the database sees it or
/// after it committed, as a killed process or a dropped connection would.
#[cfg(test)]
pub(crate) mod fault {
    use std::cell::Cell;

    use super::SinkError;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Fault {
        Before,
        After,
    }

    thread_local! {
        /// Chunks left until every chunk fails, and how.
        static AT: Cell<Option<(usize, Fault)>> = const { Cell::new(None) };
    }

    /// Fails chunk `part` (from 0) and every later one. `After` applies to
    /// that chunk; the later ones never reach the database.
    pub(crate) fn at_part(part: usize, fault: Fault) {
        AT.with(|at| at.set(Some((part, fault))));
    }

    pub(crate) fn clear() {
        AT.with(|at| at.set(None));
    }

    pub(super) fn next() -> Option<Fault> {
        AT.with(|at| match at.get() {
            None => None,
            Some((0, fault)) => {
                at.set(Some((0, Fault::Before)));
                Some(fault)
            }
            Some((left, fault)) => {
                at.set(Some((left - 1, fault)));
                None
            }
        })
    }

    pub(super) fn error() -> SinkError {
        SinkError::Transient(anyhow::anyhow!("scripted fault"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_and_unreadable_rows_are_rejections() {
        let rows = [serde_json::json!({ "crs": "EUS" })];
        let err = typed::<ds_store::schedule::ScheduleNetworkDeparturesRow>(&rows)
            .expect_err("no service_date or departures");
        assert!(matches!(err, SinkError::Rejected(_)), "{err:?}");
        assert!(err.to_string().starts_with("row 0 does not read"), "{err}");
    }

    #[test]
    fn database_failures_keep_their_class() {
        let busy = anyhow::Error::new(ds_store::schedule::SchedulePublishBusy {
            product: "schedule_calling_points_full",
        });
        assert!(matches!(db_error(busy), SinkError::Busy(_)));
        assert!(matches!(
            db_error(anyhow::Error::new(sqlx::Error::PoolTimedOut)),
            SinkError::Transient(_)
        ));
    }
}
