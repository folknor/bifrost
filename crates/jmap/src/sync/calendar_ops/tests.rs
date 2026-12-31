use super::*;
use crate::account::Account as JmapProtoAccount;
use crate::calendar::CalendarRights;
use crate::calendar_event::{
    CalendarEvent as JmapCalendarEvent, CalendarEventCreate, CalendarEventId, CalendarEventPatch,
};
use crate::sync::page_cursor::PageKind;
use bifrost_types::calendar::{AttendeeKind, EventDuration, OccurrenceKey, ViewerZone};
use bifrost_types::{
    AccountError, AccountErrorKind, AccountOperation, AttendeeRole, CalendarAddress, CalendarEvent,
    CalendarId, CalendarProvenance, EventAttendee, EventAvailability, EventCreate, EventId,
    EventOrganizer, EventPatch, EventRange, EventRecurrence, EventSearchRequest, EventStatus,
    EventTime, EventVisibility, Page, ProtocolKind, RecurrenceEdit, ReminderRelativeTo,
    ReminderTrigger, RsvpStatus,
};
use serde_json::{Map, Value, json};

fn time(value: &str) -> EventTime {
    EventTime::from_observed(value.to_string(), None)
}

/// An id of the `primary` test account as every door mints it.
fn pq(native: &str) -> String {
    crate::sync::foreign::encode_object("primary", native)
}

/// The native id the account door strips a read's qualified id to.
fn native(id: &EventId) -> EventId {
    EventId(crate::sync::foreign::native_object(&id.0).to_owned())
}

/// Answers `CalendarEvent/query` with a fixed id list and total, and
/// `CalendarEvent/get` with events in calendar `other`. A query carrying an
/// `inCalendar` condition for any other calendar matches nothing, as a
/// server applying the condition would answer.
struct SearchTransport;

fn in_calendar_condition(filter: &Value) -> Option<&str> {
    filter
        .get("inCalendar")
        .and_then(Value::as_str)
        .or_else(|| {
            filter
                .get("conditions")?
                .as_array()?
                .iter()
                .find_map(in_calendar_condition)
        })
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for SearchTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: Value = serde_json::from_slice(&body).expect("request json");
        let call = request["methodCalls"][0].clone();
        let name = call[0].as_str().expect("method name").to_string();
        let call_id = call[2].as_str().expect("call id").to_string();
        let arguments = match name.as_str() {
            "CalendarEvent/query"
                if in_calendar_condition(&call[1]["filter"]).is_some_and(|c| c != "other") =>
            {
                json!({
                    "accountId": "primary",
                    "queryState": "q1",
                    "canCalculateChanges": false,
                    "position": 0,
                    "total": 0,
                    "ids": []
                })
            }
            "CalendarEvent/query" => json!({
                "accountId": "primary",
                "queryState": "q1",
                "canCalculateChanges": false,
                "position": 0,
                "total": 9,
                "ids": ["e1", "e2"]
            }),
            "CalendarEvent/get" => json!({
                "accountId": "primary",
                "state": "s1",
                "list": [{
                    "id": "e1",
                    "calendarIds": {"other": true},
                    "start": "2026-06-01T09:00:00",
                    "duration": "PT1H"
                }, {
                    "id": "e2",
                    "calendarIds": {"other": true},
                    "status": "cancelled",
                    "start": "2026-06-02T09:00:00",
                    "duration": "PT1H"
                }],
                "notFound": []
            }),
            other => panic!("unexpected method {other}"),
        };
        let response = json!({
            "sessionState": "session-1",
            "methodResponses": [[name, arguments, call_id]]
        });
        Ok(bytes::Bytes::from(response.to_string()))
    }
}

fn search_account() -> CalendarRoute {
    let session: crate::core::session::Session = serde_json::from_value(json!({
        "capabilities": {
            "urn:ietf:params:jmap:core": {
                "maxSizeUpload": 1000,
                "maxConcurrentUpload": 2,
                "maxSizeRequest": 100_000,
                "maxConcurrentRequests": 4,
                "maxCallsInRequest": 8,
                "maxObjectsInGet": 256,
                "maxObjectsInSet": 256,
                "collationAlgorithms": []
            },
            "urn:ietf:params:jmap:calendars": {}
        },
        "accounts": {
            "primary": {"name": "Primary", "isPersonal": true, "isReadOnly": false,
                "accountCapabilities": {"urn:ietf:params:jmap:calendars": {}}}
        },
        "primaryAccounts": {"urn:ietf:params:jmap:calendars": "primary"},
        "username": "user@example.test",
        "apiUrl": "https://example.test/jmap/api",
        "downloadUrl": "https://example.test/download/{accountId}/{blobId}/{name}/{type}",
        "uploadUrl": "https://example.test/upload/{accountId}",
        "eventSourceUrl": "https://example.test/eventsource",
        "state": "session-1"
    }))
    .expect("session parses");
    let client = crate::client::Client::with_transport(
        SearchTransport,
        session,
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    CalendarRoute::primary(JmapProtoAccount::new(client, "primary"))
}

#[tokio::test]
async fn single_event_reads_correlate_identity_and_reject_unanswered_ids() {
    let account = search_account();
    let event = get_raw_event(
        &account,
        CalendarEventId::new("e2"),
        "e2",
        AccountOperation::EventGet,
    )
    .await
    .expect("second returned event");
    assert_eq!(event.0.id(), Some(CalendarEventId::new("e2")));
    for operation in [
        AccountOperation::EventGet,
        AccountOperation::EventUpdate,
        AccountOperation::EventRsvp,
    ] {
        let error = get_raw_event(
            &account,
            CalendarEventId::new("absent"),
            "absent",
            operation,
        )
        .await
        .expect_err("unrelated events do not answer this id");
        assert_eq!(
            error.kind(),
            &AccountErrorKind::Protocol(bifrost_types::ProtocolErrorKind::PartialResponse,)
        );
        assert_eq!(
            error.scope(),
            Some(&bifrost_types::ErrorScope::Event {
                id: EventId(pq("absent")),
            })
        );
        assert_eq!(error.operation(), Some(operation));
    }
}

#[tokio::test]
async fn read_minted_event_versions_round_trip_through_writes() {
    let transport = ScriptedQueryTransport::new(vec![
        ScriptedPage {
            ids: vec!["one"],
            position: 0,
            total: 1,
            query_state: "query-only",
        };
        2
    ]);
    let range = EventRange::new(
        CalendarId("cal".into()),
        EventTime::from_observed("2026-06-01T00:00:00Z", None),
        EventTime::from_observed("2026-06-02T00:00:00Z", None),
        ViewerZone::utc(),
    );
    let events = [
        get(transport.account(), EventId("one".into()))
            .await
            .unwrap(),
        events_in_range(transport.account(), range)
            .await
            .unwrap()
            .items
            .remove(0),
        search(transport.account(), EventSearchRequest::new("one"))
            .await
            .unwrap()
            .items
            .remove(0),
    ];
    for event in events {
        let version = event
            .version
            .expect("CalendarEvent/get exposes its type state");
        assert_eq!(
            version
                .expected_jmap_state("primary", AccountOperation::EventUpdate)
                .unwrap(),
            "s1"
        );
        assert!(
            version
                .expected_jmap_state("primary", AccountOperation::ContactUpdate)
                .is_err()
        );
        update(
            transport.account(),
            native(&event.id),
            EventPatch {
                expected_version: Some(version.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        delete_if_version(
            transport.account(),
            native(&event.id),
            Some(version.clone()),
        )
        .await
        .unwrap();
        rsvp_if_version(
            transport.account(),
            native(&event.id),
            RsvpStatus::Accepted,
            Some(version),
        )
        .await
        .unwrap();
    }
    for (_, args) in transport
        .calls()
        .iter()
        .filter(|(method, _)| method == "CalendarEvent/set")
    {
        assert_eq!(args["ifInState"], "s1", "use /get state, never queryState");
    }
}

/// BITES the unusable-id refusal for calendars, as for address books.
#[test]
fn a_calendar_without_a_usable_id_fails_the_listing() {
    for calendar in [
        json!({"name": "Payroll"}),
        json!({"id": "", "name": "Payroll"}),
    ] {
        let calendar: crate::calendar::Calendar =
            serde_json::from_value(calendar).expect("calendar");
        assert!(matches!(
            calendar_from_jmap(calendar),
            Err(crate::Error::MissingResponseField(_))
        ));
    }
}

/// BITES reply delivery. An answer to an invitation is sent to the organizer
/// (`sendSchedulingMessages: true`); a change back to `needs-action` sends
/// nothing, as draft-26 s5.9.2 defines no REPLY for it. Every RSVP write is
/// guarded by the state its participant was chosen from.
#[tokio::test]
async fn an_rsvp_is_sent_as_a_reply_unless_it_resets_to_needs_action() {
    // A status change on the organizer's copy would send a meeting update.
    for (status, origin, send) in [
        (RsvpStatus::Accepted, false, true),
        (RsvpStatus::NeedsAction, false, false),
        (RsvpStatus::Accepted, true, false),
    ] {
        let transport = ScriptedQueryTransport::new(Vec::new());
        let transport = if origin {
            transport.with_origin()
        } else {
            transport
        };
        rsvp(transport.account(), EventId("one".into()), status)
            .await
            .expect("rsvp");
        let sets: Vec<Value> = transport
            .calls()
            .into_iter()
            .filter(|(method, _)| method == "CalendarEvent/set")
            .map(|(_, args)| args)
            .collect();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0]["sendSchedulingMessages"], json!(send), "{status:?}");
        assert_eq!(sets[0]["ifInState"], json!("s1"), "{status:?}");
    }
}

/// A session of the user's own calendar account and a colleague's, whose
/// principals capability nests `block` as its calendars object.
fn delegate_session(block: Option<Value>) -> Value {
    let mut session = serde_json::to_value(calendar_session()).expect("session");
    session["accounts"]["colleague"] = json!({
        "name": "Boss", "isPersonal": false, "isReadOnly": false,
        "accountCapabilities": {
            "urn:ietf:params:jmap:calendars": {},
            "urn:ietf:params:jmap:principals": {"currentUserPrincipalId": null}
        }
    });
    if let Some(block) = block {
        session["accounts"]["colleague"]["accountCapabilities"]["urn:ietf:params:jmap:principals"]
            ["urn:ietf:params:jmap:calendars"] = block;
    }
    session
}

/// A server where the user (`me@`) and the colleague (`boss@`) are both
/// invited, listing `own` as the identities of the user's account and `theirs`
/// for the colleague's. `None` drops the connection.
fn delegate_server(
    own: Option<Value>,
    theirs: Value,
    legacy: bool,
) -> std::sync::Arc<bifrost_net::test_support::ScriptedDispatch> {
    crate::test_wire::api_server(move |request| {
        let call = &request["methodCalls"][0];
        let account = &call[1]["accountId"];
        let answer = match call[0].as_str().expect("method name") {
            "CalendarEvent/get" if call[1]["properties"].is_array() => {
                json!({"accountId": account, "state": "later", "list": [], "notFound": []})
            }
            "CalendarEvent/get" => {
                let row = |address: &str| {
                    let mut row = json!({"roles": {"attendee": true}});
                    if legacy {
                        row["sendTo"] = json!({"imip": address});
                    } else {
                        row["calendarAddress"] = json!(address);
                    }
                    row
                };
                json!({"accountId": account, "state": "s1", "notFound": [], "list": [{
                    "id": "e1", "calendarIds": {"cal": true}, "isOrigin": false,
                    "start": "2026-06-02T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
                    "participants": {
                        "me": row("mailto:me@example.test"),
                        "boss": row("mailto:boss@example.test")
                    },
                    "recurrenceOverrides": {"2026-06-08T09:00:00": {"title": "Moved"}}
                }]})
            }
            "CalendarEvent/set" => json!({
                "accountId": account, "oldState": "s1", "newState": "s2",
                "created": {"c0": {"id": "n1"}}, "updated": {"e1": null}
            }),
            "ParticipantIdentity/get" => {
                let list = if account == "primary" {
                    let Some(own) = own.clone() else {
                        return crate::test_wire::lost("dropped");
                    };
                    own
                } else {
                    theirs.clone()
                };
                json!({"accountId": account, "state": "i1", "list": list, "notFound": []})
            }
            other => panic!("unexpected method {other}"),
        };
        crate::test_wire::ok_json(&json!({
            "sessionState": "session-1", "methodResponses": [[call[0], answer, call[2]]]
        }))
    })
}

fn colleague_route(
    script: &std::sync::Arc<bifrost_net::test_support::ScriptedDispatch>,
    session: Value,
) -> CalendarRoute {
    let client = crate::test_wire::client_json(script, session);
    CalendarRoute::shared(JmapProtoAccount::new(client, "colleague"))
}

/// BITES whose identity a delegate acts under. On a colleague's calendar an
/// RSVP answers for the colleague and a create in the colleague's name invites,
/// or neither happens; the delegate's own row beside it is never answered.
#[tokio::test]
async fn a_delegate_acts_for_the_owner_or_not_at_all() {
    let identity = |address: &str| json!({"id": address, "calendarAddress": address});
    let older = |address: &str| json!({"id": address, "sendTo": {"imip": address}});
    let me = identity("mailto:me@example.test");
    let boss = identity("mailto:boss@example.test");
    let alias = identity("mailto:chief@example.test");
    let methods = json!({"imip": "mailto:boss@example.test"});
    let block = |stated: Value| {
        let mut block = json!({"accountId": "colleague", "mayGetAvailability": true});
        block
            .as_object_mut()
            .expect("block")
            .extend(stated.as_object().expect("stated").clone());
        Some(block)
    };
    // The block, the user's identities, the colleague account's, the rows'
    // spelling, whether the owner is found, and the identity reads made.
    let cases = [
        // Cyrus: the identities are the delegate's, the block the owner's.
        (
            block(json!({"sendTo": methods})),
            json!([me]),
            json!([me]),
            true,
            true,
            vec![],
        ),
        (
            block(json!({"sendTo": methods, "calendarAddress": "mailto:boss@example.test"})),
            json!([me]),
            json!([me]),
            false,
            true,
            vec![],
        ),
        // An owner it states no usable address for is not looked up elsewhere.
        (
            block(json!({"sendTo": null})),
            json!([me]),
            json!([boss]),
            false,
            false,
            vec![],
        ),
        (
            block(json!({"calendarAddress": "boss"})),
            json!([me]),
            json!([boss]),
            false,
            false,
            vec![],
        ),
        (
            Some(json!({"accountId": "primary", "calendarAddress": "mailto:boss@example.test"})),
            json!([me]),
            json!([boss]),
            false,
            false,
            vec![],
        ),
        // No statement: what is not the user's own is the owner's.
        (
            block(json!({})),
            json!([me]),
            json!([alias, boss]),
            false,
            true,
            vec!["colleague", "primary"],
        ),
        (
            None,
            json!([me]),
            json!([me, boss]),
            true,
            true,
            vec!["colleague", "primary"],
        ),
        (
            None,
            json!([me]),
            json!([me]),
            false,
            false,
            vec!["colleague", "primary"],
        ),
        (
            None,
            json!([older("mailto:me@EXAMPLE.test")]),
            json!([older("mailto:me@example.test")]),
            true,
            false,
            vec!["colleague", "primary"],
        ),
        // Nothing usable to compare with proves nothing.
        (
            None,
            json!([identity("boss")]),
            json!([me]),
            false,
            false,
            vec!["colleague", "primary"],
        ),
        (
            None,
            json!([]),
            json!([me]),
            false,
            false,
            vec!["colleague", "primary"],
        ),
        (
            None,
            json!([me]),
            json!([]),
            false,
            false,
            vec!["colleague"],
        ),
    ];
    for (index, (block, own, theirs, legacy, found, reads)) in cases.into_iter().enumerate() {
        let identity_reads = |script: &bifrost_net::test_support::ScriptedDispatch| {
            crate::test_wire::api_bodies(script)
                .iter()
                .map(|body| body["methodCalls"][0].clone())
                .filter(|call| call[0] == "ParticipantIdentity/get")
                .map(|call| call[1]["accountId"].as_str().expect("account").to_owned())
                .collect::<Vec<_>>()
        };
        let answer = "participants/boss/participationStatus";
        for (id, update) in [
            ("e1", json!({answer: "accepted"})),
            (
                "e1#2026-06-08T09:00:00",
                json!({"recurrenceOverrides/2026-06-08T09:00:00":
                    {"title": "Moved", answer: "accepted"}}),
            ),
        ] {
            let script = delegate_server(Some(own.clone()), theirs.clone(), legacy);
            let route = colleague_route(&script, delegate_session(block.clone()));
            let answered = rsvp(route, EventId(id.into()), RsvpStatus::Accepted).await;
            let sets = dialect_calls(&script).1;
            assert_eq!(identity_reads(&script), reads, "case {index}");
            if found {
                answered.expect("answered for the owner");
                assert_eq!(sets[0]["accountId"], "colleague");
                assert_eq!(sets[0]["sendSchedulingMessages"], true);
                assert_eq!(sets[0]["update"]["e1"], update, "case {index}");
            } else {
                assert_eq!(
                    answered.expect_err("no owner to answer for").kind(),
                    &AccountErrorKind::Unsupported(AccountOperation::EventRsvp),
                    "case {index}"
                );
                assert_eq!(sets, Vec::<Value>::new());
            }
        }

        for (organizer, invites) in [("boss@example.test", found), ("me@example.test", false)] {
            let script = delegate_server(Some(own.clone()), theirs.clone(), legacy);
            let route = colleague_route(&script, delegate_session(block.clone()));
            let mut event = create_with("2026-06-02T09:00:00Z", "2026-06-02T10:00:00Z");
            event.organizer = Some(EventOrganizer {
                address: CalendarAddress::Email(organizer.into()),
                name: None,
            });
            event.attendees = vec![meeting_guest()];
            assert!(create(route, event).await.expect("created").id().is_some());
            assert_eq!(
                dialect_calls(&script).1[0]["sendSchedulingMessages"],
                invites,
                "case {index}, {organizer}"
            );
        }
    }
}

/// A comparison that was not answered is a retry, never an empty list the
/// delegate's own identity survives.
#[tokio::test]
async fn an_unanswered_identity_comparison_answers_for_nobody() {
    let script = delegate_server(
        None,
        json!([{"id": "i", "calendarAddress": "mailto:me@example.test"}]),
        false,
    );
    let route = colleague_route(&script, delegate_session(None));
    let error = rsvp(route, EventId("e1".into()), RsvpStatus::Accepted)
        .await
        .expect_err("the comparison was dropped");
    let bifrost_types::RecoveryClass::Retry(advice) = error.recovery() else {
        panic!("nothing was written: {error:?}");
    };
    assert_eq!(
        advice.disposition,
        bifrost_types::RetryDisposition::SameRequest
    );
    assert_eq!(dialect_calls(&script).1, Vec::<Value>::new());

    // The user's calendar primary is compared with even where the session
    // omits its account block, as the client serves it all the same.
    let identity =
        |name: &str| json!({"id": name, "calendarAddress": format!("mailto:{name}@example.test")});
    let mut session = delegate_session(None);
    session["accounts"]["primary"]["accountCapabilities"] = json!({});
    let script = delegate_server(
        Some(json!([identity("me")])),
        json!([identity("me"), identity("boss")]),
        false,
    );
    rsvp(
        colleague_route(&script, session),
        EventId("e1".into()),
        RsvpStatus::Accepted,
    )
    .await
    .expect("answered for the owner");
    assert_eq!(
        dialect_calls(&script).1[0]["update"]["e1"],
        json!({"participants/boss/participationStatus": "accepted"})
    );

    // With no own calendar account there is nothing to ask.
    let mut session = delegate_session(None);
    session["accounts"]["primary"]["isPersonal"] = json!(false);
    let script = delegate_server(None, json!([]), false);
    rsvp(
        colleague_route(&script, session),
        EventId("e1".into()),
        RsvpStatus::Accepted,
    )
    .await
    .expect_err("nothing proves whose the identities are");
    assert_eq!(crate::test_wire::api_bodies(&script).len(), 1);
}

#[tokio::test]
async fn caller_event_state_is_enforced_without_replacing_it() {
    for state in [Some("old"), Some("s1"), None] {
        let transport = ScriptedQueryTransport::new(Vec::new());
        let expected = state.map(|state| {
            bifrost_types::ServerVersion::jmap_state(
                "primary",
                bifrost_types::ObjectType::CalendarEvent,
                state,
            )
        });
        let stale = state == Some("old");
        let result = update(
            transport.account(),
            EventId("one".into()),
            EventPatch {
                expected_version: expected.clone(),
                availability: Some(bifrost_types::EventAvailability::Free),
                ..Default::default()
            },
        )
        .await;
        if stale {
            assert_eq!(
                *result.unwrap_err().kind(),
                bifrost_types::AccountErrorKind::ConcurrencyConflict
            );
        } else {
            result.unwrap();
        }
        let result =
            delete_if_version(transport.account(), EventId("one".into()), expected.clone()).await;
        if stale {
            assert_eq!(
                *result.unwrap_err().kind(),
                bifrost_types::AccountErrorKind::ConcurrencyConflict
            );
        } else {
            result.unwrap();
        }

        let result = rsvp_if_version(
            transport.account(),
            EventId("one".into()),
            RsvpStatus::Accepted,
            expected.clone(),
        )
        .await;
        if stale {
            assert_eq!(
                *result.unwrap_err().kind(),
                bifrost_types::AccountErrorKind::ConcurrencyConflict
            );
        } else {
            result.unwrap();
        }

        let guards: Vec<Option<String>> = transport
            .calls()
            .iter()
            .filter(|(method, _)| method == "CalendarEvent/set")
            .map(|(_, args)| {
                args.get("ifInState")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        // All three decisions depend on the event we read.
        let expected_guards = if stale {
            vec![]
        } else {
            vec![Some("s1".to_owned()); 3]
        };
        assert_eq!(guards, expected_guards, "caller state {state:?}");
    }
}

/// The scripted server omits "two" from every answer map. The omission does
/// not prove the write failed: update, RSVP and delete must report the
/// partial response (which reconciles or retries), never the terminal
/// `MissingField` a bare `IdNotFound` classified as.
#[tokio::test]
async fn an_omitted_event_set_answer_is_a_partial_response() {
    let partial = bifrost_types::AccountErrorKind::Protocol(
        bifrost_types::ProtocolErrorKind::PartialResponse,
    );
    for expected in [
        None,
        Some(bifrost_types::ServerVersion::jmap_state(
            "primary",
            bifrost_types::ObjectType::CalendarEvent,
            "s1",
        )),
    ] {
        let transport = ScriptedQueryTransport::new(Vec::new());
        let update = update(
            transport.account(),
            EventId("two".into()),
            EventPatch {
                expected_version: expected.clone(),
                availability: Some(bifrost_types::EventAvailability::Free),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(update.kind(), &partial, "{update:?}");
        let rsvp = rsvp_if_version(
            transport.account(),
            EventId("two".into()),
            RsvpStatus::Accepted,
            expected.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(rsvp.kind(), &partial, "{rsvp:?}");
        let delete =
            delete_if_version(transport.account(), EventId("two".into()), expected.clone())
                .await
                .unwrap_err();
        assert_eq!(delete.kind(), &partial, "{delete:?}");
    }
    // The scripted set answers no create either: an omitted create may
    // have landed, so it reconciles rather than terminating.
    let transport = ScriptedQueryTransport::new(Vec::new());
    let create = create(
        transport.account(),
        create_with("2026-06-02T12:00:00Z", "2026-06-02T13:00:00Z"),
    )
    .await
    .unwrap_err();
    assert_eq!(create.kind(), &partial, "{create:?}");
    assert!(create.recovery().requires_reconciliation(), "{create:?}");
}

/// A create answered in the success map without a usable id is refused,
/// never handed back as `EventId("")`.
#[tokio::test]
async fn a_created_event_without_a_usable_id_is_an_unidentified_success() {
    let call = |created: Value| async move {
        let transport = ScriptedQueryTransport::new(Vec::new()).with_created(created);
        create(
            transport.account(),
            create_with("2026-06-02T12:00:00Z", "2026-06-02T13:00:00Z"),
        )
        .await
    };
    for entry in [json!({}), json!({"id": ""})] {
        let created = call(json!({"c0": entry}))
            .await
            .expect("an acknowledged create is a success");
        crate::sync::error::assert_unidentified_create(&created);
    }
    let created = call(json!({"c0": {"id": "event-1"}}))
        .await
        .expect("a usable created id");
    assert_eq!(created.id(), Some(&EventId(pq("event-1"))));
}

#[tokio::test]
async fn wrong_event_version_kind_is_refused_before_io() {
    let transport = ScriptedQueryTransport::new(Vec::new());
    for expected_version in [
        bifrost_types::ServerVersion::etag(
            bifrost_types::Protocol::Jmap,
            bifrost_types::ObjectType::CalendarEvent,
            "s1",
        ),
        bifrost_types::ServerVersion::jmap_state(
            "primary",
            bifrost_types::ObjectType::CalendarEvent,
            String::new(),
        ),
        bifrost_types::ServerVersion::jmap_state(
            "shared",
            bifrost_types::ObjectType::CalendarEvent,
            "s1",
        ),
        bifrost_types::ServerVersion::jmap_state(
            "primary",
            bifrost_types::ObjectType::Contact,
            "s1",
        ),
    ] {
        let error = update(
            transport.account(),
            EventId("one".into()),
            EventPatch {
                expected_version: Some(expected_version),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            *error.kind(),
            bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
        );
    }
    assert!(transport.calls().is_empty());
}

/// BITES the server-side calendar condition. A requested calendar is an
/// `inCalendar` condition on the query, so the filtered walk matches nothing
/// here while the unfiltered one matches two. Dropping the condition from the
/// wire returns the account-wide hits. No total is reported either way: the
/// server counts series, and a series can project to several items.
#[tokio::test]
async fn a_calendar_filtered_search_sends_the_condition_and_reports_no_total() {
    let unfiltered = search(
        search_account(),
        EventSearchRequest {
            include_cancelled: true,
            ..EventSearchRequest::new("standup")
        },
    )
    .await
    .expect("search");
    assert_eq!(unfiltered.items.len(), 2);
    assert_eq!(unfiltered.estimated_total, None);

    let filtered = search(
        search_account(),
        EventSearchRequest {
            calendar_id: Some(CalendarId("wanted".to_string())),
            include_cancelled: true,
            ..EventSearchRequest::new("standup")
        },
    )
    .await
    .expect("search");
    assert!(filtered.items.is_empty());
    assert_eq!(filtered.estimated_total, None);
}

/// On a colleague's calendar the requested calendar arrives native and the
/// membership recheck compares native memberships; only the events handed
/// back carry the owner. Qualifying before the recheck would drop every hit.
#[tokio::test]
async fn a_shared_calendar_search_filters_natively_and_qualifies_its_results() {
    let shared = CalendarRoute::shared((*search_account()).clone());
    let page = search(
        shared,
        EventSearchRequest {
            calendar_id: Some(CalendarId("other".to_string())),
            include_cancelled: true,
            ..EventSearchRequest::new("standup")
        },
    )
    .await
    .expect("search");
    let qualified = |native: &str| format!("primary\u{1f}{native}");
    assert_eq!(
        page.items
            .iter()
            .map(|event| (event.id.0.clone(), event.calendar_id.0.clone()))
            .collect::<Vec<_>>(),
        [
            (qualified("e1"), qualified("other")),
            (qualified("e2"), qualified("other"))
        ]
    );
    assert_eq!(page.items[0].native_id, "e1");
}

/// The default search drops cancelled events client-side, and the
/// server total (which counts them) is suppressed: the consumer could not
/// reconcile it against the pages it receives.
#[tokio::test]
async fn a_default_search_drops_cancelled_events_and_reports_no_total() {
    let page = search(search_account(), EventSearchRequest::new("standup"))
        .await
        .expect("search");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].native_id, "e1");
    assert_eq!(page.items[0].status, EventStatus::Confirmed);
    assert_eq!(page.estimated_total, None);
}

#[tokio::test]
async fn an_include_cancelled_search_keeps_cancelled_events() {
    let page = search(
        search_account(),
        EventSearchRequest {
            include_cancelled: true,
            ..EventSearchRequest::new("standup")
        },
    )
    .await
    .expect("search");
    assert_eq!(
        page.items
            .iter()
            .map(|event| event.native_id.as_str())
            .collect::<Vec<_>>(),
        ["e1", "e2"]
    );
    assert_eq!(page.items[1].status, EventStatus::Cancelled);
}

#[test]
fn jmap_event_status_absent_is_confirmed_and_unrecognized_is_unknown() {
    assert_eq!(event_status(None), EventStatus::Confirmed);
    assert_eq!(event_status(Some("tentative")), EventStatus::Tentative);
    assert_eq!(event_status(Some("x-weird")), EventStatus::Unknown);
}

fn create_payload(event: &EventCreate) -> CalendarEventCreate {
    jmap_create_from_event(event, AccountOperation::EventCreate).expect("create payload")
}

/// Builds the JMAP patch using only the context the `EventPatch` itself
/// carries, which is what `update` does when it does not need to read the
/// current event.
fn patch_with_patch_context(
    patch: &EventPatch,
    operation: AccountOperation,
) -> Result<CalendarEventPatch, AccountError> {
    jmap_patch_from_event_patch(patch, &event_context_from_patch(patch, None), operation)
}

fn event(start: &str, end: &str, expected_all_day: bool) -> CalendarEvent {
    assert_eq!(time(start).is_all_day(), expected_all_day);
    CalendarEvent {
        id: EventId("e1".to_string()),
        calendar_id: CalendarId("c1".to_string()),
        native_id: "e1".to_string(),
        uid: None,
        version: None,
        provenance: CalendarProvenance {
            provider: ProtocolKind::Jmap,
            native: "e1".to_string(),
            calendar_native: Some("c1".to_string()),
        },
        title: None,
        description: None,
        location: None,
        start: time(start),
        end: Some(time(end)).filter(|end| !end.value().is_empty()),
        duration: None,
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        self_response: RsvpStatus::Unknown,
        organizer: None,
        attendees: Vec::new(),
        reminders: Vec::new(),
        recurrence: EventRecurrence::default(),
        html_link: None,
        raw_ical: None,
    }
}

#[test]
fn duration_handles_all_day_dates() {
    // All-day ends are exclusive: a single all-day event is start D /
    // end D+1 (P1D); a three-day event is start D / end D+3 (P3D).
    let op = AccountOperation::EventCreate;
    let dur = |start: &str, end: &str, all_day: bool| {
        event_duration(&time(start), &time(end), all_day, op).expect("valid times")
    };
    assert_eq!(dur("2026-06-02", "2026-06-03", true), "P1D");
    assert_eq!(dur("2026-06-02", "2026-06-05", true), "P3D");
    assert_eq!(dur("2026-06-02", "2026-06-05", false), "P3D");
}

fn assert_malformed_field(error: &AccountError, expected: &str) {
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
    let text = format!("{error:?}");
    assert!(
        text.contains(&format!("field: Some(\"{expected}\")")),
        "expected field {expected}: {text}"
    );
}

/// Fails if `event_duration` falls back to a zero-length duration for a
/// time it cannot parse.
#[test]
fn unparseable_bounds_are_malformed_naming_the_field() {
    let op = AccountOperation::EventCreate;
    let bad_end = event_duration(&time("2026-06-02T12:00:00Z"), &time("tomorrow"), false, op)
        .expect_err("garbage end");
    assert_malformed_field(&bad_end, "end");
    let bad_start = event_duration(
        &time("not-a-time"),
        &time("2026-06-02T12:00:00Z"),
        false,
        op,
    )
    .expect_err("garbage start");
    assert_malformed_field(&bad_start, "start");
    let bad_date = validate_start(Some(&time("2026-13-45")), true, op).expect_err("bad date");
    assert_malformed_field(&bad_date, "start");
}

/// Fails if an end before its start is clamped instead of refused.
#[test]
fn end_before_start_is_malformed() {
    let op = AccountOperation::EventCreate;
    for (start, end, all_day) in [
        ("2026-06-02T13:00:00Z", "2026-06-02T12:00:00Z", false),
        ("2026-06-02T13:00:00", "2026-06-02T12:00:00", false),
        ("2026-06-05", "2026-06-02", true),
    ] {
        let error =
            event_duration(&time(start), &time(end), all_day, op).expect_err("end before start");
        assert_malformed_field(&error, "end");
    }
}

/// Fails if a local date-time pair still collapses to `PT0S` (it did not
/// parse as an instant) or if mixed shapes are silently compared.
#[test]
fn local_and_offset_times_have_real_durations() {
    let op = AccountOperation::EventCreate;
    assert_eq!(
        event_duration(
            &time("2026-06-02T12:00:00"),
            &time("2026-06-02T13:30:00"),
            false,
            op
        )
        .expect("local"),
        "PT5400S"
    );
    assert_eq!(
        event_duration(
            &time("2026-06-02T12:00:00+02:00"),
            &time("2026-06-02T12:00:00Z"),
            false,
            op
        )
        .expect("offset"),
        "PT7200S"
    );
    let mixed = event_duration(
        &time("2026-06-02T12:00:00"),
        &time("2026-06-02T13:00:00Z"),
        false,
        op,
    )
    .expect_err("mixed shapes");
    assert_malformed_field(&mixed, "end");
}

/// Fails if create or patch send a request-bound value for an
/// unparseable time.
#[test]
fn create_and_patch_refuse_unparseable_times() {
    let error = jmap_create_from_event(
        &create_with("2026-06-02T12:00:00Z", "later"),
        AccountOperation::EventCreate,
    )
    .expect_err("bad end");
    assert_malformed_field(&error, "end");
    let error = jmap_create_from_event(
        &create_with("garbage", "2026-06-02T12:00:00Z"),
        AccountOperation::EventCreate,
    )
    .expect_err("bad start");
    assert_malformed_field(&error, "start");
    let error = patch_with_patch_context(
        &EventPatch {
            start: Some(time("2026-06-02T12:00:00Z")),
            end: Some(time("garbage").into()),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect_err("bad patch end");
    assert_malformed_field(&error, "end");
    let error = patch_with_patch_context(
        &EventPatch {
            start: Some(time("garbage")),
            end: Some(time("").into()),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect_err("bad patch start with blank end");
    assert_malformed_field(&error, "start");
}

#[test]
fn week_durations_preserve_timed_and_all_day_event_ends() {
    for (start, duration, all_day, expected) in [
        ("2026-06-02T12:00:00", "P1W", false, "2026-06-09T12:00:00"),
        ("2026-06-02T00:00:00", "P1W1D", true, "2026-06-10"),
        (
            "2026-06-02T12:00:00",
            "P1WT1H",
            false,
            "2026-06-09T13:00:00",
        ),
        (
            "2026-03-01T12:00:00",
            "P1W1DT1H",
            false,
            "2026-03-09T13:00:00",
        ),
    ] {
        let event = JmapCalendarEvent {
            properties: serde_json::from_value(json!({
                "id": "weekly",
                "start": start,
                "duration": duration,
                "timeZone": "America/New_York",
                "showWithoutTime": all_day
            }))
            .expect("event properties"),
        };
        let projected =
            event_from_jmap(event, AccountOperation::EventGet).expect("supported event");
        assert_eq!(projected.end.expect("event end").value(), expected);
    }
    assert_eq!(parse_duration_seconds("P2W"), Some(1_209_600));
    assert_eq!(parse_duration_seconds("P18446744073709551615W"), None);
    assert_eq!(parse_duration_seconds("PT1W"), None);
}

#[test]
fn end_from_duration_handles_timed_and_all_day_events() {
    assert_eq!(
        end_from_start_duration("2026-06-02T12:00:00Z", "PT90M", false, None).unwrap(),
        "2026-06-02T13:30:00+00:00"
    );
    // Exclusive end: start 2026-06-02 + P3D = 2026-06-05.
    assert_eq!(
        end_from_start_duration("2026-06-02", "P3D", true, None).unwrap(),
        "2026-06-05"
    );
}

#[test]
fn end_from_duration_rejects_invalid_start_but_preserves_absence() {
    for all_day in [false, true] {
        for start in ["not a time", " ", "2026-99-99", "2026-06-02T99:99:99"] {
            assert_eq!(end_from_start_duration(start, "PT90M", all_day, None), None);
        }
        assert_eq!(
            end_from_start_duration("", "PT90M", all_day, None),
            Some(String::new())
        );
    }
}

#[test]
fn jmap_local_datetime_reads_as_a_wall_clock_never_anchored_to_utc() {
    assert_eq!(
        shared_time_from_jmap("2026-06-02T12:00:00", false),
        "2026-06-02T12:00:00"
    );
    assert_eq!(shared_time_from_jmap("2026-06-02", true), "2026-06-02");
    for (zone, kind_is_zoned) in [(None, false), (Some("Europe/Oslo"), true)] {
        let mut properties =
            json!({ "id": "e", "start": "2026-06-02T09:00:00", "duration": "PT1H" });
        if let Some(zone) = zone {
            properties["timeZone"] = json!(zone);
        }
        let event = JmapCalendarEvent {
            properties: serde_json::from_value(properties).expect("event properties"),
        };
        let projected = event_from_jmap(event, AccountOperation::EventGet).expect("event");
        assert_eq!(projected.start.value(), "2026-06-02T09:00:00");
        assert_eq!(projected.start.instant(), None, "{zone:?}");
        assert_eq!(
            matches!(
                projected.start.kind(),
                bifrost_types::EventTimeKind::Zoned(..)
            ),
            kind_is_zoned
        );
        assert_eq!(
            matches!(
                projected.start.kind(),
                bifrost_types::EventTimeKind::Floating(_)
            ),
            !kind_is_zoned
        );
        assert_eq!(projected.end.expect("end").value(), "2026-06-02T10:00:00");
    }
}

#[test]
fn shared_rfc3339_writes_as_jmap_local_datetime() {
    assert_eq!(
        written_start("2026-06-02T12:00:00+02:00", Some("Europe/Oslo")).expect("writable"),
        ("2026-06-02T12:00:00".into(), Some("Europe/Oslo".into()))
    );
}

fn written_start(
    value: &str,
    zone: Option<&str>,
) -> Result<(String, Option<String>), AccountError> {
    let time = EventTime::from_observed(value.to_string(), zone.map(str::to_string));
    jmap_time_from_shared(&time, false, AccountOperation::EventCreate)
        .map(|(start, zone)| (start.to_string(), zone))
}

/// An explicit instant is written as its wall clock in the zone sent beside
/// it, so the server resolves the same instant whatever offset the value was
/// spelled in; with no zone it goes out in `Etc/UTC`, not floating; an
/// unknown zone keeps the value's own clock.
#[test]
fn an_offset_start_is_written_in_the_zone_sent_beside_it() {
    let own = |value: &str, zone: Option<&str>| written_start(value, zone).expect("writable");
    assert_eq!(
        own("2026-06-02T12:00:00+00:00", Some("Europe/Oslo")),
        ("2026-06-02T14:00:00".into(), Some("Europe/Oslo".into()))
    );
    assert_eq!(
        own("2026-06-02T12:00:00Z", Some("America/New_York")),
        (
            "2026-06-02T08:00:00".into(),
            Some("America/New_York".into())
        )
    );
    assert_eq!(
        own("2026-06-02T09:00:00+01:00", None),
        ("2026-06-02T08:00:00".into(), Some("Etc/UTC".into()))
    );
    assert_eq!(
        own("2026-06-02T09:00:00+01:00", Some("Not/AZone")),
        ("2026-06-02T09:00:00".into(), Some("Not/AZone".into()))
    );
    // A wall clock is written untouched with its own annotation.
    assert_eq!(
        own("2026-06-02T09:00:00", None),
        ("2026-06-02T09:00:00".into(), None)
    );
}

#[test]
fn jmap_preserves_the_instant_with_an_empty_zone_name() {
    for value in ["2026-06-02T09:00:00+01:00", "2026-06-02T09:00:00"] {
        assert_eq!(
            written_start(value, Some("")).unwrap(),
            written_start(value, None).unwrap()
        );
    }
}

#[test]
fn jmap_preserves_a_guests_null_name_on_an_unchanged_save() {
    let mut stored = Map::new();
    stored.insert(
        "p1".into(),
        json!({"email": "guest@example.test", "name": null}),
    );
    let guests = attendees(Some(&stored)).unwrap();
    assert_eq!(
        reconcile_participants(Some(&stored), &guests).unwrap(),
        stored
    );
}

/// The second 02:30 of Oslo's 2026 fall-back cannot be written in Oslo:
/// JSCalendar resolves that wall clock to the first one, an hour earlier.
#[test]
fn an_offset_start_in_a_repeated_hour_is_refused() {
    let error = written_start("2026-10-25T02:30:00+01:00", Some("Europe/Oslo"))
        .expect_err("the second pass of the hour is unrepresentable");
    assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
    assert_eq!(
        written_start("2026-10-25T02:30:00+02:00", Some("Europe/Oslo")).expect("first pass"),
        ("2026-10-25T02:30:00".into(), Some("Europe/Oslo".into()))
    );
}

/// A zoneless offset start is written in `Etc/UTC`, so its UTC `UNTIL` is
/// converted in that clock and a floating `UNTIL` no longer matches it.
#[test]
fn a_zoneless_offset_start_takes_its_until_in_utc() {
    let start = time("2026-06-02T09:00:00+01:00");
    let rule =
        jmap_recurrence_rule_from_rrule("FREQ=DAILY;UNTIL=20260610T080000Z", Some(&start), false)
            .expect("utc until");
    assert_eq!(rule["until"], "2026-06-10T08:00:00");
    assert!(
        jmap_recurrence_rule_from_rrule("FREQ=DAILY;UNTIL=20260610T080000", Some(&start), false)
            .is_none()
    );
}

fn okey(value: &str) -> OccurrenceKey {
    value.parse().expect("occurrence key")
}

/// Supplied recurrence keys are on the clock of the start the caller spelled,
/// so a zoneless `09:00+01:00` start written as `08:00 Etc/UTC` has its
/// `09:00` exclusion written as the `08:00` key the UTC series generates; a
/// start in a named zone keeps its keys as they are.
#[test]
fn supplied_recurrence_keys_are_rekeyed_onto_the_written_clock() {
    let op = AccountOperation::EventCreate;
    let keyed = EventRecurrence {
        rrule: Some("FREQ=DAILY".into()),
        exdate: vec![okey("2026-06-03T09:00:00"), okey("2026-06-05")],
        ..EventRecurrence::default()
    };
    let moved = time("2026-06-02T09:00:00+01:00");
    let overrides = recurrence_overrides_from_shared(&keyed, Some(&moved), op).expect("rekeys");
    assert_eq!(
        Value::Object(overrides),
        json!({
            "2026-06-03T08:00:00": { "excluded": true },
            "2026-06-05T00:00:00": { "excluded": true },
        })
    );
    let named = EventTime::from_observed(
        "2026-06-02T09:00:00+00:00".to_string(),
        Some("Europe/Oslo".to_string()),
    );
    let overrides = recurrence_overrides_from_shared(&keyed, Some(&named), op).expect("as is");
    assert!(overrides.contains_key("2026-06-03T09:00:00"));
    // A period has no override form, and one key cannot be both added and
    // excluded.
    let period = EventRecurrence {
        rdate: vec![bifrost_types::calendar::RecurrenceDate::Period(
            bifrost_types::calendar::Period {
                start: "2026-06-03T09:00:00".parse().unwrap(),
                end: bifrost_types::calendar::PeriodEnd::At("2026-06-03T10:00:00".parse().unwrap()),
            },
        )],
        ..EventRecurrence::default()
    };
    assert!(matches!(
        recurrence_overrides_from_shared(&period, Some(&named), op)
            .unwrap_err()
            .kind(),
        AccountErrorKind::Unsupported(_)
    ));
    let both = EventRecurrence {
        rdate: vec![okey("2026-06-03T09:00:00").into()],
        exdate: vec![okey("2026-06-03T09:00:00"), okey("2026-06-03T09:00:00")],
        ..EventRecurrence::default()
    };
    assert!(recurrence_overrides_from_shared(&both, Some(&named), op).is_err());
    let twice = EventRecurrence {
        exdate: vec![okey("2026-06-03T09:00:00"), okey("2026-06-03T09:00:00")],
        ..EventRecurrence::default()
    };
    assert_eq!(
        recurrence_overrides_from_shared(&twice, Some(&named), op)
            .expect("coalesced")
            .len(),
        1
    );
}

/// The series-move gate as `update` runs it: on the encoded patch of a
/// start (and optionally restated recurrence) against the stored event.
fn rekey_gate(
    start: &EventTime,
    supplied: Option<&EventRecurrence>,
    stored: &JmapCalendarEvent,
) -> Result<CalendarEventPatch, AccountError> {
    let op = AccountOperation::EventUpdate;
    let patch = EventPatch {
        start: Some(start.clone()),
        // An empty end keeps the stored duration (the time patch rule).
        end: Some(EventTime::from_observed(String::new(), None).into()),
        recurrence: supplied.map(|recurrence| {
            if recurrence.is_schedule_empty() {
                RecurrenceEdit::Clear
            } else {
                RecurrenceEdit::Set(recurrence.clone())
            }
        }),
        ..EventPatch::default()
    };
    let encoded =
        jmap_patch_from_event_patch(&patch, &event_context_from_patch(&patch, Some(stored)), op)?;
    refuse_rekeyed_overrides(
        &encoded,
        patch.start.as_ref(),
        patch.recurrence_write(),
        stored,
        op,
    )?;
    Ok(encoded)
}

fn stored_event(value: Value) -> JmapCalendarEvent {
    serde_json::from_value(value).expect("stored event")
}

/// Keys the write leaves STORED are on the stored clock, and nothing says
/// which clock the caller means them on once the written start moves, so
/// that write is refused; a start written on the stored pair passes.
#[test]
fn a_moved_start_clock_over_stored_recurrence_keys_is_refused() {
    let moved = time("2026-06-02T09:00:00+01:00");
    let stored = stored_event(json!({
        "id": "e1",
        "start": "2026-06-02T09:00:00",
        "timeZone": "Europe/Paris",
        "recurrenceOverrides": { "2026-06-03T09:00:00": { "excluded": true } }
    }));
    let error = rekey_gate(&moved, None, &stored).expect_err("stored keys would be orphaned");
    assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
    let excluded = stored_event(json!({
        "id": "e1",
        "start": "2026-06-02T09:00:00",
        "excludedDates": { "2026-06-03T09:00:00": true }
    }));
    let error =
        rekey_gate(&moved, None, &excluded).expect_err("stored excluded dates would be orphaned");
    assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
    // Already stored on the clock the start is written on: the keys match.
    let in_utc = stored_event(json!({
        "id": "e1",
        "start": "2026-06-02T08:00:00",
        "timeZone": "Etc/UTC",
        "excludedDates": { "2026-06-03T08:00:00": true }
    }));
    rekey_gate(&moved, None, &in_utc).expect("same stored clock");
}

/// A start that names the series zone is on that zone's clock however its
/// instant is spelled, so a write landing on the stored pair passes with its
/// kept keys and `until`, and one that lands an hour later is a move.
#[test]
fn a_named_zone_start_spelled_in_another_offset_keeps_its_clock() {
    let stored = stored_event(json!({
        "id": "e1",
        "start": "2026-06-01T08:00:00",
        "timeZone": "Etc/UTC",
        "recurrenceRules": [{
            "@type": "RecurrenceRule",
            "frequency": "daily",
            "until": "2026-07-01T08:00:00"
        }],
        "excludedDates": { "2026-06-03T08:00:00": true }
    }));
    for spelled in ["2026-06-01T09:00:00+01:00", "2026-06-01T08:00:00+00:00"] {
        let start = EventTime::from_observed(spelled.to_string(), Some("Etc/UTC".to_string()));
        rekey_gate(&start, None, &stored)
            .unwrap_or_else(|error| panic!("{spelled} keeps the series clock: {error}"));
    }
    let later = EventTime::from_observed(
        "2026-06-01T10:00:00+01:00".to_string(),
        Some("Etc/UTC".to_string()),
    );
    assert!(rekey_gate(&later, None, &stored).is_err(), "08:00 to 09:00");
    // The same instant with no zone is written in UTC from a +01:00 clock,
    // which leaves the caller's meaning for the kept keys unstated.
    let zoneless = time("2026-06-01T10:00:00+01:00");
    assert!(rekey_gate(&zoneless, None, &stored).is_err());
}

/// A series moved within its zone or into another one keeps stored keys and
/// an `until` that no longer name its meetings, so the move is refused until
/// the caller restates the recurrence, whose keys are then written on the new
/// clock. A stored exclusion rule outlives the restatement and still refuses.
#[test]
fn a_named_zone_series_move_over_kept_keys_is_refused() {
    let paris =
        |wall: &str| EventTime::from_observed(wall.to_string(), Some("Europe/Paris".to_string()));
    let stored = |extra: Value| {
        let mut event = json!({
            "id": "e1",
            "start": "2026-06-01T09:00:00",
            "timeZone": "Europe/Paris",
            "recurrenceRules": [{ "@type": "RecurrenceRule", "frequency": "daily" }],
        });
        for (key, value) in extra.as_object().expect("object") {
            event[key] = value.clone();
        }
        stored_event(event)
    };
    let excluded = stored(json!({ "excludedDates": { "2026-06-03T09:00:00": true } }));
    let until = stored(json!({
        "recurrenceRules": [{
            "@type": "RecurrenceRule",
            "frequency": "daily",
            "until": "2026-06-30T09:00:00"
        }]
    }));
    let added = stored(json!({ "recurrenceOverrides": { "2026-06-04T15:00:00": {} } }));
    let new_york = EventTime::from_observed(
        "2026-06-01T10:00:00".to_string(),
        Some("America/New_York".to_string()),
    );
    for event in [&excluded, &until, &added] {
        for moved in [
            paris("2026-06-01T10:00:00"),
            new_york.clone(),
            paris("2026-06-02T09:00:00"),
        ] {
            let error = rekey_gate(&moved, None, event)
                .expect_err("kept recurrence data would name other meetings");
            assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
        }
        // An echo of the stored start, and a series with nothing kept, pass.
        rekey_gate(&paris("2026-06-01T09:00:00"), None, event).expect("unmoved");
    }
    rekey_gate(&paris("2026-06-01T10:00:00"), None, &stored(json!({}))).expect("nothing kept");

    let restated = EventRecurrence {
        rrule: Some("FREQ=DAILY".into()),
        exdate: vec![okey("2026-06-03T10:00:00")],
        ..EventRecurrence::default()
    };
    let encoded = rekey_gate(&paris("2026-06-01T10:00:00"), Some(&restated), &excluded)
        .expect("a restated recurrence passes");
    let written = serde_json::to_value(&encoded).expect("patch");
    assert_eq!(
        written["recurrenceOverrides"],
        json!({ "2026-06-03T10:00:00": { "excluded": true } }),
        "{written}"
    );
    let ruled = stored(json!({
        "excludedRecurrenceRules": [{ "@type": "RecurrenceRule", "frequency": "weekly" }]
    }));
    assert!(rekey_gate(&paris("2026-06-01T10:00:00"), Some(&restated), &ruled).is_err());
}

#[test]
fn malformed_excluded_rules_fail_hydration_and_clock_moves() {
    let start =
        |wall: &str| EventTime::from_observed(wall.to_string(), Some("Europe/Paris".into()));
    let restated = EventRecurrence {
        rrule: Some("FREQ=DAILY".into()),
        ..Default::default()
    };
    for (rules, supported) in [
        (Value::Null, true),
        (json!([]), true),
        (json!({}), false),
        (json!(false), false),
        (json!("weekly"), false),
    ] {
        let event = jmap_event(json!({
            "id": "e1",
            "start": "2026-06-01T09:00:00",
            "timeZone": "Europe/Paris",
            "duration": "PT1H",
            "recurrenceRule": { "frequency": "daily" },
            "excludedRecurrenceRules": rules,
        }));
        let read = series_from_jmap(event.clone(), AccountOperation::EventGet);
        if supported {
            assert!(read.is_ok(), "{rules}");
        } else {
            let error = read.expect_err("unprojectable exclusions");
            assert_eq!(
                *error.kind(),
                AccountErrorKind::Unsupported(AccountOperation::EventGet),
            );
        }
        for recurrence in [None, Some(&restated)] {
            let moved = rekey_gate(&start("2026-06-01T10:00:00"), recurrence, &event);
            assert_eq!(moved.is_ok(), supported, "{rules}");
            assert!(rekey_gate(&start("2026-06-01T09:00:00"), recurrence, &event).is_ok());
        }
    }
}

#[tokio::test]
async fn malformed_excluded_dates_are_incomplete_and_block_schedule_writes() {
    for (dates, malformed) in [
        (Value::Null, false),
        (json!({}), false),
        (json!([]), true),
        (json!(false), true),
    ] {
        let properties = json!({
            "start": "2026-06-01T09:00:00",
            "duration": "PT1H",
            "recurrenceRule": {"frequency": "daily"},
            "excludedDates": dates,
        });
        let mut event = properties.clone();
        event["id"] = json!("one");
        let series = series_from_jmap(jmap_event(event), AccountOperation::EventGet)
            .expect("readable master");
        assert_eq!(series.master.recurrence.incomplete, malformed, "{dates}");
        if !malformed {
            continue;
        }
        let mut transport = ScriptedQueryTransport::new(Vec::new()).with_origin();
        transport.event_properties = serde_json::from_value(properties).expect("properties");
        for patch in [
            EventPatch {
                start: Some(time("2026-06-01T10:00:00")),
                end: Some(time("2026-06-01T11:00:00").into()),
                ..Default::default()
            },
            EventPatch {
                recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
                    rrule: Some("FREQ=WEEKLY".into()),
                    ..Default::default()
                })),
                ..Default::default()
            },
            EventPatch {
                recurrence: Some(RecurrenceEdit::Clear),
                ..Default::default()
            },
        ] {
            let error = update(transport.account(), EventId("one".into()), patch)
                .await
                .expect_err("unsafe schedule write");
            assert_eq!(
                *error.kind(),
                AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
            );
        }
        assert_eq!(
            transport
                .calls()
                .iter()
                .map(|(method, _)| method.as_str())
                .collect::<Vec<_>>(),
            ["CalendarEvent/get"; 3]
        );
    }
}

#[test]
fn zoneless_series_uses_fixed_zone_only_when_utc_changes_its_rule() {
    let monday = time("2026-06-01T00:30:00+01:00");
    let rule = |rrule: &str| EventRecurrence {
        rrule: Some(rrule.into()),
        ..EventRecurrence::default()
    };
    let op = AccountOperation::EventCreate;
    let mut event = EventCreate {
        calendar_id: CalendarId("cal".into()),
        title: None,
        description: None,
        location: None,
        start: monday.clone(),
        end: time("2026-05-31T20:30:00-04:00").into(),
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        organizer: None,
        attendees: Vec::new(),
        recurrence: EventRecurrence {
            exdate: vec![okey("2026-06-08T00:30:00")],
            ..rule("FREQ=WEEKLY;BYDAY=MO;UNTIL=20260628T233000Z")
        },
    };
    let fixed = jmap_create_from_event(&event, op).expect("fixed-offset recurrence");
    assert_eq!(fixed.properties["start"], "2026-06-01T00:30:00");
    assert_eq!(fixed.properties["timeZone"], "Etc/GMT-1");
    assert_eq!(fixed.properties["duration"], "PT3600S");
    assert_eq!(
        fixed.properties["recurrenceRule"]["until"],
        "2026-06-29T00:30:00"
    );
    assert_eq!(
        fixed.properties["recurrenceOverrides"]["2026-06-08T00:30:00"]["excluded"],
        true
    );

    let mut raw = fixed.properties.clone();
    raw.insert("id".into(), json!("e1"));
    let fixed_read = stored_event(Value::Object(raw));
    let master = series_from_jmap(fixed_read.clone(), op)
        .expect("read back")
        .master;
    assert_eq!(master.start.timezone(), Some("Etc/GMT-1"));
    assert_eq!(master.start.resolved_instant(), monday.instant());
    assert_eq!(
        master.end.as_ref().and_then(EventTime::resolved_instant),
        event.end.bound().and_then(EventTime::instant)
    );
    assert_eq!(master.recurrence.exdate, event.recurrence.exdate);
    let saved =
        rekey_gate(&monday, None, &fixed_read).expect("offset echo with kept keys and cutoff");
    assert!(!saved.properties.contains_key("start"));
    assert!(!saved.properties.contains_key("timeZone"));
    let clear = rekey_gate(&monday, Some(&EventRecurrence::default()), &fixed_read)
        .expect("clear recurrence by offset echo");
    assert_eq!(clear.properties["recurrenceRule"], Value::Null);
    assert!(!clear.properties.contains_key("timeZone"));
    let replaced = rekey_gate(
        &monday,
        Some(&rule("FREQ=DAILY;UNTIL=20260628T233000Z")),
        &fixed_read,
    )
    .expect("replace recurrence by offset echo");
    assert_eq!(
        replaced.properties["recurrenceRule"]["until"],
        "2026-06-29T00:30:00"
    );
    assert!(!replaced.properties.contains_key("timeZone"));
    assert!(rekey_gate(&time("2026-06-01T00:45:00+01:00"), None, &fixed_read).is_err());

    event.end = time("2026-06-01T01:30:00").into();
    assert!(
        jmap_create_from_event(&event, op).is_err(),
        "end has no zone of its own"
    );
    event.end = time("2026-06-01T00:30:00Z").into();
    let update = rekey_gate(
        &monday,
        Some(&event.recurrence),
        &stored_event(json!({
            "id": "e1", "start": "2026-06-01T09:00:00", "timeZone": "Etc/UTC",
        })),
    )
    .expect("update switches to the fixed clock");
    for property in ["start", "timeZone", "recurrenceRule", "recurrenceOverrides"] {
        assert_eq!(
            update.properties[property], fixed.properties[property],
            "{property}"
        );
    }

    event.start = time("2026-06-01T00:30:00+01:30");
    let error = jmap_create_from_event(&event, op).expect_err("fractional start still refused");
    assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));

    event.start = monday.clone();
    event.recurrence.rrule = Some("FREQ=WEEKLY;COUNT=3".into());
    let utc = jmap_create_from_event(&event, op).expect("equivalent UTC wire clock");
    assert_eq!(utc.properties["start"], "2026-05-31T23:30:00");
    assert_eq!(utc.properties["timeZone"], "Etc/UTC");
    assert_eq!(
        utc.properties["recurrenceOverrides"]["2026-06-07T23:30:00"]["excluded"],
        true
    );
    let sunday_rule = EventRecurrence {
        exdate: vec![okey("2026-06-07T23:30:00")],
        ..rule("FREQ=WEEKLY;BYDAY=SU")
    };
    let utc_echo = rekey_gate(
        &monday,
        Some(&sunday_rule),
        &stored_event(json!({
            "id": "e1", "start": "2026-05-31T23:30:00", "timeZone": "Etc/UTC",
            "recurrenceRules": [{ "@type": "RecurrenceRule", "frequency": "weekly",
                "byDay": [{ "@type": "NDay", "day": "su" }] }],
        })),
    )
    .expect("UTC echo stays on Sunday when the recurrence is restated");
    assert!(!utc_echo.properties.contains_key("start"));
    assert!(!utc_echo.properties.contains_key("timeZone"));
    assert_eq!(
        utc_echo.properties["recurrenceRules"][0]["byDay"][0]["day"],
        "su"
    );
    assert_eq!(
        utc_echo.properties["recurrenceOverrides"]["2026-06-07T23:30:00"]["excluded"],
        true
    );

    let stored = |rule: Value| -> JmapCalendarEvent {
        serde_json::from_value(json!({
            "id": "e1",
            "start": "2026-06-01T00:30:00",
            "timeZone": "Europe/Paris",
            "recurrenceRules": [rule],
        }))
        .expect("stored event")
    };
    let by_monday = stored(
        json!({ "@type": "RecurrenceRule", "frequency": "weekly", "byDay": [{ "@type": "NDay", "day": "mo" }] }),
    );
    let kept = rekey_gate(&monday, None, &by_monday).expect("kept rule gets a fixed clock");
    assert_eq!(kept.properties["timeZone"], "Etc/GMT-1");
    let undecodable =
        stored(json!({ "@type": "RecurrenceRule", "frequency": "weekly", "byDay": false }));
    assert!(rekey_gate(&monday, None, &undecodable).is_err());
    rekey_gate(&monday, Some(&rule("FREQ=WEEKLY")), &by_monday)
        .expect("a restated rule is checked as supplied");
    let plain = stored(json!({ "@type": "RecurrenceRule", "frequency": "weekly" }));
    rekey_gate(&monday, None, &plain).expect("proven alike");
    let until = stored(
        json!({ "@type": "RecurrenceRule", "frequency": "weekly", "until": "2026-07-01T00:00:00" }),
    );
    assert!(rekey_gate(&monday, None, &until).is_err());
    // An exclusion rule outlives a restated recurrence, so it is refused even
    // then.
    let excluding = stored_event(json!({
        "id": "e1",
        "start": "2026-06-01T00:30:00",
        "timeZone": "Europe/Paris",
        "recurrenceRules": [{ "@type": "RecurrenceRule", "frequency": "daily" }],
        "excludedRecurrenceRules": [{ "@type": "RecurrenceRule", "frequency": "weekly" }],
    }));
    assert!(rekey_gate(&monday, Some(&rule("FREQ=DAILY")), &excluding).is_err());
}

/// No unparsed text reaches the wire as a `start`: an empty or
/// unparseable time is refused as `Request(Malformed)` naming `start`,
/// whichever caller reached the writer. Restoring the raw fallback
/// returns the input string instead.
#[test]
fn an_unparseable_start_is_refused_not_written_raw() {
    for value in ["", "next tuesday", "2026-13-40"] {
        for is_all_day in [false, true] {
            let error =
                jmap_time_from_shared(&time(value), is_all_day, AccountOperation::EventUpdate)
                    .expect_err("an unparseable start is refused");
            assert_malformed_field(&error, "start");
            assert_eq!(error.operation(), Some(AccountOperation::EventUpdate));
        }
    }
}

fn utc_window(start: &str, end: &str) -> RangeWindow {
    viewer_window(start, end, ViewerZone::utc())
}

fn viewer_window(start: &str, end: &str, zone: ViewerZone) -> RangeWindow {
    EventRange::new(CalendarId("cal".to_string()), time(start), time(end), zone)
        .window()
        .expect("plannable window")
}

fn filter_labels(window: &RangeWindow) -> (String, String) {
    let value =
        serde_json::to_value(range_filter(&CalendarId("cal".to_string()), window).expect("filter"))
            .expect("filter json");
    (
        value["conditions"][1]["after"].as_str().unwrap().to_owned(),
        value["conditions"][2]["before"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

/// Filter labels are on the viewer's clock: an Oslo viewer's June 2 is
/// Oslo's midnights, an offset bound is its instant's Oslo wall clock, and
/// the lower label sits one second below the start for the strict `after`.
#[test]
fn range_filter_labels_are_on_the_viewers_clock() {
    let oslo = ViewerZone::new("Europe/Oslo").unwrap();
    assert_eq!(
        filter_labels(&viewer_window("2026-06-02", "2026-06-03", oslo.clone())),
        (
            "2026-06-01T23:59:59".to_owned(),
            "2026-06-03T00:00:00".to_owned()
        )
    );
    let offset = EventRange::new(
        CalendarId("cal".to_string()),
        EventTime::from_observed("2026-06-02T12:00:00+02:00", Some("Europe/Oslo".into())),
        time("2026-06-02T13:00:00+02:00"),
        oslo,
    )
    .window()
    .unwrap();
    assert_eq!(
        filter_labels(&offset),
        (
            "2026-06-02T11:59:59".to_owned(),
            "2026-06-02T13:00:00".to_owned()
        )
    );
}

/// The query names the viewer's zone, so the server reads floating events
/// and the filter labels on the viewer's clock rather than Etc/UTC.
#[tokio::test]
async fn a_range_query_names_the_viewers_time_zone() {
    let transport = ScriptedQueryTransport::new(vec![ScriptedPage {
        ids: vec![],
        position: 0,
        total: 0,
        query_state: "q",
    }]);
    let range = EventRange::new(
        CalendarId("cal".into()),
        time("2026-06-02"),
        time("2026-06-03"),
        ViewerZone::new("Europe/Oslo").unwrap(),
    );
    events_in_range(transport.account(), range)
        .await
        .expect("range");
    let query = &transport.queries()[0];
    assert_eq!(query["timeZone"], "Europe/Oslo", "{query}");
    assert_eq!(
        query["filter"]["conditions"][1]["after"],
        "2026-06-01T23:59:59"
    );
}

/// An empty or unparseable bound is refused before any request, naming the
/// bound, instead of being sent raw; so is a zoned bound nobody resolves.
#[test]
fn range_bounds_are_planned_or_refused() {
    for value in ["", "soon", "2026-06-02T25:00:00"] {
        let error = EventRange::new(
            CalendarId("cal".to_string()),
            time("2026-06-02T00:00:00Z"),
            time(value),
            ViewerZone::utc(),
        )
        .window()
        .map_err(range_window_error)
        .expect_err("an unparseable bound is refused");
        assert_malformed_field(&error, "end");
        assert_eq!(error.operation(), Some(AccountOperation::EventsInRange));
    }
    let error = EventRange::new(
        CalendarId("cal".to_string()),
        EventTime::from_observed("2026-06-02T00:00:00", Some("Not/AZone".into())),
        time("2026-06-03T00:00:00Z"),
        ViewerZone::utc(),
    )
    .window()
    .map_err(range_window_error)
    .expect_err("an unresolved zone is refused");
    assert_malformed_field(&error, "start");
}

#[test]
fn range_filter_uses_overlap_not_lexicographic_start() {
    let event = event("2026-06-01T23:00:00Z", "2026-06-02T01:00:00Z", false);
    assert!(utc_window("2026-06-02T00:00:00Z", "2026-06-02T23:59:59Z").admits(&event));
}

#[test]
fn range_filter_includes_all_day_on_window_start() {
    // Single all-day event on 2026-06-02 under the exclusive contract:
    // start 2026-06-02, end 2026-06-03.
    let on_the_day = event("2026-06-02", "2026-06-03", true);
    // The day before is what the one-second widening lets in; the guard
    // drops it by its label.
    let before = event("2026-06-01", "2026-06-02", true);
    assert!(utc_window("2026-06-02T00:00:00Z", "2026-06-03T00:00:00Z").admits(&on_the_day));
    assert!(!utc_window("2026-06-02T00:00:00Z", "2026-06-03T00:00:00Z").admits(&before));
}

#[test]
fn range_filter_excludes_events_touching_only_an_exclusive_boundary() {
    let before = event("2026-06-01T23:00:00Z", "2026-06-02T00:00:00Z", false);
    let after = event("2026-06-03T00:00:00Z", "2026-06-03T01:00:00Z", false);
    let window = utc_window("2026-06-02T00:00:00Z", "2026-06-03T00:00:00Z");
    assert!(!window.admits(&before));
    assert!(!window.admits(&after));
}

#[test]
fn range_query_filter_includes_calendar_and_time_bounds() {
    let value = serde_json::to_value(
        range_filter(
            &CalendarId("cal".to_string()),
            &utc_window("2026-06-02T00:00:00Z", "2026-06-03T00:00:00Z"),
        )
        .expect("parseable bounds"),
    )
    .expect("filter json");

    assert_eq!(value["operator"].as_str(), Some("AND"));
    assert_eq!(value["conditions"][0]["inCalendar"].as_str(), Some("cal"));
    assert_eq!(
        value["conditions"][1]["after"].as_str(),
        Some("2026-06-01T23:59:59")
    );
    assert_eq!(
        value["conditions"][2]["before"].as_str(),
        Some("2026-06-03T00:00:00")
    );
}

fn event_ids(values: &[&str]) -> Vec<CalendarEventId> {
    values.iter().map(|id| CalendarEventId::new(*id)).collect()
}

fn cursor(anchor: &str, query_state: &str) -> crate::sync::page_cursor::PageCursor {
    crate::sync::page_cursor::PageCursor {
        anchor: anchor.to_string(),
        query_state: query_state.to_string(),
    }
}

/// Build a page cursor the way a real page would have minted it, so no
/// test hand-writes the encoding. It belongs to `walk_range`'s walk.
fn page_cursor(anchor: &str, query_state: &str) -> bifrost_types::PageCursor {
    crate::sync::page_cursor::bind_account(
        CalendarPages::next_cursor(
            None,
            0,
            &event_ids(&[anchor]),
            Some(1_000),
            query_state,
            &walked_range_criteria(),
            AccountOperation::EventsInRange,
        )
        .expect("valid envelope"),
        "primary",
    )
    .expect("cursor")
}

/// The first page positions at zero; a continuation carries the anchor
/// and NO position, so an event destroyed behind the cursor cannot shift
/// the window.
#[test]
fn a_continuation_page_queries_by_anchor_not_position() {
    let first = serde_json::to_value(CalendarPages::anchor_query(
        crate::calendar_event::CalendarEventQuery::new().limit(2),
        None,
    ))
    .expect("query serializes");
    assert_eq!(first.get("position"), Some(&json!(0)));
    assert_eq!(first.get("anchor"), None);

    let next = serde_json::to_value(CalendarPages::anchor_query(
        crate::calendar_event::CalendarEventQuery::new().limit(2),
        Some(&cursor("e2", "q1")),
    ))
    .expect("query serializes");
    assert_eq!(next.get("anchor"), Some(&json!("e2")));
    assert_eq!(next.get("anchorOffset"), Some(&json!(1)));
    assert_eq!(next.get("position"), None);
}

/// One scripted `CalendarEvent/query` answer: the ids it serves, the
/// position it claims to have served from, the server-side total, and
/// the `queryState` that result order belongs to.
#[derive(Clone)]
struct ScriptedPage {
    ids: Vec<&'static str>,
    position: u64,
    total: usize,
    query_state: &'static str,
}

/// A `CalendarEvent/query` server that answers from a script, one entry
/// per query, and records every method call it received.
///
/// A script rather than a simulated list because the interesting cases
/// are not "what would a correct server serve" - they are the answers a
/// server gives when its result ORDER moved between two pages, which is
/// precisely the situation no single list can represent.
#[derive(Clone)]
struct ScriptedQueryTransport {
    pages: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<ScriptedPage>>>,
    calls: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    /// The `created` map a `CalendarEvent/set` answers with; `None`
    /// leaves every create unanswered.
    created: Option<Value>,
    /// The one `calendarAddress` `ParticipantIdentity/get` lists.
    identity: &'static str,
    /// The `isOrigin` every hydrated event carries.
    is_origin: bool,
    /// The `recurrenceOverrides` every hydrated event carries, if any.
    overrides: Option<Value>,
    event_properties: Map<String, Value>,
}

impl ScriptedQueryTransport {
    fn new(pages: Vec<ScriptedPage>) -> Self {
        Self {
            pages: std::sync::Arc::new(std::sync::Mutex::new(pages.into())),
            calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            created: None,
            identity: "MAILTO:attendee@EXAMPLE.test",
            is_origin: false,
            overrides: None,
            event_properties: Map::new(),
        }
    }

    fn with_overrides(mut self, overrides: Value) -> Self {
        self.overrides = Some(overrides);
        self
    }

    fn with_origin(mut self) -> Self {
        self.is_origin = true;
        self
    }

    fn with_created(mut self, created: Value) -> Self {
        self.created = Some(created);
        self
    }

    fn with_identity(mut self, identity: &'static str) -> Self {
        self.identity = identity;
        self
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().expect("calls").clone()
    }

    fn queries(&self) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|(name, _)| name == "CalendarEvent/query")
            .map(|(_, args)| args)
            .collect()
    }

    fn account(&self) -> CalendarRoute {
        let client = crate::client::Client::with_transport(
            self.clone(),
            calendar_session(),
            "https://example.test/.well-known/jmap",
        )
        .expect("client builds");
        CalendarRoute::primary(JmapProtoAccount::new(client, "primary"))
    }
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for ScriptedQueryTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: Value = serde_json::from_slice(&body).expect("request json");
        let call = request["methodCalls"][0].clone();
        let name = call[0].as_str().expect("method name").to_string();
        let call_id = call[2].as_str().expect("call id").to_string();
        self.calls
            .lock()
            .expect("calls")
            .push((name.clone(), call[1].clone()));
        let arguments = match name.as_str() {
            "CalendarEvent/query" => {
                let page = self
                    .pages
                    .lock()
                    .expect("pages")
                    .pop_front()
                    .expect("script has a page for this query");
                json!({
                    "accountId": "primary",
                    "queryState": page.query_state,
                    "canCalculateChanges": false,
                    "position": page.position,
                    "total": page.total,
                    "ids": page.ids
                })
            }
            "CalendarEvent/get" => {
                let list: Vec<Value> = call[1]["ids"]
                    .as_array()
                    .expect("ids")
                    .iter()
                    .map(|id| {
                        let mut event = json!({
                            "id": id,
                            "calendarIds": {"cal": true},
                            "isOrigin": self.is_origin,
                            "start": "2026-06-01T09:00:00",
                            "duration": "PT1H",
                            "participants": {"p1": {
                                "email": "attendee@example.test",
                                "calendarAddress": "mailto:attendee@example.test",
                                "roles": {"attendee": true},
                                "participationStatus": "needs-action"
                            }}
                        });
                        if let Some(overrides) = &self.overrides {
                            event["recurrenceOverrides"] = overrides.clone();
                        }
                        event
                            .as_object_mut()
                            .expect("event object")
                            .extend(self.event_properties.clone());
                        event
                    })
                    .collect();
                json!({
                    "accountId": "primary",
                    "state": "s1",
                    "list": list,
                    "notFound": []
                })
            }
            "CalendarEvent/set" => {
                // A fixed server state, independent of the production guard wiring.
                if call[1]
                    .get("ifInState")
                    .is_some_and(|state| state.as_str() != Some("s1"))
                {
                    return Ok(bytes::Bytes::from(
                        json!({
                            "sessionState": "session-1",
                            "methodResponses": [["error", {"type": "stateMismatch"}, call_id]]
                        })
                        .to_string(),
                    ));
                }
                let updated: Map<_, _> = call[1]["update"]
                    .as_object()
                    .into_iter()
                    .flat_map(Map::keys)
                    .filter(|id| *id != "two")
                    .map(|id| (id.clone(), Value::Null))
                    .collect();
                let destroyed: Vec<_> = call[1]["destroy"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|id| *id != "two")
                    .collect();
                let mut answer = json!({
                    "accountId": "primary", "oldState": "s1", "newState": "s2",
                    "updated": updated, "destroyed": destroyed
                });
                if let Some(created) = &self.created {
                    answer["created"] = created.clone();
                }
                answer
            }
            "ParticipantIdentity/get" => json!({
                "accountId": "primary",
                "state": "i1",
                "list": [{"id": "pi1", "calendarAddress": self.identity}],
                "notFound": []
            }),
            other => panic!("unexpected method {other}"),
        };
        let response = json!({
            "sessionState": "session-1",
            "methodResponses": [[name, arguments, call_id]]
        });
        Ok(bytes::Bytes::from(response.to_string()))
    }
}

fn calendar_session() -> crate::core::session::Session {
    serde_json::from_value(json!({
        "capabilities": {
            "urn:ietf:params:jmap:core": {
                "maxSizeUpload": 1000,
                "maxConcurrentUpload": 2,
                "maxSizeRequest": 100_000,
                "maxConcurrentRequests": 4,
                "maxCallsInRequest": 8,
                "maxObjectsInGet": 256,
                "maxObjectsInSet": 256,
                "collationAlgorithms": []
            },
            "urn:ietf:params:jmap:calendars": {}
        },
        "accounts": {
            "primary": {"name": "Primary", "isPersonal": true, "isReadOnly": false,
                "accountCapabilities": {"urn:ietf:params:jmap:calendars": {}}}
        },
        "primaryAccounts": {"urn:ietf:params:jmap:calendars": "primary"},
        "username": "user@example.test",
        "apiUrl": "https://example.test/jmap/api",
        "downloadUrl": "https://example.test/download/{accountId}/{blobId}/{name}/{type}",
        "uploadUrl": "https://example.test/upload/{accountId}",
        "eventSourceUrl": "https://example.test/eventsource",
        "state": "session-1"
    }))
    .expect("session parses")
}

fn walked_range(page_cursor: Option<bifrost_types::PageCursor>) -> EventRange {
    EventRange {
        calendar_id: CalendarId("cal".to_string()),
        start: time("2026-01-01T00:00:00Z"),
        end: time("2027-01-01T00:00:00Z"),
        viewer_zone: ViewerZone::utc(),
        limit: Some(2),
        page_cursor,
    }
}

/// The criteria `walk_range` binds its cursors to.
fn walked_range_criteria() -> String {
    let range = walked_range(None);
    let window = range.window().expect("window");
    crate::sync::page_cursor::walk_criteria(&(
        &range_filter(&range.calendar_id, &window).expect("filter"),
        window.zone().name(),
        window.start(),
        window.end(),
        window.dates(),
    ))
}

async fn walk_range(
    transport: &ScriptedQueryTransport,
    page_cursor: Option<bifrost_types::PageCursor>,
) -> Result<Page<CalendarEvent>, AccountError> {
    events_in_range(transport.account(), walked_range(page_cursor)).await
}

/// The happy path, and the only shape a continuation is allowed to
/// succeed on: the result set did NOT move, so both pages report the
/// same `queryState`. The walk sees every event exactly once, and it got
/// there by anchoring on page one's last id rather than by offsetting.
///
/// The earlier version of this fixture deleted an event between the
/// pages while continuing to answer `q1`. That models a server claiming
/// its ordered result list did not change while it did - a
/// contradiction, not a scenario worth pinning.
#[tokio::test]
async fn an_unmoved_result_set_pages_through_every_event_once() {
    let transport = ScriptedQueryTransport::new(vec![
        ScriptedPage {
            ids: vec!["e0", "e1"],
            position: 0,
            total: 4,
            query_state: "q1",
        },
        ScriptedPage {
            ids: vec!["e2", "e3"],
            position: 2,
            total: 4,
            query_state: "q1",
        },
    ]);

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<bifrost_types::PageCursor> = None;
    loop {
        let page = walk_range(&transport, cursor.take()).await.expect("page");
        seen.extend(page.items.iter().map(|event| event.id.0.clone()));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }

    assert_eq!(
        seen,
        vec![pq("e0"), pq("e1"), pq("e2"), pq("e3")],
        "walk saw {seen:?}"
    );

    let queries = transport.queries();
    assert_eq!(queries.len(), 2, "expected two pages");
    assert_eq!(queries[0].get("position"), Some(&json!(0)));
    assert_eq!(queries[1].get("anchor"), Some(&json!("e1")));
    assert_eq!(queries[1].get("anchorOffset"), Some(&json!(1)));
    assert_eq!(queries[1].get("position"), None);
}

/// The defect the state pin exists for. Page one serves `[e0, e1]`; `e2`
/// is then edited so the server's order becomes `[e2, e0, e1, e3]` and
/// the state moves to `q2`. Resuming after `e1` legitimately returns
/// `[e3]` - the anchor is exactly where the server says it is - and `e2`
/// is gone from the walk forever.
///
/// The anchor cannot see this: nothing about `e1`'s position reveals that
/// something crossed it. Only the moved `queryState` does, so the page is
/// refused as a `ConcurrencyConflict` instead of silently dropping `e2`.
#[tokio::test]
async fn an_item_reordered_across_the_anchor_refuses_the_continuation() {
    let transport = ScriptedQueryTransport::new(vec![
        ScriptedPage {
            ids: vec!["e0", "e1"],
            position: 0,
            total: 4,
            query_state: "q1",
        },
        ScriptedPage {
            ids: vec!["e3"],
            position: 3,
            total: 4,
            query_state: "q2",
        },
    ]);

    let first = walk_range(&transport, None).await.expect("first page");
    let cursor = first.next_cursor.expect("a second page is promised");

    let error = walk_range(&transport, Some(cursor))
        .await
        .expect_err("a moved result set must not page on");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::ConcurrencyConflict
    );
}

/// The check runs BEFORE anything is exposed. An implementation that
/// compared the state after hydrating would pass the test above and still
/// hand the caller rows out of a list it had already decided was the
/// wrong one, so the bite here is the absence of the `CalendarEvent/get`:
/// the refused page hydrates nothing and, being an `Err`, carries neither
/// items nor a successor cursor.
#[tokio::test]
async fn a_moved_result_set_is_refused_before_the_page_is_hydrated() {
    let transport = ScriptedQueryTransport::new(vec![ScriptedPage {
        ids: vec!["e7", "e8"],
        position: 2,
        total: 9,
        query_state: "q2",
    }]);

    let error = walk_range(&transport, Some(page_cursor("e1", "q1")))
        .await
        .expect_err("a moved result set must not page on");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::ConcurrencyConflict
    );

    let methods: Vec<String> = transport
        .calls()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        methods,
        vec!["CalendarEvent/query".to_string()],
        "the refused page must not hydrate: {methods:?}"
    );
}

/// A page that looks final - no ids at all, and a total the walk has
/// already reached - is still refused when the state moved. Otherwise a
/// walk whose tail was reordered away reports clean completion, which is
/// the silent version of the same loss.
#[tokio::test]
async fn an_empty_final_page_under_a_moved_state_is_still_refused() {
    let transport = ScriptedQueryTransport::new(vec![ScriptedPage {
        ids: vec![],
        position: 2,
        total: 2,
        query_state: "q2",
    }]);

    let error = walk_range(&transport, Some(page_cursor("e1", "q1")))
        .await
        .expect_err("an empty page under a moved state must not read as done");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::ConcurrencyConflict
    );
}

/// A first page captures the response's own `queryState` into the cursor
/// it mints, so the continuation has something to compare against at
/// all, and anchors on the last id the QUERY answered with.
#[tokio::test]
async fn a_first_page_pins_the_state_and_anchors_on_the_query_result() {
    let transport = ScriptedQueryTransport::new(vec![ScriptedPage {
        ids: vec!["e0", "e1"],
        position: 0,
        total: 4,
        query_state: "q-first",
    }]);

    let page = walk_range(&transport, None).await.expect("first page");
    let minted = page.next_cursor.expect("a second page is promised");
    assert_eq!(
        CalendarPages::decode_page_cursor(
            crate::sync::page_cursor::unbind_account(
                Some(minted),
                "primary",
                AccountOperation::EventsInRange
            )
            .expect("bound to the walked account"),
            &walked_range_criteria(),
            AccountOperation::EventsInRange
        )
        .expect("decodes"),
        Some(cursor("e1", "q-first"))
    );
}

#[test]
fn create_payload_stamps_jscalendar_types() {
    let create = create_payload(&EventCreate {
        calendar_id: CalendarId("cal".to_string()),
        title: None,
        description: None,
        location: Some("Room".to_string()),
        start: time("2026-06-02T12:00:00Z"),
        end: time("2026-06-02T13:00:00Z").into(),
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        organizer: None,
        attendees: vec![EventAttendee {
            address: CalendarAddress::Email("a@example.test".to_string()),
            name: None,
            kind: AttendeeKind::Unknown,
            role: AttendeeRole::Required,
            status: RsvpStatus::NeedsAction,
        }],
        recurrence: EventRecurrence {
            // 2026-06-02 is a Tuesday: the rule must generate the start.
            rrule: Some("FREQ=WEEKLY;BYDAY=TU".to_string()),
            rdate: Vec::new(),
            exdate: Vec::new(),
            recurrence_id: None,
            incomplete: false,
        },
    });

    assert_eq!(create.properties.get("@type"), Some(&json!("Event")));
    assert!(!create.properties.contains_key("organizerCalendarAddress"));
    assert_eq!(
        create.properties["locations"]["loc1"]["@type"],
        json!("Location")
    );
    assert_eq!(
        create.properties["participants"]["p0"]["@type"],
        json!("Participant")
    );
    assert_eq!(
        create.properties["recurrenceRule"]["@type"],
        json!("RecurrenceRule")
    );
    assert_eq!(
        create.properties["recurrenceRule"]["byDay"][0]["@type"],
        json!("NDay")
    );
}

#[test]
fn event_patch_recomputes_duration_from_both_bounds() {
    let patch = patch_with_patch_context(
        &EventPatch {
            start: Some(time("2026-06-02T12:00:00Z")),
            end: Some(time("2026-06-02T13:30:00Z").into()),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect("patch");

    assert_eq!(
        patch.properties.get("start").and_then(Value::as_str),
        Some("2026-06-02T12:00:00")
    );
    assert_eq!(
        patch.properties.get("duration").and_then(Value::as_str),
        Some("PT5400S")
    );
}

fn create_with(start: &str, end: &str) -> EventCreate {
    EventCreate {
        calendar_id: CalendarId("cal".to_string()),
        title: None,
        description: None,
        location: None,
        start: time(start),
        end: time(end).into(),
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        organizer: None,
        attendees: Vec::new(),
        recurrence: EventRecurrence::default(),
    }
}

/// The read path itself can hand a consumer an empty time: a server that
/// omits the mandatory `start` projects an empty start and no end. This
/// pins that the empty-start write handling below is reachable from this
/// crate's own output, not just from other providers.
#[test]
fn a_server_event_without_start_projects_an_empty_start_and_no_end() {
    let raw: JmapCalendarEvent = serde_json::from_value(json!({
        "id": "e1",
        "calendarIds": {"c1": true},
        "duration": "PT1H"
    }))
    .expect("event parses");
    let event = event_from_jmap(raw, AccountOperation::EventGet).expect("projects");
    assert!(event.start.value().is_empty());
    assert_eq!(event.end, None);
}

/// The all-day assertion fails when projection derives the mode only from a date.
#[test]
fn a_server_event_without_start_retains_its_all_day_mode() {
    for all_day in [true, false] {
        let raw: JmapCalendarEvent = serde_json::from_value(json!({
            "id": "e1",
            "calendarIds": {"c1": true},
            "showWithoutTime": all_day,
            "duration": "PT1H"
        }))
        .expect("event parses");
        let event = event_from_jmap(raw, AccountOperation::EventGet).expect("projects");
        assert_eq!(event.is_all_day(), all_day);
        assert!(event.start.is_unspecified());
        assert_eq!(event.start.value(), "");
        assert_eq!(event.start.local_datetime(), None);
        assert!(event.start.validate().is_err());
        assert_eq!(event.end, None);
    }
}

/// Fails if `validate_start` is removed from `write_event_create`:
/// `start: ""` would be sent to the server.
#[test]
fn create_with_an_empty_start_is_malformed() {
    let error = jmap_create_from_event(
        &create_with("  ", "2026-06-02T13:00:00Z"),
        AccountOperation::EventCreate,
    )
    .expect_err("empty start");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
}

/// Fails if the blank-end refusal is removed from `write_event_create`:
/// the create would carry `duration: PT0S`, a zero-length event.
#[test]
fn create_with_an_empty_end_is_unsupported_not_a_zero_length_event() {
    let error = jmap_create_from_event(
        &create_with("2026-06-02T12:00:00Z", ""),
        AccountOperation::EventCreate,
    )
    .expect_err("empty end");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventCreate)
    ));
}

/// Fails if `validate_start` is removed from
/// `jmap_patch_from_event_patch`.
#[test]
fn patch_with_an_empty_start_is_malformed() {
    let error = patch_with_patch_context(
        &EventPatch {
            start: Some(time("")),
            end: Some(time("2026-06-02T13:00:00Z").into()),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect_err("empty start");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
}

/// A read-modify-write echoing start with an empty end applies the start
/// and leaves the stored `duration` alone. Fails if the blank-end filter
/// is removed: the patch would carry `duration: PT0S` (or be refused as a
/// single-bound patch).
#[test]
fn patch_echoing_start_with_an_empty_end_omits_duration() {
    let patch = patch_with_patch_context(
        &EventPatch {
            title: Some(Some("Renamed".to_string())),
            start: Some(time("2026-06-02T12:00:00Z")),
            end: Some(time("").into()),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect("echo is written");
    assert_eq!(
        patch.properties.get("start").and_then(Value::as_str),
        Some("2026-06-02T12:00:00")
    );
    assert!(patch.properties.get("duration").is_none());
}

/// An empty end alone is a no-op for the time fields, not an error and
/// not a duration write.
#[test]
fn patch_with_only_an_empty_end_writes_no_time_fields() {
    let patch = patch_with_patch_context(
        &EventPatch {
            title: Some(Some("Renamed".to_string())),
            end: Some(time("").into()),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect("empty end alone is omitted");
    assert!(patch.properties.get("duration").is_none());
    assert!(patch.properties.get("start").is_none());
}

#[test]
fn event_patch_rejects_single_bound_time_change() {
    for patch in [
        EventPatch {
            start: Some(time("2026-06-02T12:00:00Z")),
            ..EventPatch::default()
        },
        EventPatch {
            end: Some(time("2026-06-02T13:00:00Z").into()),
            ..EventPatch::default()
        },
    ] {
        let error = patch_with_patch_context(&patch, AccountOperation::EventUpdate)
            .expect_err("single-bound time patch should reject");
        assert!(matches!(
            error.kind(),
            bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
        ));
    }
}

#[test]
fn recurrence_rule_normalizes_until_to_event_local_datetime() {
    let zoned_start = EventTime::from_observed(
        "2025-01-01T09:00:00+01:00".to_string(),
        Some("Europe/Oslo".to_string()),
    );
    let utc = jmap_recurrence_rule_from_rrule(
        "FREQ=DAILY;UNTIL=20260601T070000Z",
        Some(&zoned_start),
        false,
    )
    .expect("UTC until");
    assert_eq!(utc["until"].as_str(), Some("2026-06-01T09:00:00"));

    let floating_start = EventTime::from_observed("2025-01-01T09:00:00".to_string(), None);
    let floating = jmap_recurrence_rule_from_rrule(
        "FREQ=DAILY;UNTIL=20260101T000000",
        Some(&floating_start),
        false,
    )
    .expect("floating until");
    assert_eq!(floating["until"].as_str(), Some("2026-01-01T00:00:00"));
    let date_only = jmap_recurrence_rule_from_rrule(
        "FREQ=DAILY;UNTIL=20260101",
        Some(&time("2025-01-01")),
        true,
    )
    .expect("date until");
    assert_eq!(date_only["until"].as_str(), Some("2026-01-01T00:00:00"));
}

/// A UTC cutoff in the Oslo fall-back hour: the first pass has a label that
/// reads back to it, the second pass has none (its label would resolve an
/// hour early and cut the meetings between), so it is refused.
#[test]
fn a_utc_until_in_the_second_pass_of_a_fold_is_refused() {
    let start = EventTime::from_observed(
        "2026-01-01T09:00:00+01:00".to_string(),
        Some("Europe/Oslo".to_string()),
    );
    let first =
        jmap_recurrence_rule_from_rrule("FREQ=HOURLY;UNTIL=20261025T003000Z", Some(&start), false)
            .expect("first pass");
    assert_eq!(first["until"].as_str(), Some("2026-10-25T02:30:00"));
    assert!(
        jmap_recurrence_rule_from_rrule("FREQ=HOURLY;UNTIL=20261025T013000Z", Some(&start), false)
            .is_none()
    );
}

/// A written rule must generate the series start the server will hold: on
/// create against the written start, on update against the patch start or
/// the stored one.
#[test]
fn a_rule_that_does_not_generate_the_start_is_refused() {
    let operation = AccountOperation::EventUpdate;
    // 2026-06-01 is a Monday.
    let stored = jmap_event(json!({
        "start": "2026-06-01T09:00:00", "duration": "PT1H", "timeZone": "Europe/Oslo"
    }));
    let encode = |edit: RecurrenceEdit| {
        let patch = EventPatch {
            recurrence: Some(edit),
            ..Default::default()
        };
        jmap_patch_from_event_patch(
            &patch,
            &event_context_from_patch(&patch, Some(&stored)),
            operation,
        )
    };
    let set = |rrule: &str| {
        RecurrenceEdit::Set(EventRecurrence {
            rrule: Some(rrule.into()),
            ..EventRecurrence::default()
        })
    };
    let rule = |rrule: &str| RecurrenceEdit::Rule(rrule.parse().expect("rule"));
    for edit in [set("FREQ=WEEKLY;BYDAY=TU"), rule("FREQ=WEEKLY;BYDAY=TU")] {
        let error = encode(edit).expect_err("Tuesday rule over a Monday start");
        assert!(matches!(error.kind(), AccountErrorKind::Request(_)));
    }
    for edit in [set("FREQ=WEEKLY;BYDAY=MO"), rule("FREQ=WEEKLY;BYDAY=MO,TU")] {
        encode(edit).expect("the start is an occurrence");
    }
    // A start moved onto the pattern with the rule passes.
    let patch = EventPatch {
        start: Some(time("2026-06-02T09:00:00")),
        end: Some(time("2026-06-02T10:00:00").into()),
        recurrence: Some(set("FREQ=WEEKLY;BYDAY=TU")),
        ..Default::default()
    };
    jmap_patch_from_event_patch(
        &patch,
        &event_context_from_patch(&patch, Some(&stored)),
        operation,
    )
    .expect("moved onto the pattern");
}

/// An all-day toggle keeps the labels kept data names, so it passes the
/// move guard, unless a kept rule that read before would no longer read.
#[test]
fn an_all_day_toggle_is_refused_only_when_a_kept_rule_stops_reading() {
    let operation = AccountOperation::EventUpdate;
    let gate = |stored: &JmapCalendarEvent| {
        let mut encoded = CalendarEventPatch::default();
        encoded.show_without_time(true);
        refuse_rekeyed_overrides(&encoded, None, None, stored, operation)
    };
    let series = |until: &str| {
        stored_event(json!({
            "id": "e1",
            "start": "2026-06-01T00:00:00",
            "recurrenceRules": [{"@type": "RecurrenceRule", "frequency": "daily", "until": until}],
            "excludedDates": { "2026-06-03T00:00:00": true }
        }))
    };
    gate(&series("2026-07-01T00:00:00")).expect("a midnight cutoff and key keep their labels");
    let error = gate(&series("2026-07-01T09:00:00")).expect_err("the cutoff has no all-day form");
    assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
}

/// A start moved under a kept rule onto a date it does not select is
/// refused on `start`; one moved along the pattern passes, and so does a
/// move of a series already held off its pattern.
#[test]
fn a_start_moved_off_the_kept_rule_is_refused() {
    let series = |start: &str| {
        stored_event(json!({
            "id": "e1",
            "start": start,
            "timeZone": "Etc/UTC",
            "recurrenceRules": [{
                "@type": "RecurrenceRule",
                "frequency": "weekly",
                "byDay": [{"@type": "NDay", "day": "mo"}]
            }]
        }))
    };
    let mondays = series("2026-06-01T09:00:00");
    let error = rekey_gate(&time("2026-06-02T09:00:00Z"), None, &mondays)
        .expect_err("a Tuesday start under a Monday rule");
    assert!(
        matches!(
            error.kind(),
            AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
        ),
        "{error:?}"
    );
    rekey_gate(&time("2026-06-08T10:00:00Z"), None, &mondays).expect("the next Monday");
    rekey_gate(
        &time("2026-06-03T09:00:00Z"),
        None,
        &series("2026-06-02T09:00:00"),
    )
    .expect("a series already off its pattern");
}

#[test]
fn event_patch_clears_nullable_fields_with_null() {
    let patch = patch_with_patch_context(
        &EventPatch {
            title: Some(None),
            description: Some(None),
            location: Some(None),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect("patch");

    assert_eq!(patch.properties.get("title"), Some(&Value::Null));
    assert_eq!(patch.properties.get("description"), Some(&Value::Null));
    assert_eq!(patch.properties.get("locations"), Some(&Value::Null));
}

#[test]
fn recurrence_rule_writes_jscalendar_object() {
    let rule = jmap_recurrence_rule_from_rrule(
        "FREQ=MONTHLY;INTERVAL=2;COUNT=5;BYDAY=MO,WE;BYMONTH=6;BYMONTHDAY=2",
        None,
        false,
    )
    .expect("rrule should convert");

    assert_eq!(rule["frequency"].as_str(), Some("monthly"));
    assert_eq!(rule["interval"].as_u64(), Some(2));
    assert_eq!(rule["count"].as_u64(), Some(5));
    assert_eq!(rule["byDay"][0]["day"].as_str(), Some("mo"));
    assert_eq!(rule["byDay"][1]["day"].as_str(), Some("we"));
    // RFC 8984 section 4.3.3: byMonth is String[], byMonthDay is Int[].
    assert_eq!(rule["byMonth"][0].as_str(), Some("6"));
    assert_eq!(rule["byMonthDay"][0].as_i64(), Some(2));
}

#[test]
fn recurrence_rule_reads_rfc8984_string_by_month() {
    // RFC 8984 types byMonth as String[]; a conforming server's
    // `["12"]` must convert, and an "L"-suffixed leap month (no RRULE
    // representation) must refuse rather than silently drop.
    let rrule = rrule_from_jmap_recurrence_rule(
        &json!({
            "@type": "RecurrenceRule",
            "frequency": "yearly",
            "byMonth": ["12"],
            "byMonthDay": [24]
        }),
        "2026-12-24T18:00:00",
        false,
        Some("UTC"),
    )
    .expect("string byMonth should convert")
    .expect("rrule");
    assert_eq!(rrule, "FREQ=YEARLY;BYMONTH=12;BYMONTHDAY=24");

    // Legacy integer entries stay readable.
    let rrule = rrule_from_jmap_recurrence_rule(
        &json!({"frequency": "yearly", "byMonth": [6]}),
        "2026-06-01T09:00:00",
        false,
        None,
    )
    .expect("integer byMonth should convert")
    .expect("rrule");
    assert_eq!(rrule, "FREQ=YEARLY;BYMONTH=6");

    let leap = rrule_from_jmap_recurrence_rule(
        &json!({"frequency": "yearly", "byMonth": ["5L"]}),
        "2026-05-01T09:00:00",
        false,
        None,
    );
    assert!(leap.is_err(), "leap-month byMonth must refuse");
}

#[test]
fn recurrence_rule_reads_jscalendar_object_as_rrule() {
    let rrule = rrule_from_jmap_recurrence_rule(
        &json!({
            "frequency": "monthly",
            "interval": 1,
            "count": 3,
            "byDay": [{"day": "tu", "nthOfPeriod": 2}],
            "byMonthDay": [14]
        }),
        "2025-01-01T09:00:00",
        false,
        None,
    )
    .expect("jscalendar rule should convert")
    .expect("rrule");

    assert_eq!(
        rrule,
        "FREQ=MONTHLY;INTERVAL=1;COUNT=3;BYDAY=2TU;BYMONTHDAY=14"
    );
}

#[test]
fn zoned_jscalendar_until_writes_inclusive_utc_ical_until() {
    let rrule = rrule_from_jmap_recurrence_rule(
        &json!({
            "@type": "RecurrenceRule",
            "frequency": "daily",
            "until": "2026-06-01T09:00:00"
        }),
        "2025-01-01T09:00:00",
        false,
        Some("Europe/Oslo"),
    )
    .expect("supported rule")
    .expect("rrule");
    assert_eq!(rrule, "FREQ=DAILY;UNTIL=20260601T070000Z");
}

#[test]
fn unknown_jscalendar_recurrence_component_is_not_silently_dropped() {
    let error = rrule_from_jmap_recurrence_rule(
        &json!({
            "@type": "RecurrenceRule",
            "frequency": "daily",
            "byHour": [9]
        }),
        "2025-01-01T09:00:00",
        false,
        None,
    )
    .expect_err("unknown recurrence component must reject");
    assert_eq!(
        error,
        "JMAP recurrence rule contains an unsupported component"
    );
}

#[test]
fn an_all_day_start_is_written_as_a_jscalendar_local_datetime() {
    // Absolute wire values, not a round trip: both directions previously
    // shared a bare-DATE assumption, so a round trip proved nothing.
    assert_eq!(
        jmap_time_from_shared(&time("2026-06-02"), true, AccountOperation::EventCreate)
            .expect("writable")
            .0,
        "2026-06-02T00:00:00"
    );
    // And a conformant server's midnight LocalDateTime reads back as the
    // shared bare date.
    assert_eq!(
        shared_time_from_jmap("2026-06-02T00:00:00", true),
        "2026-06-02"
    );
    // The exclusive all-day end still lands a day out from either form.
    assert_eq!(
        end_from_start_duration("2026-06-02T00:00:00", "P1D", true, None).unwrap(),
        "2026-06-03"
    );
    assert_eq!(
        end_from_start_duration("2026-06-02", "P1D", true, None).unwrap(),
        "2026-06-03"
    );
}

#[test]
fn recurrence_only_patch_with_until_demands_the_current_event() {
    // A patch that touches nothing but the RRULE cannot supply the start
    // timezone or the all-day flag, so `update` must read them back.
    let recurrence_only = EventPatch {
        recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
            rrule: Some("FREQ=DAILY;UNTIL=20260601T070000Z".to_string()),
            ..EventRecurrence::default()
        })),
        ..EventPatch::default()
    };
    // Without that read the payload builder refuses the cutoff.
    let error = patch_with_patch_context(&recurrence_only, AccountOperation::EventUpdate)
        .expect_err("no context, no conversion");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
    ));

    // A recurrence patch with no UNTIL needs nothing extra.
    let countable = EventPatch {
        recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
            rrule: Some("FREQ=DAILY;COUNT=3".to_string()),
            ..EventRecurrence::default()
        })),
        ..EventPatch::default()
    };
    patch_with_patch_context(&countable, AccountOperation::EventUpdate)
        .expect("no cutoff to convert");
}

#[test]
fn recurrence_context_falls_back_to_the_current_event() {
    let current = JmapCalendarEvent {
        properties: serde_json::from_value(json!({
            "id": "e1",
            "start": "2025-01-01T09:00:00",
            "timeZone": "Europe/Oslo",
            "showWithoutTime": false
        }))
        .expect("event"),
    };
    let patch = EventPatch {
        recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
            rrule: Some("FREQ=DAILY;UNTIL=20260601T070000Z".to_string()),
            ..EventRecurrence::default()
        })),
        ..EventPatch::default()
    };
    let context = event_context_from_patch(&patch, Some(&current));
    assert_eq!(
        context.start.as_ref().and_then(|start| start.timezone()),
        Some("Europe/Oslo")
    );
    assert!(!context.is_all_day);

    let built = jmap_patch_from_event_patch(&patch, &context, AccountOperation::EventUpdate)
        .expect("patch");
    // 07:00 UTC is 09:00 Oslo summer wall clock; the inclusive bound holds.
    assert_eq!(
        built.properties["recurrenceRule"]["until"].as_str(),
        Some("2026-06-01T09:00:00")
    );
}

#[test]
fn typed_time_patches_own_the_wire_mode_without_a_sibling_flag() {
    for (start, end, all_day, wire_start, duration) in [
        (
            "2026-06-02",
            "2026-06-03",
            true,
            "2026-06-02T00:00:00",
            "P1D",
        ),
        (
            "2026-06-02T12:00:00",
            "2026-06-02T13:00:00",
            false,
            "2026-06-02T12:00:00",
            "PT3600S",
        ),
    ] {
        for stored_mode in [true, false] {
            let current = JmapCalendarEvent {
                properties: serde_json::from_value(json!({
                    "id": "e1", "start": "2026-06-01T00:00:00",
                    "showWithoutTime": stored_mode
                }))
                .expect("event"),
            };
            let patch = EventPatch {
                start: Some(time(start)),
                end: Some(time(end).into()),
                ..EventPatch::default()
            };
            let context = event_context_from_patch(&patch, Some(&current));
            let built =
                jmap_patch_from_event_patch(&patch, &context, AccountOperation::EventUpdate)
                    .expect("patch");
            assert_eq!(
                built.properties.get("showWithoutTime"),
                (all_day != stored_mode).then_some(&json!(all_day))
            );
            assert_eq!(built.properties["start"].as_str(), Some(wire_start));
            assert_eq!(built.properties["duration"].as_str(), Some(duration));
        }
    }
}

#[test]
fn calendar_wire_mode_changes_require_two_nonblank_bounds() {
    let operation = AccountOperation::EventUpdate;
    for stored_mode in [false, true] {
        let stored = stored_event(json!({
            "id": "e1", "start": "2026-06-01T09:00:00", "duration": "PT1H",
            "showWithoutTime": stored_mode
        }));
        let start = if stored_mode {
            "2026-06-01T09:00:00"
        } else {
            "2026-06-01"
        };
        for (start, end) in [(None, None), (Some(time(start)), Some(time("")))] {
            let patch = EventPatch {
                is_all_day: Some(!stored_mode),
                start,
                end: end.map(Into::into),
                ..Default::default()
            };
            let error = jmap_patch_from_event_patch(
                &patch,
                &event_context_from_patch(&patch, Some(&stored)),
                operation,
            )
            .expect_err("a mode change needs both bounds");
            assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
        }
        let echo = EventPatch {
            is_all_day: Some(stored_mode),
            ..Default::default()
        };
        assert!(
            jmap_patch_from_event_patch(
                &echo,
                &event_context_from_patch(&echo, Some(&stored)),
                operation,
            )
            .is_ok()
        );
    }
}

/// A weekly series in Oslo with one retitled occurrence, one moved and
/// lengthened, one answered by a single attendee, and one exclusion.
fn edited_series() -> JmapCalendarEvent {
    jmap_event(json!({
        "id": "e1",
        "uid": "series-uid",
        "calendarIds": {"cal": true},
        "title": "Shift",
        "start": "2026-06-01T09:00:00",
        "timeZone": "Europe/Oslo",
        "duration": "PT1H",
        "recurrenceRule": {"@type": "RecurrenceRule", "frequency": "weekly"},
        "participants": {
            "p1": {"@type": "Participant", "email": "a@example.test",
                "calendarAddress": "mailto:a@example.test",
                "roles": {"attendee": true}, "participationStatus": "accepted"}
        },
        "recurrenceOverrides": {
            "2026-06-08T09:00:00": {"title": "Swapped shift"},
            "2026-06-15T09:00:00": {"start": "2026-06-16T14:00:00", "duration": "PT2H"},
            "2026-06-22T09:00:00": {"participants/p1/participationStatus": "declined",
                "uid": "ignored", "recurrenceRule": null},
            "2026-06-29T09:00:00": {"excluded": true}
        }
    }))
}

/// A projected Oslo wall clock, carrying the instant the projection attaches.
fn oslo(value: &str) -> EventTime {
    EventTime::from_observed(
        shared_time_from_jmap(value, false),
        Some("Europe/Oslo".into()),
    )
    .converted(false)
    .resolved_in(&jiff::tz::TimeZone::get("Europe/Oslo").expect("tzdb knows Oslo"))
}

/// BITES the projection of patched overrides (bz bifrost#18): each edited
/// occurrence is its own event under `{native}#{key}`, inheriting the master
/// and taking the key as its start unless the patch moves it, while the
/// master keeps its rule and the exclusion. Restricted pointers are ignored.
#[test]
fn patched_overrides_project_as_occurrences_of_their_series() {
    let series = series_from_jmap(edited_series(), AccountOperation::EventsInRange)
        .expect("an edited series projects");
    assert_eq!(series.master.id.0, "e1");
    assert_eq!(series.master.title.as_deref(), Some("Shift"));
    assert!(series.master.recurrence.rrule.is_some());
    assert_eq!(
        series.master.recurrence.exdate,
        [okey("2026-06-29T09:00:00")]
    );
    assert!(series.master.recurrence.rdate.is_empty());

    let ids = series
        .instances
        .iter()
        .map(|event| event.id.0.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            "e1#2026-06-08T09:00:00",
            "e1#2026-06-15T09:00:00",
            "e1#2026-06-22T09:00:00"
        ]
    );
    for (event, key) in series.instances.iter().zip([
        "2026-06-08T09:00:00",
        "2026-06-15T09:00:00",
        "2026-06-22T09:00:00",
    ]) {
        assert_eq!(event.native_id, "e1");
        assert_eq!(event.provenance.native, "e1");
        assert_eq!(event.uid.as_deref(), Some("series-uid"));
        assert_eq!(event.recurrence.recurrence_id, Some(okey(key)));
        assert!(event.recurrence.rrule.is_none());
        assert!(event.recurrence.exdate.is_empty());
    }

    let retitled = &series.instances[0];
    assert_eq!(retitled.title.as_deref(), Some("Swapped shift"));
    assert_eq!(retitled.start, oslo("2026-06-08T09:00:00"));
    assert_eq!(retitled.end, Some(oslo("2026-06-08T10:00:00")));

    let moved = &series.instances[1];
    assert_eq!(moved.title.as_deref(), Some("Shift"));
    assert_eq!(moved.start, oslo("2026-06-16T14:00:00"));
    assert_eq!(moved.end, Some(oslo("2026-06-16T16:00:00")));

    let answered = &series.instances[2];
    assert_eq!(answered.attendees[0].status, RsvpStatus::Declined);
    assert_eq!(series.master.attendees[0].status, RsvpStatus::Accepted);
}

/// An exception that cannot be projected fails its whole series: a master
/// without it would expand a meeting back into the slot it was moved from.
#[test]
fn an_unprojectable_occurrence_fails_its_series() {
    for overrides in [
        json!({"2026-06-08T09:00:00": {"excluded": true, "title": "moved"}}),
        json!({"2026-06-08T09:00:00": {"start": null}}),
        json!({"2026-06-08T09:00:00": {"locations/none/name": "Room"}}),
        json!({"2026-06-08T09:00:00": {"title~2": "bad escape"}}),
        json!({"not-a-date": {"title": "x"}}),
        json!({"2026-06-08T09:00:00": "not an object"}),
        json!("not a map"),
    ] {
        let event = jmap_event(json!({
            "id": "e1",
            "start": "2026-06-01T09:00:00",
            "duration": "PT1H",
            "recurrenceOverrides": overrides
        }));
        let error = series_from_jmap(event, AccountOperation::EventGet)
            .expect_err("the series must fail whole");
        assert_eq!(
            *error.kind(),
            AccountErrorKind::Unsupported(AccountOperation::EventGet),
            "{overrides}"
        );
    }
    // `null` is the property's default, not a malformed map.
    let event = jmap_event(json!({
        "id": "e1",
        "start": "2026-06-01T09:00:00",
        "recurrenceOverrides": null
    }));
    assert!(series_from_jmap(event, AccountOperation::EventGet).is_ok());
}

/// A listed occurrence id reads that occurrence even when a sibling is
/// malformed; a key that names no patched occurrence is no occurrence.
#[test]
fn an_occurrence_reads_on_its_own() {
    let event = jmap_event(json!({
        "id": "e1",
        "start": "2026-06-01T09:00:00",
        "duration": "PT1H",
        "recurrenceOverrides": {
            "2026-06-08T09:00:00": {"title": "Swapped"},
            "2026-06-15T09:00:00": {"excluded": true, "title": "bad"},
            "2026-06-22T09:00:00": {"excluded": true},
            "2026-06-29T09:00:00": {}
        }
    }));
    let operation = AccountOperation::EventGet;
    let read = occurrence_from_jmap(&event, "2026-06-08T09:00:00", operation)
        .expect("readable")
        .expect("a patched occurrence");
    assert_eq!(read.id.0, "e1#2026-06-08T09:00:00");
    assert_eq!(read.title.as_deref(), Some("Swapped"));
    for absent in [
        "2026-06-22T09:00:00",
        "2026-06-29T09:00:00",
        "2026-07-06T09:00:00",
    ] {
        assert!(
            occurrence_from_jmap(&event, absent, operation)
                .expect("readable")
                .is_none()
        );
    }
    assert!(occurrence_from_jmap(&event, "2026-06-15T09:00:00", operation).is_err());
    assert_eq!(
        split_occurrence_id("e1#2026-06-08T09:00:00"),
        ("e1", Some("2026-06-08T09:00:00"))
    );
    assert_eq!(split_occurrence_id("e1"), ("e1", None));
}

#[test]
fn patch_objects_apply_by_rfc_8984_pointer_rules() {
    let apply = |patch: Value| {
        let mut target: Map<String, Value> = serde_json::from_value(json!({
            "title": "t",
            "locations": {"a/b": {"name": "x"}, "l~1": {"name": "y"}},
            "keywords": ["k"]
        }))
        .expect("target");
        let patch: Map<String, Value> = serde_json::from_value(patch).expect("patch");
        let edits = patch.iter().collect::<Vec<_>>();
        apply_patch_object(&mut target, &edits).map(|()| target)
    };
    let applied = apply(json!({
        "locations/a~1b/name": "slash",
        "locations/l~01/name": "tilde",
        "title": null,
        "description": "new"
    }))
    .expect("applies");
    assert_eq!(applied["locations"]["a/b"]["name"], "slash");
    assert_eq!(applied["locations"]["l~1"]["name"], "tilde");
    assert!(!applied.contains_key("title"));
    assert_eq!(applied["description"], "new");
    // A null leaf that is already absent is a no-op.
    assert!(apply(json!({"color": null})).is_ok());

    for refused in [
        json!({"locations/missing/name": "x"}),
        json!({"keywords/0": "y"}),
        json!({"locations/a~1b": {}, "locations/a~1b/name": "x"}),
        json!({"title~": "x"}),
    ] {
        assert!(apply(refused.clone()).is_err(), "{refused}");
    }
}

/// BITES the series-edit guard: a write that would rebase or orphan a
/// stored exception is refused, a write with no such effect passes.
#[test]
fn series_edits_that_would_undo_an_exception_are_refused() {
    let current = edited_series();
    let patch = |properties: Value| CalendarEventPatch {
        properties: serde_json::from_value(properties).expect("patch"),
    };
    for disturbing in [
        json!({"start": "2026-06-01T10:00:00"}),
        json!({"timeZone": "Europe/London"}),
        json!({"showWithoutTime": true}),
        json!({"recurrenceRule": null}),
        json!({"recurrenceOverrides": null}),
        json!({"participants": {}}),
        json!({"locations": {"x": {"name": "Room"}}}),
    ] {
        assert!(
            patch_disturbs_occurrences(&patch(disturbing.clone()), &current),
            "{disturbing}"
        );
    }
    for harmless in [
        json!({"title": "Renamed", "duration": "PT2H"}),
        json!({"start": "2026-06-01T09:00:00", "timeZone": "Europe/Oslo",
            "showWithoutTime": false, "duration": "PT90M"}),
        json!({"locations": null}),
    ] {
        assert!(
            !patch_disturbs_occurrences(&patch(harmless.clone()), &current),
            "{harmless}"
        );
    }
    // No patched occurrence, nothing to disturb.
    let plain = jmap_event(json!({
        "id": "e2",
        "start": "2026-06-01T09:00:00",
        "recurrenceOverrides": {"2026-06-08T09:00:00": {"excluded": true}}
    }));
    assert!(!patch_disturbs_occurrences(
        &patch(json!({"start": "2026-06-01T10:00:00"})),
        &plain
    ));
    // Unclassifiable override data is presumed to hold one.
    let malformed = jmap_event(json!({"id": "e3", "recurrenceOverrides": []}));
    assert!(patch_disturbs_occurrences(
        &patch(json!({"recurrenceOverrides": {}})),
        &malformed
    ));
}

/// A range page keeps a series whole: an exception moved out of the window
/// travels with its admitted master, and a master outside the window comes
/// back when an exception moved into it.
#[test]
fn a_range_admits_a_series_whole() {
    let one_off = jmap_event(json!({
        "id": "e1",
        "start": "2026-06-01T09:00:00",
        "timeZone": "Europe/Oslo",
        "duration": "PT1H",
        "recurrenceOverrides": {"2026-07-01T09:00:00": {"title": "added and edited"}}
    }));
    // The projection's own zoned times decide: each carries the instant its
    // Oslo wall clock names, so the guard can exclude a zoned row.
    let series = series_from_jmap(one_off, AccountOperation::EventsInRange).expect("series");
    let range = utc_window;
    // Only the edited addition falls in July; the whole series comes back.
    let july = range("2026-07-01T00:00:00Z", "2026-07-02T00:00:00Z");
    assert!(!july.admits(&series.master));
    assert!(range_admits_series(&july, &series));
    let august = range("2026-08-01T00:00:00Z", "2026-08-02T00:00:00Z");
    assert!(!range_admits_series(&august, &series));
}

/// BITES the update wiring of the series-edit guard: a series start change
/// over a stored exception is refused after the read and never written, a
/// duration-only change goes through pinned to the read's state.
#[tokio::test]
async fn an_update_that_would_undo_an_exception_is_refused_after_the_read() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    let error = update(
        transport.account(),
        EventId("e1".into()),
        EventPatch {
            start: Some(time("2026-06-01T10:00:00")),
            end: Some(time("2026-06-01T11:00:00").into()),
            ..Default::default()
        },
    )
    .await
    .expect_err("a rebasing edit is refused");
    assert_eq!(
        *error.kind(),
        AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
    );
    let names = |transport: &ScriptedQueryTransport| {
        transport
            .calls()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&transport), ["CalendarEvent/get"]);

    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    // The double answers no update, so the outcome is a partial response;
    // what matters is that the write was sent, and how it was guarded.
    let _ = update(
        transport.account(),
        EventId("e1".into()),
        EventPatch {
            start: Some(time("2026-06-01T09:00:00")),
            end: Some(time("2026-06-01T11:00:00").into()),
            ..Default::default()
        },
    )
    .await;
    let calls = transport.calls();
    let (_, set) = calls
        .iter()
        .find(|(name, _)| name == "CalendarEvent/set")
        .expect("written");
    assert_eq!(set["ifInState"], "s1");
}

/// A recurrence write replaces `recurrenceOverrides` and clears
/// `excludedDates` from the shared lists, so over a stored key the read had to
/// drop it is refused after the read, never sent: it would delete the
/// exclusion the reader could not carry.
#[tokio::test]
async fn a_recurrence_write_over_an_unreadable_stored_key_is_refused() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({"not a key": {"excluded": true}}));
    let error = update(
        transport.account(),
        EventId("e1".into()),
        EventPatch {
            recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
                rrule: Some("FREQ=WEEKLY".into()),
                ..EventRecurrence::default()
            })),
            ..Default::default()
        },
    )
    .await
    .expect_err("the dropped exclusion would be deleted");
    assert_eq!(
        *error.kind(),
        AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
    );
    assert!(
        transport
            .calls()
            .iter()
            .all(|(name, _)| name != "CalendarEvent/set")
    );
}

/// A listed occurrence id reads that occurrence through its master; a key
/// the series no longer holds is a locally concluded `NotFound`.
#[tokio::test]
async fn an_occurrence_id_reads_through_its_master() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    let read = get(
        transport.account(),
        EventId("e1#2026-06-08T09:00:00".into()),
    )
    .await
    .expect("the occurrence reads");
    assert_eq!(read.id.0, pq("e1#2026-06-08T09:00:00"));
    assert_eq!(read.title.as_deref(), Some("Swapped"));
    assert!(read.version.is_some());
    let (_, sent) = &transport.calls()[0];
    assert_eq!(sent["ids"], json!(["e1"]));

    let missing = get(
        transport.account(),
        EventId("e1#2026-06-15T09:00:00".into()),
    )
    .await
    .expect_err("no such occurrence");
    assert_eq!(
        *missing.kind(),
        AccountErrorKind::NotFound(bifrost_types::ResourceKind::Event)
    );
    assert!(!missing.permits_absence_inference(bifrost_types::ResourceKind::Event));
    assert_eq!(
        missing.scope(),
        Some(&bifrost_types::ErrorScope::Event {
            id: EventId(pq("e1#2026-06-15T09:00:00"))
        })
    );
}

/// The one `CalendarEvent/set` a write sent, if any.
fn sent_set(transport: &ScriptedQueryTransport) -> Option<Value> {
    transport
        .calls()
        .into_iter()
        .find(|(name, _)| name == "CalendarEvent/set")
        .map(|(_, args)| args)
}

/// BITES the occurrence write path: an edit of one occurrence replaces its
/// override entry on the master, pinned to the read, keeping what the entry
/// already patched and leaving the series alone.
#[tokio::test]
async fn an_occurrence_update_rewrites_its_override_entry() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({
            "2026-06-08T09:00:00": {"title": "Swapped", "locations": {"l1": {"name": "A"}}}
        }));
    update(
        transport.account(),
        EventId("e1#2026-06-08T09:00:00".into()),
        EventPatch {
            title: Some(Some("Retitled".into())),
            description: Some(None),
            location: Some(Some("Room 2".into())),
            ..Default::default()
        },
    )
    .await
    .expect("occurrence updated");
    let set = sent_set(&transport).expect("written");
    assert_eq!(set["ifInState"], "s1");
    let patch = set["update"]["e1"]
        .as_object()
        .expect("the master is patched");
    assert_eq!(patch.len(), 1, "{patch:?}");
    let entry = &patch["recurrenceOverrides/2026-06-08T09:00:00"];
    assert_eq!(entry["title"], "Retitled");
    // A clear stays in the entry, removing the inherited value.
    assert_eq!(entry["description"], Value::Null);
    assert_eq!(
        entry["locations"]
            .as_object()
            .expect("locations")
            .values()
            .next()
            .expect("one")["name"],
        "Room 2"
    );
    assert!(entry.get("showWithoutTime").is_none());
}

/// A time echo with a title change adds no all-day pin, and a write with
/// nothing left after echoes is a no-op after the read.
#[tokio::test]
async fn an_occurrence_echo_writes_nothing_it_did_not_change() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    let id = || EventId("e1#2026-06-08T09:00:00".into());
    let read = get(transport.account(), id()).await.expect("reads");
    update(
        transport.account(),
        id(),
        EventPatch {
            title: Some(Some("Retitled".into())),
            start: Some(read.start.clone()),
            end: read.end.clone().map(Into::into),
            attendees: Some(read.attendees.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("title updated");
    let set = sent_set(&transport).expect("written");
    let entry = &set["update"]["e1"]["recurrenceOverrides/2026-06-08T09:00:00"];
    assert_eq!(entry, &json!({"title": "Retitled"}));

    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    update(
        transport.account(),
        id(),
        EventPatch {
            attendees: Some(read.attendees.clone()),
            location: Some(read.location.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("an echo is a no-op");
    assert!(sent_set(&transport).is_none());
}

#[tokio::test]
async fn scheduling_identity_occurrence_echo() {
    let mut transport = ScriptedQueryTransport::new(Vec::new())
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    transport.event_properties.insert(
        "participants".into(),
        json!({"p1": {
            "calendarAddress": "https://CAL.example.test/a/../ada",
            "roles": {"required": true}
        }}),
    );
    let id = EventId("e1#2026-06-08T09:00:00".into());
    let mut attendees = get(transport.account(), id.clone())
        .await
        .expect("occurrence reads")
        .attendees;
    attendees[0].address = CalendarAddress::Uri("https://cal.example.test/ada".into());
    update(
        transport.account(),
        id.clone(),
        EventPatch {
            attendees: Some(attendees.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("equivalent address is an echo");

    attendees[0].name = Some("Edited name".into());
    let error = update(
        transport.account(),
        id,
        EventPatch {
            attendees: Some(attendees),
            ..Default::default()
        },
    )
    .await
    .expect_err("an invitee cannot change the organizer's attendee list");
    assert_eq!(
        *error.kind(),
        AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
    );
    assert!(sent_set(&transport).is_none());
}

fn meeting_guest() -> EventAttendee {
    EventAttendee {
        address: CalendarAddress::Email("guest@example.test".into()),
        name: None,
        kind: AttendeeKind::Unknown,
        role: AttendeeRole::Required,
        status: RsvpStatus::NeedsAction,
    }
}

#[tokio::test]
async fn meeting_scheduling_create_invites_guests_only_for_this_accounts_organizer() {
    for (organizer, guest, send) in [
        (None, true, true),
        (None, false, false),
        (Some("owner@example.test"), true, true),
        (Some("owner@example.test"), false, false),
        (Some("elsewhere@example.test"), true, false),
    ] {
        let transport = ScriptedQueryTransport::new(Vec::new())
            .with_identity("MAILTO:owner@EXAMPLE.test")
            .with_created(json!({"c0": {"id": "e1"}}));
        let mut event = create_with("2026-06-02T12:00:00Z", "2026-06-02T13:00:00Z");
        event.organizer = organizer.map(|address| EventOrganizer {
            address: CalendarAddress::Email(address.into()),
            name: None,
        });
        if guest {
            let mut attendee = meeting_guest();
            if organizer == Some("elsewhere@example.test") {
                // A copy with an existing answer would send a REPLY.
                attendee.address = CalendarAddress::Email("owner@example.test".into());
                attendee.status = RsvpStatus::Accepted;
            }
            event.attendees.push(attendee);
        }
        let created = create(transport.account(), event).await.unwrap();
        assert_eq!(created.id(), Some(&EventId(pq("e1"))));
        let set = sent_set(&transport).unwrap();
        assert_eq!(
            set["sendSchedulingMessages"], send,
            "{organizer:?}, guest={guest}"
        );
        assert_eq!(
            transport.calls().len(),
            1 + usize::from(guest && organizer.is_some())
                + usize::from(guest || organizer.is_some()),
            "an identity read, and the participant spelling asked"
        );
    }
}

#[tokio::test]
async fn meeting_scheduling_update_includes_first_invite_and_last_cancellation() {
    for (stored_guest, attendees) in [(true, vec![]), (false, vec![meeting_guest()])] {
        let mut transport = ScriptedQueryTransport::new(Vec::new()).with_origin();
        if !stored_guest {
            transport
                .event_properties
                .insert("participants".into(), Value::Null);
        }
        update(
            transport.account(),
            EventId("e1".into()),
            EventPatch {
                attendees: Some(attendees),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let set = sent_set(&transport).unwrap();
        assert_eq!(set["ifInState"], "s1");
        assert_eq!(set["sendSchedulingMessages"], true);
        assert_eq!(
            set["update"]["e1"]["participants"]
                .as_object()
                .unwrap()
                .is_empty(),
            stored_guest
        );
    }
}

#[tokio::test]
async fn meeting_scheduling_update_distinguishes_reschedules_from_personal_edits() {
    for (origin, draft, reschedule, send) in [
        (true, false, true, true),
        (true, true, true, false),
        (true, false, false, false),
        (false, false, false, false),
    ] {
        let mut transport = ScriptedQueryTransport::new(Vec::new());
        transport.is_origin = origin;
        transport
            .event_properties
            .insert("isDraft".into(), json!(draft));
        let mut patch = EventPatch {
            availability: Some(EventAvailability::Free),
            ..Default::default()
        };
        if reschedule {
            patch.start = Some(time("2026-06-01T10:00:00"));
            patch.end = Some(time("2026-06-01T11:00:00").into());
        } else if origin {
            patch.calendar_id = Some(CalendarId("other".into()));
            patch.visibility = Some(EventVisibility::Private);
            patch.start = Some(time("2026-06-01T09:00:00"));
            patch.end = Some(time("2026-06-01T10:00:00").into());
            patch.status = Some(EventStatus::Confirmed);
        }
        update(transport.account(), EventId("e1".into()), patch)
            .await
            .unwrap();
        let set = sent_set(&transport).unwrap();
        assert_eq!(set["ifInState"], "s1");
        assert_eq!(
            set["sendSchedulingMessages"], send,
            "origin={origin}, draft={draft}, reschedule={reschedule}"
        );
    }
}

#[tokio::test]
async fn attendee_kind_only_edit_on_an_occurrence_keeps_the_inherited_role() {
    let key = "2026-06-08T09:00:00";
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({key: {"title": "Extra"}}));
    let id = EventId(format!("e1#{key}"));
    let mut guests = get(transport.account(), id.clone())
        .await
        .unwrap()
        .attendees;
    guests[0].kind = AttendeeKind::Location;
    update(
        transport.account(),
        id,
        EventPatch {
            attendees: Some(guests),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let set = sent_set(&transport).unwrap();
    assert_eq!(set["sendSchedulingMessages"], true);
    assert_eq!(
        set["update"]["e1"][format!("recurrenceOverrides/{key}")],
        json!({"title": "Extra", "participants/p1/kind": "location"})
    );
}

#[tokio::test]
async fn meeting_scheduling_occurrence_uses_effective_changes() {
    let key = "2026-06-08T09:00:00";
    for (draft, start, end, send) in [
        (false, "2026-06-08T09:00:00", "2026-06-08T10:00:00", true),
        (false, "2026-06-08T11:00:00", "2026-06-08T12:00:00", false),
        (true, "2026-06-08T09:00:00", "2026-06-08T10:00:00", false),
    ] {
        let mut transport = ScriptedQueryTransport::new(Vec::new())
            .with_origin()
            .with_overrides(json!({key: {"start": "2026-06-08T11:00:00", "title": "Moved"}}));
        transport
            .event_properties
            .insert("isDraft".into(), json!(draft));
        update(
            transport.account(),
            EventId(format!("e1#{key}")),
            EventPatch {
                start: Some(time(start)),
                end: Some(time(end).into()),
                title: Some(Some("Moved".into())),
                availability: Some(EventAvailability::Free),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let set = sent_set(&transport).unwrap();
        let entry = &set["update"]["e1"][format!("recurrenceOverrides/{key}")];
        assert_eq!(entry["start"], start);
        assert_eq!(entry["freeBusyStatus"], "free");
        assert_eq!(
            set["sendSchedulingMessages"].as_bool().unwrap_or(false),
            send,
            "{set}"
        );
    }
}

#[tokio::test]
async fn meeting_scheduling_series_change_reaches_occurrence_only_guests() {
    for has_guest in [true, false] {
        let mut transport = ScriptedQueryTransport::new(Vec::new()).with_origin();
        transport
            .event_properties
            .insert("participants".into(), Value::Null);
        if has_guest {
            transport = transport.with_overrides(json!({"2026-06-08T09:00:00": {
                "participants": {"p1": {"calendarAddress": "mailto:guest@example.test"}}
            }}));
        }
        update(
            transport.account(),
            EventId("e1".into()),
            EventPatch {
                title: Some(Some("Retitled".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            sent_set(&transport).unwrap()["sendSchedulingMessages"],
            has_guest
        );
    }
}

#[tokio::test]
async fn calendar_edit_deletes_request_cancellation_only_on_the_origin() {
    let key = "2026-06-08T09:00:00";
    for (origin, draft, send) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        for id in ["e1", "e1#2026-06-08T09:00:00"] {
            let mut transport = ScriptedQueryTransport::new(Vec::new())
                .with_overrides(json!({key: {"title": "Moved"}}));
            transport.is_origin = origin;
            transport
                .event_properties
                .insert("isDraft".into(), json!(draft));
            delete(transport.account(), EventId(id.into()))
                .await
                .unwrap();
            let set = sent_set(&transport).unwrap();
            assert_eq!(set["sendSchedulingMessages"], send, "{id}");
            assert_eq!(set["ifInState"], "s1");
            if id == "e1" {
                assert_eq!(set["destroy"], json!(["e1"]));
            } else {
                assert_eq!(
                    set["update"]["e1"][format!("recurrenceOverrides/{key}")],
                    json!({"excluded": true})
                );
            }
        }
    }
}

#[tokio::test]
async fn calendar_edit_occurrence_attendees_keep_inheriting_series_answers() {
    let key = "2026-06-08T09:00:00";
    let mut transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({key: {
            "participants/p0": null,
            "participants/drop/name": "Only here",
            "participants/a~1~0/name": "Guest",
            "participants/local": {"email": "local@example.test", "roles": {"optional": true}}
        }}));
    transport.event_properties.insert("participants".into(), json!({
        "p0": {"email": "absent@example.test"},
        "a/~": {"calendarAddress": "mailto:guest@example.test", "roles": {"required": true}, "participationStatus": "accepted"},
        "drop": {"email": "drop@example.test"},
        "owner": {"roles": {"owner": true}, "email": "owner@example.test"}
    }));
    let id = EventId(format!("e1#{key}"));
    let mut list = get(transport.account(), id.clone())
        .await
        .unwrap()
        .attendees;
    list.retain(|a| {
        matches!(
            a.address.email(),
            Some("guest@example.test" | "local@example.test")
        )
    });
    for attendee in &mut list {
        if attendee.address.email() == Some("guest@example.test") {
            attendee.name = None;
            attendee.role = AttendeeRole::Informational;
        } else {
            attendee.status = RsvpStatus::Tentative;
        }
    }
    list.push(EventAttendee {
        address: CalendarAddress::Email("new@example.test".into()),
        name: None,
        kind: AttendeeKind::Unknown,
        role: AttendeeRole::Required,
        status: RsvpStatus::NeedsAction,
    });
    update(
        transport.account(),
        id.clone(),
        EventPatch {
            attendees: Some(list),
            ..Default::default()
        },
    )
    .await
    .expect("organizer edits one meeting");
    let set = sent_set(&transport).unwrap();
    assert_eq!(set["ifInState"], "s1");
    assert_eq!(set["sendSchedulingMessages"], true);
    let entry = &set["update"]["e1"][format!("recurrenceOverrides/{key}")];
    assert_eq!(
        entry["participants/p1"]["calendarAddress"],
        "mailto:new@example.test"
    );
    assert_eq!(
        entry["participants/local"]["participationStatus"],
        "tentative"
    );
    assert_eq!(
        entry["participants/a~1~0/roles"],
        json!({"informational": true})
    );
    assert_eq!(entry["participants/a~1~0/expectReply"], false);
    for pointer in [
        "participants/p0",
        "participants/drop",
        "participants/a~1~0/name",
    ] {
        assert_eq!(entry.get(pointer), Some(&Value::Null));
    }

    // Read the actual outgoing override after the series RSVP changes.
    transport.overrides = Some(json!({key: entry}));
    transport.event_properties["participants"]["a/~"]["participationStatus"] = json!("declined");
    let read = get(transport.account(), id).await.unwrap();
    assert_eq!(read.attendees.len(), 4);
    let guest = read
        .attendees
        .iter()
        .find(|a| a.address.email() == Some("guest@example.test"))
        .unwrap();
    assert_eq!(guest.status, RsvpStatus::Declined);
    assert_eq!(guest.name, None);
}

#[tokio::test]
async fn calendar_edit_first_occurrence_attendee_creates_the_missing_parent() {
    let key = "2026-06-08T09:00:00";
    let mut transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({key: {"title": "Extra"}}));
    transport
        .event_properties
        .insert("participants".into(), Value::Null);
    update(
        transport.account(),
        EventId(format!("e1#{key}")),
        EventPatch {
            attendees: Some(vec![EventAttendee {
                address: CalendarAddress::Email("first@example.test".into()),
                name: None,
                kind: AttendeeKind::Unknown,
                role: AttendeeRole::Optional,
                status: RsvpStatus::NeedsAction,
            }]),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let set = sent_set(&transport).unwrap();
    let entry = &set["update"]["e1"][format!("recurrenceOverrides/{key}")];
    assert_eq!(entry["participants"]["p0"]["email"], "first@example.test");
}

/// Deleting an occurrence excludes its key on the master; answering one
/// writes the status inside its entry and replies.
#[tokio::test]
async fn an_occurrence_delete_excludes_and_an_answer_patches_its_entry() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    let id = || EventId("e1#2026-06-08T09:00:00".into());
    delete(transport.account(), id())
        .await
        .expect("occurrence deleted");
    let set = sent_set(&transport).expect("written");
    assert_eq!(set["ifInState"], "s1");
    assert!(set.get("destroy").is_none_or(Value::is_null));
    assert_eq!(
        set["update"]["e1"],
        json!({"recurrenceOverrides/2026-06-08T09:00:00": {"excluded": true}})
    );

    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    rsvp(transport.account(), id(), RsvpStatus::Declined)
        .await
        .expect("answered");
    let set = sent_set(&transport).expect("written");
    assert_eq!(set["sendSchedulingMessages"], true);
    assert_eq!(
        set["update"]["e1"],
        json!({"recurrenceOverrides/2026-06-08T09:00:00": {
            "title": "Swapped",
            "participants/p1/participationStatus": "declined"
        }})
    );
}

/// A key the series no longer patches is a local `NotFound` for every
/// write, and a change the override cannot carry is refused unwritten.
#[tokio::test]
async fn occurrence_writes_refuse_what_they_cannot_reach() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    let gone = || EventId("e1#2026-06-15T09:00:00".into());
    let update_error = update(
        transport.account(),
        gone(),
        EventPatch {
            title: Some(Some("x".into())),
            ..Default::default()
        },
    )
    .await
    .expect_err("absent");
    let delete_error = delete(transport.account(), gone())
        .await
        .expect_err("absent");
    let rsvp_error = rsvp(transport.account(), gone(), RsvpStatus::Declined)
        .await
        .expect_err("absent");
    for error in [update_error, delete_error, rsvp_error] {
        assert_eq!(
            *error.kind(),
            AccountErrorKind::NotFound(bifrost_types::ResourceKind::Event)
        );
        assert_eq!(
            error.scope(),
            Some(&bifrost_types::ErrorScope::Event {
                id: EventId(pq(&gone().0))
            })
        );
    }
    let id = || EventId("e1#2026-06-08T09:00:00".into());
    for patch in [
        EventPatch {
            calendar_id: Some(bifrost_types::CalendarId("other".into())),
            ..Default::default()
        },
        EventPatch {
            attendees: Some(Vec::new()),
            ..Default::default()
        },
        EventPatch {
            recurrence: Some(RecurrenceEdit::Clear),
            ..Default::default()
        },
    ] {
        let error = update(transport.account(), id(), patch)
            .await
            .expect_err("refused");
        assert_eq!(
            *error.kind(),
            AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
        );
    }
    assert!(sent_set(&transport).is_none());
}

#[test]
fn override_edits_compose_by_pointer() {
    let map = |value: Value| -> Map<String, Value> { serde_json::from_value(value).expect("map") };
    let entry = map(json!({
        "participants": {"p1": {"participationStatus": "accepted", "name": "A"}},
        "locations/l1/name": "Old",
        "title": "T"
    }));
    let composed = compose_override(
        &entry,
        &map(json!({
            "participants/p1/participationStatus": "declined",
            "participants/p1/name": null,
            "locations": null,
            "title": "U",
            "description": null
        })),
    )
    .expect("composes");
    assert_eq!(
        Value::Object(composed),
        json!({
            "participants": {"p1": {"participationStatus": "declined"}},
            "locations": null,
            "title": "U",
            "description": null
        })
    );
    assert!(
        compose_override(
            &map(json!({"participants": {}})),
            &map(json!({"participants/p9": {"name": "x"}}))
        )
        .is_ok()
    );
    assert!(
        compose_override(
            &map(json!({"participants": {}})),
            &map(json!({"participants/p9/roles/owner": true}))
        )
        .is_err()
    );
}

/// A recurrence copied from an incomplete read carries only the dates the
/// read could keep; replaying it would rewrite the series without the rest,
/// so it is refused before the snapshot read. The same schedule built whole
/// goes on to the read.
#[tokio::test]
async fn an_incomplete_recurrence_write_is_refused_before_io() {
    let transport = ScriptedQueryTransport::new(Vec::new());
    let recurrence = |incomplete| EventRecurrence {
        rrule: Some("FREQ=DAILY".to_string()),
        exdate: vec![okey("2026-06-04T12:00:00")],
        incomplete,
        ..EventRecurrence::default()
    };
    let error = update(
        transport.account(),
        EventId("e1".into()),
        EventPatch {
            recurrence: Some(RecurrenceEdit::Set(recurrence(true))),
            ..Default::default()
        },
    )
    .await
    .expect_err("partial copy refused");
    assert_eq!(
        *error.kind(),
        AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
    );
    assert!(transport.calls().is_empty());
    // Whole, the same write goes on to the snapshot read; its outcome is not
    // what this pins.
    let _ = update(
        transport.account(),
        EventId("e1".into()),
        EventPatch {
            recurrence: Some(RecurrenceEdit::Set(recurrence(false))),
            ..Default::default()
        },
    )
    .await;
    assert!(!transport.calls().is_empty());
}

/// A create copied from a read marked `incomplete` is refused before any
/// I/O, with a rule or with nothing at all.
#[tokio::test]
async fn an_incomplete_recurrence_create_is_refused_before_io() {
    for rrule in [Some("FREQ=DAILY".to_string()), None] {
        let transport = ScriptedQueryTransport::new(Vec::new());
        let mut event = create_with("2026-06-02T12:00:00Z", "2026-06-02T13:00:00Z");
        event.recurrence = EventRecurrence {
            rrule,
            incomplete: true,
            ..EventRecurrence::default()
        };
        let error = create(transport.account(), event)
            .await
            .expect_err("partial copy refused");
        assert_eq!(
            *error.kind(),
            AccountErrorKind::Unsupported(AccountOperation::EventCreate)
        );
        assert!(transport.calls().is_empty());
    }
}

fn jmap_event(properties: Value) -> JmapCalendarEvent {
    JmapCalendarEvent {
        properties: serde_json::from_value(properties).expect("event"),
    }
}

/// One unrepresentable event must cost its own row and nothing else,
/// and every submitted id the server answered in neither `list` nor
/// `notFound` must reach `failed_ids` rather than vanish - absence
/// from `items` reads as a deletion downstream.
#[test]
fn unconvertible_and_unanswered_event_ids_ride_failed_ids() {
    let hydrated = reconcile_events(
        vec![
            "e0".to_string(),
            "e1".to_string(),
            "e2".to_string(),
            "e3".to_string(),
            "e4".to_string(),
        ],
        &[CalendarEventId::new("e0")],
        vec![
            jmap_event(json!({
                "id": "e1",
                "start": "2026-06-01T09:00:00",
                "duration": "PT1H"
            })),
            // Refused by `series_from_jmap`: an override that both
            // excludes and edits its occurrence is malformed.
            jmap_event(json!({
                "id": "e2",
                "start": "2026-06-01T09:00:00",
                "duration": "PT1H",
                "recurrenceOverrides": {
                    "2026-06-03T09:00:00": {"excluded": true, "title": "moved"}
                }
            })),
            jmap_event(json!({
                "id": "e4",
                "start": "2026-06-01T09:00:00",
                "duration": "PT1\u{e9}"
            })),
        ],
        None,
        AccountOperation::EventSearch,
    );

    assert_eq!(hydrated.series.len(), 1);
    assert_eq!(hydrated.series[0].master.id.0, "e1");
    let mut failed_ids = hydrated.failed_ids;
    failed_ids.sort();
    assert_eq!(
        failed_ids,
        vec![
            "e0".to_string(),
            "e2".to_string(),
            "e3".to_string(),
            "e4".to_string()
        ]
    );
}

/// A declared `notFound` id and an id the answer simply omitted are
/// the same loss, and must not be counted twice when they overlap.
#[test]
fn a_not_found_event_id_is_reported_once() {
    let hydrated = reconcile_events(
        vec!["e0".to_string()],
        &[CalendarEventId::new("e0")],
        Vec::new(),
        Some("cal"),
        AccountOperation::EventsInRange,
    );
    assert!(hydrated.series.is_empty());
    assert_eq!(hydrated.failed_ids, vec!["e0".to_string()]);
}

/// BITES the scoped projection. An event in calendars `a` and `b` walked in
/// `b` is shown in `b` (the old lexically-first pick said `a`); one that left
/// `b` after the query is out of the view; one with no usable membership is
/// a hydration failure, not a move.
#[test]
fn a_scoped_walk_projects_its_own_calendar_and_rechecks_membership() {
    let event = |id: &str, calendars: Value| {
        jmap_event(json!({
            "id": id,
            "calendarIds": calendars,
            "start": "2026-06-01T09:00:00",
            "duration": "PT1H"
        }))
    };
    let hydrated = reconcile_events(
        ["both", "moved", "empty", "malformed", "false-member"]
            .map(str::to_string)
            .to_vec(),
        &[],
        vec![
            event("both", json!({"a": true, "b": true})),
            event("moved", json!({"a": true})),
            event("empty", json!({})),
            event("malformed", json!({"b": false})),
            // Not a move out of `b`: a `false` member is malformed.
            event("false-member", json!({"a": true, "b": false})),
        ],
        Some("b"),
        AccountOperation::EventSearch,
    );
    assert_eq!(hydrated.series.len(), 1);
    assert_eq!(hydrated.series[0].master.id.0, "both");
    assert_eq!(hydrated.series[0].master.calendar_id.0, "b");
    assert_eq!(
        hydrated.series[0]
            .master
            .provenance
            .calendar_native
            .as_deref(),
        Some("b")
    );
    let mut failed_ids = hydrated.failed_ids;
    failed_ids.sort();
    assert_eq!(
        failed_ids,
        ["empty", "false-member", "malformed"].map(str::to_string)
    );
}

#[test]
fn recurrence_patch_clears_or_writes_recurrence_rules() {
    let singular = stored_event(json!({"recurrenceRule": {"frequency": "daily"}}));
    let patch = EventPatch {
        recurrence: Some(RecurrenceEdit::Clear),
        ..EventPatch::default()
    };
    let clear = jmap_patch_from_event_patch(
        &patch,
        &event_context_from_patch(&patch, Some(&singular)),
        AccountOperation::EventUpdate,
    )
    .expect("patch");
    assert_eq!(clear.properties.get("recurrenceRule"), Some(&Value::Null));
    assert_eq!(
        clear.properties.get("recurrenceOverrides"),
        Some(&Value::Null)
    );

    let legacy = stored_event(json!({"recurrenceRules": [{"frequency": "daily"}]}));
    let patch = EventPatch {
        recurrence: Some(RecurrenceEdit::Clear),
        ..EventPatch::default()
    };
    let clear_legacy = jmap_patch_from_event_patch(
        &patch,
        &event_context_from_patch(&patch, Some(&legacy)),
        AccountOperation::EventUpdate,
    )
    .expect("legacy clear");
    assert_eq!(
        clear_legacy.properties.get("recurrenceRules"),
        Some(&Value::Null)
    );
    assert!(!clear_legacy.properties.contains_key("recurrenceRule"));

    // A recurrence read back with no rule and no dates and copied into a
    // patch writes no schedule: nothing recurrence-shaped reaches the wire.
    let copied = patch_with_patch_context(
        &EventPatch {
            recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
                incomplete: true,
                ..EventRecurrence::default()
            })),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect("patch");
    assert_eq!(copied.properties.get("recurrenceRule"), None);
    assert_eq!(copied.properties.get("recurrenceOverrides"), None);

    let write = patch_with_patch_context(
        &EventPatch {
            recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
                rrule: Some("FREQ=DAILY;COUNT=2".to_string()),
                rdate: vec![okey("2026-06-03T12:00:00").into()],
                exdate: vec![okey("2026-06-04T12:00:00")],
                recurrence_id: None,
                incomplete: false,
            })),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect("patch");
    // Nothing is stored under `excludedDates`, and a server that does not
    // know the property would refuse the edit over a null.
    assert!(!write.properties.contains_key("excludedDates"));
    // The read folds a stored `excludedDates` into `exdate`, so a replacement
    // clears it rather than leave a removed exclusion in force.
    let excluding = stored_event(json!({
        "recurrenceRule": {"frequency": "daily"},
        "excludedDates": {"2026-06-05T12:00:00": true}
    }));
    let replace = EventPatch {
        recurrence: Some(RecurrenceEdit::Set(EventRecurrence {
            rrule: Some("FREQ=DAILY;COUNT=2".to_string()),
            ..EventRecurrence::default()
        })),
        ..EventPatch::default()
    };
    for patch in [&patch, &replace] {
        let over = jmap_patch_from_event_patch(
            patch,
            &event_context_from_patch(patch, Some(&excluding)),
            AccountOperation::EventUpdate,
        )
        .expect("a recurrence edit over stored exclusions");
        assert_eq!(over.properties.get("excludedDates"), Some(&Value::Null));
    }
    let rule = &write.properties["recurrenceRule"];
    assert_eq!(rule["frequency"].as_str(), Some("daily"));
    assert_eq!(rule["count"].as_u64(), Some(2));
    assert_eq!(
        write.properties["recurrenceOverrides"]["2026-06-03T12:00:00"],
        json!({})
    );
    assert_eq!(
        write.properties["recurrenceOverrides"]["2026-06-04T12:00:00"]["excluded"].as_bool(),
        Some(true)
    );
}

/// The payload builders must reject a failed RRULE conversion on their
/// own, not clear or drop the recurrence. The callers validate first,
/// but an invariant that holds only by call order is not a guard: a
/// future caller that built a payload without validating would have
/// silently erased (patch) or omitted (create) the recurrence.
#[test]
fn payload_builders_reject_a_failed_rrule_conversion_instead_of_clearing() {
    let bad_recurrence = EventRecurrence {
        rrule: Some("FREQ=DAILY;BYHOUR=9".to_string()),
        ..EventRecurrence::default()
    };

    let error = patch_with_patch_context(
        &EventPatch {
            recurrence: Some(RecurrenceEdit::Set(bad_recurrence.clone())),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect_err("a failed conversion must not become a clear");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
    ));

    // An explicit clear still clears.
    let patch = EventPatch {
        recurrence: Some(RecurrenceEdit::Clear),
        ..EventPatch::default()
    };
    let singular = stored_event(json!({"recurrenceRule": {"frequency": "daily"}}));
    let clear = jmap_patch_from_event_patch(
        &patch,
        &event_context_from_patch(&patch, Some(&singular)),
        AccountOperation::EventUpdate,
    )
    .expect("clearing patch");
    assert_eq!(clear.properties.get("recurrenceRule"), Some(&Value::Null));

    let error = jmap_create_from_event(
        &EventCreate {
            calendar_id: CalendarId("cal".to_string()),
            title: None,
            description: None,
            location: None,
            // On the rule's hour, so only the unmappable part refuses it.
            start: time("2026-06-02T09:00:00Z"),
            end: time("2026-06-02T10:00:00Z").into(),
            status: EventStatus::Confirmed,
            availability: EventAvailability::Busy,
            visibility: EventVisibility::Default,
            organizer: None,
            attendees: Vec::new(),
            recurrence: bad_recurrence,
        },
        AccountOperation::EventCreate,
    )
    .expect_err("a failed conversion must not become an omission");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventCreate)
    ));
}

/// JSCalendar keeps the organizer in the same `participants` map as the
/// attendees, so a whole-map attendee write must carry the owner entries
/// over or the patch silently deletes the organizer from the event.
/// Driven through the whole path `update` takes - the fetch decision,
/// the context extraction, and the patch builder - so an ablation of
/// any one stage fails it.
#[test]
fn an_attendee_patch_preserves_the_owner_participant() {
    let current = JmapCalendarEvent {
        properties: serde_json::from_value(json!({
            "id": "e1",
            "start": "2026-06-01T09:00:00",
            "participants": {
                "owner": {
                    "@type": "Participant",
                    "email": "owner@example.test",
                    "roles": {"owner": true}
                },
                "x1": {
                    "@type": "Participant",
                    "email": "old@example.test",
                    "roles": {"attendee": true}
                }
            }
        }))
        .expect("event"),
    };
    let patch = EventPatch {
        attendees: Some(vec![EventAttendee {
            address: CalendarAddress::Email("a@example.test".to_string()),
            name: None,
            kind: AttendeeKind::Unknown,
            role: AttendeeRole::Required,
            status: RsvpStatus::NeedsAction,
        }]),
        ..EventPatch::default()
    };
    let context = event_context_from_patch(&patch, Some(&current));
    let built = jmap_patch_from_event_patch(&patch, &context, AccountOperation::EventUpdate)
        .expect("patch");
    let participants = built.properties["participants"]
        .as_object()
        .expect("participants map");

    assert_eq!(
        participants["owner"]["email"].as_str(),
        Some("owner@example.test"),
        "the owner participant survives an attendee write"
    );
    assert_eq!(
        participants["owner"]["roles"]["owner"].as_bool(),
        Some(true)
    );
    assert_eq!(participants["p0"]["email"].as_str(), Some("a@example.test"));
    assert_eq!(
        participants.len(),
        2,
        "non-owner participants are replaced by the new attendee list"
    );
}

/// The read path surfaces an owner without attendance roles as a `Chair`, so a
/// read-modify-write of the attendee list includes the organizer's
/// email. That entry must update the kept owner participant in place -
/// keeping its owner role and key - rather than duplicating it or
/// demoting it to a plain chair.
#[test]
fn an_attendee_matching_the_owner_updates_it_in_place() {
    let owners: Map<String, Value> = serde_json::from_value(json!({
        "owner": {
            "@type": "Participant",
            "email": "owner@example.test",
            "roles": {"owner": true},
            "participationStatus": "needs-action"
        }
    }))
    .expect("owners");

    let merged = reconcile_participants(
        Some(&owners),
        &[EventAttendee {
            address: CalendarAddress::Email("Owner@Example.Test".to_string()),
            name: Some("The Owner".to_string()),
            kind: AttendeeKind::Unknown,
            role: AttendeeRole::Chair,
            status: RsvpStatus::Accepted,
        }],
    )
    .expect("participants");

    assert_eq!(merged.len(), 1, "no duplicate participant for the owner");
    assert_eq!(merged["owner"]["roles"]["owner"].as_bool(), Some(true));
    assert_eq!(
        merged["owner"]["participationStatus"].as_str(),
        Some("accepted")
    );
    assert_eq!(merged["owner"]["name"].as_str(), Some("The Owner"));
}

/// Fresh attendee keys must never collide with a kept owner key, even
/// when the server happened to store its owner participant under the
/// same `p{n}` shape the attendee writer mints.
#[test]
fn fresh_attendee_keys_skip_a_colliding_owner_key() {
    let owners: Map<String, Value> = serde_json::from_value(json!({
        "p0": {
            "@type": "Participant",
            "email": "owner@example.test",
            "roles": {"owner": true}
        }
    }))
    .expect("owners");

    let merged = reconcile_participants(
        Some(&owners),
        &[EventAttendee {
            address: CalendarAddress::Email("a@example.test".to_string()),
            name: None,
            kind: AttendeeKind::Unknown,
            role: AttendeeRole::Required,
            status: RsvpStatus::NeedsAction,
        }],
    )
    .expect("participants");

    assert_eq!(merged.len(), 2);
    assert_eq!(
        merged["p0"]["email"].as_str(),
        Some("owner@example.test"),
        "the owner keeps its key"
    );
    assert_eq!(merged["p1"]["email"].as_str(), Some("a@example.test"));
}

#[test]
fn calendar_wire_attendee_patch_preserves_scheduling_identity_and_provider_fields() {
    let event = stored_event(json!({
        "id": "e1",
        "participants": {
            "p0": {"email": "removed@example.test"},
            "p1": {
                "email": "a@example.test",
                "calendarAddress": "mailto:scheduler@example.test",
                "roles": {"attendee": true},
                "expectReply": false,
                "participationStatus": "accepted",
                "delegatedFrom": {"p9": true}
            },
            "p9": {"calendarAddress": "urn:example:delegate"}
        }
    }));
    let patch = EventPatch {
        attendees: Some(vec![
            EventAttendee {
                address: CalendarAddress::Email("new@example.test".into()),
                name: None,
                kind: AttendeeKind::Unknown,
                role: AttendeeRole::Required,
                status: RsvpStatus::NeedsAction,
            },
            // p1 is scheduled at its calendarAddress, which is the identity
            // it projects as; its contact email is not.
            EventAttendee {
                address: CalendarAddress::Email("scheduler@example.test".into()),
                name: Some("A".into()),
                kind: AttendeeKind::Unknown,
                role: AttendeeRole::Optional,
                status: RsvpStatus::Tentative,
            },
            // p9 projects as a URI attendee; listing it unchanged keeps it.
            EventAttendee {
                address: CalendarAddress::Uri("urn:example:delegate".into()),
                name: None,
                kind: AttendeeKind::Unknown,
                role: AttendeeRole::Unknown,
                status: RsvpStatus::NeedsAction,
            },
        ]),
        ..Default::default()
    };
    let encoded = jmap_patch_from_event_patch(
        &patch,
        &event_context_from_patch(&patch, Some(&event)),
        AccountOperation::EventUpdate,
    )
    .expect("attendee patch");
    let participants = encoded.properties["participants"].as_object().unwrap();
    assert!(!participants.contains_key("p0"));
    assert_eq!(participants["p2"]["email"], "new@example.test");
    assert_eq!(
        participants["p2"]["calendarAddress"],
        "mailto:new@example.test"
    );
    assert_eq!(participants["p1"]["name"], "A");
    assert_eq!(participants["p1"]["roles"], json!({"optional": true}));
    assert_eq!(participants["p1"]["participationStatus"], "tentative");
    assert_eq!(
        participants["p1"]["calendarAddress"],
        "mailto:scheduler@example.test"
    );
    assert_eq!(participants["p1"]["expectReply"], false);
    assert_eq!(participants["p1"]["delegatedFrom"], json!({"p9": true}));
    assert_eq!(participants["p9"], event.participants().unwrap()["p9"]);
    assert_eq!(participants.len(), 3);
    let rsvp = jmap_rsvp_patch_from_participants(
        Some(participants),
        &["mailto:scheduler@example.test".into()],
        RsvpStatus::Declined,
    )
    .expect("stored scheduling address still resolves");
    assert_eq!(
        rsvp.properties["participants/p1/participationStatus"],
        "declined"
    );
}

#[tokio::test]
async fn series_attendee_edit_preserves_missing_status() {
    let mut transport = ScriptedQueryTransport::new(Vec::new()).with_origin();
    transport.event_properties.insert(
        "participants".into(),
        json!({
            "p1": {"email": "retained@example.test", "roles": {"attendee": true}},
            "p2": {"email": "edited@example.test", "roles": {"attendee": true},
                   "participationStatus": "accepted"}
        }),
    );
    let id = EventId("one".into());
    let mut projected = get(transport.account(), id.clone())
        .await
        .unwrap()
        .attendees;
    assert_eq!(projected[0].status, RsvpStatus::NeedsAction);
    projected[1].name = Some("Guest".into());
    update(
        transport.account(),
        id.clone(),
        EventPatch {
            attendees: Some(projected.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("edit with an unchanged missing status");
    let set = sent_set(&transport).expect("attendee edit sent");
    let participants = &set["update"]["one"]["participants"];
    assert!(
        !participants["p1"]
            .as_object()
            .unwrap()
            .contains_key("participationStatus")
    );
    assert_eq!(participants["p2"]["name"], "Guest");
    assert_eq!(participants["p2"]["participationStatus"], "accepted");

    let mut new_attendee = projected[0].clone();
    new_attendee.address = CalendarAddress::Email("new@example.test".into());
    new_attendee.status = RsvpStatus::Unknown;
    let mut changed_status = projected[1].clone();
    changed_status.status = RsvpStatus::Unknown;
    for attendee in [new_attendee, changed_status] {
        let error = update(
            transport.account(),
            id.clone(),
            EventPatch {
                attendees: Some(vec![attendee]),
                ..Default::default()
            },
        )
        .await
        .expect_err("unknown status cannot be authored");
        assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
    }
    assert_eq!(
        transport
            .calls()
            .iter()
            .filter(|(name, _)| name == "CalendarEvent/set")
            .count(),
        1
    );
}

#[test]
fn series_attendee_edit_preserves_missing_role() {
    for roles in [None, Some(json!({"attendee": false, "extension": false}))] {
        let mut stored = Map::new();
        let mut retained = json!({"email": "retained@example.test"});
        if let Some(roles) = roles {
            retained["roles"] = roles;
        }
        stored.insert("p1".into(), retained);
        stored.insert(
            "p2".into(),
            json!({"email": "edited@example.test", "roles": {"attendee": true}}),
        );
        let mut projected = attendees(Some(&stored)).unwrap();
        assert_eq!(projected[0].role, AttendeeRole::Unknown);
        projected[1].name = Some("Guest".into());

        let edited = reconcile_participants(Some(&stored), &projected).unwrap();
        assert_eq!(edited["p1"], stored["p1"]);
        assert_eq!(edited["p2"]["name"], "Guest");

        projected[0].address = CalendarAddress::Email("new@example.test".into());
        projected[0].status = RsvpStatus::NeedsAction;
        assert_eq!(
            reconcile_participants(Some(&stored), &projected),
            Err("JMAP cannot serialize an unknown attendee role")
        );

        projected.remove(0);
        projected[0].role = AttendeeRole::Unknown;
        assert_eq!(
            reconcile_participants(Some(&stored), &projected),
            Err("JMAP cannot serialize an unknown attendee role")
        );
    }
}

#[test]
fn mailto_only_attendees_project_and_can_be_edited_or_removed() {
    let stored = serde_json::from_value(json!({
        "attendee": {
            "calendarAddress": "MAILTO:guest%2Btag@example.test",
            "roles": {"attendee": true},
            "participationStatus": "accepted"
        },
        "owner": {
            "email": null,
            "calendarAddress": "mailto:chair@example.test",
            "roles": {"owner": true}
        },
        "delegate": {"calendarAddress": "urn:example:delegate"},
        "invalid": {"calendarAddress": "mailto:a%0A@example.test"}
    }))
    .unwrap();
    let mut projected = attendees(Some(&stored)).unwrap();
    assert_eq!(projected.len(), 3);
    assert_eq!(
        projected[0].address,
        CalendarAddress::Email("guest+tag@example.test".into())
    );
    assert_eq!(projected[0].status, RsvpStatus::Accepted);
    // The stored map iterates in key order: attendee, delegate, owner.
    assert_eq!(
        projected[2].address,
        CalendarAddress::Email("chair@example.test".into())
    );
    assert_eq!(
        projected[1].address,
        CalendarAddress::Uri("urn:example:delegate".into())
    );

    projected[0].name = Some("Guest".into());
    let edited = reconcile_participants(Some(&stored), &projected).unwrap();
    assert_eq!(edited.len(), stored.len());
    assert_eq!(edited["attendee"]["name"], "Guest");
    assert_eq!(
        edited["attendee"]["calendarAddress"],
        stored["attendee"]["calendarAddress"]
    );
    assert_eq!(edited["delegate"], stored["delegate"]);

    projected.remove(0);
    let edited = reconcile_participants(Some(&stored), &projected).unwrap();
    assert!(!edited.contains_key("attendee"));
    assert_eq!(edited["owner"], stored["owner"]);
    assert_eq!(edited["delegate"], stored["delegate"]);
    assert_eq!(edited["invalid"], stored["invalid"]);
}

/// A participant scheduled at a non-mailto URI is an attendee an Outlook
/// user sees and can remove, matched by that URI even when it also carries a
/// contact email; two such participants sharing one contact email stay
/// distinct, and a new URI attendee is written without inventing an email.
#[test]
fn uri_attendees_project_by_scheduling_address_and_are_editable() {
    let stored: Map<String, Value> = serde_json::from_value(json!({
        "r1": {
            "calendarAddress": "urn:uuid:room-1",
            "email": "office@example.test",
            "name": "Room 1",
            "roles": {"attendee": true},
            "participationStatus": "accepted",
            "x-kept": true
        },
        "r2": {
            "calendarAddress": "urn:uuid:room-2",
            "email": "office@example.test",
            "roles": {"attendee": true},
            "participationStatus": "tentative"
        }
    }))
    .unwrap();
    let mut projected = attendees(Some(&stored)).unwrap();
    assert_eq!(
        projected
            .iter()
            .map(|a| a.address.clone())
            .collect::<Vec<_>>(),
        [
            CalendarAddress::Uri("urn:uuid:room-1".into()),
            CalendarAddress::Uri("urn:uuid:room-2".into()),
        ]
    );
    assert_eq!(projected[0].name.as_deref(), Some("Room 1"));

    projected[0].name = Some("Big room".into());
    projected.remove(1);
    let edited = reconcile_participants(Some(&stored), &projected).unwrap();
    assert_eq!(edited.len(), 1);
    assert_eq!(edited["r1"]["name"], "Big room");
    assert_eq!(edited["r1"]["email"], "office@example.test");
    assert_eq!(edited["r1"]["x-kept"], true);

    projected.push(EventAttendee {
        address: CalendarAddress::Uri("sip:desk@example.test".into()),
        name: None,
        kind: AttendeeKind::Unknown,
        role: AttendeeRole::Required,
        status: RsvpStatus::NeedsAction,
    });
    let edited = reconcile_participants(Some(&stored), &projected).unwrap();
    let added = edited["p0"].as_object().unwrap();
    assert_eq!(added["calendarAddress"], "sip:desk@example.test");
    assert!(!added.contains_key("email"));

    projected[1].address = CalendarAddress::Uri("sip:bad address".into());
    assert!(reconcile_participants(Some(&stored), &projected).is_err());
}

/// A URI participant whose role the shared model cannot carry stays out of
/// the projection and survives an attendee edit, instead of failing the read;
/// a participant with a malformed calendarAddress is never matched by its
/// contact email.
#[test]
fn unprojectable_uri_and_malformed_address_participants_are_kept_aside() {
    let stored: Map<String, Value> = serde_json::from_value(json!({
        "odd": {"calendarAddress": "urn:uuid:odd", "roles": {"example.test:observer": true}},
        "bad": {"calendarAddress": 7, "email": "bad@example.test",
                "roles": {"attendee": true}}
    }))
    .unwrap();
    assert!(attendees(Some(&stored)).unwrap().is_empty());
    let added = EventAttendee {
        address: CalendarAddress::Email("bad@example.test".into()),
        name: None,
        kind: AttendeeKind::Unknown,
        role: AttendeeRole::Required,
        status: RsvpStatus::NeedsAction,
    };
    let edited = reconcile_participants(Some(&stored), &[added]).unwrap();
    assert_eq!(edited["odd"], stored["odd"]);
    assert_eq!(edited["bad"], stored["bad"]);
    assert_eq!(edited["p0"]["calendarAddress"], "mailto:bad@example.test");
    assert_eq!(edited.len(), 3);
}

#[test]
fn recurrence_validation_rejects_unsupported_rrule_parts() {
    let recurrence = EventRecurrence {
        rrule: Some("FREQ=DAILY;BYHOUR=9".to_string()),
        rdate: Vec::new(),
        exdate: Vec::new(),
        recurrence_id: None,
        incomplete: false,
    };

    let create =
        validate_shared_recurrence(&recurrence, None, false, AccountOperation::EventCreate)
            .expect_err("unsupported create recurrence should fail");
    assert!(matches!(
        create.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventCreate)
    ));

    let update =
        validate_shared_recurrence(&recurrence, None, false, AccountOperation::EventUpdate)
            .expect_err("unsupported update recurrence should fail");
    assert!(matches!(
        update.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
    ));
}

#[test]
fn recurrence_overrides_read_simple_rdate_and_exdate() {
    let event = jmap_event(json!({
        "id": "e1",
        "recurrenceOverrides": {
            "2026-06-03T12:00:00": {},
            "2026-06-04T12:00:00": {"excluded": true},
            // Only ignored members: still an unmodified added occurrence.
            "2026-06-05T12:00:00": {"excluded": false, "uid": "x"}
        }
    }));
    let classified = classify_overrides(&event).expect("representable overrides");

    assert_eq!(
        classified.rdate,
        vec![
            okey("2026-06-03T12:00:00").into(),
            okey("2026-06-05T12:00:00").into()
        ]
    );
    assert_eq!(classified.exdate, vec![okey("2026-06-04T12:00:00")]);
    assert!(classified.patched.is_empty());
    assert!(!classified.incomplete);
}

/// On an all-day series a midnight override key is the shared bare date, and
/// writes back as midnight; `excludedDates` naming the same day as an excluded
/// override is one exclusion. A key that is no LocalDateTime is dropped and
/// marks the recurrence incomplete rather than failing the series.
#[test]
fn all_day_override_keys_are_dates_and_bad_keys_mark_the_series_incomplete() {
    let event = jmap_event(json!({
        "id": "e1",
        "start": "2026-06-02T00:00:00",
        "showWithoutTime": true,
        "duration": "P1D",
        "recurrenceRules": [{"@type": "RecurrenceRule", "frequency": "daily"}],
        "recurrenceOverrides": {
            "2026-06-03T00:00:00": {"excluded": true},
            "not a key": {"excluded": true}
        },
        "excludedDates": {"2026-06-03T00:00:00": true, "2026-06-04T00:00:00": true}
    }));
    let master = event_from_jmap(event, AccountOperation::EventGet).expect("projects");
    assert_eq!(
        master.recurrence.exdate,
        [okey("2026-06-03"), okey("2026-06-04")]
    );
    assert!(master.recurrence.incomplete);
    let start = EventTime::parse("2026-06-02", None).unwrap();
    let written = recurrence_overrides_from_shared(
        &master.recurrence,
        Some(&start),
        AccountOperation::EventUpdate,
    )
    .expect("writes");
    assert_eq!(
        Value::Object(written),
        json!({
            "2026-06-03T00:00:00": {"excluded": true},
            "2026-06-04T00:00:00": {"excluded": true},
        })
    );
}

/// A gap time and the time after the gap name one instant: two such keys
/// mark the recurrence incomplete.
#[test]
fn aliased_gap_keys_mark_the_series_incomplete() {
    let event = jmap_event(json!({
        "id": "e1",
        "start": "2026-03-28T02:30:00",
        "timeZone": "Europe/Oslo",
        "recurrenceRules": [{"@type": "RecurrenceRule", "frequency": "daily"}],
        "recurrenceOverrides": {
            "2026-03-29T02:30:00": {},
            "2026-03-29T03:30:00": {"excluded": true}
        }
    }));
    let master = event_from_jmap(event, AccountOperation::EventGet).expect("projects");
    assert!(master.recurrence.incomplete);
    // An edited occurrence's key collides the same way.
    let event = jmap_event(json!({
        "id": "e1",
        "start": "2026-03-28T02:30:00",
        "timeZone": "Europe/Oslo",
        "recurrenceRules": [{"@type": "RecurrenceRule", "frequency": "daily"}],
        "recurrenceOverrides": {
            "2026-03-29T02:30:00": {"title": "Moved"},
            "2026-03-29T03:30:00": {"excluded": true}
        }
    }));
    let series = series_from_jmap(event, AccountOperation::EventGet).expect("projects");
    assert!(series.master.recurrence.incomplete);
}

#[test]
fn alerts_project_offset_and_absolute_reminders() {
    let alerts = serde_json::from_value(json!({
        "a1": {
            "@type": "Alert",
            "trigger": {
                "@type": "OffsetTrigger",
                "offset": "-PT15M"
            },
            "action": "display"
        },
        "a2": {
            "@type": "Alert",
            "trigger": {
                "@type": "OffsetTrigger",
                "offset": "PT5M",
                "relativeTo": "end"
            },
            "action": "email"
        },
        "a3": {
            "@type": "Alert",
            "trigger": {
                "@type": "AbsoluteTrigger",
                "when": "2026-06-02T11:00:00Z"
            }
        }
    }))
    .expect("alerts");

    let reminders = reminders_from_alerts(Some(&alerts));

    assert_eq!(reminders.len(), 3);
    assert!(reminders.iter().any(|reminder| reminder.trigger
        == ReminderTrigger::Relative {
            offset: "-PT15M".parse().unwrap(),
            relative_to: ReminderRelativeTo::Start,
        }
        && reminder.action.as_deref() == Some("DISPLAY")));
    assert!(reminders.iter().any(|reminder| reminder.trigger
        == ReminderTrigger::Relative {
            offset: "PT5M".parse().unwrap(),
            relative_to: ReminderRelativeTo::End,
        }
        && reminder.action.as_deref() == Some("EMAIL")));
    assert!(reminders.iter().any(|reminder| reminder.trigger
        == ReminderTrigger::Absolute("2026-06-02T11:00:00Z".parse().unwrap())
        && reminder.action.is_none()));
}

#[test]
fn attendee_kind_survives_copy_and_role_edit() {
    let stored = serde_json::from_value(json!({
        "room": {"calendarAddress": "mailto:room@example.test", "kind": "location",
                 "roles": {"optional": true}},
        "kit": {"calendarAddress": "mailto:kit@example.test", "kind": "resource",
                "roles": {"required": true}}
    }))
    .unwrap();
    let mut guests = attendees(Some(&stored)).unwrap();
    let copy = participants_from_attendees(&guests).unwrap();
    assert_eq!(copy["p0"]["kind"], "resource");
    assert_eq!(copy["p0"]["roles"], json!({"required":true}));
    assert_eq!(copy["p1"]["kind"], "location");
    assert_eq!(copy["p1"]["roles"], json!({"optional":true}));
    guests[1].role = AttendeeRole::Required;
    let edited = reconcile_participants(Some(&stored), &guests).unwrap();
    assert_eq!(edited["room"]["kind"], "location");
    assert_eq!(edited["room"]["roles"], json!({"required":true}));
}

#[test]
fn attendees_read_roles_from_jscalendar_roles() {
    let participants = serde_json::from_value(json!({
        "p1": {
            "email": "required@example.test",
            "roles": {"attendee": true},
            "participationStatus": "accepted"
        },
        "p2": {
            "email": "optional@example.test",
            "roles": {"optional": true}
        },
        "p3": {
            "email": "room@example.test",
            "roles": {"resource": true}
        },
        "p4": {
            "email": "chair@example.test",
            "roles": {"chair": true}
        }
    }))
    .expect("participants");

    let attendees = attendees(Some(&participants)).expect("supported participants");

    assert_eq!(attendees[0].role, AttendeeRole::Required);
    assert_eq!(attendees[1].role, AttendeeRole::Optional);
    assert_eq!(attendees[2].kind, AttendeeKind::Resource);
    assert_eq!(attendees[2].role, AttendeeRole::Required);
    let mut edited = attendees.clone();
    edited[2].role = AttendeeRole::Optional;
    let participants = reconcile_participants(Some(&participants), &edited).unwrap();
    assert_eq!(participants["p3"]["kind"], "resource");
    assert_eq!(participants["p3"]["roles"], json!({"optional":true}));
    assert_eq!(attendees[3].role, AttendeeRole::Chair);
    assert_eq!(attendees[0].status, RsvpStatus::Accepted);
}

#[test]
fn participants_write_roles_to_jscalendar_roles() {
    let participants = participants_from_attendees(&[
        EventAttendee {
            address: CalendarAddress::Email("required?tag+info@example.test".to_string()),
            name: None,
            kind: AttendeeKind::Unknown,
            role: AttendeeRole::Required,
            status: RsvpStatus::NeedsAction,
        },
        EventAttendee {
            address: CalendarAddress::Email("room@example.test".to_string()),
            name: None,
            kind: AttendeeKind::Resource,
            role: AttendeeRole::Required,
            status: RsvpStatus::Accepted,
        },
    ])
    .expect("participants");

    assert_eq!(
        participants["p0"]["calendarAddress"],
        "mailto:required%3Ftag+info@example.test"
    );
    assert_eq!(
        participants["p0"]["roles"]["required"].as_bool(),
        Some(true)
    );
    assert_eq!(participants["p1"]["kind"], "resource");
    assert_eq!(participants["p1"]["roles"], json!({"required": true}));
    assert_eq!(participants["p0"]["expectReply"].as_bool(), Some(true));
    assert_eq!(participants["p1"]["expectReply"].as_bool(), Some(true));
}

#[test]
fn scheduling_regression_uri_comparison_preserves_non_host_case_and_separators() {
    assert!(same_calendar_address(
        "HTTPS://User@[2001:DB8::1]:443/a/%2E%2e/B//?q=/../#f",
        "https://User@[2001:db8::1]:443/B//?q=/../#f",
    ));
    let address = "https://User@cal.example.test/A//%2F?q=/../#a";
    for different in [
        "https://user@cal.example.test/A//%2F?q=/../#a",
        "https://User@cal.example.test/a//%2F?q=/../#a",
        "https://User@cal.example.test/A/%2F?q=/../#a",
        "https://User@cal.example.test/A///?q=/../#a",
        "https://User@cal.example.test/A//%2F?q=/#a",
        "https://User@cal.example.test/A//%2F?q=/../#A",
        "https://User@cal.example.test:443/A//%2F?q=/../#a",
    ] {
        assert!(!same_calendar_address(address, different), "{different}");
    }
}

#[test]
fn scheduling_regression_attendee_edit_preserves_uri_and_roles() {
    let stored = json!({
        "guest": {
            "calendarAddress": "mailto:guest@example.test",
            "roles": {"required": true, "optional": true}
        },
        "observer": {
            "calendarAddress": "https://CAL.example.test/users/./ada",
            "roles": {"informational": true},
            "participationStatus": "accepted"
        }
    });
    let stored = stored.as_object().unwrap();
    let mut projected = attendees(Some(stored)).unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].role, AttendeeRole::Required);
    assert_eq!(projected[1].role, AttendeeRole::Informational);
    projected[1].address = CalendarAddress::Uri("https://cal.example.test/users/ada".into());
    projected[1].name = Some("Ada".into());
    let edited = reconcile_participants(Some(stored), &projected).unwrap();
    assert_eq!(edited.len(), 2);
    assert_eq!(edited["observer"]["name"], "Ada");
    assert_eq!(
        edited["observer"]["calendarAddress"],
        stored["observer"]["calendarAddress"]
    );
    assert_eq!(edited["observer"]["roles"], stored["observer"]["roles"]);
    assert_eq!(edited["observer"]["participationStatus"], "accepted");
}

#[tokio::test]
async fn calendar_edit_informational_recipient_copies_without_requesting_a_reply() {
    let stored = json!({
        "p0": {
            "calendarAddress": "mailto:fyi@example.test",
            "roles": {"informational": true},
            "expectReply": false
        }
    });
    let projected = attendees(stored.as_object()).unwrap();
    assert_eq!(projected[0].role, AttendeeRole::Informational);
    let transport =
        ScriptedQueryTransport::new(Vec::new()).with_created(json!({"c0":{"id":"copy"}}));
    let mut copy = create_with("2026-06-02T12:00:00Z", "2026-06-02T13:00:00Z");
    copy.attendees = projected;
    let created = create(transport.account(), copy).await.expect("copy");
    assert_eq!(created.id(), Some(&EventId(pq("copy"))));
    let set = sent_set(&transport).unwrap();
    let copied = &set["create"]["c0"]["participants"];
    assert_eq!(copied["p0"]["participationStatus"], "needs-action");
    assert_eq!(copied["p0"]["roles"], json!({"informational": true}));
    assert_eq!(copied["p0"]["expectReply"], false);
}

#[test]
fn calendar_edit_owner_retains_ownership_across_attendance_changes() {
    let stored = json!({"o": {
        "email": "owner@example.test",
        "roles": {"owner": true, "informational": true},
        "expectReply": false
    }});
    let mut list = attendees(stored.as_object()).unwrap();
    assert_eq!(list[0].role, AttendeeRole::Informational);
    list[0].role = AttendeeRole::Optional;
    let edited = reconcile_participants(stored.as_object(), &list).unwrap();
    assert_eq!(edited["o"]["roles"], json!({"owner":true, "optional":true}));
    assert_eq!(edited["o"]["expectReply"], true);
    let mut list = attendees(Some(&edited)).unwrap();
    assert_eq!(list[0].role, AttendeeRole::Optional);
    list[0].role = AttendeeRole::Informational;
    let restored = reconcile_participants(Some(&edited), &list).unwrap();
    assert_eq!(Value::Object(restored), stored);
}

#[test]
fn informational_role_edit_switches_the_reply_request() {
    let stored = json!({
        "a": {
            "calendarAddress": "mailto:a@example.test",
            "roles": {"optional": true},
            "participationStatus": "needs-action",
            "expectReply": true
        },
        "b": {
            "calendarAddress": "mailto:b@example.test",
            "roles": {"informational": true},
            "participationStatus": "needs-action",
            "expectReply": false
        }
    });
    let stored = stored.as_object().unwrap();
    let mut projected = attendees(Some(stored)).unwrap();
    projected[0].role = AttendeeRole::Informational;
    projected[1].role = AttendeeRole::Optional;
    let edited = reconcile_participants(Some(stored), &projected).unwrap();
    assert_eq!(edited["a"]["roles"], json!({"informational": true}));
    assert_eq!(edited["a"]["expectReply"], false);
    assert_eq!(edited["b"]["roles"], json!({"optional": true}));
    assert_eq!(edited["b"]["expectReply"], true);
}

#[tokio::test]
async fn scheduling_regression_read_prefers_event_organizer_address() {
    let mut transport = ScriptedQueryTransport::new(Vec::new());
    transport.event_properties.insert(
        "organizerCalendarAddress".into(),
        json!("https://CAL.example.test/users/./ada"),
    );
    transport.event_properties.insert(
        "participants".into(),
        json!({
            "owner": {
                "calendarAddress": "mailto:editor@example.test",
                "name": "Editor",
                "roles": {"owner": true}
            },
            "organizer": {
                "calendarAddress": "https://cal.example.test/users/ada",
                "name": "Ada"
            }
        }),
    );

    let event = get(transport.account(), EventId("one".into()))
        .await
        .unwrap();
    let organizer = event.organizer.unwrap();
    assert_eq!(
        organizer.address,
        CalendarAddress::Uri("https://CAL.example.test/users/./ada".into())
    );
    assert_eq!(organizer.name.as_deref(), Some("Ada"));
}

#[test]
fn unknown_participation_vocabulary_is_not_presented_as_success() {
    let participants = serde_json::from_value(json!({
        "p0": {
            "email": "future@example.test",
            "roles": {"future-role": true},
            "participationStatus": "future-status"
        }
    }))
    .expect("participants");
    assert!(attendees(Some(&participants)).is_err());
}

#[test]
fn scheduling_regression_create_writes_mailbox_organizer() {
    let create = create_payload(&EventCreate {
        calendar_id: CalendarId("cal".to_string()),
        title: None,
        description: None,
        location: None,
        start: time("2026-06-02T12:00:00Z"),
        end: time("2026-06-02T13:00:00Z").into(),
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        organizer: Some(EventOrganizer {
            address: CalendarAddress::Email("owner@example.test".to_string()),
            name: Some("Owner".to_string()),
        }),
        attendees: Vec::new(),
        recurrence: EventRecurrence::default(),
    });

    assert_eq!(
        create.properties["organizerCalendarAddress"],
        "mailto:owner@example.test"
    );
    let participants = create
        .properties
        .get("participants")
        .and_then(Value::as_object)
        .expect("participants");
    assert_eq!(
        participants["owner"]["email"].as_str(),
        Some("owner@example.test")
    );
    assert_eq!(
        participants["owner"]["calendarAddress"],
        "mailto:owner@example.test"
    );
    assert_eq!(
        participants["owner"]["roles"]["owner"].as_bool(),
        Some(true)
    );
}

#[test]
fn scheduling_regression_create_merges_equivalent_uri_organizer() {
    let create = create_payload(&EventCreate {
        calendar_id: CalendarId("cal".into()),
        title: None,
        description: None,
        location: None,
        start: time("2026-06-02T12:00:00Z"),
        end: time("2026-06-02T13:00:00Z").into(),
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        organizer: Some(EventOrganizer {
            address: CalendarAddress::Uri("https://CAL.example.test/users/./ada".into()),
            name: Some("Organizer".into()),
        }),
        attendees: vec![
            EventAttendee {
                address: CalendarAddress::Uri("HTTPS://cal.example.test/users/ada".into()),
                name: Some("Chair".into()),
                kind: AttendeeKind::Unknown,
                role: AttendeeRole::Chair,
                status: RsvpStatus::Accepted,
            },
            EventAttendee {
                address: CalendarAddress::Email("guest@example.test".into()),
                name: None,
                kind: AttendeeKind::Unknown,
                role: AttendeeRole::Required,
                status: RsvpStatus::NeedsAction,
            },
        ],
        recurrence: EventRecurrence::default(),
    });
    assert_eq!(
        create.properties["organizerCalendarAddress"],
        "https://CAL.example.test/users/./ada"
    );
    let participants = create.properties["participants"].as_object().unwrap();
    assert_eq!(participants.len(), 2);
    assert_eq!(participants["p1"]["email"], "guest@example.test");
    let owner = &participants["owner"];
    assert_eq!(owner["roles"], json!({"owner": true, "chair": true}));
    assert_eq!(owner["name"], "Organizer");
    assert_eq!(owner["expectReply"], true);
    assert_eq!(owner["participationStatus"], "accepted");
    let reply = jmap_rsvp_patch_from_participants(
        Some(participants),
        &["https://cal.example.test/users/a/../%61da".into()],
        RsvpStatus::Declined,
    )
    .expect("one scheduling identity for the organizer");
    assert_eq!(
        reply.properties["participants/owner/participationStatus"],
        "declined"
    );
}

#[tokio::test]
async fn a_personal_calendar_rsvp_refuses_an_unmatched_sole_attendee() {
    let transport =
        ScriptedQueryTransport::new(Vec::new()).with_identity("mailto:other@example.test");
    let error = rsvp(
        transport.account(),
        EventId("one".into()),
        RsvpStatus::Accepted,
    )
    .await
    .expect_err("the sole attendee is somebody else");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::EventRsvp)
    );
    assert!(
        transport
            .calls()
            .iter()
            .all(|(method, _)| method != "CalendarEvent/set")
    );
}

/// BITES delegate selection. On a colleague's calendar the participant
/// answered for is the one whose `calendarAddress` is the owner's identity -
/// not the signed-in user, not a participant whose `email` merely names the
/// owner's mailbox, and never a sole-attendee guess.
#[test]
fn a_delegate_rsvp_answers_for_the_identity_matched_by_calendar_address() {
    let participants: Map<String, Value> = serde_json::from_value(json!({
        "me": {
            "email": "me@example.test",
            "calendarAddress": "mailto:me@example.test",
            "roles": {"attendee": true}
        },
        "boss": {
            "email": "other@example.test",
            "calendarAddress": "MAILTO:Boss@EXAMPLE.test",
            "roles": {"attendee": true}
        },
        "lookalike": {
            "email": "Boss@example.test",
            "calendarAddress": "mailto:scheduler@example.test",
            "roles": {"attendee": true}
        }
    }))
    .expect("participants");
    let identities = ["mailto:Boss@example.test".to_string()];
    let patch =
        jmap_rsvp_patch_from_participants(Some(&participants), &identities, RsvpStatus::Accepted)
            .expect("the owner's participant");
    assert_eq!(
        patch
            .properties
            .get("participants/boss/participationStatus")
            .and_then(Value::as_str),
        Some("accepted")
    );

    // Percent-encoded unreserved characters are the characters themselves.
    assert!(same_calendar_address(
        "mailto:%42oss@example.test",
        "MAILTO:Boss@EXAMPLE.test"
    ));
    assert!(same_calendar_address("mailto:a%2fb@x", "mailto:a%2Fb@x"));
    assert!(!same_calendar_address("mailto:a%2Fb@x", "mailto:a/b@x"));

    // The local part keeps its case: `boss@` is another mailbox.
    let error = jmap_rsvp_patch_from_participants(
        Some(&participants),
        &["mailto:boss@example.test".to_string()],
        RsvpStatus::Accepted,
    )
    .expect_err("no participant is that identity");
    assert!(error.contains("no participant"), "{error}");

    // No identity at all is a refusal, not the sole-attendee fallback.
    let sole: Map<String, Value> = serde_json::from_value(json!({
        "p1": {"email": "x@example.test", "calendarAddress": "mailto:x@example.test"}
    }))
    .expect("participants");
    assert!(jmap_rsvp_patch_from_participants(Some(&sole), &[], RsvpStatus::Accepted).is_err());
}

#[test]
fn scheduling_identity_mailto_headers() {
    assert!(!same_calendar_address(
        "mailto:ada@example.test?subject=FOO",
        "mailto:ada@example.test?subject=foo"
    ));
    assert!(same_calendar_address(
        "mailto:ada@EXAMPLE.test?subject=Meet%40Noon",
        "MAILTO:ada@example.test?subject=Meet%40Noon"
    ));
    assert!(same_calendar_address(
        "mailto:ada@EXAMPLE.test,bea@EXAMPLE.test?cc=copy@other.test",
        "mailto:ada@example.test,bea@example.test?cc=copy@other.test"
    ));
    assert!(!same_calendar_address(
        "mailto:ada@example.test,Bea@example.test",
        "mailto:ada@example.test,bea@example.test"
    ));
}

#[test]
fn create_payload_does_not_synthesize_uid() {
    let create = create_payload(&EventCreate {
        calendar_id: CalendarId("cal".to_string()),
        title: Some("Planning".to_string()),
        description: None,
        location: None,
        start: time("2026-06-02T12:00:00Z"),
        end: time("2026-06-02T13:00:00Z").into(),
        status: EventStatus::Tentative,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        organizer: None,
        attendees: Vec::new(),
        recurrence: EventRecurrence::default(),
    });

    assert!(!create.properties.contains_key("uid"));
    assert!(create.properties.contains_key("calendarIds"));
    assert_eq!(create.properties.get("status"), Some(&json!("tentative")));
}

#[test]
fn visibility_maps_to_and_from_jscalendar_privacy() {
    assert_eq!(visibility(Some("public")), EventVisibility::Public);
    assert_eq!(visibility(Some("private")), EventVisibility::Private);
    assert_eq!(visibility(Some("secret")), EventVisibility::Confidential);
    assert_eq!(jmap_visibility(EventVisibility::Confidential), "secret");

    let patch = patch_with_patch_context(
        &EventPatch {
            visibility: Some(EventVisibility::Private),
            status: Some(EventStatus::Cancelled),
            ..EventPatch::default()
        },
        AccountOperation::EventUpdate,
    )
    .expect("patch");
    assert_eq!(patch.properties.get("privacy"), Some(&json!("private")));
    assert_eq!(patch.properties.get("status"), Some(&json!("cancelled")));
}

#[test]
fn create_payload_writes_privacy() {
    let create = create_payload(&EventCreate {
        calendar_id: CalendarId("cal".to_string()),
        title: None,
        description: None,
        location: None,
        start: time("2026-06-02T12:00:00Z"),
        end: time("2026-06-02T13:00:00Z").into(),
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Confidential,
        organizer: None,
        attendees: Vec::new(),
        recurrence: EventRecurrence::default(),
    });

    assert_eq!(create.properties.get("privacy"), Some(&json!("secret")));
}

#[test]
fn create_payload_writes_recurrence_rules_as_objects() {
    let create = create_payload(&EventCreate {
        calendar_id: CalendarId("cal".to_string()),
        title: None,
        description: None,
        location: None,
        start: time("2026-06-02T12:00:00Z"),
        end: time("2026-06-02T13:00:00Z").into(),
        status: EventStatus::Confirmed,
        availability: EventAvailability::Busy,
        visibility: EventVisibility::Default,
        organizer: None,
        attendees: Vec::new(),
        recurrence: EventRecurrence {
            rrule: Some("FREQ=DAILY;COUNT=2".to_string()),
            rdate: vec![okey("2026-06-03T12:00:00").into()],
            exdate: vec![okey("2026-06-04T12:00:00")],
            recurrence_id: None,
            incomplete: false,
        },
    });

    let rule = &create.properties["recurrenceRule"];
    assert_eq!(rule["frequency"].as_str(), Some("daily"));
    assert_eq!(rule["count"].as_u64(), Some(2));
    assert_eq!(
        create.properties["recurrenceOverrides"]["2026-06-03T12:00:00"],
        json!({})
    );
    assert_eq!(
        create.properties["recurrenceOverrides"]["2026-06-04T12:00:00"]["excluded"].as_bool(),
        Some(true)
    );
}

#[test]
fn calendar_event_rights_come_from_the_write_rights_not_may_delete() {
    assert!(!rights_can_write_events(None));
    let rights =
        |write_all: Option<bool>, write_own: Option<bool>, delete: Option<bool>| CalendarRights {
            may_read_free_busy: Some(true),
            may_read_items: Some(true),
            may_write_all: write_all,
            may_write_own: write_own,
            may_update_private: None,
            may_rsvp: None,
            may_share: None,
            may_delete: delete,
        };
    // A writer share: event writes, but not the right to delete the calendar.
    let writer = calendar_from_jmap(
        serde_json::from_value(json!({
            "id": "team",
            "myRights": {"mayWriteAll": true, "mayWriteOwn": true, "mayDelete": false}
        }))
        .expect("calendar"),
    )
    .expect("listed calendar");
    assert!(writer.can_create_events && writer.can_update_events && writer.can_delete_events);
    // An own-only grant: a `false` mayWriteAll must not mask mayWriteOwn.
    assert!(rights_can_write_events(Some(&rights(
        Some(false),
        Some(true),
        Some(false)
    ))));
    assert!(rights_can_write_events(Some(&rights(
        None,
        Some(true),
        None
    ))));
    // Calendar deletion alone grants no event write.
    assert!(!rights_can_write_events(Some(&rights(
        Some(false),
        Some(false),
        Some(true)
    ))));
    assert!(!rights_can_write_events(Some(&rights(None, None, None))));
}

/// RFC 8984 section 1.4.6 across the Oslo spring-forward on 2026-03-29:
/// whole days move the wall clock, the time part is exact elapsed time.
#[test]
fn zoned_durations_add_days_to_the_wall_clock_and_time_exactly() {
    let oslo = Some("Europe/Oslo");
    for (start, duration, end) in [
        // 11 elapsed hours across the gap end at 08:00, not 07:00.
        ("2026-03-28T20:00:00", "PT11H", "2026-03-29T08:00:00"),
        ("2026-03-28T00:30:00", "PT27H", "2026-03-29T04:30:00"),
        // A whole day keeps the wall clock.
        ("2026-03-28T20:00:00", "P1D", "2026-03-29T20:00:00"),
        // Day first on the wall clock, then the exact hour.
        ("2026-03-28T01:30:00", "P1DT1H", "2026-03-29T03:30:00"),
    ] {
        assert_eq!(
            end_from_start_duration(start, duration, false, oslo).as_deref(),
            Some(end),
            "{start} + {duration}"
        );
    }
    // Floating: no zone, civil arithmetic.
    assert_eq!(
        end_from_start_duration("2026-03-28T20:00:00", "PT11H", false, None).as_deref(),
        Some("2026-03-29T07:00:00")
    );

    let zoned = |value: &str| EventTime::from_observed(value, Some("Europe/Oslo".into()));
    let op = AccountOperation::EventCreate;
    for (start, end, duration) in [
        ("2026-03-28T20:00:00", "2026-03-29T08:00:00", "PT39600S"),
        ("2026-03-28T00:30:00", "2026-03-29T04:30:00", "P1DT10800S"),
        ("2026-03-28T20:00:00", "2026-03-29T20:00:00", "P1D"),
        ("2026-06-02T12:00:00", "2026-06-02T13:30:00", "PT5400S"),
    ] {
        let written = event_duration(&zoned(start), &zoned(end), false, op).expect("duration");
        assert_eq!(written, duration, "{start} to {end}");
        assert_eq!(
            end_from_start_duration(start, written.as_str(), false, oslo).as_deref(),
            Some(end),
            "round trip {start} to {end}"
        );
    }
    // Each bound is resolved in its own zone: noon Oslo to noon New York.
    let new_york = EventTime::from_observed("2026-06-02T12:00:00", Some("America/New_York".into()));
    assert_eq!(
        event_duration(&zoned("2026-06-02T12:00:00"), &new_york, false, op).expect("cross zone"),
        "PT21600S"
    );
    // Ordered by instant: 02:45 in the gap resolves to 03:45, after 03:15.
    assert_eq!(
        event_duration(
            &zoned("2026-03-29T03:15:00"),
            &zoned("2026-03-29T02:45:00"),
            false,
            op
        )
        .expect("gap end"),
        "PT1800S"
    );
    // A fold across midnight: the end is still 2009-10-31 in both written
    // zones, yet one whole day of St. John's wall clock fits before it.
    assert_eq!(
        event_duration(
            &EventTime::from_observed("2009-10-31T00:00:00", Some("America/St_Johns".into())),
            &EventTime::from_observed("2009-10-31T23:00:00", Some("America/New_York".into())),
            false,
            op
        )
        .expect("fold seed"),
        "P1DT1800S"
    );
    let error = event_duration(&time("2026-06-02T12:00:00"), &new_york, false, op)
        .expect_err("floating start, zoned end");
    assert_malformed_field(&error, "end");
}
/// BITES the fall-back end: Oslo 02:45 plus PT30M ends in the SECOND 02:15,
/// and the projection carries that instant, so the pair measures back to
/// thirty minutes instead of being refused as backwards. An echo of the read
/// writes no time field at all, a genuine edit still does, and a start that
/// carries the second pass is refused like an explicit one.
#[test]
fn a_fall_back_end_survives_a_read_modify_write() {
    let op = AccountOperation::EventUpdate;
    let fold = jmap_event(json!({
        "id": "e1",
        "start": "2026-10-25T02:45:00",
        "timeZone": "Europe/Oslo",
        "duration": "PT30M"
    }));
    let read = series_from_jmap(fold, op).expect("series").master;
    let end = read.end.clone().expect("end");
    assert_eq!(
        end.local_datetime(),
        Some("2026-10-25T02:15:00".parse().unwrap())
    );
    assert_eq!(
        end.resolved_instant(),
        Some("2026-10-25T01:15:00Z".parse().unwrap())
    );
    assert_eq!(
        event_duration(&read.start, &end, false, op).expect("fold pair"),
        "PT1800S"
    );

    let day = jmap_event(json!({
        "id": "e2",
        "start": "2026-10-24T12:00:00",
        "timeZone": "Europe/Oslo",
        "duration": "PT24H"
    }));
    let read = series_from_jmap(day.clone(), op).expect("series").master;
    let echo = EventPatch {
        start: Some(read.start.clone()),
        end: read.end.clone().map(Into::into),
        ..EventPatch::default()
    };
    let built =
        jmap_patch_from_event_patch(&echo, &event_context_from_patch(&echo, Some(&day)), op)
            .expect("echo");
    for name in ["start", "timeZone", "duration"] {
        assert!(!built.properties.contains_key(name), "{name}");
    }
    // Bounds rebuilt from their wall clock and zone are the same echo: the
    // stored PT24H is not re-encoded as P1D.
    let ordinary = jmap_event(json!({
        "id": "e3",
        "start": "2026-06-01T12:00:00",
        "timeZone": "Europe/Oslo",
        "duration": "PT24H"
    }));
    let rebuilt = EventPatch {
        start: Some(EventTime::from_observed(
            "2026-06-01T12:00:00",
            Some("Europe/Oslo".into()),
        )),
        end: Some(
            EventTime::from_observed("2026-06-02T12:00:00", Some("Europe/Oslo".into())).into(),
        ),
        ..EventPatch::default()
    };
    let built = jmap_patch_from_event_patch(
        &rebuilt,
        &event_context_from_patch(&rebuilt, Some(&ordinary)),
        op,
    )
    .expect("rebuilt echo");
    assert!(!built.properties.contains_key("duration"));
    let mut moved = echo.clone();
    moved.start = Some(EventTime::from_observed(
        "2026-10-24T13:00:00",
        Some("Europe/Oslo".into()),
    ));
    let built =
        jmap_patch_from_event_patch(&moved, &event_context_from_patch(&moved, Some(&day)), op)
            .expect("edit");
    assert!(built.properties.contains_key("duration"));

    let second_pass = EventTime::zoned_at(
        "2026-10-25T02:15:00".parse().unwrap(),
        "Europe/Oslo",
        "2026-10-25T01:15:00Z".parse().unwrap(),
    );
    assert!(jmap_time_from_shared(&second_pass, false, op).is_err());
}

/// Times sent back in another spelling are the stored times: nothing is
/// written, so a nominal day is not turned into 24 hours and the series keeps
/// its zone. What says something else is still an edit.
#[test]
fn respelled_times_are_the_stored_times() {
    let op = AccountOperation::EventUpdate;
    let stored = |start: &str, zone: Option<&str>, duration: &str, all_day: bool| {
        stored_event(json!({
            "id": "e1", "start": start, "timeZone": zone,
            "duration": duration, "showWithoutTime": all_day,
        }))
    };
    let at =
        |value: &str, zone: Option<&str>| EventTime::from_observed(value, zone.map(str::to_string));
    let encode = |event: &JmapCalendarEvent, start: EventTime, end: EventTime| {
        let patch = EventPatch {
            is_all_day: Some(event.show_without_time() == Some(true)),
            start: Some(start),
            end: Some(end.into()),
            ..EventPatch::default()
        };
        jmap_patch_from_event_patch(&patch, &event_context_from_patch(&patch, Some(event)), op)
            .map(|patch| Value::Object(patch.properties))
    };
    let oslo = Some("Europe/Oslo");
    let utc = Some("Etc/UTC");
    let custom = Some("Custom/Zone");

    // 09:00 to 09:00 across the spring change: a day of 23 hours.
    let day = stored("2026-03-28T09:00:00", oslo, "P1D", false);
    let (z_start, z_end) = ("2026-03-28T08:00:00Z", "2026-03-29T07:00:00Z");
    for (start, end) in [
        (at(z_start, oslo), at(z_end, oslo)),
        (at(z_start, None), at(z_end, None)),
        (
            at("2026-03-28T09:00:00+01:00", oslo),
            at("2026-03-29T09:00:00+02:00", oslo),
        ),
        (at("2026-03-28T09:00:00", oslo), at(z_end, utc)),
        (at(z_start, oslo), at("2026-03-29T09:00:00", None)),
        (at(z_start, None), at("2026-03-29T09:00:00", oslo)),
    ] {
        let label = format!("{start:?} {end:?}");
        assert_eq!(
            encode(&day, start, end).expect("echo"),
            json!({}),
            "{label}"
        );
    }
    // A respelled start keeps its place while the end changes.
    assert_eq!(
        encode(&day, at(z_start, None), at("2026-03-29T08:00:00Z", None)).expect("resize"),
        json!({"duration": "PT86400S"})
    );
    // The stored zone is no clock for an end beside a start that names none.
    assert!(encode(&day, at(z_start, None), at("2026-03-29T09:00:00", None)).is_err());
    // A named zone is a zone change, a wall clock without one is floating, and
    // an hour later is a move.
    let moved = encode(&day, at(z_start, utc), at(z_end, utc)).expect("zone change");
    assert_eq!(moved["start"], "2026-03-28T08:00:00");
    assert_eq!(moved["timeZone"], "Etc/UTC");
    let floating = encode(
        &day,
        at("2026-03-28T09:00:00", None),
        at("2026-03-29T09:00:00", None),
    )
    .expect("made floating");
    assert_eq!(floating["timeZone"], Value::Null);
    let later = encode(&day, at("2026-03-28T09:00:00Z", None), at(z_end, None)).expect("move");
    assert_eq!(later["timeZone"], "Etc/UTC");

    // A start stored inside the spring gap keeps its label under an instant,
    // while a stated 03:30 is another clock time for later occurrences.
    let gap = stored("2026-03-29T02:30:00", oslo, "P1D", false);
    let end = "2026-03-30T00:30:00Z";
    assert_eq!(
        encode(&gap, at("2026-03-29T01:30:00Z", oslo), at(end, oslo)).expect("gap echo"),
        json!({})
    );
    assert_eq!(
        encode(&gap, at("2026-03-29T03:30:00", oslo), at(end, oslo)).expect("gap edit")["start"],
        "2026-03-29T03:30:00"
    );

    // No instant exists in a zone nobody here knows, so both the wall clocks
    // and the length must be the stored ones.
    let unknown = stored("2026-03-28T09:00:00", custom, "P1D", false);
    let encode_unknown = |start: &str, end: &str| {
        encode(&unknown, at(start, custom), at(end, custom)).expect("encodes")
    };
    assert_eq!(
        encode_unknown("2026-03-28T09:00:00Z", "2026-03-29T09:00:00Z"),
        json!({})
    );
    assert_eq!(
        encode_unknown("2026-03-28T09:00:00+01:00", "2026-03-29T10:00:00+02:00"),
        json!({"duration": "PT86400S"})
    );
    assert_eq!(
        encode_unknown("2026-03-28T09:00:00+01:00", "2026-03-29T09:00:00+02:00"),
        json!({"duration": "PT82800S"})
    );
    assert_eq!(
        encode(
            &unknown,
            at("2026-03-28T09:00:00Z", custom),
            at("2026-03-29T09:00:00Z", None)
        )
        .expect("end without its zone"),
        json!({})
    );
    let moved = encode_unknown("2026-03-28T10:00:00+01:00", "2026-03-29T10:00:00+01:00");
    assert_eq!(moved["start"], "2026-03-28T10:00:00");

    // A date has no clock: the zone can go missing, an instant is refused.
    let dates = stored("2026-06-02T00:00:00", oslo, "PT24H", true);
    assert_eq!(
        encode(&dates, at("2026-06-02", None), at("2026-06-03", None)).expect("dates"),
        json!({})
    );
    assert!(
        encode(
            &dates,
            at("2026-06-02", None),
            at("2026-06-03T00:00:00Z", None)
        )
        .is_err()
    );

    // A clock time on it is written, not dropped. The read shows no clock
    // time, so a stated midnight over a stored noon is one too.
    let noon = stored("2026-06-02T12:00:00", oslo, "P1D", true);
    assert_eq!(
        encode(&noon, at("2026-06-02", None), at("2026-06-03", None)).expect("date over noon"),
        json!({})
    );
    assert_eq!(
        encode(
            &noon,
            at("2026-06-02T00:00:00", oslo),
            at("2026-06-03", None)
        )
        .expect("midnight")["start"],
        "2026-06-02T00:00:00"
    );
    assert_eq!(
        encode(
            &dates,
            at("2026-06-02T12:00:00", oslo),
            at("2026-06-03", None)
        )
        .expect("noon")["start"],
        "2026-06-02T12:00:00"
    );
    let second_midnight = EventTime::zoned_at(
        "2026-11-01T00:00:00".parse().unwrap(),
        "America/Havana",
        "2026-11-01T05:00:00Z".parse().unwrap(),
    );
    let havana = stored("2026-11-01T00:00:00", Some("America/Havana"), "P1D", true);
    assert!(encode(&havana, second_midnight, at("2026-11-02", None)).is_err());

    // A stored length nobody can read does not hide the stored start.
    let broken = stored("2026-03-28T09:00:00", oslo, "PT1H2H", false);
    assert_eq!(
        encode(&broken, at(z_start, None), at("2026-03-28T09:00:00Z", None)).expect("repair"),
        json!({"duration": "PT3600S"})
    );

    // A floating event sent as an instant is pinned to it.
    let float = stored("2026-06-02T09:00:00", None, "PT1H", false);
    let pinned = encode(
        &float,
        at("2026-06-02T09:00:00Z", None),
        at("2026-06-02T10:00:00Z", None),
    )
    .expect("pinned");
    assert_eq!(pinned["timeZone"], "Etc/UTC");
}

/// A start sent back without its zone keeps the stored clock, and so does the
/// schedule sent beside it: the user adding a cancellation keeps the earlier
/// ones. A series moved to UTC says so.
#[test]
fn a_schedule_beside_a_zoneless_echo_is_on_the_stored_clock() {
    let stored = stored_event(json!({
        "id": "e1", "start": "2026-01-05T09:00:00", "timeZone": "Europe/Oslo",
        "duration": "P1D",
        "recurrenceRule": {"@type": "RecurrenceRule", "frequency": "weekly"},
        "recurrenceOverrides": {"2026-06-08T09:00:00": {"excluded": true}},
    }));
    let start = time("2026-01-05T08:00:00Z");
    let kept = rekey_gate(&start, None, &stored).expect("kept keys stay named");
    assert!(kept.properties.is_empty(), "{kept:?}");

    let schedule = EventRecurrence {
        rrule: Some("FREQ=WEEKLY;UNTIL=20260629T070000Z".into()),
        exdate: vec![okey("2026-06-08T09:00:00"), okey("2026-06-15T09:00:00")],
        ..EventRecurrence::default()
    };
    let edited = rekey_gate(&start, Some(&schedule), &stored).expect("edited schedule");
    for name in ["start", "timeZone", "duration"] {
        assert!(!edited.properties.contains_key(name), "{name}");
    }
    assert_eq!(
        edited.properties["recurrenceOverrides"],
        json!({
            "2026-06-08T09:00:00": {"excluded": true},
            "2026-06-15T09:00:00": {"excluded": true},
        })
    );
    assert_eq!(
        edited.properties["recurrenceRule"]["until"],
        "2026-06-29T09:00:00"
    );

    let named = EventTime::from_observed("2026-01-05T08:00:00Z", Some("Etc/UTC".into()));
    let moved = rekey_gate(&named, Some(&schedule), &stored).expect("moved to UTC");
    assert_eq!(moved.properties["timeZone"], "Etc/UTC");
}

/// The times and the all-day flag a full form sends back with an edit do not
/// pin an occurrence, refuse a personal edit of an invitation, or send an
/// empty write.
#[tokio::test]
async fn a_full_form_writes_only_what_changed() {
    let key = "2026-06-08T09:00:00";
    for id in ["e1".to_string(), format!("e1#{key}")] {
        let transport = ScriptedQueryTransport::new(Vec::new())
            .with_overrides(json!({key: {"title": "Swapped"}}));
        let read = get(transport.account(), EventId(id.clone()))
            .await
            .expect("reads");
        let form = EventPatch {
            start: Some(read.start.clone()),
            end: read.end.clone().map(Into::into),
            is_all_day: Some(false),
            ..EventPatch::default()
        };
        update(transport.account(), EventId(id.clone()), form.clone())
            .await
            .expect("nothing to write");
        assert!(sent_set(&transport).is_none(), "{id}");
        update(
            transport.account(),
            EventId(id.clone()),
            EventPatch {
                availability: Some(bifrost_types::EventAvailability::Free),
                ..form
            },
        )
        .await
        .expect("a personal edit of an invitation");
        let set = sent_set(&transport).expect("written");
        let update = &set["update"]["e1"];
        if id == "e1" {
            assert_eq!(update, &json!({"freeBusyStatus": "free"}));
        } else {
            assert_eq!(
                update[format!("recurrenceOverrides/{key}")],
                json!({"title": "Swapped", "freeBusyStatus": "free"})
            );
        }
    }
}

/// BITES the length a caller states: a day and 24 hours name the same first
/// end in most weeks, and are written as what was asked on create, on a resize
/// with no start and on a move. The stored length sent back writes nothing.
#[test]
fn a_stated_length_is_written_as_nominal_days_or_exact_hours() {
    let hours = |hours: u64| EventDuration::elapsed(std::time::Duration::from_secs(hours * 3600));
    let day = EventDuration::from_days(1);
    for (length, wire) in [(day, "P1D"), (hours(24), "PT86400S")] {
        let mut create = create_with("2026-06-02T09:00:00", "2026-06-03T09:00:00");
        create.start = oslo("2026-06-02T09:00:00");
        create.end = length.into();
        assert_eq!(create_payload(&create).properties["duration"], wire);
    }

    let op = AccountOperation::EventUpdate;
    let stored = |duration: &str, all_day: bool| {
        jmap_event(json!({
            "id": "e1",
            "start": if all_day { "2026-06-02T00:00:00" } else { "2026-06-02T09:00:00" },
            "timeZone": "Europe/Oslo",
            "showWithoutTime": all_day,
            "duration": duration,
        }))
    };
    let patch = |event: &JmapCalendarEvent, start: Option<EventTime>, length: EventDuration| {
        let patch = EventPatch {
            start,
            end: Some(length.into()),
            ..EventPatch::default()
        };
        jmap_patch_from_event_patch(&patch, &event_context_from_patch(&patch, Some(event)), op)
            .map(|patch| patch.properties)
    };
    let timed = stored("PT24H", false);
    let read = series_from_jmap(timed.clone(), op).expect("series").master;
    assert_eq!(read.duration, Some(hours(24)));
    assert_eq!(read.restated_end(), Some(hours(24).into()));

    let resized = patch(&timed, None, day).expect("resize");
    assert_eq!(resized["duration"], "P1D");
    assert_eq!(resized.len(), 1, "{resized:?}");
    assert!(patch(&timed, None, hours(24)).expect("echo").is_empty());
    let echo = patch(&timed, Some(read.start), hours(24)).expect("full echo");
    for name in ["start", "timeZone", "duration"] {
        assert!(!echo.contains_key(name), "{name}");
    }
    let moved = patch(&timed, Some(oslo("2026-06-04T09:00:00")), hours(24)).expect("move");
    assert_eq!(moved["start"], "2026-06-04T09:00:00");
    assert!(!moved.contains_key("duration"));

    // A kept length must fit after the new start too.
    let last = Some(time("9999-12-31T09:00:00"));
    assert!(patch(&timed, last, hours(24)).is_err());

    // An all-day event that stores hours shows whole dates. The hours echo,
    // a real day is a change, and nothing but days can be written.
    let odd = stored("PT1H", true);
    let read = series_from_jmap(odd.clone(), op).expect("series").master;
    assert_eq!(read.duration, Some(hours(1)));
    assert_eq!(
        read.restated_end().and_then(|end| end.bound().cloned()),
        read.end
    );
    assert!(patch(&odd, None, hours(1)).expect("echo").is_empty());
    assert_eq!(patch(&odd, None, day).expect("a day")["duration"], "P1D");
    for length in [hours(24), EventDuration::ZERO] {
        let error = patch(&odd, None, length).expect_err("not whole days");
        assert_malformed_field(&error, "end");
    }
    // Turned all-day, even the stored 24 hours are not a day.
    let flipped = EventPatch {
        start: Some(time("2026-06-02")),
        end: Some(hours(24).into()),
        ..EventPatch::default()
    };
    let context = event_context_from_patch(&flipped, Some(&timed));
    assert!(jmap_patch_from_event_patch(&flipped, &context, op).is_err());
    assert!(patch(&timed, None, EventDuration::from_days(u32::MAX)).is_err());
}

/// The stored length sent back on one occurrence is not pinned to it, so it
/// keeps following the series.
#[tokio::test]
async fn an_occurrence_keeps_inheriting_a_length_sent_back() {
    let transport = ScriptedQueryTransport::new(Vec::new())
        .with_origin()
        .with_overrides(json!({"2026-06-08T09:00:00": {"title": "Swapped"}}));
    let id = || EventId("e1#2026-06-08T09:00:00".into());
    let read = get(transport.account(), id()).await.expect("reads");
    let length = read.duration.expect("JMAP gives a length");
    let patch = |length: EventDuration| EventPatch {
        start: Some(read.start.clone()),
        end: Some(length.into()),
        ..Default::default()
    };
    update(transport.account(), id(), patch(length))
        .await
        .expect("an echo");
    assert!(sent_set(&transport).is_none());
    update(
        transport.account(),
        id(),
        patch(EventDuration::from_days(1)),
    )
    .await
    .expect("a resize");
    let set = sent_set(&transport).expect("written");
    assert_eq!(
        set["update"]["e1"]["recurrenceOverrides/2026-06-08T09:00:00"],
        json!({"title": "Swapped", "duration": "P1D"})
    );
}

/// An explicit-instant start pairs with a zoned end in a known zone, and an
/// end in a zone nobody knows is not measured against a known start.
#[test]
fn mixed_time_shapes_are_measured_on_one_basis() {
    let op = AccountOperation::EventUpdate;
    let start = EventTime::from_observed("2026-06-02T10:00:00+00:00", Some("Europe/Oslo".into()));
    let end = EventTime::from_observed("2026-06-02T13:00:00", Some("Europe/Oslo".into()));
    assert_eq!(
        event_duration(&start, &end, false, op).expect("mixed"),
        "PT3600S"
    );
    // An explicit start naming no zone has no clock a floating end is in.
    let error = event_duration(
        &time("2026-06-02T12:00:00+02:00"),
        &time("2026-06-02T13:00:00"),
        false,
        op,
    )
    .expect_err("floating end beside an explicit start");
    assert_malformed_field(&error, "end");
    let office = EventTime::from_observed("2026-06-02T13:00:00", Some("Custom/Office".into()));
    let error = event_duration(&end, &office, false, op).expect_err("no common basis");
    assert_malformed_field(&error, "end");
    // The same unknown zone keeps each value's own clock.
    let office_start =
        EventTime::from_observed("2026-06-02T12:00:00", Some("Custom/Office".into()));
    assert_eq!(
        event_duration(&office_start, &office, false, op).expect("civil"),
        "PT3600S"
    );
}

#[test]
fn invalid_recurrence_is_malformed_before_provider_projection() {
    for text in [
        "FREQ=DAILY;COUNT=0",
        "FREQ=DAILY;INTERVAL=0",
        "FREQ=DAILY;FREQ=WEEKLY",
        "FREQ=DAILY;BYDAY=1MO",
    ] {
        let recurrence = EventRecurrence {
            rrule: Some(text.into()),
            ..Default::default()
        };
        let error =
            validate_shared_recurrence(&recurrence, None, false, AccountOperation::EventCreate)
                .expect_err("shared grammar must refuse malformed rules");
        assert_malformed_field(&error, "recurrence.rrule");
    }
}

#[test]
fn fractional_duration_survives_the_conversion_boundary() {
    let duration = event_duration(
        &time("2026-06-02T12:00:00Z"),
        &time("2026-06-02T12:00:00.125Z"),
        false,
        AccountOperation::EventCreate,
    )
    .unwrap();
    assert_eq!(duration, "PT0.125S");
    assert_eq!(
        end_from_start_duration("2026-06-02T12:00:00", "PT1H1.10S", false, Some("Etc/UTC"))
            .as_deref(),
        Some("2026-06-02T13:00:01.1")
    );
    assert_eq!(
        end_from_start_duration("2026-06-02T12:00:00", duration.as_str(), false, None).unwrap(),
        "2026-06-02T12:00:00.125"
    );
}

#[test]
fn malformed_server_duration_is_not_a_zero_length_event() {
    for duration in ["PT1H2H", "PT1\u{e9}"] {
        let raw: JmapCalendarEvent = serde_json::from_value(json!({
            "id": "e1", "start": "2026-06-02T12:00:00", "duration": duration
        }))
        .unwrap();
        let error = event_from_jmap(raw, AccountOperation::EventGet).unwrap_err();
        assert!(matches!(
            error.kind(),
            AccountErrorKind::Protocol(bifrost_types::ProtocolErrorKind::ParseFailed)
        ));
    }
}

fn partial_rule() -> RecurrenceEdit {
    RecurrenceEdit::Rule("FREQ=MONTHLY;COUNT=3".parse().expect("rule"))
}

fn partial_end(until: &str) -> RecurrenceEdit {
    let rule: bifrost_types::calendar::RecurrenceRule =
        format!("FREQ=DAILY;UNTIL={until}").parse().expect("rule");
    RecurrenceEdit::End(
        bifrost_types::calendar::RecurrenceEnd::until(rule.until().expect("cutoff")).expect("end"),
    )
}

#[tokio::test]
async fn partial_recurrence_updates_pin_the_snapshot_and_keep_native_dates() {
    use bifrost_types::calendar::RecurrenceEnd;

    let native_rule = json!({
        "@type": "RecurrenceRule", "frequency": "daily",
        "byHour": [15], "x:serverMember": {"value": true}, "until": "2026-07-01T10:00:00"
    });
    for (property, stored_rule) in [
        ("recurrenceRule", native_rule.clone()),
        ("recurrenceRules", json!([native_rule])),
    ] {
        let mut transport = ScriptedQueryTransport::new(Vec::new())
            .with_origin()
            .with_overrides(json!({"unreadable key": {"excluded": true}}));
        transport.event_properties = serde_json::from_value(json!({
            (property): stored_rule,
            "excludedDates": {"2026-06-05T09:00:00": true},
            "timeZone": "Europe/Oslo",
            "showWithoutTime": true
        }))
        .expect("properties");
        for (edit, expected_rule) in [
            (
                partial_rule(),
                json!({"@type": "RecurrenceRule", "frequency": "monthly", "count": 3}),
            ),
            (
                RecurrenceEdit::End(RecurrenceEnd::never()),
                json!({
                    "@type": "RecurrenceRule", "frequency": "daily",
                    "byHour": [15], "x:serverMember": {"value": true}
                }),
            ),
            (
                RecurrenceEdit::End(RecurrenceEnd::count(7).expect("count")),
                json!({
                    "@type": "RecurrenceRule", "frequency": "daily",
                    "byHour": [15], "x:serverMember": {"value": true}, "count": 7
                }),
            ),
            (
                partial_end("20260703"),
                json!({
                    "@type": "RecurrenceRule", "frequency": "daily",
                    "byHour": [15], "x:serverMember": {"value": true},
                    "until": "2026-07-03T23:59:59.999999999"
                }),
            ),
            (
                partial_end("20260703T150000Z"),
                json!({
                    "@type": "RecurrenceRule", "frequency": "daily",
                    "byHour": [15], "x:serverMember": {"value": true}, "until": "2026-07-03T17:00:00"
                }),
            ),
        ] {
            update(
                transport.account(),
                EventId("one".into()),
                EventPatch {
                    recurrence: Some(edit),
                    ..Default::default()
                },
            )
            .await
            .expect("guarded edit");
            let calls = transport.calls();
            let [(get, _), (set, args)] = &calls[calls.len() - 2..] else {
                panic!("expected a read and a write");
            };
            assert_eq!(get, "CalendarEvent/get");
            assert_eq!(set, "CalendarEvent/set");
            assert_eq!(args["ifInState"], "s1");
            let wire_rule = if property == "recurrenceRules" {
                json!([expected_rule])
            } else {
                expected_rule
            };
            assert_eq!(args["update"]["one"], json!({(property): wire_rule}));
        }
    }
}

/// A fetched split-off row (native id, stored `recurrenceId`) has no
/// schedule of its own: every recurrence edit is refused after the read,
/// before any write, scoped to the row; a malformed key counts too.
#[tokio::test]
async fn every_recurrence_edit_on_a_split_off_row_is_refused_before_write() {
    for recurrence_id in [json!("2026-06-01T09:00:00"), json!("not a key")] {
        let mut transport = ScriptedQueryTransport::new(Vec::new()).with_origin();
        transport.event_properties = serde_json::from_value(json!({
            "recurrenceId": recurrence_id,
            "timeZone": "Europe/Oslo"
        }))
        .expect("properties");
        for edit in [
            RecurrenceEdit::Set(EventRecurrence {
                rrule: Some("FREQ=DAILY".into()),
                ..EventRecurrence::default()
            }),
            RecurrenceEdit::Clear,
            partial_rule(),
            partial_end("20260703"),
        ] {
            let error = update(
                transport.account(),
                EventId("one".into()),
                EventPatch {
                    recurrence: Some(edit),
                    ..Default::default()
                },
            )
            .await
            .expect_err("split-off recurrence edit");
            assert!(matches!(error.kind(), AccountErrorKind::Unsupported(_)));
            assert!(matches!(
                error.scope(),
                Some(bifrost_types::ErrorScope::Event { .. })
            ));
        }
        assert!(
            transport
                .calls()
                .iter()
                .all(|(method, _)| method == "CalendarEvent/get")
        );
    }
}

#[test]
fn partial_recurrence_refuses_unsafe_snapshots_and_clock_edits() {
    let operation = AccountOperation::EventUpdate;
    let daily = json!({"frequency": "daily"});
    let encode = |properties: Value, patch: EventPatch| {
        let current = jmap_event(properties);
        jmap_patch_from_event_patch(
            &patch,
            &event_context_from_patch(&patch, Some(&current)),
            operation,
        )
    };
    let patch = |edit| EventPatch {
        recurrence: Some(edit),
        ..Default::default()
    };
    for (key, value) in [
        ("recurrenceRule", daily.clone()),
        ("recurrenceRules", json!([daily, daily])),
        ("recurrenceRules", json!([null])),
        ("recurrenceRules", json!({})),
        ("excludedRecurrenceRules", json!([daily])),
        ("excludedRecurrenceRules", json!({})),
        ("recurrenceOverrides", json!([])),
        ("excludedDates", json!([])),
    ] {
        for edit in [partial_rule(), partial_end("20260703")] {
            let mut stored = json!({"recurrenceRules": [daily]});
            stored[key] = value.clone();
            assert_eq!(
                *encode(stored, patch(edit)).expect_err(key).kind(),
                AccountErrorKind::Unsupported(operation)
            );
        }
    }
    assert!(encode(json!({}), patch(partial_end("20260703"))).is_err());
    assert!(encode(json!({}), patch(partial_rule())).is_ok());

    for edit in [partial_rule(), partial_end("20260703")] {
        for (start, is_all_day) in [
            (Some(time("2026-06-01T09:00:00")), None),
            (None, Some(false)),
        ] {
            let mut patch = patch(edit.clone());
            patch.end = start.as_ref().map(|_| time("2026-06-01T10:00:00").into());
            patch.start = start;
            patch.is_all_day = is_all_day;
            assert!(
                encode(
                    json!({
                        "start": "2026-06-01T09:00:00", "duration": "PT1H",
                        "recurrenceRules": [daily], "excludedDates": {"unreadable": true}
                    }),
                    patch.clone()
                )
                .is_err()
            );
            assert_eq!(encode(json!({
                "start": "2026-06-01T09:00:00", "duration": "PT1H", "recurrenceRules": [daily]
            }), patch).is_ok(), matches!(edit, RecurrenceEdit::Rule(_)));
        }
    }
}

#[tokio::test]
async fn partial_recurrence_rejects_folds_gaps_and_rebased_occurrences_before_write() {
    for (edit, overrides) in [
        (partial_end("20261025T003000Z"), json!({})),
        (partial_end("20261025T013000Z"), json!({})),
        (partial_end("20260329T023000"), json!({})),
        (
            partial_end("20260703"),
            json!({"2026-06-02T09:00:00": {"title": "Moved"}}),
        ),
        (
            partial_rule(),
            json!({"2026-06-02T09:00:00": {"title": "Moved"}}),
        ),
    ] {
        let mut transport = ScriptedQueryTransport::new(Vec::new())
            .with_origin()
            .with_overrides(overrides);
        transport.event_properties = serde_json::from_value(json!({
            "recurrenceRules": [{"frequency": "daily"}], "timeZone": "Europe/Oslo"
        }))
        .expect("properties");
        let error = update(
            transport.account(),
            EventId("one".into()),
            EventPatch {
                recurrence: Some(edit),
                ..Default::default()
            },
        )
        .await
        .expect_err("unsafe cutoff or edited occurrence");
        assert_eq!(
            *error.kind(),
            AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
        );
        assert_eq!(transport.calls().len(), 1);
        assert_eq!(transport.calls()[0].0, "CalendarEvent/get");
    }
}

#[test]
fn partial_recurrence_rule_cutoff_uses_the_authored_clock() {
    let current = jmap_event(json!({
        "start": "2026-06-01T09:00:00", "timeZone": "Europe/Oslo",
        "duration": "PT1H", "recurrenceRules": [{"frequency": "daily"}]
    }));
    let edit = |until| EventPatch {
        start: Some(EventTime::from_observed(
            "2026-06-01T09:00:00",
            Some("America/New_York".into()),
        )),
        end: Some(
            EventTime::from_observed("2026-06-01T10:00:00", Some("America/New_York".into())).into(),
        ),
        recurrence: Some(RecurrenceEdit::Rule(
            format!("FREQ=WEEKLY;UNTIL={until}").parse().expect("rule"),
        )),
        ..Default::default()
    };
    for (until, expected) in [
        ("20260703T150000Z", "2026-07-03T11:00:00"),
        ("20260703", "2026-07-03T23:59:59.999999999"),
    ] {
        let patch = edit(until);
        let encoded = jmap_patch_from_event_patch(
            &patch,
            &event_context_from_patch(&patch, Some(&current)),
            AccountOperation::EventUpdate,
        )
        .expect("replacement on the new clock");
        assert_eq!(encoded.properties["timeZone"], "America/New_York");
        assert_eq!(encoded.properties["recurrenceRules"][0]["until"], expected);
    }
    for all_day in [false, true] {
        assert_eq!(
            ical_until_from_jmap(
                "2026-07-03T23:59:59.999999999",
                "2026-06-01T09:00:00",
                all_day,
                Some("America/New_York")
            )
            .expect("end of day carries the cutoff date"),
            "20260703",
        );
    }
}

#[test]
fn organizer_requires_an_enabled_owner_role() {
    let participants = json!({
        "a": {"roles": {"owner": false}, "email": "disabled@example.test"},
        "b": {"roles": {"owner": true}, "email": "organizer@example.test"}
    });
    assert_eq!(
        organizer(None, participants.as_object())
            .expect("organizer")
            .address,
        CalendarAddress::Email("organizer@example.test".into())
    );
    // An owner with no scheduling address is not offered as an organizer
    // with an empty address.
    let participants = json!({"a": {"roles": {"owner": true}, "name": "Nobody"}});
    assert_eq!(organizer(None, participants.as_object()), None);
}

#[tokio::test]
async fn received_invitation_allows_only_personal_edits() {
    let key = "2026-06-08T09:00:00";
    for id in ["one".to_string(), format!("one#{key}")] {
        let transport = ScriptedQueryTransport::new(Vec::new())
            .with_overrides(json!({key: {"title": "Original"}}));
        let patch = EventPatch {
            title: Some(Some("Renamed".into())),
            availability: Some(bifrost_types::EventAvailability::Free),
            ..Default::default()
        };
        let error = update(transport.account(), EventId(id.clone()), patch)
            .await
            .expect_err("organizer-only field refuses the whole edit");
        assert_eq!(
            error.kind(),
            &AccountErrorKind::Unsupported(AccountOperation::EventUpdate)
        );
        assert_eq!(
            error.scope(),
            Some(&bifrost_types::ErrorScope::Event {
                id: EventId(pq(&id)),
            })
        );
        assert!(sent_set(&transport).is_none());

        update(
            transport.account(),
            EventId(id.clone()),
            EventPatch {
                availability: Some(bifrost_types::EventAvailability::Free),
                ..Default::default()
            },
        )
        .await
        .expect("personal availability is writable");
        let set = sent_set(&transport).expect("guarded update");
        assert_eq!(set["ifInState"], "s1");
        let update = &set["update"]["one"];
        let edits = if id.contains('#') {
            &update[format!("recurrenceOverrides/{key}")]
        } else {
            update
        };
        assert_eq!(edits["freeBusyStatus"], "free");
    }
}

#[tokio::test]
async fn ignored_override_address_cannot_change_projection_or_rsvp() {
    let key = "2026-06-08T09:00:00";
    let mut transport = ScriptedQueryTransport::new(Vec::new()).with_overrides(json!({
        key: {
            "title": "Moved",
            "participants/p~1~01/calendarAddress": "mailto:wrong@example.test",
            "participants/p1/calendarAddress": "mailto:wrong@example.test",
            "participants/p1/calendarAddress/invalid": true,
            "organizerCalendarAddress": "mailto:wrong@example.test"
        }
    }));
    transport.event_properties.insert(
        "participants".into(),
        json!({
            "p1": {"calendarAddress": "mailto:attendee@example.test", "roles": {"attendee": true}}
        }),
    );
    let id = EventId(format!("one#{key}"));
    let projected = get(transport.account(), id.clone())
        .await
        .expect("occurrence");
    assert_eq!(projected.title.as_deref(), Some("Moved"));
    assert_eq!(
        projected.attendees[0].address.email(),
        Some("attendee@example.test")
    );
    rsvp(transport.account(), id, RsvpStatus::Declined)
        .await
        .expect("the inherited participant can answer");
    let set = sent_set(&transport).expect("reply");
    assert_eq!(set["sendSchedulingMessages"], true);
    assert_eq!(
        set["update"]["one"][format!("recurrenceOverrides/{key}")],
        json!({
            "title": "Moved",
            "participants/p1/participationStatus": "declined"
        })
    );
    assert!(
        compose_override(
            &Map::new(),
            json!({
                "participants/p~1~01/calendarAddress": "mailto:wrong@example.test"
            })
            .as_object()
            .unwrap()
        )
        .is_err()
    );
}

/// A calendar server that refuses a `CalendarEvent/get` naming a property it
/// does not know, as RFC 8620 section 5.1 asks. Any other read hydrates one
/// event with `stored` merged in; every answer to a probe carries a state no
/// write may adopt.
fn dialect_server(
    known: &'static [&'static str],
    stored: Value,
) -> std::sync::Arc<bifrost_net::test_support::ScriptedDispatch> {
    crate::test_wire::api_server(move |request| {
        let [name, args, call_id] = request["methodCalls"][0]
            .as_array()
            .and_then(|call| <&[Value; 3]>::try_from(call.as_slice()).ok())
            .expect("one method call");
        let account = &args["accountId"];
        let answer = match name.as_str().expect("method name") {
            "CalendarEvent/get" if args["properties"].is_array() => {
                assert_eq!(args["ids"], json!([]), "a probe reads no event");
                let asked = args["properties"][0].as_str().expect("a property name");
                if !known.contains(&asked) {
                    return crate::test_wire::ok_json(&json!({
                        "sessionState": "session-1",
                        "methodResponses": [["error", {"type": "invalidArguments"}, call_id]]
                    }));
                }
                json!({"accountId": account, "state": "later", "list": [], "notFound": []})
            }
            "CalendarEvent/get" => {
                let mut event = json!({
                    "id": args["ids"][0], "calendarIds": {"cal": true}, "isOrigin": true,
                    "start": "2026-06-02T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H"
                });
                event
                    .as_object_mut()
                    .expect("event object")
                    .extend(stored.as_object().expect("properties").clone());
                json!({"accountId": account, "state": "s1", "list": [event], "notFound": []})
            }
            "CalendarEvent/set" => json!({
                "accountId": account, "oldState": "s1", "newState": "s2",
                "created": {"c0": {"id": "n1"}}, "updated": {"e1": null}
            }),
            // Only the older spelling, as Cyrus 3.12 answers.
            "ParticipantIdentity/get" => json!({
                "accountId": account, "state": "i1", "notFound": [],
                "list": [{"id": "pi1", "name": "", "sendTo": {"imip": "mailto:me@example.test"}}]
            }),
            other => panic!("unexpected method {other}"),
        };
        crate::test_wire::ok_json(&json!({
            "sessionState": "session-1", "methodResponses": [[name, answer, call_id]]
        }))
    })
}

fn dialect_route(
    script: &std::sync::Arc<bifrost_net::test_support::ScriptedDispatch>,
    account: &str,
) -> CalendarRoute {
    CalendarRoute::primary(JmapProtoAccount::new(
        crate::test_wire::client(script, calendar_session()),
        account,
    ))
}

/// The probed property of each probe, and the arguments of each set.
fn dialect_calls(
    script: &bifrost_net::test_support::ScriptedDispatch,
) -> (Vec<String>, Vec<Value>) {
    let mut probes = Vec::new();
    let mut sets = Vec::new();
    for body in crate::test_wire::api_bodies(script) {
        let call = &body["methodCalls"][0];
        if call[0] == "CalendarEvent/set" {
            sets.push(call[1].clone());
        } else if let Some(asked) = call[1]["properties"][0].as_str() {
            probes.push(asked.to_owned());
        }
    }
    (probes, sets)
}

fn recurring_create() -> EventCreate {
    let mut event = create_with("2026-06-02T09:00:00Z", "2026-06-02T10:00:00Z");
    event.recurrence.rrule = Some("FREQ=DAILY;COUNT=3".into());
    event
}

/// BITES the create's dialect probe: an RFC 8984 server is written the array
/// it knows, a draft-26 or name-ignoring one the object, each in one set on
/// the calendar's own account, and a one-off asks nothing.
#[tokio::test]
async fn a_recurring_create_is_spelled_for_the_server_that_stores_it() {
    let rule = json!({"@type": "RecurrenceRule", "frequency": "daily", "count": 3});
    let (singular, legacy) = ("recurrenceRule", "recurrenceRules");
    for (known, probed, property, value) in [
        (
            &["recurrenceRules"][..],
            vec![singular, legacy],
            legacy,
            json!([rule]),
        ),
        (&["recurrenceRule"], vec![singular], singular, rule.clone()),
        (
            &["recurrenceRule", "recurrenceRules"],
            vec![singular],
            singular,
            rule.clone(),
        ),
    ] {
        let script = dialect_server(known, json!({}));
        let created = create(dialect_route(&script, "colleague"), recurring_create())
            .await
            .expect("created");
        assert!(created.id().is_some());
        let (probes, sets) = dialect_calls(&script);
        assert_eq!(probes, probed);
        let [set] = &sets[..] else {
            panic!("one create: {sets:?}");
        };
        assert_eq!(set["accountId"], "colleague");
        let payload = &set["create"]["c0"];
        assert_eq!(payload[property], value);
        let other = if property == legacy { singular } else { legacy };
        assert!(payload.get(other).is_none());
        for body in crate::test_wire::api_bodies(&script) {
            assert_eq!(body["methodCalls"][0][1]["accountId"], "colleague");
        }
    }

    let script = dialect_server(&["recurrenceRules"], json!({}));
    let created = create(
        dialect_route(&script, "primary"),
        create_with("2026-06-02T09:00:00Z", "2026-06-02T10:00:00Z"),
    )
    .await
    .expect("a one-off is created");
    assert!(created.id().is_some());
    assert_eq!(dialect_calls(&script).0, Vec::<String>::new());
}

/// BITES the update's settling: only a row with neither property asks, the
/// answer moves the rule and not the guard state, and nothing else in the
/// patch names a property the server may not know.
#[tokio::test]
async fn a_rule_added_to_a_one_off_is_spelled_for_the_server() {
    let set_rule = RecurrenceEdit::Set(EventRecurrence {
        rrule: Some("FREQ=DAILY;COUNT=3".into()),
        ..EventRecurrence::default()
    });
    let dates = RecurrenceEdit::Set(EventRecurrence {
        rdate: vec![okey("2026-06-03T09:00:00").into()],
        ..EventRecurrence::default()
    });
    let both = vec!["recurrenceRule", "recurrenceRules"];
    for (stored, edit, probed, written) in [
        (
            json!({}),
            set_rule.clone(),
            both.clone(),
            Some("recurrenceRules"),
        ),
        (json!({}), partial_rule(), both, Some("recurrenceRules")),
        (json!({}), RecurrenceEdit::Clear, vec![], None),
        (json!({}), dates, vec![], None),
        // An empty stored property is still the server's spelling.
        (
            json!({"recurrenceRules": []}),
            set_rule.clone(),
            vec![],
            Some("recurrenceRules"),
        ),
        (
            json!({"recurrenceRule": null}),
            set_rule,
            vec![],
            Some("recurrenceRule"),
        ),
    ] {
        let script = dialect_server(&["recurrenceRules"], stored.clone());
        update(
            dialect_route(&script, "primary"),
            EventId("e1".into()),
            EventPatch {
                recurrence: Some(edit.clone()),
                ..EventPatch::default()
            },
        )
        .await
        .expect("updated");
        let (probes, sets) = dialect_calls(&script);
        assert_eq!(probes, probed, "{stored} {edit:?}");
        let [set] = &sets[..] else {
            panic!("one update: {sets:?}");
        };
        assert_eq!(set["ifInState"], "s1", "the edit's own read guards it");
        let patch = set["update"]["e1"].as_object().expect("patch");
        for property in ["recurrenceRule", "recurrenceRules"] {
            assert_eq!(
                patch.contains_key(property),
                written == Some(property),
                "{stored} {edit:?} {patch:?}"
            );
        }
        assert!(!patch.contains_key("excludedDates"));
    }
}

/// A server that knows neither property is told nothing and the user is told
/// the pattern cannot be saved.
#[tokio::test]
async fn a_rule_no_spelling_can_carry_is_refused_unwritten() {
    let script = dialect_server(&[], json!({}));
    let error = create(dialect_route(&script, "primary"), recurring_create())
        .await
        .expect_err("no property to write the rule in");
    assert_eq!(
        error.kind(),
        &AccountErrorKind::Unsupported(AccountOperation::EventCreate)
    );
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::OperationUnavailable)
    );
    assert_eq!(dialect_calls(&script).1, Vec::<Value>::new());
}

/// BITES the pre-write read mapping: a dropped probe or identity read wrote
/// nothing, so it is retried, while a dropped create stays uncertain.
#[tokio::test]
async fn only_a_dropped_create_needs_reconciling() {
    for (lost, sets) in [
        ("CalendarEvent/get", 0),
        ("ParticipantIdentity/get", 0),
        ("CalendarEvent/set", 1),
    ] {
        let script = crate::test_wire::api_server(move |request| {
            let call = &request["methodCalls"][0];
            if call[0] == lost {
                return crate::test_wire::lost("dropped");
            }
            let list = if call[0] == "ParticipantIdentity/get" {
                json!([{"id": "pi1", "calendarAddress": "mailto:owner@example.test"}])
            } else {
                json!([])
            };
            crate::test_wire::ok_json(&json!({
                "sessionState": "session-1",
                "methodResponses": [[call[0], {
                    "accountId": "primary", "state": "s1", "list": list, "notFound": []
                }, call[2]]]
            }))
        });
        let mut event = recurring_create();
        event.organizer = Some(EventOrganizer {
            address: CalendarAddress::Email("owner@example.test".into()),
            name: None,
        });
        event.attendees.push(meeting_guest());
        let error = create(dialect_route(&script, "primary"), event)
            .await
            .expect_err("dropped");
        let recovery = error.recovery();
        let expected = match recovery {
            bifrost_types::RecoveryClass::Retry(advice) => {
                sets == 0 && advice.disposition == bifrost_types::RetryDisposition::SameRequest
            }
            bifrost_types::RecoveryClass::Reconcile(_) => sets == 1,
            _ => false,
        };
        assert!(expected, "{lost}: {recovery:?}");
        assert_eq!(error.operation(), Some(AccountOperation::EventCreate));
        assert_eq!(dialect_calls(&script).1.len(), sets, "{lost}");
    }
}

/// BITES the Cyrus representation switch: every calendar call names it when
/// the session advertises it, and never when it does not.
#[tokio::test]
async fn calendar_calls_select_the_draft_objects_where_cyrus_offers_them() {
    const SWITCH: &str = "https://cyrusimap.org/ns/jmap/jscalendarbis";
    for advertised in [true, false] {
        let script = dialect_server(&["recurrenceRule", "recurrenceRules"], json!({}));
        let mut session = json!({
            "capabilities": {
                "urn:ietf:params:jmap:core": {
                    "maxSizeUpload": 1000, "maxConcurrentUpload": 2,
                    "maxSizeRequest": 100_000, "maxConcurrentRequests": 4,
                    "maxCallsInRequest": 1, "maxObjectsInGet": 256,
                    "maxObjectsInSet": 256, "collationAlgorithms": []
                },
                "urn:ietf:params:jmap:calendars": {}
            },
            "accounts": {
                "primary": {"name": "Primary", "isPersonal": true, "isReadOnly": false,
                    "accountCapabilities": {"urn:ietf:params:jmap:calendars": {}}}
            },
            "primaryAccounts": {"urn:ietf:params:jmap:calendars": "primary"},
            "username": "user@example.test",
            "apiUrl": "https://example.test/jmap/api",
            "downloadUrl": "https://example.test/download/{accountId}/{blobId}/{name}/{type}",
            "uploadUrl": "https://example.test/upload/{accountId}",
            "eventSourceUrl": "https://example.test/eventsource",
            "state": "session-1"
        });
        if advertised {
            session["capabilities"][SWITCH] = json!({});
        }
        let client = crate::test_wire::client_json(&script, session);
        let route = CalendarRoute::primary(JmapProtoAccount::new(client, "primary"));
        let created = create(route.clone(), recurring_create())
            .await
            .expect("created");
        assert!(created.id().is_some());
        get(route, EventId("e1".into())).await.expect("read");
        let bodies = crate::test_wire::api_bodies(&script);
        assert_eq!(bodies.len(), 3, "a probe, a create and a read");
        for body in bodies {
            let using = body["using"].as_array().expect("using");
            assert_eq!(
                using.iter().filter(|uri| *uri == SWITCH).count(),
                usize::from(advertised),
                "{body}"
            );
        }
    }
}

/// BITES the condition on the settling: a row holding a rule under both
/// properties refuses recurrence edits, not an unrelated one.
#[tokio::test]
async fn a_conflicting_stored_rule_does_not_block_a_title_edit() {
    let rule = json!({"frequency": "daily"});
    let script = dialect_server(
        &["recurrenceRule"],
        json!({"recurrenceRule": rule, "recurrenceRules": [rule]}),
    );
    update(
        dialect_route(&script, "primary"),
        EventId("e1".into()),
        EventPatch {
            title: Some(Some("Retitled".into())),
            ..EventPatch::default()
        },
    )
    .await
    .expect("title saved");
    let (probes, sets) = dialect_calls(&script);
    assert_eq!(probes, Vec::<String>::new());
    assert_eq!(sets[0]["update"]["e1"], json!({"title": "Retitled"}));
}

/// BITES the pre-write read mapping for every write to a stored event: a
/// dropped read, or one that leaves the id unanswered, wrote nothing and is a
/// retry. A dropped answer to the write itself stays uncertain.
#[tokio::test]
async fn only_a_dropped_event_write_needs_reconciling() {
    const KEY: &str = "2026-06-08T09:00:00";
    for occurrence in [false, true] {
        for door in ["update", "delete", "rsvp"] {
            for fault in ["read", "unanswered", "write"] {
                let script = crate::test_wire::api_server(move |request| {
                    let call = &request["methodCalls"][0];
                    let answer = match (call[0].as_str().expect("method"), fault) {
                        ("CalendarEvent/get", "read") | ("CalendarEvent/set", _) => {
                            return crate::test_wire::lost("dropped");
                        }
                        ("CalendarEvent/get", "unanswered") => json!([]),
                        ("CalendarEvent/get", _) => json!([{
                            "id": "e1", "calendarIds": {"cal": true}, "isOrigin": door != "rsvp",
                            "start": "2026-06-01T09:00:00", "duration": "PT1H",
                            "participants": {"p1": {"calendarAddress": "mailto:me@example.test"}},
                            "recurrenceOverrides": {KEY: {"title": "Moved"}}
                        }]),
                        _ => json!([{"id": "pi1", "calendarAddress": "mailto:me@example.test"}]),
                    };
                    crate::test_wire::ok_json(&json!({
                        "sessionState": "session-1",
                        "methodResponses": [[call[0], {
                            "accountId": "primary", "state": "s1", "list": answer, "notFound": []
                        }, call[2]]]
                    }))
                });
                let route = dialect_route(&script, "primary");
                let id = EventId(if occurrence {
                    format!("e1#{KEY}")
                } else {
                    "e1".into()
                });
                let result = match door {
                    "update" => {
                        let patch = EventPatch {
                            title: Some(Some("Renamed".into())),
                            ..EventPatch::default()
                        };
                        update(route, id, patch).await
                    }
                    "delete" => delete(route, id).await,
                    _ => rsvp(route, id, RsvpStatus::Accepted).await,
                };
                let error = result.expect_err("the exchange failed");
                let context = format!("{door} {fault} occurrence={occurrence}: {error:?}");
                let sent = dialect_calls(&script).1.len();
                assert_eq!(sent, usize::from(fault == "write"), "{context}");
                match error.recovery() {
                    bifrost_types::RecoveryClass::Retry(advice) => {
                        assert_ne!(fault, "write", "{context}");
                        assert_eq!(
                            advice.disposition,
                            bifrost_types::RetryDisposition::SameRequest,
                            "{context}"
                        );
                    }
                    bifrost_types::RecoveryClass::Reconcile(_) => {
                        assert_eq!(fault, "write", "{context}");
                    }
                    other => panic!("{other:?} {context}"),
                }
            }
        }
    }
}

/// A meeting as Cyrus 3.12 hydrates it: addresses in method maps alone,
/// `email` only where the invitation carried one.
fn legacy_meeting(origin: bool) -> Value {
    json!({
        "isOrigin": origin,
        "replyTo": {"imip": "mailto:boss@example.test"},
        "participants": {
            "org": {"sendTo": {"imip": "mailto:boss@example.test"}, "name": "Boss",
                    "roles": {"owner": true, "attendee": true}},
            "me": {"sendTo": {"web": "https://example.test/rsvp", "imip": "mailto:me@example.test"},
                   "name": "Me", "roles": {"attendee": true, "required": true},
                   "participationStatus": "needs-action"},
            "odd": {"sendTo": {"imip": "mailto:odd@example.test"}, "roles": {"x-vip": true}}
        }
    })
}

fn guest_named(address: &str) -> EventAttendee {
    EventAttendee {
        address: CalendarAddress::Email(address.into()),
        ..meeting_guest()
    }
}

/// BITES the create's participant spelling. A server knowing only `replyTo`
/// is written method maps and the `attendee` role, a draft-26 one its own
/// names, and one knowing neither is written nothing.
#[tokio::test]
async fn a_meeting_is_created_in_the_spelling_the_server_knows() {
    let (draft, legacy) = ("organizerCalendarAddress", "replyTo");
    for (known, probed) in [
        (&["organizerCalendarAddress"][..], vec![draft]),
        (&["replyTo"], vec![draft, legacy]),
        (&[], vec![draft, legacy]),
    ] {
        let script = dialect_server(known, json!({}));
        let mut event = create_with("2026-06-02T09:00:00Z", "2026-06-02T10:00:00Z");
        event.organizer = Some(EventOrganizer {
            address: CalendarAddress::Email("me@example.test".into()),
            name: None,
        });
        event.attendees = vec![
            meeting_guest(),
            EventAttendee {
                address: CalendarAddress::Uri("urn:uuid:room".into()),
                role: AttendeeRole::Optional,
                ..meeting_guest()
            },
        ];
        let result = create(dialect_route(&script, "primary"), event).await;
        let (probes, sets) = dialect_calls(&script);
        assert_eq!(probes, probed);
        if known.is_empty() {
            assert_eq!(
                result.expect_err("no spelling").unsupported_reason(),
                Some(bifrost_types::UnsupportedReason::OperationUnavailable)
            );
            assert_eq!(sets, Vec::<Value>::new());
            continue;
        }
        assert!(result.expect("created").id().is_some());
        assert_eq!(sets[0]["sendSchedulingMessages"], true);
        let payload = &sets[0]["create"]["c0"];
        let people = &payload["participants"];
        if known == [legacy] {
            let methods = |address: &str| json!({"imip": address});
            assert!(payload.get(draft).is_none());
            assert_eq!(payload[legacy], methods("mailto:me@example.test"));
            assert_eq!(people["owner"]["sendTo"], methods("mailto:me@example.test"));
            assert_eq!(people["p0"]["sendTo"], methods("mailto:guest@example.test"));
            assert_eq!(people["p0"]["roles"], json!({"attendee": true}));
            assert_eq!(people["p1"]["sendTo"], json!({"other": "urn:uuid:room"}));
            assert_eq!(people["p1"]["roles"], json!({"optional": true}));
        } else {
            assert!(payload.get(legacy).is_none());
            assert_eq!(payload[draft], "mailto:me@example.test");
            assert_eq!(people["p0"]["roles"], json!({"required": true}));
        }
        for row in people.as_object().expect("participants").values() {
            assert_eq!(row.get("sendTo").is_some(), known == [legacy]);
            assert_eq!(row.get("calendarAddress").is_some(), known == [draft]);
        }
    }
}

/// BITES the read of method maps: the guests and the organizer of an RFC 8984
/// meeting show, and a guest the shared model cannot carry stays aside.
#[tokio::test]
async fn a_legacy_meeting_shows_its_guests_and_organizer() {
    let script = dialect_server(&["replyTo"], legacy_meeting(false));
    let event = get(dialect_route(&script, "primary"), EventId("e1".into()))
        .await
        .expect("read");
    let organizer = event.organizer.expect("organizer");
    assert_eq!(organizer.address.email(), Some("boss@example.test"));
    assert_eq!(organizer.name.as_deref(), Some("Boss"));
    let mut guests = event
        .attendees
        .iter()
        .map(|guest| guest.address.email().expect("mailbox"))
        .collect::<Vec<_>>();
    guests.sort_unstable();
    assert_eq!(guests, ["boss@example.test", "me@example.test"]);
}

#[test]
fn a_method_map_names_one_address_or_none() {
    for (methods, expected) in [
        (json!(null), StoredAddress::Absent),
        (json!({}), StoredAddress::Absent),
        (
            json!({"other": "b:1", "imip": "a:1"}),
            StoredAddress::At("a:1"),
        ),
        (
            json!({"other": "b:1", "web": "c:1"}),
            StoredAddress::At("b:1"),
        ),
        (json!({"web": "c:1"}), StoredAddress::At("c:1")),
        (json!({"web": "c:1", "x": "d:1"}), StoredAddress::Unusable),
        (json!({"imip": 7, "other": "b:1"}), StoredAddress::Unusable),
        (
            json!({"imip": null, "other": "b:1"}),
            StoredAddress::Unusable,
        ),
        // No scheme: invisible to a read, so never answered for either.
        (json!({"imip": "me@example.test"}), StoredAddress::Unusable),
        (json!("mailto:a@example.test"), StoredAddress::Unusable),
    ] {
        assert_eq!(method_address(Some(&methods)), expected, "{methods}");
    }
    // An unusable address never falls back to the contact mailbox, a usable
    // one ignores a malformed contact, and an unusable reply address does not
    // promote the owner.
    let event = event_from_jmap(
        stored_event(json!({
            "id": "e1",
            "replyTo": {"web": "https://example.test/a", "x": "urn:x"},
            "participants": {
                "a": {"sendTo": {"imip": 7}, "email": "a@example.test", "roles": {"attendee": true}},
                "b": {"sendTo": {"imip": "mailto:b@example.test"}, "email": 7,
                      "roles": {"owner": true}}
            }
        })),
        AccountOperation::EventGet,
    )
    .expect("projects");
    assert_eq!(event.organizer, None);
    assert_eq!(event.attendees.len(), 1);
    assert_eq!(event.attendees[0].address.email(), Some("b@example.test"));
}

/// BITES the update's spelling: stored rows settle it without a question,
/// what the edit authored is translated, and what the server stored stays as
/// it wrote it, on renamed rows too.
#[tokio::test]
async fn an_attendee_edit_follows_the_stored_participants() {
    const KEY: &str = "2026-06-08T09:00:00";
    for occurrence in [false, true] {
        let mut stored = legacy_meeting(true);
        if occurrence {
            stored["recurrenceOverrides"] = json!({KEY: {"title": "Moved"}});
        }
        let script = dialect_server(&["organizerCalendarAddress"], stored.clone());
        let id = EventId(if occurrence {
            format!("e1#{KEY}")
        } else {
            "e1".into()
        });
        let mut list = get(dialect_route(&script, "primary"), id.clone())
            .await
            .expect("read")
            .attendees;
        for guest in &mut list {
            if guest.address.email() == Some("me@example.test") {
                guest.name = Some("Renamed".into());
            } else {
                guest.role = AttendeeRole::Optional;
            }
        }
        list.push(guest_named("new@example.test"));
        let patch = EventPatch {
            attendees: Some(list),
            ..EventPatch::default()
        };
        update(dialect_route(&script, "primary"), id, patch)
            .await
            .expect("updated");
        let (probes, sets) = dialect_calls(&script);
        assert_eq!(probes, Vec::<String>::new());
        let written = &sets[0]["update"]["e1"];
        let added = if occurrence {
            let entry = &written[format!("recurrenceOverrides/{KEY}")];
            assert_eq!(
                entry
                    .as_object()
                    .expect("override")
                    .keys()
                    .map(String::as_str)
                    .collect::<std::collections::BTreeSet<_>>(),
                [
                    "title",
                    "participants/me/name",
                    "participants/org/roles",
                    "participants/p0"
                ]
                .into()
            );
            &entry["participants/p0"]
        } else {
            let people = &written["participants"];
            let mut me = stored["participants"]["me"].clone();
            me["name"] = json!("Renamed");
            assert_eq!(people["me"], me);
            assert_eq!(people["odd"], stored["participants"]["odd"]);
            assert_eq!(
                people["org"]["sendTo"],
                stored["participants"]["org"]["sendTo"]
            );
            &people["p0"]
        };
        assert_eq!(added["sendTo"], json!({"imip": "mailto:new@example.test"}));
        assert_eq!(added["roles"], json!({"attendee": true}));
        assert!(added.get("calendarAddress").is_none());
    }
}

/// With no stored address to follow, an authored guest or role asks the
/// server; an edit that authors neither does not.
#[tokio::test]
async fn an_attendee_edit_without_stored_addresses_asks_the_server() {
    let stored = json!({"participants": {
        "p1": {"email": "guest@example.test", "roles": {"optional": true}}
    }});
    let both = vec!["organizerCalendarAddress", "replyTo"];
    let optional = EventAttendee {
        role: AttendeeRole::Optional,
        name: Some("Renamed".into()),
        ..meeting_guest()
    };
    for (list, probed, role) in [
        (vec![meeting_guest()], both.clone(), "attendee"),
        (
            vec![optional.clone(), guest_named("new@example.test")],
            both,
            "optional",
        ),
        (vec![optional], vec![], "optional"),
    ] {
        let script = dialect_server(&["replyTo"], stored.clone());
        let patch = EventPatch {
            attendees: Some(list),
            ..EventPatch::default()
        };
        update(
            dialect_route(&script, "primary"),
            EventId("e1".into()),
            patch,
        )
        .await
        .expect("updated");
        let (probes, sets) = dialect_calls(&script);
        assert_eq!(probes, probed);
        let people = &sets[0]["update"]["e1"]["participants"];
        assert_eq!(people["p1"]["roles"], json!({role: true}));
        assert!(people["p1"].get("sendTo").is_none());
        for row in people.as_object().expect("participants").values() {
            assert!(row.get("calendarAddress").is_none());
        }
    }
}

#[test]
fn contradictory_stored_spellings_settle_nothing() {
    let draft =
        stored_event(json!({"participants": {"a": {"calendarAddress": "mailto:a@x.test"}}}));
    let legacy = stored_event(json!({
        "organizerCalendarAddress": "mailto:a@x.test",
        "participants": {"a": {"sendTo": {"imip": "mailto:a@x.test"}}}
    }));
    let mixed = stored_event(json!({
        "organizerCalendarAddress": "mailto:a@x.test",
        "participants": {"a": {"calendarAddress": "mailto:a@x.test"}, "b": {"sendTo": {"web": "u:1"}}}
    }));
    let organized = stored_event(json!({"replyTo": {"imip": "mailto:a@x.test"}}));
    for (events, expected) in [
        (vec![&draft], Some(ParticipantSpelling::CalendarAddress)),
        (vec![&legacy], Some(ParticipantSpelling::SendTo)),
        (vec![&mixed, &draft], None),
        (vec![&organized], Some(ParticipantSpelling::SendTo)),
        (
            vec![&organized, &draft],
            Some(ParticipantSpelling::CalendarAddress),
        ),
        (vec![], None),
    ] {
        assert_eq!(stored_participant_spelling(&events), expected);
    }
}

/// An attendee already on the event under details no read shows cannot be
/// added over them, and a legacy room gains an address beside a stored null
/// without that null reading as an edit.
#[test]
fn hidden_and_addressless_rows_are_not_rewritten_blindly() {
    let stored = legacy_meeting(true)["participants"]
        .as_object()
        .expect("participants")
        .clone();
    assert!(reconcile_participants(Some(&stored), &[guest_named("odd@example.test")]).is_err());

    let stored: Map<String, Value> = serde_json::from_value(json!({
        "room": {"email": "room@example.test", "calendarAddress": null, "roles": {"resource": true}}
    }))
    .expect("participants");
    let mut list = attendees(Some(&stored)).expect("projects");
    list[0].name = Some("Room 1".into());
    let mut edited = reconcile_participants(Some(&stored), &list).expect("renamed");
    assert!(authors_participant_spelling(&edited, Some(&stored)));
    // A draft-26 occurrence keeps the rename without an address no override
    // can carry.
    let edits = occurrence_participant_edits(Some(&stored), edited.clone()).expect("diff");
    assert_eq!(edits["participants/room/name"], "Room 1");
    compose_override(&Map::new(), &edits).expect("writable on an occurrence");
    respell_participants_as_legacy(&mut edited, Some(&stored));
    assert_eq!(
        edited["room"],
        json!({
            "email": "room@example.test", "calendarAddress": null, "name": "Room 1",
            "kind": "resource", "roles": {"attendee": true},
            "sendTo": {"imip": "mailto:room@example.test"}
        })
    );
}

/// BITES the RSVP over method maps, and its limit: these servers answer with
/// the signed-in user's own identities on any account, so where the session
/// does not state the owner nobody is answered for.
#[tokio::test]
async fn a_legacy_rsvp_answers_only_on_the_users_own_account() {
    for id in ["e1", "e1#2026-06-08T09:00:00"] {
        for own in [true, false] {
            let mut stored = legacy_meeting(false);
            stored["recurrenceOverrides"] = json!({"2026-06-08T09:00:00": {"title": "Moved"}});
            let script = dialect_server(&["replyTo"], stored);
            let route = if own {
                dialect_route(&script, "primary")
            } else {
                colleague_route(&script, delegate_session(None))
            };
            let result = rsvp(route, EventId(id.into()), RsvpStatus::Accepted).await;
            let sets = dialect_calls(&script).1;
            if own {
                result.expect("answered");
                assert_eq!(sets[0]["sendSchedulingMessages"], true);
                let update = &sets[0]["update"]["e1"];
                let edits = if id.contains('#') {
                    &update["recurrenceOverrides/2026-06-08T09:00:00"]
                } else {
                    update
                };
                assert_eq!(edits["participants/me/participationStatus"], "accepted");
            } else {
                let error = result.expect_err("not the owner's identity");
                assert_eq!(
                    error.kind(),
                    &AccountErrorKind::Unsupported(AccountOperation::EventRsvp)
                );
                assert_eq!(sets, Vec::<Value>::new());
            }
        }
    }
    let meeting = legacy_meeting(false);
    let people = meeting["participants"].as_object();
    // The other methods of a row are not who it schedules.
    let web = ["https://example.test/rsvp".to_owned()];
    assert!(jmap_rsvp_patch_from_participants(people, &web, RsvpStatus::Accepted).is_err());

    // A shared account named as the session's calendar primary is still not
    // the user's own.
    let script = dialect_server(&["replyTo"], legacy_meeting(false));
    let mut session = serde_json::to_value(calendar_session()).expect("session");
    session["accounts"]["primary"]["isPersonal"] = json!(false);
    let client = crate::test_wire::client_json(&script, session);
    let route = CalendarRoute::primary(JmapProtoAccount::new(client, "primary"));
    rsvp(route, EventId("e1".into()), RsvpStatus::Accepted)
        .await
        .expect_err("somebody else's calendar");
    assert_eq!(dialect_calls(&script).1, Vec::<Value>::new());
}
