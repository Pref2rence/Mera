//! One local civil-time occurrence per day. Never add 24 hours to a UTC instant.
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DailySummary {
    pub zone: String,
    pub next: Timestamp,
    pub last_skipped: Option<Timestamp>,
}

impl DailySummary {
    pub(super) fn new(zone: String, now: Timestamp) -> Result<Self, jiff::Error> {
        let date = now.in_tz(&zone)?.date();
        let today = date.at(9, 0, 0, 0).in_tz(&zone)?.timestamp();
        let next = if today > now {
            today
        } else {
            date.tomorrow()?.at(9, 0, 0, 0).in_tz(&zone)?.timestamp()
        };
        Ok(Self {
            zone,
            next,
            last_skipped: None,
        })
    }

    pub(super) fn advance(&mut self, now: Timestamp, skip: bool) -> Result<(), jiff::Error> {
        let next = Self::new(self.zone.clone(), now)?.next;
        if skip {
            self.last_skipped = Some(
                next.in_tz(&self.zone)?
                    .date()
                    .yesterday()?
                    .at(9, 0, 0, 0)
                    .in_tz(&self.zone)?
                    .timestamp(),
            );
        }
        self.next = next;
        Ok(())
    }
}

#[test]
fn local_nine_survives_both_dst_transitions() {
    for (start, expected) in [
        ("2026-03-07T14:00:00Z", "2026-03-08T13:00:00Z"),
        ("2026-10-31T13:00:00Z", "2026-11-01T14:00:00Z"),
    ] {
        let schedule =
            DailySummary::new("America/New_York".into(), start.parse().unwrap()).unwrap();
        assert_eq!(schedule.next, expected.parse::<Timestamp>().unwrap());
    }
}
