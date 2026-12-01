//! Bus and ferry rows on a polled LDBWS board (ds-core v0.20.0's
//! `StationDeparture.mode`, DS-638). A board lists `busServices` and
//! `ferryServices` beside the trains; they are shown as what they are on the
//! live board, but they are never a train: a row with a mode must not be
//! matched to a CIF train (by headcode, RSID or time), counted in train
//! statistics, or feed a train's delay estimate, platform or skipped stop.
//! Every reader that matches or counts rows goes through [`trains`].

use std::borrow::Cow;

use common::StationDeparture;

/// Whether `row` is a train: it carries no mode.
#[must_use]
pub fn is_train(row: &StationDeparture) -> bool {
    row.mode.is_none()
}

/// `board` without its bus and ferry rows. Borrowed when there are none
/// (nearly every board), so the common path copies nothing.
#[must_use]
pub fn trains(board: &[StationDeparture]) -> Cow<'_, [StationDeparture]> {
    if board.iter().all(is_train) {
        Cow::Borrowed(board)
    } else {
        Cow::Owned(board.iter().filter(|row| is_train(row)).cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::ServiceMode;

    fn row(service_id: &str, mode: Option<ServiceMode>) -> StationDeparture {
        serde_json::from_value(serde_json::json!({
            "service_id": service_id, "operator": "SW", "destination_crs": "WOK",
            "scheduled": "18:32", "estimated": "On time", "is_cancelled": false,
            "delay_minutes": 0, "mode": mode,
        }))
        .unwrap()
    }

    #[test]
    fn a_board_of_trains_is_borrowed_whole() {
        let board = vec![row("a", None), row("b", None)];
        assert!(matches!(trains(&board), Cow::Borrowed(_)));
    }

    #[test]
    fn bus_ferry_and_unknown_modes_are_dropped() {
        let board = vec![
            row("train", None),
            row("bus", Some(ServiceMode::Bus)),
            row("ferry", Some(ServiceMode::Ferry)),
            row("other", Some(ServiceMode::Other)),
        ];
        let kept = trains(&board);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].service_id, "train");
    }
}
