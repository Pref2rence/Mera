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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn local_nine_stays_stable_around_both_dst_transition_days() {
        // Before 09:00 local: the same civil day remains next.
        let spring = DailySummary::new(
            "America/New_York".into(),
            "2026-03-08T12:00:00Z".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            spring.next,
            "2026-03-08T13:00:00Z".parse::<Timestamp>().unwrap()
        );
        let fall = DailySummary::new(
            "America/New_York".into(),
            "2026-11-01T13:30:00Z".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            fall.next,
            "2026-11-01T14:00:00Z".parse::<Timestamp>().unwrap()
        );
        // Exactly 09:00 local moves to the next civil day without adding 24h.
        let after_spring = DailySummary::new(
            "America/New_York".into(),
            "2026-03-08T13:00:00Z".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            after_spring.next,
            "2026-03-09T13:00:00Z".parse::<Timestamp>().unwrap()
        );
        let after_fall = DailySummary::new(
            "America/New_York".into(),
            "2026-11-01T14:00:00Z".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            after_fall.next,
            "2026-11-02T14:00:00Z".parse::<Timestamp>().unwrap()
        );
    }

    #[test]
    fn advance_skips_to_the_latest_missed_local_nine() {
        let mut schedule = DailySummary::new(
            "America/New_York".into(),
            "2026-03-06T15:00:00Z".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            schedule.next,
            "2026-03-07T14:00:00Z".parse::<Timestamp>().unwrap()
        );
        schedule
            .advance("2026-03-09T14:00:00Z".parse().unwrap(), true)
            .unwrap();
        assert_eq!(
            schedule.next,
            "2026-03-10T13:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            schedule.last_skipped,
            Some("2026-03-09T13:00:00Z".parse().unwrap())
        );
        let mut schedule = DailySummary::new(
            "America/New_York".into(),
            "2026-10-31T14:00:00Z".parse().unwrap(),
        )
        .unwrap();
        schedule
            .advance("2026-11-02T15:00:00Z".parse().unwrap(), true)
            .unwrap();
        assert_eq!(
            schedule.next,
            "2026-11-03T14:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            schedule.last_skipped,
            Some("2026-11-02T14:00:00Z".parse().unwrap())
        );
        // A late-but-run occurrence advances without recording a skipped date.
        let mut on_time =
            DailySummary::new("UTC".into(), "2026-03-07T08:00:00Z".parse().unwrap()).unwrap();
        on_time
            .advance("2026-03-07T09:00:01Z".parse().unwrap(), false)
            .unwrap();
        assert_eq!(
            on_time.next,
            "2026-03-08T09:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(on_time.last_skipped, None);
    }

    #[test]
    fn rejects_unknown_time_zone() {
        assert!(DailySummary::new("Invalid/Zone".into(), Timestamp::now()).is_err());
    }
}
