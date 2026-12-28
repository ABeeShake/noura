use std::collections::BTreeMap;

use ics_import::{
    EventTime, ImportError, ImportOptions, ImportedEvent, SkippedReason, import_ics,
    import_ics_bytes,
};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde_json::Value;
use workspace_format::{ObjectTypeRegistry, WorkspaceObject};

const EVENT_SCHEMA: &str = r#"{"properties":[
  {"name":"calendar","kind":{"id":"calendar"}},
  {"name":"start","kind":"date"},
  {"name":"end","kind":"date","nullable":true}
]}"#;

fn event_registry() -> ObjectTypeRegistry {
    let mut registry = ObjectTypeRegistry::new();
    registry
        .register("event", serde_json::from_str(EVENT_SCHEMA).unwrap())
        .unwrap();
    registry
}

fn assert_valid_noura_event(registry: &ObjectTypeRegistry, event: &ImportedEvent) {
    let mut properties = BTreeMap::new();
    properties.insert(
        "calendar".into(),
        Value::String("calendar_01j00000000000000000000001".into()),
    );
    properties.insert("start".into(), Value::String(event.start_string()));
    properties.insert(
        "end".into(),
        event.end_string().map_or(Value::Null, Value::String),
    );
    let mut object = WorkspaceObject {
        id: "event_01j00000000000000000000002".into(),
        object_type: "event".into(),
        title: event.title.clone(),
        body: event.notes.clone(),
        relative_path: "Events/Imported.md".into(),
        revision: String::new(),
        created: None,
        updated: None,
        properties,
    };
    registry
        .normalize(&mut object)
        .unwrap_or_else(|error| panic!("invalid event {:?}: {error:?}", event));
    let bytes = registry.serialize(&object).unwrap();
    assert!(!bytes.is_empty());
}

#[test]
fn google_calendar_export_handles_utc_dst_all_day_notes_and_recurrence() {
    let ics = "\
BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//Google Inc//Google Calendar 70.9054//EN\r\n\
X-WR-CALNAME:Work\r\n\
X-WR-TIMEZONE:America/New_York\r\n\
BEGIN:VEVENT\r\n\
UID:utc-1@google.com\r\n\
SUMMARY:Sync call\r\n\
DTSTART:20261121T150000Z\r\n\
DTEND:20261121T153000Z\r\n\
DESCRIPTION:Line one\\nLine two\\, with comma and a folded\r\n\
\x20 continuation.\r\n\
LOCATION:Meet\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:ny-winter@google.com\r\n\
SUMMARY:Winter review\r\n\
DTSTART;TZID=America/New_York:20260115T090000\r\n\
DTEND;TZID=America/New_York:20260115T100000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:ny-summer@google.com\r\n\
SUMMARY:Summer review\r\n\
DTSTART;TZID=America/New_York:20260715T090000\r\n\
DTEND;TZID=America/New_York:20260715T100000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:retreat@google.com\r\n\
SUMMARY:Team retreat\r\n\
DTSTART;VALUE=DATE:20261121\r\n\
DTEND;VALUE=DATE:20261123\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:weekly@google.com\r\n\
SUMMARY:Weekly standup\r\n\
DTSTART;TZID=America/New_York:20261123T100000\r\n\
DTEND;TZID=America/New_York:20261123T101500\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    let result = import_ics(ics, &ImportOptions::default()).unwrap();
    let registry = event_registry();

    assert_eq!(result.calendar_name.as_deref(), Some("Work"));
    assert_eq!(result.events.len(), 4);
    assert_eq!(result.skipped.len(), 1);
    assert_eq!(result.skipped[0].uid.as_deref(), Some("weekly@google.com"));
    assert_eq!(result.skipped[0].reason, SkippedReason::Recurring);

    for event in &result.events {
        assert_valid_noura_event(&registry, event);
    }

    assert_eq!(result.events[0].start_string(), "2026-11-21T15:00:00Z");
    assert_eq!(
        result.events[0].end_string().as_deref(),
        Some("2026-11-21T15:30:00Z")
    );
    assert_eq!(
        result.events[0].notes,
        "Line one\nLine two, with comma and a folded continuation."
    );
    assert_eq!(result.events[0].location.as_deref(), Some("Meet"));

    assert_eq!(result.events[1].start_string(), "2026-01-15T09:00:00-05:00");
    assert_eq!(result.events[2].start_string(), "2026-07-15T09:00:00-04:00");

    assert_eq!(
        result.events[3].start,
        EventTime::AllDay(Date::constant(2026, 11, 21))
    );
    assert_eq!(
        result.events[3].end,
        Some(EventTime::AllDay(Date::constant(2026, 11, 23)))
    );
    assert!(result.events[3].start.is_all_day());
}

#[test]
fn apple_calendar_export_handles_vtimezone_duration_and_valarm() {
    let ics = "\
BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//Apple Inc.//macOS 15.0//EN\r\n\
BEGIN:VTIMEZONE\r\n\
TZID:America/Los_Angeles\r\n\
X-LIC-LOCATION:America/Los_Angeles\r\n\
BEGIN:STANDARD\r\n\
TZOFFSETFROM:-0700\r\n\
TZOFFSETTO:-0800\r\n\
DTSTART:19701101T020000\r\n\
END:STANDARD\r\n\
END:VTIMEZONE\r\n\
BEGIN:VEVENT\r\n\
UID:apple-1\r\n\
SUMMARY:Dentist\r\n\
DTSTART;TZID=America/Los_Angeles:20261121T090000\r\n\
DURATION:PT45M\r\n\
LOCATION:Downtown Clinic\r\n\
BEGIN:VALARM\r\n\
ACTION:DISPLAY\r\n\
TRIGGER:-PT15M\r\n\
DESCRIPTION:Reminder\r\n\
END:VALARM\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    let result = import_ics(ics, &ImportOptions::default()).unwrap();
    let registry = event_registry();

    assert_eq!(result.events.len(), 1);
    assert!(result.skipped.is_empty());
    let event = &result.events[0];
    assert_valid_noura_event(&registry, event);
    assert_eq!(event.title, "Dentist");
    assert_eq!(event.start_string(), "2026-11-21T09:00:00-08:00");
    assert_eq!(
        event.end_string().as_deref(),
        Some("2026-11-21T09:45:00-08:00")
    );
    assert_eq!(event.location.as_deref(), Some("Downtown Clinic"));
    assert_eq!(event.notes, "");
}

#[test]
fn outlook_export_handles_bom_windows_time_zones_and_cancelled_events() {
    let ics = "\u{feff}\
BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:Microsoft Exchange Server 2010\r\n\
BEGIN:VEVENT\r\n\
UID:outlook-1\r\n\
SUMMARY:Planning\r\n\
DTSTART;TZID=Eastern Standard Time:20261121T100000\r\n\
DTEND;TZID=Pacific Standard Time:20261121T080000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:outlook-cancelled\r\n\
SUMMARY:Cancelled sync\r\n\
STATUS:CANCELLED\r\n\
DTSTART:20261122T100000Z\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    let result = import_ics_bytes(ics.as_bytes(), &ImportOptions::default()).unwrap();
    let registry = event_registry();

    assert_eq!(result.events.len(), 1);
    assert_valid_noura_event(&registry, &result.events[0]);
    assert_eq!(result.events[0].start_string(), "2026-11-21T10:00:00-05:00");
    assert_eq!(
        result.events[0].end_string().as_deref(),
        Some("2026-11-21T08:00:00-08:00")
    );
    assert_eq!(result.skipped.len(), 1);
    assert_eq!(result.skipped[0].reason, SkippedReason::Cancelled);
}

#[test]
fn handles_floating_custom_vtimezone_cross_zone_and_edge_cases() {
    let ics = "\
BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//Test//Test//EN\r\n\
BEGIN:VTIMEZONE\r\n\
TZID:Custom/India\r\n\
BEGIN:STANDARD\r\n\
TZOFFSETFROM:+0530\r\n\
TZOFFSETTO:+0530\r\n\
DTSTART:19700101T000000\r\n\
END:STANDARD\r\n\
END:VTIMEZONE\r\n\
BEGIN:VEVENT\r\n\
UID:floating\r\n\
DTSTART:20261121T090000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:custom-tz\r\n\
SUMMARY:Tea\r\n\
DTSTART;TZID=Custom/India:20261121T160000\r\n\
DTEND;TZID=Custom/India:20261121T163000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:flight\r\n\
SUMMARY:NYC to London\r\n\
DTSTART;TZID=America/New_York:20261121T190000\r\n\
DTEND;TZID=Europe/London:20261122T070000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:one-day\r\n\
SUMMARY:Holiday\r\n\
DTSTART;VALUE=DATE:20261125\r\n\
DTEND;VALUE=DATE:20261125\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:unknown-tz\r\n\
SUMMARY:Bad zone\r\n\
DTSTART;TZID=Mars/Olympus_Mons:20261121T090000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:backwards\r\n\
SUMMARY:Backwards\r\n\
DTSTART;VALUE=DATE:20261125\r\n\
DTEND;VALUE=DATE:20261124\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:no-start\r\n\
SUMMARY:No start\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    let options = ImportOptions::with_time_zone(TimeZone::get("America/Chicago").unwrap());
    let result = import_ics(ics, &options).unwrap();
    let registry = event_registry();

    assert_eq!(result.events.len(), 4);
    for event in &result.events {
        assert_valid_noura_event(&registry, event);
    }

    assert_eq!(result.events[0].title, "Untitled event");
    assert_eq!(result.events[0].start_string(), "2026-11-21T09:00:00-06:00");
    assert_eq!(result.events[0].end, None);

    assert_eq!(result.events[1].start_string(), "2026-11-21T16:00:00+05:30");
    assert_eq!(
        result.events[1].end_string().as_deref(),
        Some("2026-11-21T16:30:00+05:30")
    );

    assert_eq!(result.events[2].start_string(), "2026-11-21T19:00:00-05:00");
    assert_eq!(
        result.events[2].end_string().as_deref(),
        Some("2026-11-22T07:00:00Z")
    );

    assert_eq!(result.events[3].start_string(), "2026-11-25");
    assert_eq!(result.events[3].end, None);

    assert_eq!(result.skipped.len(), 3);
    assert_eq!(
        result.skipped[0].reason,
        SkippedReason::UnknownTimeZone("Mars/Olympus_Mons".into())
    );
    assert_eq!(result.skipped[1].reason, SkippedReason::InvalidEnd);
    assert_eq!(result.skipped[2].reason, SkippedReason::MissingStart);
}

#[test]
fn rejects_invalid_utf8_and_non_calendar_input() {
    assert_eq!(
        import_ics_bytes(&[0xff, 0xfe], &ImportOptions::default()),
        Err(ImportError::InvalidUtf8)
    );
    assert_eq!(
        import_ics("not an ics file", &ImportOptions::default()),
        Err(ImportError::InvalidCalendar)
    );
}
