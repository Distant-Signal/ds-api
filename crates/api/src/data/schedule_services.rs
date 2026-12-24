//! `schedule_services`: what kind of vehicle each CIF schedule is, per
//! `(service_date, uid)` -- see migration `20261006160000_schedule_services.sql`.
//!
//! Buses and ferries are in the CIF timetable (9% of weekday schedules, 25%
//! on Sundays) but TRUST never reports them, so they have no live position,
//! delay or arrival. This module is the one place `api` learns a schedule's
//! [`ServiceMode`]:
//!
//! * the write side, [`replace_for_date`] (`ds_store`), which
//!   `schedule-reference` publishes through directly (the api's
//!   `POST /private/schedule-services` went in release B, ingest phase 5);
//! * the read side, [`modes_for`]/[`mode_for`], which every public surface
//!   uses to add `serviceMode`/`liveTracking` (see [`ServiceModeFields`]).
//!
//! A schedule with no row is a [`ServiceMode::Train`]: the table may not be
//! published yet for a date, and degrading to "train" is the old behaviour.

use std::collections::HashMap;

use anyhow::Result;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize, Serializer};
use sqlx::PgPool;

/// What kind of vehicle a schedule is. The stored spelling is
/// [`Self::as_db_str`] (`replacement_bus`), the wire spelling camelCase
/// (`replacementBus`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Default,
    Serialize,
    Deserialize,
    ts_rs::TS,
    schemars::JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum ServiceMode {
    #[default]
    Train,
    ReplacementBus,
    Bus,
    Ferry,
}

impl ServiceMode {
    /// The `schedule_services.mode` spelling.
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::Train => "train",
            Self::ReplacementBus => "replacement_bus",
            Self::Bus => "bus",
            Self::Ferry => "ferry",
        }
    }

    /// Parses [`Self::as_db_str`]; anything else (there is a CHECK
    /// constraint, so nothing should be) reads as a train.
    pub fn from_db_str(value: &str) -> Self {
        Self::known_from_db_str(value).unwrap_or(Self::Train)
    }

    /// Parses [`Self::as_db_str`]; `None` for anything else, for a reader
    /// that tells unknown from a train.
    pub fn known_from_db_str(value: &str) -> Option<Self> {
        match value {
            "train" => Some(Self::Train),
            "replacement_bus" => Some(Self::ReplacementBus),
            "bus" => Some(Self::Bus),
            "ferry" => Some(Self::Ferry),
            _ => None,
        }
    }

    /// Classifies from a CIF Train Status alone -- the fallback for a
    /// reader that has the status (the line population carries it) but no
    /// `schedule_services` row. Without the category a permanent `B` bus
    /// cannot be told from a `BBR` replacement one; it reads as a bus.
    pub fn from_train_status(train_status: Option<char>) -> Self {
        Self::from(schedule_query::service_mode(train_status, None))
    }

    /// Classifies from the headcode alone, for a service whose mode could
    /// not be read: the timetable gives every bus `0B00` and every ferry
    /// `0S00`, and no train either. A replacement bus reads as a bus.
    /// `None` for any other headcode: probably a train, but not known.
    pub fn from_headcode(headcode: Option<&str>) -> Option<Self> {
        match headcode {
            Some("0B00") => Some(Self::Bus),
            Some("0S00") => Some(Self::Ferry),
            _ => None,
        }
    }

    /// Whether TRUST reports this service live. Only a train.
    pub const fn live_tracking(self) -> bool {
        matches!(self, Self::Train)
    }

    /// Whether this is a bus or ferry: timetable-only.
    pub const fn is_timetable_only(self) -> bool {
        !self.live_tracking()
    }
}

impl From<schedule_query::ServiceMode> for ServiceMode {
    fn from(mode: schedule_query::ServiceMode) -> Self {
        match mode {
            schedule_query::ServiceMode::Train => Self::Train,
            schedule_query::ServiceMode::ReplacementBus => Self::ReplacementBus,
            schedule_query::ServiceMode::Bus => Self::Bus,
            schedule_query::ServiceMode::Ferry => Self::Ferry,
        }
    }
}

/// The two public fields every surface adds for a schedule: `serviceMode`
/// (`train`/`replacementBus`/`bus`/`ferry`) and `liveTracking` (`false` for
/// anything but a train). One value, so the two can never disagree;
/// `#[serde(flatten)]` it into a response struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServiceModeFields(pub ServiceMode);

/// [`ServiceModeFields`]'s wire shape, for its generated TypeScript only
/// (`api_types`): the `Serialize` impl below writes these two entries.
#[derive(ts_rs::TS, schemars::JsonSchema)]
#[ts(rename = "ServiceModeFields", rename_all = "camelCase")]
#[schemars(rename = "ServiceModeFields", rename_all = "camelCase")]
pub struct ServiceModeFieldsWire {
    pub service_mode: ServiceMode,
    pub live_tracking: bool,
}

/// `ts_rs::TS` by way of [`ServiceModeFieldsWire`], written out because `#[ts(as)]` cannot
/// be flattened, and this type is `#[serde(flatten)]`ed into response types.
/// `schemars::JsonSchema` by way of [`ServiceModeFieldsWire`], for the same
/// reason as its `ts_rs::TS` below (the `OpenAPI` document).
impl schemars::JsonSchema for ServiceModeFields {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        <ServiceModeFieldsWire as schemars::JsonSchema>::schema_name()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <ServiceModeFieldsWire as schemars::JsonSchema>::json_schema(generator)
    }
}

impl ts_rs::TS for ServiceModeFields {
    type WithoutGenerics = <ServiceModeFieldsWire as ts_rs::TS>::WithoutGenerics;
    type OptionInnerType = Self;

    fn docs() -> Option<String> {
        <ServiceModeFieldsWire as ts_rs::TS>::docs()
    }
    fn ident(cfg: &ts_rs::Config) -> String {
        <ServiceModeFieldsWire as ts_rs::TS>::ident(cfg)
    }
    fn name(cfg: &ts_rs::Config) -> String {
        <ServiceModeFieldsWire as ts_rs::TS>::name(cfg)
    }
    fn inline(cfg: &ts_rs::Config) -> String {
        <ServiceModeFieldsWire as ts_rs::TS>::inline(cfg)
    }
    fn inline_flattened(cfg: &ts_rs::Config) -> String {
        <ServiceModeFieldsWire as ts_rs::TS>::inline_flattened(cfg)
    }
    fn decl(cfg: &ts_rs::Config) -> String {
        <ServiceModeFieldsWire as ts_rs::TS>::decl(cfg)
    }
    fn decl_concrete(cfg: &ts_rs::Config) -> String {
        <ServiceModeFieldsWire as ts_rs::TS>::decl_concrete(cfg)
    }
    fn visit_dependencies(v: &mut impl ts_rs::TypeVisitor) {
        <ServiceModeFieldsWire as ts_rs::TS>::visit_dependencies(v);
    }
    fn output_path() -> Option<std::path::PathBuf> {
        <ServiceModeFieldsWire as ts_rs::TS>::output_path()
    }
}

impl Serialize for ServiceModeFields {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("serviceMode", &self.0)?;
        map.serialize_entry("liveTracking", &self.0.live_tracking())?;
        map.end()
    }
}

/// [`ServiceModeFields`] for a row that may have no schedule: both fields
/// when `Some`, neither when `None`. `#[serde(flatten)]` it as you would
/// an `Option<ServiceModeFields>`, which it serializes exactly as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OptionalServiceModeFields(pub Option<ServiceModeFields>);

impl Serialize for OptionalServiceModeFields {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// [`OptionalServiceModeFields`]'s wire shape, for its generated
/// TypeScript only (`api_types`): both fields are absent together.
#[derive(ts_rs::TS)]
#[ts(rename = "OptionalServiceModeFields", rename_all = "camelCase")]
pub struct OptionalServiceModeFieldsWire {
    #[ts(optional)]
    pub service_mode: Option<ServiceMode>,
    #[ts(optional)]
    pub live_tracking: Option<bool>,
}

/// `ts_rs::TS` by way of [`OptionalServiceModeFieldsWire`], for the same
/// reason as [`ServiceModeFields`]'s.
impl ts_rs::TS for OptionalServiceModeFields {
    type WithoutGenerics = <OptionalServiceModeFieldsWire as ts_rs::TS>::WithoutGenerics;
    type OptionInnerType = Self;

    fn docs() -> Option<String> {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::docs()
    }
    fn ident(cfg: &ts_rs::Config) -> String {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::ident(cfg)
    }
    fn name(cfg: &ts_rs::Config) -> String {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::name(cfg)
    }
    fn inline(cfg: &ts_rs::Config) -> String {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::inline(cfg)
    }
    fn inline_flattened(cfg: &ts_rs::Config) -> String {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::inline_flattened(cfg)
    }
    fn decl(cfg: &ts_rs::Config) -> String {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::decl(cfg)
    }
    fn decl_concrete(cfg: &ts_rs::Config) -> String {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::decl_concrete(cfg)
    }
    fn visit_dependencies(v: &mut impl ts_rs::TypeVisitor) {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::visit_dependencies(v);
    }
    fn output_path() -> Option<std::path::PathBuf> {
        <OptionalServiceModeFieldsWire as ts_rs::TS>::output_path()
    }
}

/// Adds `serviceMode`/`liveTracking` to a hand-built JSON object (the
/// `render::*_json` rows). A non-object is left alone.
pub fn annotate_json(value: &mut serde_json::Value, mode: ServiceMode) {
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "serviceMode".to_string(),
            serde_json::to_value(mode).unwrap_or(serde_json::Value::Null),
        );
        object.insert(
            "liveTracking".to_string(),
            serde_json::Value::Bool(mode.live_tracking()),
        );
    }
}

/// A read model that carries [`ServiceModeFields`] for one schedule.
pub trait HasServiceMode {
    /// The schedule's `(uid, service_date)`, or `None` when it has no uid
    /// yet (a pending pin), which then stays a train.
    fn schedule_key(&self) -> Option<(&str, NaiveDate)>;
    fn set_service_mode(&mut self, mode: ServiceMode);
}

impl HasServiceMode for crate::data::trains::PublicTrainState {
    fn schedule_key(&self) -> Option<(&str, NaiveDate)> {
        Some((self.train_uid.as_str(), self.service_date))
    }

    fn set_service_mode(&mut self, mode: ServiceMode) {
        self.service = ServiceModeFields(mode);
    }
}

impl HasServiceMode for crate::data::train_tracking::TrackedTrainState {
    fn schedule_key(&self) -> Option<(&str, NaiveDate)> {
        self.train_uid
            .as_deref()
            .map(|uid| (uid, self.service_date))
    }

    fn set_service_mode(&mut self, mode: ServiceMode) {
        self.service = ServiceModeFields(mode);
    }
}

impl HasServiceMode for crate::data::train_tracking::TrackedTrainListItem {
    fn schedule_key(&self) -> Option<(&str, NaiveDate)> {
        self.train_uid
            .as_deref()
            .map(|uid| (uid, self.service_date))
    }

    fn set_service_mode(&mut self, mode: ServiceMode) {
        self.service = ServiceModeFields(mode);
    }
}

/// Fills every state's [`ServiceModeFields`] with one query. A database
/// error is logged and leaves them all trains: the label is an
/// enhancement, never a reason to fail the read.
pub async fn attach<T: HasServiceMode>(pool: &PgPool, states: &mut [T]) {
    let pairs: Vec<(String, NaiveDate)> = states
        .iter()
        .filter_map(|state| state.schedule_key())
        .map(|(uid, date)| (uid.to_string(), date))
        .collect();
    let modes = match modes_for_pairs(pool, &pairs).await {
        Ok(modes) => modes,
        Err(err) => {
            tracing::warn!(error = ?err, "could not read service modes");
            return;
        }
    };
    for state in states.iter_mut() {
        let mode = state
            .schedule_key()
            .and_then(|(uid, date)| modes.get(&(uid.to_string(), date)).copied())
            .unwrap_or_default();
        state.set_service_mode(mode);
    }
}

/// [`attach`] for one state, by value.
pub async fn attach_one<T: HasServiceMode>(pool: &PgPool, state: T) -> T {
    let mut states = [state];
    attach(pool, &mut states).await;
    let [state] = states;
    state
}

/// Adds `serviceMode`/`liveTracking` to every rendered departure row in
/// `rows` (each carries its schedule's `uid`), with one lookup for the
/// whole page. A database error is logged and leaves every row a train.
pub async fn annotate_uid_rows(
    pool: &PgPool,
    service_date: NaiveDate,
    rows: &mut [serde_json::Value],
) {
    let mut uids: Vec<String> = rows
        .iter()
        .filter_map(|row| row.get("uid").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect();
    uids.sort_unstable();
    uids.dedup();
    let modes = modes_for_or_trains(pool, service_date, &uids).await;
    for row in rows.iter_mut() {
        let mode = row
            .get("uid")
            .and_then(serde_json::Value::as_str)
            .map_or(ServiceMode::Train, |uid| mode_in(&modes, uid));
        annotate_json(row, mode);
    }
}

// The write side (the publish's row type, its validation and
// `replace_for_date`) moved to `ds_store::schedule::services` (ingest
// architecture plan 2a.2), so schedule-reference's `DbSink` publishes
// exactly what this route does.
pub use ds_store::schedule::services::{ScheduleServiceRow, replace_for_date};

/// The [`ServiceMode`] of every uid in `uids` that is NOT a train on
/// `service_date`. A uid absent from the map is a train (no row, or a
/// `train` row) -- look it up with [`mode_in`].
pub async fn modes_for(
    pool: &PgPool,
    service_date: NaiveDate,
    uids: &[String],
) -> Result<HashMap<String, ServiceMode>> {
    if uids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT uid, mode FROM schedule_services \
         WHERE service_date = $1 AND uid = ANY($2) AND mode <> 'train'",
    )
    .bind(service_date)
    .bind(uids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(uid, mode)| (uid, ServiceMode::from_db_str(&mode)))
        .collect())
}

/// Every published row's [`ServiceMode`] on `service_date`, `train` rows
/// included -- unlike [`modes_for`], a uid absent from the map has NO row
/// (not published yet), so a caller can tell "a train" from "unknown" and
/// fall back to its own heuristic. Used once per trip-planner graph build
/// (a day's schedules, ~25-30k rows).
pub async fn all_modes_for_date(
    pool: &PgPool,
    service_date: NaiveDate,
) -> Result<HashMap<String, ServiceMode>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT uid, mode FROM schedule_services WHERE service_date = $1")
            .bind(service_date)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(uid, mode)| (uid, ServiceMode::from_db_str(&mode)))
        .collect())
}

/// The [`ServiceMode`] of every pair that has one, trains included: unlike
/// [`modes_for_pairs`], a pair absent from the map is of UNKNOWN mode (no
/// row, or a word this build does not know), not a train.
pub async fn known_modes_for_pairs(
    pool: &PgPool,
    pairs: &[(String, NaiveDate)],
) -> Result<HashMap<(String, NaiveDate), ServiceMode>> {
    if pairs.is_empty() {
        return Ok(HashMap::new());
    }
    let uids: Vec<&str> = pairs.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = pairs.iter().map(|(_, date)| *date).collect();
    let rows: Vec<(String, NaiveDate, String)> = sqlx::query_as(
        "SELECT s.uid, s.service_date, s.mode \
         FROM UNNEST($1::text[], $2::date[]) AS p(uid, service_date) \
         JOIN schedule_services s ON s.uid = p.uid AND s.service_date = p.service_date",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(uid, date, mode)| Some(((uid, date), ServiceMode::known_from_db_str(&mode)?)))
        .collect())
}

/// [`modes_for`] across several service dates at once (a journey's legs).
pub async fn modes_for_pairs(
    pool: &PgPool,
    pairs: &[(String, NaiveDate)],
) -> Result<HashMap<(String, NaiveDate), ServiceMode>> {
    if pairs.is_empty() {
        return Ok(HashMap::new());
    }
    let uids: Vec<&str> = pairs.iter().map(|(uid, _)| uid.as_str()).collect();
    let dates: Vec<NaiveDate> = pairs.iter().map(|(_, date)| *date).collect();
    let rows: Vec<(String, NaiveDate, String)> = sqlx::query_as(
        "SELECT s.uid, s.service_date, s.mode \
         FROM UNNEST($1::text[], $2::date[]) AS p(uid, service_date) \
         JOIN schedule_services s ON s.uid = p.uid AND s.service_date = p.service_date \
         WHERE s.mode <> 'train'",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(uid, date, mode)| ((uid, date), ServiceMode::from_db_str(&mode)))
        .collect())
}

/// `uid`'s mode in a [`modes_for`] result.
pub fn mode_in<S: std::hash::BuildHasher>(
    modes: &HashMap<String, ServiceMode, S>,
    uid: &str,
) -> ServiceMode {
    modes.get(uid).copied().unwrap_or_default()
}

/// One schedule's [`ServiceMode`] on `service_date`; a train when there is
/// no row.
pub async fn mode_for(pool: &PgPool, uid: &str, service_date: NaiveDate) -> Result<ServiceMode> {
    let mode: Option<String> = sqlx::query_scalar(
        "SELECT mode FROM schedule_services WHERE service_date = $1 AND uid = $2",
    )
    .bind(service_date)
    .bind(uid)
    .fetch_optional(pool)
    .await?;
    Ok(mode
        .as_deref()
        .map_or(ServiceMode::Train, ServiceMode::from_db_str))
}

/// [`mode_for`] that logs and falls back to a train on a database error,
/// for read paths where the label is an enhancement, never a reason to
/// fail the request.
pub async fn mode_for_or_train(pool: &PgPool, uid: &str, service_date: NaiveDate) -> ServiceMode {
    match mode_for(pool, uid, service_date).await {
        Ok(mode) => mode,
        Err(err) => {
            tracing::warn!(error = ?err, uid, %service_date, "could not read service mode");
            ServiceMode::Train
        }
    }
}

/// [`modes_for`] with the same log-and-fall-back-to-train posture as
/// [`mode_for_or_train`].
pub async fn modes_for_or_trains(
    pool: &PgPool,
    service_date: NaiveDate,
    uids: &[String],
) -> HashMap<String, ServiceMode> {
    match modes_for(pool, service_date, uids).await {
        Ok(modes) => modes,
        Err(err) => {
            tracing::warn!(error = ?err, %service_date, "could not read service modes");
            HashMap::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_serialize_mode_and_live_tracking_together() {
        for (mode, wire, live) in [
            (ServiceMode::Train, "train", true),
            (ServiceMode::ReplacementBus, "replacementBus", false),
            (ServiceMode::Bus, "bus", false),
            (ServiceMode::Ferry, "ferry", false),
        ] {
            let json = serde_json::to_value(ServiceModeFields(mode)).unwrap();
            assert_eq!(
                json,
                serde_json::json!({ "serviceMode": wire, "liveTracking": live })
            );
        }
    }

    #[test]
    fn fields_flatten_into_a_struct() {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Row {
            train_uid: &'static str,
            #[serde(flatten)]
            service: ServiceModeFields,
        }
        let json = serde_json::to_value(Row {
            train_uid: "C30818",
            service: ServiceModeFields(ServiceMode::Bus),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "trainUid": "C30818", "serviceMode": "bus", "liveTracking": false })
        );
    }

    #[test]
    fn db_spelling_round_trips() {
        for mode in [
            ServiceMode::Train,
            ServiceMode::ReplacementBus,
            ServiceMode::Bus,
            ServiceMode::Ferry,
        ] {
            assert_eq!(ServiceMode::from_db_str(mode.as_db_str()), mode);
            assert_eq!(mode.as_db_str(), mode_to_query(mode).as_str());
            assert_eq!(ServiceMode::from(mode_to_query(mode)), mode);
        }
        assert_eq!(ServiceMode::from_db_str("tram"), ServiceMode::Train);
    }

    fn mode_to_query(mode: ServiceMode) -> schedule_query::ServiceMode {
        match mode {
            ServiceMode::Train => schedule_query::ServiceMode::Train,
            ServiceMode::ReplacementBus => schedule_query::ServiceMode::ReplacementBus,
            ServiceMode::Bus => schedule_query::ServiceMode::Bus,
            ServiceMode::Ferry => schedule_query::ServiceMode::Ferry,
        }
    }

    #[test]
    fn status_only_fallback() {
        assert_eq!(
            ServiceMode::from_train_status(Some('P')),
            ServiceMode::Train
        );
        assert_eq!(ServiceMode::from_train_status(None), ServiceMode::Train);
        assert_eq!(ServiceMode::from_train_status(Some('B')), ServiceMode::Bus);
        assert_eq!(
            ServiceMode::from_train_status(Some('5')),
            ServiceMode::ReplacementBus
        );
        assert_eq!(
            ServiceMode::from_train_status(Some('S')),
            ServiceMode::Ferry
        );
    }

    #[test]
    fn annotate_adds_both_fields_to_an_object() {
        let mut value = serde_json::json!({ "uid": "C30818" });
        annotate_json(&mut value, ServiceMode::Ferry);
        assert_eq!(value["serviceMode"], "ferry");
        assert_eq!(value["liveTracking"], false);
    }
}

#[cfg(test)]
mod db_tests {
    use super::*;

    async fn connect() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    fn row(uid: &str, date: NaiveDate, mode: &str, status: &str) -> ScheduleServiceRow {
        ScheduleServiceRow {
            service_date: date,
            uid: uid.to_string(),
            mode: mode.to_string(),
            train_status: Some(status.to_string()),
            train_category: None,
            headcode: None,
            rsid: None,
            operator_atoc: None,
            stp: "P".to_string(),
        }
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                schedule_services -- --ignored --test-threads=1`"]
    #[expect(
        clippy::too_many_lines,
        reason = "one fixture, then each publish outcome (upsert, unchanged skip, delete, other date) checked in turn"
    )]
    async fn replace_for_date_upserts_deletes_missing_and_leaves_other_dates() {
        let pool = connect().await;
        let date = NaiveDate::from_ymd_opt(2031, 3, 3).unwrap();
        let other = NaiveDate::from_ymd_opt(2031, 3, 4).unwrap();
        sqlx::query("DELETE FROM schedule_services WHERE service_date IN ($1, $2)")
            .bind(date)
            .bind(other)
            .execute(&pool)
            .await
            .unwrap();

        replace_for_date(&pool, other, &[row("TSS0001", other, "bus", "B")])
            .await
            .unwrap();
        let first = replace_for_date(
            &pool,
            date,
            &[
                row("TSS0001", date, "train", "P"),
                row("TSS0002", date, "bus", "B"),
                row("TSS0003", date, "ferry", "S"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(first, 3);
        let tuple_of = |uid: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (String, String, String)>(
                    "SELECT xmin::text, xmax::text, ctid::text FROM schedule_services \
                     WHERE service_date = $1 AND uid = $2",
                )
                .bind(date)
                .bind(uid)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        let unchanged_before = tuple_of("TSS0001").await;

        // Re-publish: one unchanged, one changed, one dropped.
        let second = replace_for_date(
            &pool,
            date,
            &[
                row("TSS0001", date, "train", "P"),
                row("TSS0002", date, "replacement_bus", "5"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(second, 1, "only the changed row is rewritten");
        let unchanged_after = tuple_of("TSS0001").await;
        assert_eq!(
            unchanged_after, unchanged_before,
            "the unchanged row is neither rewritten nor locked (xmin, xmax, ctid)"
        );
        assert_eq!(unchanged_after.1, "0");

        let uids = vec![
            "TSS0001".to_string(),
            "TSS0002".to_string(),
            "TSS0003".to_string(),
        ];
        let modes = modes_for(&pool, date, &uids).await.unwrap();
        assert_eq!(mode_in(&modes, "TSS0001"), ServiceMode::Train);
        assert_eq!(mode_in(&modes, "TSS0002"), ServiceMode::ReplacementBus);
        assert_eq!(
            mode_in(&modes, "TSS0003"),
            ServiceMode::Train,
            "a dropped row reads as a train"
        );
        assert_eq!(
            mode_for(&pool, "TSS0001", other).await.unwrap(),
            ServiceMode::Bus,
            "another date's rows are untouched"
        );
        let all = all_modes_for_date(&pool, date).await.unwrap();
        assert_eq!(
            all,
            HashMap::from([
                ("TSS0001".to_string(), ServiceMode::Train),
                ("TSS0002".to_string(), ServiceMode::ReplacementBus),
            ]),
            "train rows are included; a dropped row is absent"
        );
        let pairs = vec![
            ("TSS0002".to_string(), date),
            ("TSS0001".to_string(), other),
            ("TSS0001".to_string(), date),
        ];
        let by_pair = modes_for_pairs(&pool, &pairs).await.unwrap();
        assert_eq!(by_pair.len(), 2);
        assert_eq!(
            by_pair[&("TSS0002".to_string(), date)],
            ServiceMode::ReplacementBus
        );
        assert_eq!(by_pair[&("TSS0001".to_string(), other)], ServiceMode::Bus);

        // An empty publish clears the date.
        replace_for_date(&pool, date, &[]).await.unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schedule_services WHERE service_date = $1")
                .bind(date)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);

        sqlx::query("DELETE FROM schedule_services WHERE service_date IN ($1, $2)")
            .bind(date)
            .bind(other)
            .execute(&pool)
            .await
            .unwrap();
    }
}
