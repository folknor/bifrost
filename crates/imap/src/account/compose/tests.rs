use super::*;
use crate::account::test_support::scripted_account_parts;
use crate::connection::test_support::{driver_pair, preauth_greeting, read_line, respond, tag_of};
use bifrost_types::StepEffect;

#[test]
fn send_as_rejected_unsupported() {
    let mut request = SendRequest::default();
    request.send_as = Some(bifrost_types::SendAs::As(bifrost_types::PrincipalId(
        "shared@contoso.com".to_string(),
    )));
    let err = send_as_guard(&request).expect("send_as request must be rejected");
    assert_eq!(
        err.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::SendAsUnavailable)
    );
    assert!(matches!(
        err.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::Send)
    ));
    assert_eq!(err.operation(), Some(AccountOperation::Send));

    // A personal send passes the guard.
    assert!(send_as_guard(&SendRequest::default()).is_none());
}

/// A keyword the encoder would refuse must not cost the Sent copy; the rest
/// keep their spelling, a literal `$seen` keyword included.
#[test]
fn inherited_flags_leave_out_what_cannot_be_written() {
    let observed = [
        "\\Recent",
        "\\*",
        "bad(one",
        "$seen",
        "\\Answered",
        "\\answered",
    ];
    let inherited = inherited_flags(observed.map(Flag::from).to_vec());
    let spelled: Vec<&str> = inherited.iter().map(Flag::as_imap_str).collect();
    assert_eq!(spelled, ["$seen", "\\Answered"]);
}

#[test]
fn only_a_tagged_refusal_flags_may_have_caused_allows_a_second_append() {
    use crate::Error;
    use crate::types::ResponseCode as Code;
    let refused = |code| flags_may_be_refused(&Error::no_with_code("no".into(), code));
    assert!(refused(None));
    for code in [
        Code::Alert,
        Code::Cannot,
        Code::ClientBug,
        Code::Limit,
        Code::NoPerm,
        Code::PermanentFlags(Vec::new()),
        Code::ServerBug,
        Code::Other {
            name: "X".into(),
            value: None,
        },
    ] {
        assert!(refused(Some(code.clone())), "{code:?}");
    }
    for code in [
        Code::OverQuota,
        Code::TooBig,
        Code::TryCreate,
        Code::NonExistent,
        Code::Unavailable,
        Code::Parse,
    ] {
        assert!(!refused(Some(code.clone())), "{code:?}");
    }
    let refusal = Error::no_with_code("no".into(), None);
    assert!(!flags_may_be_refused(&refusal.for_unsent_operation()));
    assert!(!flags_may_be_refused(&Error::timeout_inflight()));
    assert!(!flags_may_be_refused(&Error::bye_with_code(
        "bye".into(),
        None
    )));
}

#[tokio::test(start_paused = true)]
async fn append_budget_is_shortened_by_the_deadline_and_none_once_spent() {
    use std::time::Duration;
    let command = Duration::from_secs(60);
    let now = tokio::time::Instant::now();
    assert_eq!(append_budget(command, None), Some(command));
    let left = Duration::from_secs(3);
    assert_eq!(append_budget(command, Some(now + left)), Some(left));
    assert_eq!(append_budget(command, Some(now)), None);
}

#[test]
fn scheduled_send_restamp_preserves_unsupported_kind() {
    // The smtp boundary already produces `Unsupported(Send)` for an
    // unsupporting relay (brick 4.6a). The IMAP send path re-stamps
    // only the operation via `restamp`; it must not change
    // the kind. Pin that the kind survives unchanged.
    let smtp_derived = crate::account::error::test_support::smtp_unsupported();

    let restamped = restamp(smtp_derived, AccountOperation::Send);
    assert_eq!(
        restamped.kind(),
        &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::Send)
    );
    assert_eq!(restamped.operation(), Some(AccountOperation::Send));
}

#[tokio::test]
async fn partial_commit_draft_discard_expunge_failure_marks_deleted() {
    let (conn, mut server) = driver_pair(&preauth_greeting("IMAP4rev1 UIDPLUS")).await;
    let mut parts = scripted_account_parts(conn, 1);
    parts.capabilities.pim_methods.draft_discard = true;
    let account = ImapAccount::new(parts);
    let script = tokio::spawn(async move {
        crate::account::scripted_tests::serve_discard_preflight(&mut server, "\\Draft").await;
        let line = read_line(&mut server).await;
        respond(&mut server,&format!("* 1 EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Deleted)\r\n* OK [UIDVALIDITY 7] epoch\r\n{} OK selected\r\n",tag_of(&line))).await;
        crate::account::test_support::ordinary_flags(&mut server, &[1]).await;
        let line = read_line(&mut server).await;
        assert!(line.contains("UID STORE"));
        respond(&mut server, &format!("{} OK stored\r\n", tag_of(&line))).await;
        let line = read_line(&mut server).await;
        assert!(line.contains("UID EXPUNGE"));
        respond(
            &mut server,
            &format!("{} NO [UNAVAILABLE] busy\r\n", tag_of(&line)),
        )
        .await;
        server
    });
    let id = ObjectId("imap4:06:Drafts:1:007:001".into());
    let error = draft_discard(account, DraftHandle(id.0.clone()))
        .await
        .unwrap_err();
    assert_eq!(
        error.partial_commit().unwrap().steps()[0].effect(),
        Some(StepEffect::MarkedDeleted)
    );
    assert_eq!(
        error.partial_commit().unwrap().steps()[0].targets().refs[0].scope,
        bifrost_types::ErrorScope::Message { id },
    );
    let _server = script.await.unwrap();
}

#[tokio::test]
async fn draft_actions_refuse_ordinary_messages_before_any_write() {
    use bifrost_smtp::transport::smtp::ScriptedConnector;

    for send in [false, true] {
        let (conn, server) = driver_pair(&preauth_greeting("IMAP4rev1 UIDPLUS")).await;
        let mut parts = scripted_account_parts(conn, 1);
        parts.capabilities.pim_methods.draft_discard = true;
        let cfg = crate::account::SmtpSubmissionConfig::new(
            "smtp.invalid",
            crate::account::SubmissionTls::None,
            bifrost_types::Address::bare("user@example.com"),
        );
        let submission = super::super::submission::SubmissionTransport::build_with_connector(
            &cfg,
            &crate::types::Credentials::password("user", "pass"),
            None,
            bifrost_net_core::BandwidthBudget::default(),
            Some(ScriptedConnector::new(|| {
                panic!("non-draft must not submit")
            })),
        )
        .unwrap();
        parts.submission = Some(std::sync::Arc::new(submission));
        let account = ImapAccount::new(parts);
        // A closed in-memory peer makes accidental wire access fail as transport,
        // rather than hang. Only a local malformed-input refusal passes.
        drop(server);
        let handle = DraftHandle("imap1:5:INBOX:7:1".into());
        let error = if send {
            draft_send(account, handle, None, None).await.unwrap_err()
        } else {
            draft_discard(account, handle).await.unwrap_err()
        };
        assert!(matches!(
            error.kind(),
            bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
        ));
        assert_eq!(
            error.operation(),
            Some(if send {
                AccountOperation::DraftSend
            } else {
                AccountOperation::DraftDiscard
            }),
        );
        assert!(error.partial_commit().is_none());
    }
}

#[tokio::test]
async fn draft_fetch_failures_are_unsent_submission_preflight() {
    use bifrost_smtp::transport::smtp::ScriptedConnector;
    use bifrost_types::{
        AccountErrorKind, Cause, ErrorScope, ProtocolErrorKind, RecoveryClass, ResourceKind,
        RetryAdvice, RetryDisposition, TransmissionState,
    };

    for (rows, expected) in [
        (
            Some("* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n"),
            AccountErrorKind::Protocol(ProtocolErrorKind::MissingField),
        ),
        (
            Some("* 1 FETCH (UID 1 BODY[] {3}\r\nabc)\r\n"),
            AccountErrorKind::Protocol(ProtocolErrorKind::MissingField),
        ),
        (Some(""), AccountErrorKind::NotFound(ResourceKind::Message)),
        (
            None,
            AccountErrorKind::Transport(bifrost_types::TransportErrorKind::Network),
        ),
    ] {
        let (conn, mut server) = driver_pair(&preauth_greeting("IMAP4rev1 UIDPLUS")).await;
        let mut parts = scripted_account_parts(conn, 1);
        let cfg = crate::account::SmtpSubmissionConfig::new(
            "smtp.invalid",
            crate::account::SubmissionTls::None,
            bifrost_types::Address::bare("user@example.com"),
        );
        let submission = super::super::submission::SubmissionTransport::build_with_connector(
            &cfg,
            &crate::types::Credentials::password("user", "pass"),
            None,
            bifrost_net_core::BandwidthBudget::default(),
            Some(ScriptedConnector::new(|| {
                panic!("incomplete fetch must not submit")
            })),
        )
        .unwrap();
        parts.submission = Some(std::sync::Arc::new(submission));
        let account = ImapAccount::new(parts);
        let script = tokio::spawn(async move {
            let line = read_line(&mut server).await;
            respond(&mut server, &format!("* 1 EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Seen)\r\n* OK [UIDVALIDITY 7] epoch\r\n{} OK selected\r\n", tag_of(&line))).await;
            let line = read_line(&mut server).await;
            assert!(line.contains("UID FETCH 1"), "{line}");
            if let Some(rows) = rows {
                respond(
                    &mut server,
                    &format!("{rows}{} OK fetched\r\n", tag_of(&line)),
                )
                .await;
                Some(server)
            } else {
                None
            }
        });
        let id = ObjectId("imap4:06:Drafts:1:007:001".into());
        let error = draft_send(account, DraftHandle(id.0.clone()), None, None)
            .await
            .unwrap_err();
        let _server = script.await.unwrap();
        assert_eq!(error.kind(), &expected);
        assert_eq!(error.operation(), Some(AccountOperation::DraftSend));
        assert!(error.partial_commit().is_none());
        assert!(error.chain().iter().any(|cause| matches!(
            cause,
            Cause::Attempt(attempt) if attempt.transmission_state == TransmissionState::Unsent
        )));
        if rows.is_none() {
            assert!(matches!(
                error.recovery(),
                RecoveryClass::Retry(RetryAdvice {
                    disposition: RetryDisposition::SameRequest,
                    ..
                })
            ));
        }
        if rows == Some("") {
            assert_eq!(error.scope(), Some(&ErrorScope::Message { id }));
        }
    }
}
