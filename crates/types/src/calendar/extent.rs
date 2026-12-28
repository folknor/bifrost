//! How long an event lasts, and the two ways a write can say where it ends.
//!
//! A pair of bounds says where one occurrence ends. It cannot say whether a
//! meeting from 09:00 to 09:00 the next day is one nominal day or 24 hours,
//! and later occurrences of a series differ by an hour across a
//! daylight-saving change depending on which it is. [`EventDuration`] keeps the
//! two parts apart, and [`EventEnd`] lets a write state one or the other but
//! never both.

use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span};

use super::recurrence_dates::{RfcDuration, resolve};
use super::{CalendarEvent, EventTime, EventTimeKind};

/// The length of an event: whole nominal days on the wall clock, then elapsed
/// time. `P1D` and `PT24H` are different values: the first ends at the same
/// wall time the next day, the second exactly 24 hours later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct EventDuration {
    /// Nominal days, weeks counted as seven.
    pub days: u32,
    /// Elapsed time added after the days.
    pub exact: Duration,
}

impl EventDuration {
    /// No length at all.
    pub const ZERO: Self = Self::new(0, Duration::ZERO);

    #[must_use]
    pub const fn new(days: u32, exact: Duration) -> Self {
        Self { days, exact }
    }

    /// Whole nominal days.
    #[must_use]
    pub const fn from_days(days: u32) -> Self {
        Self::new(days, Duration::ZERO)
    }

    /// Elapsed time only, however many hours it is.
    #[must_use]
    pub const fn elapsed(exact: Duration) -> Self {
        Self::new(0, exact)
    }

    #[must_use]
    pub fn is_zero(&self) -> bool {
        *self == Self::ZERO
    }

    /// Whether an all-day event can have this length: whole days, at least
    /// one. An all-day end is exclusive, so zero days would cover no date.
    #[must_use]
    pub fn is_whole_days(&self) -> bool {
        self.days > 0 && self.exact.is_zero()
    }
}

/// An [`RfcDuration`] that is no event length (negative, or past what
/// [`EventDuration`] holds), or an [`EventDuration`] iCalendar cannot spell (a
/// fraction of a second).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the duration cannot be converted without changing it")]
pub struct EventDurationError;

impl TryFrom<RfcDuration> for EventDuration {
    type Error = EventDurationError;

    fn try_from(value: RfcDuration) -> Result<Self, Self::Error> {
        if value.negative && !value.is_zero() {
            return Err(EventDurationError);
        }
        Ok(Self {
            days: value.days.try_into().map_err(|_| EventDurationError)?,
            exact: value.exact.try_into().map_err(|_| EventDurationError)?,
        })
    }
}

impl TryFrom<EventDuration> for RfcDuration {
    type Error = EventDurationError;

    fn try_from(value: EventDuration) -> Result<Self, Self::Error> {
        if value.exact.subsec_nanos() != 0 {
            return Err(EventDurationError);
        }
        Ok(Self {
            negative: false,
            days: value.days.into(),
            exact: value.exact.try_into().map_err(|_| EventDurationError)?,
            has_time: !value.exact.is_zero(),
        })
    }
}

/// Where a written event ends: at a bound, or a length after its start.
///
/// Stating one of the two is the caller's intent, and a provider that can
/// store it does. JMAP stores a length and iCalendar either; Google and Graph
/// store only bounds, so a length is resolved against the start there and how
/// later occurrences measure is the server's rule.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EventEnd {
    /// The exclusive end of the first occurrence. It does not say whether a
    /// length of a day or more is nominal or exact. JMAP, which stores only a
    /// length, writes the most whole days that fit and then the exact rest
    /// (elapsed time alone between two explicit instants); a caller that means
    /// something else states [`After`](Self::After).
    At(EventTime),
    /// The length of every occurrence the event generates. A patch may send it
    /// with no start: the stored start stays and the event is resized.
    After(EventDuration),
}

impl From<EventTime> for EventEnd {
    fn from(time: EventTime) -> Self {
        Self::At(time)
    }
}

impl From<EventDuration> for EventEnd {
    fn from(duration: EventDuration) -> Self {
        Self::After(duration)
    }
}

impl EventEnd {
    /// The bound, when the end is stated as one.
    #[must_use]
    pub fn bound(&self) -> Option<&EventTime> {
        match self {
            Self::At(time) => Some(time),
            Self::After(_) => None,
        }
    }

    /// The length, when the end is stated as one.
    #[must_use]
    pub fn duration(&self) -> Option<EventDuration> {
        match self {
            Self::At(_) => None,
            Self::After(duration) => Some(*duration),
        }
    }

    /// The bound this end names from `start`, for a provider that stores only
    /// bounds. `zone` is the provider's reading of the zone `start` names.
    ///
    /// Days run on the wall clock and the exact part after them. With no days
    /// the length counts from the start's own instant, so a start in the
    /// second pass of a fall-back hour is not moved to the first. The result
    /// carries its instant when the start has one.
    ///
    /// `None` when the length cannot be placed: a date start with anything but
    /// whole days, days on an instant whose named zone is unknown, elapsed
    /// time on a wall clock whose zone is unknown, an unusable start, or an
    /// end outside the calendar.
    #[must_use]
    pub fn resolve(&self, start: &EventTime, zone: Option<&TimeZone>) -> Option<EventTime> {
        let length = match self {
            Self::At(time) => return Some(time.clone()),
            Self::After(length) => *length,
        };
        let days = Span::new().try_days(i64::from(length.days)).ok()?;
        let exact = SignedDuration::try_from(length.exact).ok()?;
        let label = start.timezone().map(str::to_owned);
        let name = start.timezone().filter(|name| !name.is_empty());
        let local = match start.kind() {
            EventTimeKind::Date(date) => {
                let end = length
                    .is_whole_days()
                    .then(|| date.checked_add(days).ok())??;
                return Some(EventTime::from(end).with_timezone(label));
            }
            EventTimeKind::Floating(local) => {
                let end = local.checked_add(days).ok()?.checked_add(exact).ok()?;
                return Some(EventTime::from(end).with_timezone(label));
            }
            EventTimeKind::Offset(at) => {
                let Some((name, zone)) = name.zip(zone) else {
                    // Without a named zone the start is on a fixed offset,
                    // where a nominal day is 24 hours. Under a name nobody
                    // resolved, the wall clock its days run on is unknown.
                    if name.is_some() && length.days > 0 {
                        return None;
                    }
                    let elapsed = SignedDuration::from_secs(i64::from(length.days) * 86_400);
                    let end = at.checked_add(elapsed).ok()?.checked_add(exact).ok()?;
                    return Some(EventTime::from(end).with_timezone(label));
                };
                return zoned_end(zone, at, name, length.days, days, exact);
            }
            EventTimeKind::Zoned(local) => local,
            EventTimeKind::Unspecified | EventTimeKind::Invalid => return None,
        };
        match (name, zone, start.resolved_instant()) {
            (Some(name), Some(zone), at) => {
                let at = at.or_else(|| resolve(zone, local))?;
                zoned_end(zone, at, name, length.days, days, exact)
            }
            (_, None, Some(at)) if length.days == 0 => {
                Some(EventTime::from(at.checked_add(exact).ok()?).with_timezone(label))
            }
            _ if exact.is_zero() => {
                Some(EventTime::from(local.checked_add(days).ok()?).with_timezone(label))
            }
            _ => None,
        }
    }
}

fn zoned_end(
    zone: &TimeZone,
    start: jiff::Timestamp,
    name: &str,
    days: u32,
    span: Span,
    exact: SignedDuration,
) -> Option<EventTime> {
    let anchor = if days == 0 {
        start
    } else {
        resolve(zone, zone.to_datetime(start).checked_add(span).ok()?)?
    };
    let end = anchor.checked_add(exact).ok()?;
    Some(EventTime::zoned_at(zone.to_datetime(end), name, end))
}

impl CalendarEvent {
    /// The end to write when copying this event, or when patching it beside an
    /// unmoved start: its length where the provider gave one, so a nominal day
    /// stays nominal and 24 hours stay 24 hours, else its end.
    ///
    /// Two events give their end though they have a length. One whose start
    /// and end name different zones (a flight) keeps its arrival clock; the
    /// loss is that JMAP then writes most whole days, wherever a nominal day
    /// fits. An all-day event whose stored length is not whole days gives the
    /// dates it is shown on. Send [`CalendarEvent::duration`] itself to choose
    /// the length in either case.
    ///
    /// When the start moves, send `EventEnd::After(duration)` if there is a
    /// duration and a moved bound otherwise, never this unmoved end.
    #[must_use]
    pub fn restated_end(&self) -> Option<EventEnd> {
        let length = self.duration.filter(|length| {
            let one_zone = self
                .end
                .as_ref()
                .is_none_or(|end| end.timezone() == self.start.timezone());
            one_zone && (!self.is_all_day() || length.is_whole_days())
        });
        match length {
            Some(length) => Some(length.into()),
            None => self.end.clone().map(EventEnd::At),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn oslo() -> TimeZone {
        TimeZone::get("Europe/Oslo").unwrap()
    }

    fn at(value: &str, zone: Option<&str>) -> EventTime {
        EventTime::from_observed(value, zone.map(str::to_owned))
    }

    #[test]
    fn a_day_and_24_hours_end_apart_across_a_transition() {
        let zone = oslo();
        for start in [
            at("2026-03-28T09:00:00", Some("Europe/Oslo")),
            at("2026-03-28T08:00:00Z", Some("Europe/Oslo")),
        ] {
            let end = |length: EventDuration| {
                EventEnd::After(length)
                    .resolve(&start, Some(&zone))
                    .unwrap()
                    .value()
                    .to_owned()
            };
            assert_eq!(end(EventDuration::from_days(1)), "2026-03-29T09:00:00");
            assert_eq!(
                end(EventDuration::elapsed(24 * HOUR)),
                "2026-03-29T10:00:00"
            );
            assert_eq!(end(EventDuration::new(1, HOUR)), "2026-03-29T10:00:00");
        }
    }

    /// 02:30 in the second pass plus an hour is 03:30. Resolving the start's
    /// wall clock again would take the first pass and end where it starts.
    #[test]
    fn an_elapsed_length_counts_from_the_starts_own_pass() {
        let zone = oslo();
        let second_pass: jiff::Timestamp = "2026-10-25T01:30:00Z".parse().unwrap();
        for start in [
            at("2026-10-25T01:30:00Z", Some("Europe/Oslo")),
            EventTime::zoned_at(
                "2026-10-25T02:30:00".parse().unwrap(),
                "Europe/Oslo",
                second_pass,
            ),
        ] {
            let end = EventEnd::After(EventDuration::elapsed(HOUR))
                .resolve(&start, Some(&zone))
                .unwrap();
            assert_eq!(end.value(), "2026-10-25T03:30:00");
            assert_eq!(
                end.resolved_instant(),
                Some("2026-10-25T02:30:00Z".parse().unwrap())
            );
        }
    }

    #[test]
    fn a_length_is_placed_only_where_its_clock_is_known() {
        let end = |start: &EventTime, length: EventDuration| {
            EventEnd::After(length)
                .resolve(start, None)
                .map(|end| (end.value().to_owned(), end.timezone().map(str::to_owned)))
        };
        let day = EventDuration::from_days(1);
        let hour = EventDuration::elapsed(HOUR);
        let office = Some("Office".to_owned());
        let wall = at("2026-06-02T09:00:00", Some("Office"));
        assert_eq!(
            end(&wall, day),
            Some(("2026-06-03T09:00:00".into(), office.clone()))
        );
        assert_eq!(end(&wall, hour), None);
        let instant = at("2026-06-02T09:00:00+02:00", Some("Office"));
        assert_eq!(end(&instant, day), None);
        assert_eq!(
            end(&instant, hour),
            Some(("2026-06-02T08:00:00Z".into(), office))
        );
        let fixed = at("2026-06-02T09:00:00+02:00", None);
        assert_eq!(
            end(&fixed, day),
            Some(("2026-06-03T07:00:00Z".into(), None))
        );
        let floating = at("2026-06-02T09:00:00", None);
        assert_eq!(
            end(&floating, EventDuration::new(1, HOUR)),
            Some(("2026-06-03T10:00:00".into(), None))
        );
        let date = at("2026-06-02", None);
        assert_eq!(end(&date, day), Some(("2026-06-03".into(), None)));
        assert_eq!(end(&date, hour), None);
        assert_eq!(end(&date, EventDuration::ZERO), None);
        assert_eq!(end(&floating, EventDuration::from_days(u32::MAX)), None);
        assert_eq!(end(&at("", None), hour), None);
    }

    #[test]
    fn rfc_durations_convert_only_when_nothing_is_lost() {
        let rfc = |text: &str| RfcDuration::parse(text).unwrap();
        assert_eq!(
            EventDuration::try_from(rfc("P1W1DT1H")),
            Ok(EventDuration::new(8, HOUR))
        );
        assert_ne!(
            EventDuration::try_from(rfc("P1D")),
            EventDuration::try_from(rfc("PT24H"))
        );
        assert!(EventDuration::try_from(rfc("-PT1H")).is_err());
        assert_eq!(
            RfcDuration::try_from(EventDuration::new(1, HOUR))
                .unwrap()
                .to_string(),
            "P1DT1H"
        );
        assert!(RfcDuration::try_from(EventDuration::elapsed(Duration::from_millis(500))).is_err());
    }

    #[test]
    fn a_restated_end_prefers_the_length_the_provider_gave() {
        let mut event =
            super::super::tests::event("2026-06-02T09:00:00Z", "2026-06-03T09:00:00Z", false);
        let end = event.end.clone().unwrap();
        assert_eq!(event.restated_end(), Some(EventEnd::At(end)));
        let day = EventDuration::elapsed(24 * HOUR);
        event.duration = Some(day);
        assert_eq!(event.restated_end(), Some(EventEnd::After(day)));
        // A flight keeps its arrival clock.
        event.end = Some(at("2026-06-03T10:00:00", Some("Europe/London")));
        assert_eq!(event.restated_end(), event.end.clone().map(EventEnd::At));
        // An end nobody could resolve still has its length.
        event.end = None;
        assert_eq!(event.restated_end(), Some(EventEnd::After(day)));
        // An all-day event that stores hours is copied as the dates it shows.
        let mut all_day = super::super::tests::event("2026-06-02", "2026-06-03", true);
        all_day.duration = Some(EventDuration::elapsed(HOUR));
        assert_eq!(
            all_day.restated_end(),
            all_day.end.clone().map(EventEnd::At)
        );
        all_day.duration = Some(EventDuration::from_days(1));
        assert_eq!(
            all_day.restated_end(),
            Some(EventEnd::After(EventDuration::from_days(1)))
        );
    }
}
