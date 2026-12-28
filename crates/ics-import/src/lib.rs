//! In-memory importer for iCalendar (`.ics`, RFC 5545) files into Noura's
//! calendar event representation (`docs/workspace-format/v1.md#calendar-types`).
//!
//! This crate touches no filesystem and performs no writes; callers receive
//! parsed events and a list of skipped entries to save with Noura's own
//! workspace services.

use std::collections::HashMap;

use calcard::common::PartialDateTime;
use calcard::common::timezone::Tz;
use calcard::icalendar::timezone::TzResolver;
use calcard::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarDuration, ICalendarEntry,
    ICalendarParameterName, ICalendarParameterValue, ICalendarProperty, ICalendarStatus,
    ICalendarValue, ICalendarValueType,
};
use jiff::civil::{Date, DateTime};
use jiff::tz::{Offset, TimeZone};
use jiff::{Span, Timestamp};
use thiserror::Error;

/// Options controlling how ambiguous `.ics` entries are interpreted.
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Time zone used for floating local datetimes (no `Z` and no `TZID`)
    /// when the calendar does not declare `X-WR-TIMEZONE`.
    pub default_time_zone: TimeZone,
}

impl ImportOptions {
    /// Build options using `time_zone` as the fallback for floating local datetimes.
    pub fn with_time_zone(time_zone: TimeZone) -> Self {
        Self {
            default_time_zone: time_zone,
        }
    }
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            default_time_zone: TimeZone::UTC,
        }
    }
}

/// The start or end of an imported event, matching Noura's `date` property rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTime {
    /// An all-day date (`YYYY-MM-DD`). For an event's `end`, this is exclusive
    /// (the day after its last day), matching both RFC 5545 and Noura.
    AllDay(Date),
    /// A timed instant paired with its UTC offset for RFC 3339 serialization.
    Timed {
        timestamp: Timestamp,
        offset: Offset,
    },
}

impl EventTime {
    /// Whether this value represents an all-day date rather than a timed instant.
    pub fn is_all_day(&self) -> bool {
        matches!(self, Self::AllDay(_))
    }

    /// Format this value as Noura stores it in frontmatter:
    /// - All-day: `YYYY-MM-DD`
    /// - UTC timed: `YYYY-MM-DDTHH:MM:SSZ`
    /// - Offset timed: `YYYY-MM-DDTHH:MM:SS±HH:MM`
    pub fn to_noura_string(&self) -> String {
        match *self {
            Self::AllDay(date) => {
                format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
            }
            Self::Timed { timestamp, offset } => {
                let dt = offset.to_datetime(timestamp);
                if offset == Offset::UTC {
                    format!(
                        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                        dt.year(),
                        dt.month(),
                        dt.day(),
                        dt.hour(),
                        dt.minute(),
                        dt.second()
                    )
                } else {
                    let secs = offset.seconds();
                    let sign = if secs < 0 { '-' } else { '+' };
                    let abs = secs.unsigned_abs();
                    let hours = abs / 3600;
                    let minutes = (abs % 3600) / 60;
                    format!(
                        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{hours:02}:{minutes:02}",
                        dt.year(),
                        dt.month(),
                        dt.day(),
                        dt.hour(),
                        dt.minute(),
                        dt.second()
                    )
                }
            }
        }
    }
}

/// A single imported event ready to be written as a Noura `event` Markdown file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedEvent {
    /// Event title (`SUMMARY`), defaulting to `"Untitled event"` when absent or blank.
    pub title: String,
    /// Event start date or instant.
    pub start: EventTime,
    /// Event end date or instant, or `None` when omitted (Noura treats missing
    /// end as 1 day for all-day events and 30 minutes for timed events).
    pub end: Option<EventTime>,
    /// Event body notes (`DESCRIPTION`), with normalized LF line endings.
    pub notes: String,
    /// Event location (`LOCATION`), if present and non-empty.
    pub location: Option<String>,
    /// Source `UID`, if present.
    pub uid: Option<String>,
}

impl ImportedEvent {
    /// Format `start` as Noura stores it in frontmatter.
    pub fn start_string(&self) -> String {
        self.start.to_noura_string()
    }

    /// Format `end` as Noura stores it in frontmatter, if present.
    pub fn end_string(&self) -> Option<String> {
        self.end.as_ref().map(EventTime::to_noura_string)
    }
}

/// Why a `VEVENT` was skipped instead of imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkippedReason {
    /// The event uses `RRULE`, `RDATE`, or `RECURRENCE-ID` (unsupported in Noura v1).
    Recurring,
    /// The event has `STATUS:CANCELLED`.
    Cancelled,
    /// The event has no `DTSTART`.
    MissingStart,
    /// `DTSTART` could not be converted into a valid calendar date or instant.
    InvalidStart,
    /// `DTSTART` or `DTEND` referenced a `TZID` that could not be resolved.
    UnknownTimeZone(String),
    /// `DTEND` or `DURATION` was malformed, mismatched kind with `DTSTART`, or ended before `DTSTART`.
    InvalidEnd,
}

/// Record of a `VEVENT` that was not imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedEvent {
    pub uid: Option<String>,
    pub title: Option<String>,
    pub reason: SkippedReason,
}

/// Output of importing one `.ics` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportResult {
    /// Calendar display name from `X-WR-CALNAME`, if present and non-empty.
    pub calendar_name: Option<String>,
    /// Successfully imported events in file order.
    pub events: Vec<ImportedEvent>,
    /// Events that were intentionally skipped or malformed.
    pub skipped: Vec<SkippedEvent>,
}

/// Fatal errors when the input cannot be parsed as an iCalendar file at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ImportError {
    #[error("The calendar file is not valid UTF-8.")]
    InvalidUtf8,
    #[error("The file could not be parsed as an iCalendar document.")]
    InvalidCalendar,
}

/// Parse an `.ics` file from raw UTF-8 bytes (with an optional leading BOM).
pub fn import_ics_bytes(
    bytes: &[u8],
    options: &ImportOptions,
) -> Result<ImportResult, ImportError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ImportError::InvalidUtf8)?;
    import_ics(text, options)
}

/// Parse an `.ics` document from a UTF-8 string (with an optional leading BOM).
pub fn import_ics(input: &str, options: &ImportOptions) -> Result<ImportResult, ImportError> {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let calendar = ICalendar::parse(text).map_err(|_| ImportError::InvalidCalendar)?;
    if !calendar
        .components
        .iter()
        .any(|comp| comp.component_type == ICalendarComponentType::VCalendar)
    {
        return Err(ImportError::InvalidCalendar);
    }

    let resolver = calendar.build_tz_resolver();
    let custom_offsets = collect_vtimezone_offsets(&calendar);
    let root = calendar
        .components
        .iter()
        .find(|comp| comp.component_type == ICalendarComponentType::VCalendar);
    let calendar_name = root
        .and_then(|comp| non_empty_prop(comp, &ICalendarProperty::Other("X-WR-CALNAME".into())));
    let calendar_tz = root
        .and_then(|comp| non_empty_prop(comp, &ICalendarProperty::Other("X-WR-TIMEZONE".into())))
        .and_then(|tzid| resolve_tz(&tzid, &resolver, &custom_offsets));

    let fallback_tz =
        calendar_tz.unwrap_or_else(|| ResolvedTz::Named(options.default_time_zone.clone()));

    let mut events = Vec::new();
    let mut skipped = Vec::new();

    for comp in calendar
        .components
        .iter()
        .filter(|comp| comp.component_type == ICalendarComponentType::VEvent)
    {
        match convert_event(comp, &resolver, &custom_offsets, &fallback_tz) {
            Ok(event) => events.push(event),
            Err(skip) => skipped.push(skip),
        }
    }

    Ok(ImportResult {
        calendar_name,
        events,
        skipped,
    })
}

#[derive(Debug, Clone)]
enum ResolvedTz {
    Named(TimeZone),
    Fixed(Offset),
}

impl ResolvedTz {
    fn to_event_time(&self, dt: DateTime) -> Result<EventTime, ()> {
        match self {
            Self::Named(tz) => {
                let zoned = tz.to_zoned(dt).map_err(|_| ())?;
                Ok(EventTime::Timed {
                    timestamp: zoned.timestamp(),
                    offset: zoned.offset(),
                })
            }
            Self::Fixed(offset) => {
                let timestamp = offset.to_timestamp(dt).map_err(|_| ())?;
                Ok(EventTime::Timed {
                    timestamp,
                    offset: *offset,
                })
            }
        }
    }

    fn add_seconds(&self, start: EventTime, seconds: i64) -> Result<EventTime, ()> {
        let EventTime::Timed { timestamp, offset } = start else {
            return Err(());
        };
        let end_ts = timestamp
            .checked_add(Span::new().seconds(seconds))
            .map_err(|_| ())?;
        let end_offset = match self {
            Self::Named(tz) => tz.to_offset(end_ts),
            Self::Fixed(_) => offset,
        };
        Ok(EventTime::Timed {
            timestamp: end_ts,
            offset: end_offset,
        })
    }
}

fn collect_vtimezone_offsets(calendar: &ICalendar) -> HashMap<String, Offset> {
    let mut map = HashMap::new();
    for comp in calendar.timezones() {
        let Some(tzid) = non_empty_prop(comp, &ICalendarProperty::Tzid) else {
            continue;
        };
        let offset = comp.component_ids.iter().find_map(|id| {
            let sub = calendar.component_by_id(*id)?;
            if sub.component_type != ICalendarComponentType::Standard {
                return None;
            }
            let entry = sub.property(&ICalendarProperty::Tzoffsetto)?;
            let pdt = entry.values.first()?.as_partial_date_time()?;
            partial_offset(pdt)
        });
        if let Some(offset) = offset {
            map.insert(tzid, offset);
        }
    }
    map
}

fn resolve_tz(
    tzid: &str,
    resolver: &TzResolver<&str>,
    custom_offsets: &HashMap<String, Offset>,
) -> Option<ResolvedTz> {
    if let Some(tz) = resolver.resolve(tzid) {
        match tz {
            Tz::Tz(ctz) => {
                if let Ok(zone) = TimeZone::get(ctz.name()) {
                    return Some(ResolvedTz::Named(zone));
                }
            }
            Tz::Fixed(fixed) => {
                if let Ok(offset) = Offset::from_seconds(fixed.local_minus_utc()) {
                    return Some(ResolvedTz::Fixed(offset));
                }
            }
            Tz::Floating => {}
        }
    }
    if let Ok(zone) = TimeZone::get(tzid) {
        return Some(ResolvedTz::Named(zone));
    }
    custom_offsets.get(tzid).copied().map(ResolvedTz::Fixed)
}

fn partial_offset(pdt: &PartialDateTime) -> Option<Offset> {
    let hours = i32::from(pdt.tz_hour?);
    let minutes = i32::from(pdt.tz_minute.unwrap_or(0));
    let mut seconds = hours
        .checked_mul(3600)?
        .checked_add(minutes.checked_mul(60)?)?;
    if pdt.tz_minus {
        seconds = -seconds;
    }
    Offset::from_seconds(seconds).ok()
}

fn partial_date(pdt: &PartialDateTime) -> Option<Date> {
    let year = i16::try_from(pdt.year?).ok()?;
    let month = i8::try_from(pdt.month?).ok()?;
    let day = i8::try_from(pdt.day?).ok()?;
    Date::new(year, month, day).ok()
}

fn partial_datetime(pdt: &PartialDateTime) -> Option<DateTime> {
    let date = partial_date(pdt)?;
    let hour = i8::try_from(pdt.hour.unwrap_or(0)).ok()?;
    let minute = i8::try_from(pdt.minute.unwrap_or(0)).ok()?;
    let second = i8::try_from(pdt.second.unwrap_or(0)).ok()?;
    DateTime::new(
        date.year(),
        date.month(),
        date.day(),
        hour,
        minute,
        second,
        0,
    )
    .ok()
}

fn has_value_date(entry: &ICalendarEntry) -> bool {
    entry.parameters(&ICalendarParameterName::Value).any(|val| {
        matches!(
            val,
            ICalendarParameterValue::Value(ICalendarValueType::Date)
        )
    })
}

fn non_empty_prop(comp: &ICalendarComponent, prop: &ICalendarProperty) -> Option<String> {
    let text = comp
        .property(prop)
        .and_then(|entry| entry.values.first())
        .and_then(ICalendarValue::as_text)?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn normalize_notes(raw: &str) -> String {
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end()
        .to_owned()
}

fn parse_event_time(
    entry: &ICalendarEntry,
    resolver: &TzResolver<&str>,
    custom_offsets: &HashMap<String, Offset>,
    fallback_tz: &ResolvedTz,
) -> Result<(EventTime, Option<ResolvedTz>), SkippedReason> {
    let Some(pdt) = entry
        .values
        .first()
        .and_then(ICalendarValue::as_partial_date_time)
    else {
        return Err(SkippedReason::InvalidStart);
    };

    if has_value_date(entry) || pdt.hour.is_none() {
        let date = partial_date(pdt).ok_or(SkippedReason::InvalidStart)?;
        return Ok((EventTime::AllDay(date), None));
    }

    let dt = partial_datetime(pdt).ok_or(SkippedReason::InvalidStart)?;
    if let Some(offset) = partial_offset(pdt) {
        let resolved = ResolvedTz::Fixed(offset);
        let time = resolved
            .to_event_time(dt)
            .map_err(|()| SkippedReason::InvalidStart)?;
        return Ok((time, Some(resolved)));
    }

    if let Some(tzid) = entry.tz_id() {
        let resolved = resolve_tz(tzid, resolver, custom_offsets)
            .ok_or_else(|| SkippedReason::UnknownTimeZone(tzid.to_owned()))?;
        let time = resolved
            .to_event_time(dt)
            .map_err(|()| SkippedReason::InvalidStart)?;
        return Ok((time, Some(resolved)));
    }

    let time = fallback_tz
        .to_event_time(dt)
        .map_err(|()| SkippedReason::InvalidStart)?;
    Ok((time, Some(fallback_tz.clone())))
}

fn convert_event(
    comp: &ICalendarComponent,
    resolver: &TzResolver<&str>,
    custom_offsets: &HashMap<String, Offset>,
    fallback_tz: &ResolvedTz,
) -> Result<ImportedEvent, SkippedEvent> {
    let uid = non_empty_prop(comp, &ICalendarProperty::Uid);
    let raw_title = non_empty_prop(comp, &ICalendarProperty::Summary);
    let skip = |reason| SkippedEvent {
        uid: uid.clone(),
        title: raw_title.clone(),
        reason,
    };

    if comp.status() == Some(&ICalendarStatus::Cancelled) {
        return Err(skip(SkippedReason::Cancelled));
    }
    if comp.is_recurrent_or_override() {
        return Err(skip(SkippedReason::Recurring));
    }

    let start_entry = comp
        .property(&ICalendarProperty::Dtstart)
        .ok_or_else(|| skip(SkippedReason::MissingStart))?;
    let (start, start_tz) =
        parse_event_time(start_entry, resolver, custom_offsets, fallback_tz).map_err(skip)?;

    let end = if let Some(end_entry) = comp.property(&ICalendarProperty::Dtend) {
        let (end_time, _) = parse_event_time(end_entry, resolver, custom_offsets, fallback_tz)
            .map_err(|reason| match reason {
                SkippedReason::UnknownTimeZone(tz) => skip(SkippedReason::UnknownTimeZone(tz)),
                _ => skip(SkippedReason::InvalidEnd),
            })?;
        match (start, end_time) {
            (EventTime::AllDay(s), EventTime::AllDay(e)) => {
                if e < s {
                    return Err(skip(SkippedReason::InvalidEnd));
                }
                (e > s).then_some(end_time)
            }
            (EventTime::Timed { timestamp: s, .. }, EventTime::Timed { timestamp: e, .. }) => {
                if e < s {
                    return Err(skip(SkippedReason::InvalidEnd));
                }
                Some(end_time)
            }
            _ => return Err(skip(SkippedReason::InvalidEnd)),
        }
    } else if let Some(dur) = comp
        .property(&ICalendarProperty::Duration)
        .and_then(|entry| entry.values.first())
        .and_then(|val| match val {
            ICalendarValue::Duration(d) => Some(d),
            _ => None,
        })
    {
        apply_duration(start, start_tz.as_ref(), dur)
            .map_err(|()| skip(SkippedReason::InvalidEnd))?
    } else {
        None
    };

    let notes = comp
        .property(&ICalendarProperty::Description)
        .and_then(|entry| entry.values.first())
        .and_then(ICalendarValue::as_text)
        .map(normalize_notes)
        .unwrap_or_default();
    let location = non_empty_prop(comp, &ICalendarProperty::Location);

    Ok(ImportedEvent {
        title: raw_title.unwrap_or_else(|| "Untitled event".to_owned()),
        start,
        end,
        notes,
        location,
        uid,
    })
}

fn apply_duration(
    start: EventTime,
    start_tz: Option<&ResolvedTz>,
    dur: &ICalendarDuration,
) -> Result<Option<EventTime>, ()> {
    if dur.neg {
        return Err(());
    }
    let total_days = i64::from(dur.weeks)
        .checked_mul(7)
        .and_then(|d| d.checked_add(i64::from(dur.days)))
        .ok_or(())?;
    match start {
        EventTime::AllDay(date) => {
            if dur.hours != 0 || dur.minutes != 0 || dur.seconds != 0 {
                return Err(());
            }
            if total_days == 0 {
                return Ok(None);
            }
            let end_date = date
                .checked_add(Span::new().days(total_days))
                .map_err(|_| ())?;
            Ok(Some(EventTime::AllDay(end_date)))
        }
        EventTime::Timed { .. } => {
            let total_seconds = total_days
                .checked_mul(86_400)
                .and_then(|s| s.checked_add(i64::from(dur.hours).checked_mul(3600)?))
                .and_then(|s| s.checked_add(i64::from(dur.minutes).checked_mul(60)?))
                .and_then(|s| s.checked_add(i64::from(dur.seconds)))
                .ok_or(())?;
            let tz = start_tz.ok_or(())?;
            Ok(Some(tz.add_seconds(start, total_seconds)?))
        }
    }
}
