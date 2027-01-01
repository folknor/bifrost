use super::test_support::*;

/// The draft was marked deleted but the expunge failed: the send still
/// succeeds, and the discard failure is attributed to `DraftDiscard` with the
/// committed MarkedDeleted step: the follow-up is `draft_discard`, never a
/// re-driven send.
#[tokio::test]
async fn draft_send_reports_a_failed_expunge_with_its_partial_commit() {
    let receipt = draft_send_with_discard("OK stored", Some("NO [UNAVAILABLE] busy"))
        .await
        .expect("the message was sent");
    let error = assert_discard_failure(&receipt);
    assert_eq!(
        error
            .partial_commit()
            .expect("marked deleted is recorded")
            .steps()[0]
            .effect(),
        Some(bifrost_types::StepEffect::MarkedDeleted)
    );
}

/// A refused STORE committed nothing, so the discard failure is a plain error.
#[tokio::test]
async fn draft_send_reports_a_refused_discard_without_a_partial_commit() {
    let receipt = draft_send_with_discard("NO [UNAVAILABLE] busy", None)
        .await
        .expect("the message was sent");
    assert!(assert_discard_failure(&receipt).partial_commit().is_none());
}

/// A clean discard leaves the receipt without a discard failure.
#[tokio::test]
async fn draft_send_with_a_clean_discard_reports_none() {
    let receipt = draft_send_with_discard("OK stored", Some("OK expunged"))
        .await
        .expect("the message was sent");
    assert!(receipt.draft_discard.is_none());
}

/// The call's own `save_to_sent` overrides the account default in both
/// directions: a decline over a requesting default files nothing
/// (`NotRequested`), and a request over a declining default attempts the copy
/// (`NotFiled(NoSentFolder)`, the scripted account resolving no Sent folder).
/// Either way the receipt id is a correlation token, since no APPENDUID
/// identifies a Sent copy.
#[tokio::test]
async fn draft_send_save_to_sent_overrides_the_account_default() {
    let cases = [
        (true, Some(false), None),
        (
            false,
            Some(true),
            Some(bifrost_types::SentCopyNotFiled::NoSentFolder),
        ),
    ];
    for (default, save_to_sent, not_filed) in cases {
        let receipt = draft_send_scripted_saving(
            "IMAP4rev1 UIDPLUS",
            "OK stored",
            DiscardTail::UidExpunge("OK expunged"),
            default,
            save_to_sent,
            None,
        )
        .await
        .expect("the message was sent");
        match (not_filed, &receipt.sent_copy) {
            (None, bifrost_types::SentCopy::NotRequested) => {}
            (Some(expected), bifrost_types::SentCopy::NotFiled { reason, .. })
                if *reason == expected => {}
            (_, other) => panic!("default {default}, call {save_to_sent:?}: {other:?}"),
        }
        assert!(matches!(
            receipt.id,
            bifrost_types::SubmissionRef::Correlation(_)
        ));
    }
}

/// The draft FETCH answer naming another message in Drafts is another
/// client's change there: the folder is woken, once despite the later
/// commands on it; a FETCH carrying only the draft wakes nothing.
#[tokio::test]
async fn draft_send_fetch_naming_another_draft_wakes_drafts() {
    let woken = draft_send_through(DraftScript {
        fetch_extra: "* 2 FETCH (UID 4 FLAGS (\\Seen))\r\n",
        ..DraftScript::plain(SENT_DRAFT.to_owned())
    })
    .await;
    woken.outcome.expect("the send succeeds");
    assert_eq!(
        woken.wakes,
        vec![crate::account::folder_scope(
            &crate::types::MailboxName::new("Drafts").unwrap()
        )]
    );
    let quiet = draft_send_through(DraftScript::plain(SENT_DRAFT.to_owned())).await;
    quiet.outcome.expect("the send succeeds");
    assert!(quiet.wakes.is_empty(), "{:?}", quiet.wakes);
}

#[tokio::test]
async fn draft_send_stamps_the_queued_origination_instant() {
    draft_send_scripted_saving(
        "IMAP4rev1 UIDPLUS",
        "OK stored",
        DiscardTail::UidExpunge("OK expunged"),
        false,
        None,
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(750)),
    )
    .await
    .expect("the SMTP transcript contains the queued instant, floored to seconds");
}

/// A read receipt saved as a draft goes out as the raw lane sends one:
/// `MAIL FROM:<>` although it names its author, RCPT TO its own recipients
/// including a folded Bcc, which leaves the payload whole.
#[tokio::test]
async fn draft_send_sends_a_saved_read_receipt_with_the_null_reverse_path() {
    const RECEIPT: &str = "Date: Mon, 1 Jan 2001 00:00:00 +0000\r\n\
        From: user@example.com\r\n\
        To: a@example.com\r\n\
        Bcc: b@example.com,\r\n \
        c@example.com\r\n\
        Message-ID: <mdn1@example.com>\r\n\
        Content-Type: multipart/report; report-type=disposition-notification; boundary=x\r\n\
        \r\n\
        --x--\r\n";
    const RECEIPT_ON_THE_WIRE: &str = "Date: Sun, 9 Sep 2001 01:46:40 +0000\r\n\
        From: user@example.com\r\n\
        To: a@example.com\r\n\
        Message-ID: <mdn1@example.com>\r\n\
        Content-Type: multipart/report; report-type=disposition-notification; boundary=x\r\n\
        \r\n\
        --x--\r\n";
    let sent = draft_send_through(DraftScript {
        saved: RECEIPT.to_owned(),
        mail_from: "",
        rcpts: &["a@example.com", "b@example.com", "c@example.com"],
        ..DraftScript::plain(RECEIPT_ON_THE_WIRE.to_owned())
    })
    .await;
    let receipt = sent.outcome.expect("the receipt was sent");
    assert!(receipt.draft_discard.is_none());
}

/// A draft another client saved without a Message-ID is given one at
/// finalization, and the same id is on the wire, in the Sent copy and in
/// the receipt's correlation token.
#[tokio::test]
async fn draft_send_stamps_one_message_id_on_the_wire_the_sent_copy_and_the_receipt() {
    const SAVED: &str = "From: user@example.com\r\n\
        To: to@example.com\r\n\
        Subject: hi\r\n\
        \r\n\
        body\r\n";
    const FINALIZED: &str = "Date: Sun, 9 Sep 2001 01:46:40 +0000\r\n\
        Message-ID: <stamped.user@example.com>\r\n\
        From: user@example.com\r\n\
        To: to@example.com\r\n\
        Subject: hi\r\n\
        \r\n\
        body\r\n";
    let sent = draft_send_through(DraftScript {
        greeting_caps: "IMAP4rev1 LITERAL+ UIDPLUS",
        save_to_sent: Some(true),
        saved: SAVED.to_owned(),
        sent_append: Some("OK filed"),
        mint: |candidates| format!("stamped.{}", candidates[0].address),
        ..DraftScript::plain(FINALIZED.to_owned())
    })
    .await;
    let receipt = sent.outcome.expect("the message was sent");
    assert_eq!(sent.appended.unwrap(), FINALIZED.as_bytes());
    assert_eq!(
        receipt.id,
        bifrost_types::SubmissionRef::Correlation(bifrost_types::CorrelationToken(
            "imapmsgid1:stamped.user@example.com".into()
        ))
    );
}

/// The flags a draft is stored with, as the FETCH answers them: a stale row,
/// another message's, then the draft's current ones.
const DRAFT_FLAG_ROWS: &str = "* 1 FETCH (UID 1 FLAGS (\\Draft Stale))\r\n\
    * 2 FETCH (UID 4 FLAGS (Foreign))\r\n";
const DRAFT_FLAGS: &str = "* 1 FETCH (UID 1 FLAGS (\\Draft \\Deleted \\Seen \\Flagged \
    $Important ProjectBlue projectblue $Bifrost-Draft-Save-01))\r\n";

/// The Sent copy takes the flags the draft has when it is read, not those
/// about the draft itself nor a bifrost marker.
#[tokio::test]
async fn draft_send_files_the_sent_copy_with_the_drafts_flags() {
    let sent = draft_send_through(DraftScript {
        greeting_caps: "IMAP4rev1 LITERAL+ UIDPLUS",
        save_to_sent: Some(true),
        sent_append: Some("OK filed"),
        sent_flags: "\\Seen \\Flagged $Important ProjectBlue",
        fetch_extra: DRAFT_FLAG_ROWS,
        fetch_after: DRAFT_FLAGS,
        ..DraftScript::plain(SENT_DRAFT.to_owned())
    })
    .await;
    let receipt = sent.outcome.expect("the message was sent");
    assert!(matches!(
        receipt.sent_copy,
        bifrost_types::SentCopy::Filed { id: None }
    ));
    assert!(receipt.draft_discard.is_none());
}

/// A server that refuses the draft's flags in Sent still gets the copy, the
/// same bytes with `\Seen` alone, and that APPEND names it on the receipt.
#[tokio::test]
async fn draft_send_files_the_sent_copy_without_flags_the_server_refuses() {
    for refusal in ["NO [LIMIT] too many flags", "BAD unknown flag"] {
        let sent = draft_send_through(DraftScript {
            greeting_caps: "IMAP4rev1 LITERAL+ UIDPLUS",
            save_to_sent: Some(true),
            sent_append: Some("OK [APPENDUID 7 3] filed"),
            sent_flags: "\\Seen \\Flagged $Important ProjectBlue",
            sent_refusal: Some(refusal),
            fetch_after: DRAFT_FLAGS,
            ..DraftScript::plain(SENT_DRAFT.to_owned())
        })
        .await;
        let receipt = sent.outcome.expect("the message was sent");
        assert_eq!(sent.appended.unwrap(), SENT_DRAFT.as_bytes());
        assert!(matches!(
            receipt.sent_copy,
            bifrost_types::SentCopy::Filed { id: Some(_) }
        ));
        assert!(receipt.draft_discard.is_none());
    }
}

/// Without UIDPLUS, `draft_send` still discards: `UID SEARCH DELETED` finds
/// only the draft just marked, so the plain EXPUNGE runs and the receipt is
/// clean.
#[tokio::test]
async fn draft_send_without_uidplus_discards_through_the_guarded_expunge() {
    let tail = DiscardTail::Fallback {
        deleted: "1",
        expunge: true,
    };
    let receipt = draft_send_scripted("IMAP4rev1", "OK stored", tail)
        .await
        .expect("the message was sent");
    assert!(receipt.draft_discard.is_none());
}

/// Without UIDPLUS and with another `\Deleted` message in Drafts, no EXPUNGE
/// is sent (the script would hang the send past its timeout): the draft stays
/// flagged, and the receipt carries an `Unsupported(DraftDiscard)` failure with
/// the MarkedDeleted step.
#[tokio::test]
async fn draft_send_without_uidplus_never_expunges_a_foreign_deleted_message() {
    let tail = DiscardTail::Fallback {
        deleted: "1 9",
        expunge: false,
    };
    let receipt = draft_send_scripted("IMAP4rev1", "OK stored", tail)
        .await
        .expect("the message was sent");
    let error = assert_discard_failure(&receipt);
    assert_eq!(
        error.kind(),
        &AccountErrorKind::Unsupported(AccountOperation::DraftDiscard)
    );
    assert_eq!(
        error
            .partial_commit()
            .expect("marked deleted is recorded")
            .steps()[0]
            .effect(),
        Some(bifrost_types::StepEffect::MarkedDeleted)
    );
}

/// The follow-up a failed post-send discard names is reachable on a bare
/// server: `draft_discard`, with the capabilities a server without UIDPLUS or
/// IMAP4rev2 really gets, goes to the wire and completes once the foreign
/// `\Deleted` message is gone.
#[tokio::test]
async fn draft_discard_on_a_bare_server_retries_a_failed_post_send_discard() {
    let (conn, mut server) = driver_pair(&preauth_greeting("IMAP4rev1")).await;
    let profile = crate::types::ServerProfile::new(Vec::new(), Vec::new());
    let account = ImapAccount::new(ImapAccountParts {
        capabilities: crate::account::capabilities::build_capabilities(
            &profile,
            &[],
            false,
            None,
            None,
            true,
            false,
            1,
        ),
        ..scripted_account_parts(conn, 1)
    });
    let script = tokio::spawn(async move {
        let line = read_line(&mut server).await;
        assert!(line.contains("SELECT"), "expected SELECT, got {line}");
        respond(
            &mut server,
            &format!(
                "* 1 EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Deleted)\r\n\
                 * OK [UIDVALIDITY 7] epoch\r\n{} OK selected\r\n",
                tag_of(&line)
            ),
        )
        .await;
        crate::account::test_support::ordinary_flags(&mut server, &[1]).await;
        let line = read_line(&mut server).await;
        assert!(line.contains("UID STORE"), "expected UID STORE, got {line}");
        respond(&mut server, &format!("{} OK stored\r\n", tag_of(&line))).await;
        let line = read_line(&mut server).await;
        assert!(
            line.contains("UID SEARCH DELETED"),
            "expected UID SEARCH DELETED, got {line}"
        );
        respond(
            &mut server,
            &format!("* SEARCH 1\r\n{} OK searched\r\n", tag_of(&line)),
        )
        .await;
        let line = read_line(&mut server).await;
        assert!(
            line.ends_with(" EXPUNGE\r\n") && !line.contains("UID"),
            "expected a plain EXPUNGE, got {line}"
        );
        respond(
            &mut server,
            &format!("* 1 EXPUNGE\r\n{} OK expunged\r\n", tag_of(&line)),
        )
        .await;
        let line = read_line(&mut server).await;
        assert!(
            line.contains("UID SEARCH UID 1"),
            "expected the removal probe, got {line}"
        );
        respond(
            &mut server,
            &format!("* SEARCH\r\n{} OK searched\r\n", tag_of(&line)),
        )
        .await;
        server
    });
    let draft = crate::account::encode_object_id(
        &crate::types::MailboxName::new("Drafts").unwrap(),
        crate::types::UidValidity::new(7).expect("nonzero epoch"),
        crate::types::Uid::new(1).expect("valid protocol test value"),
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        crate::account::compose::draft_discard(account, bifrost_types::DraftHandle(draft.0)),
    )
    .await
    .expect("draft_discard must finish")
    .expect("the retried discard completes");
    let _server = script.await.unwrap();
}

// A stale writer can put `\Draft` back even after the message went out.
const PROTECTED_FLAGS: &[&str] = &[
    "$Bifrost-Held",
    "\\Draft $BIFROST-HELD",
    "\\Draft $Bifrost-Consumed",
    "\\Draft $Bifrost-Rescheduling",
    "\\Draft $Bifrost-Withdrawing-01",
    "\\Draft $Bifrost-Withdrawn-01",
    "\\Draft $Bifrost-Dispatching-01",
    "\\Draft $Bifrost-Cancelling-01",
];

#[tokio::test(start_paused = true)]
async fn protected_draft_send_never_dials_smtp() {
    for flags in PROTECTED_FLAGS {
        let sent = draft_send_under_deadlines(
            "IMAP4rev1 UIDPLUS",
            |cfg| cfg,
            false,
            |mut server| async move {
                let row = format!("* 1 FETCH (UID 1 FLAGS ({flags}))\r\n");
                serve_draft_preflight(&mut server, SAVED_DRAFT, "", &row).await;
                server
            },
        )
        .await;
        assert_eq!(sent.dials, 0, "{flags}");
        let error = sent.outcome.unwrap_err();
        assert_eq!(
            error.kind(),
            &AccountErrorKind::Unsupported(AccountOperation::DraftSend)
        );
        assert_eq!(
            error.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::RequestShape)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn protected_draft_discard_stops_before_store() {
    for flags in PROTECTED_FLAGS {
        let (conn, mut server) = driver_pair(&preauth_greeting("IMAP4rev1 UIDPLUS")).await;
        let mut parts = scripted_account_parts(conn, 1);
        parts.capabilities.pim_methods.draft_discard = true;
        let script = tokio::spawn(async move {
            let row = format!("* 1 FETCH (UID 1 FLAGS ({flags}))\r\n");
            serve_discard_read(&mut server, &row).await;
            server
        });
        let error =
            crate::account::compose::draft_discard(ImapAccount::new(parts), scripted_draft())
                .await
                .unwrap_err();
        let _server = script.await.unwrap();
        assert_eq!(
            error.kind(),
            &AccountErrorKind::Unsupported(AccountOperation::DraftDiscard)
        );
        assert_eq!(
            error.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::RequestShape)
        );
    }
}

/// Discarding a draft the FLAGS read proves gone is done without a write. A
/// row without its UID may be the draft itself, so beside one the draft is not
/// called gone, and nothing is written either.
#[tokio::test(start_paused = true)]
async fn discarding_a_vanished_draft_is_done_and_an_unnamed_row_proves_nothing() {
    for (rows, done) in [
        ("", true),
        ("* 2 FETCH (UID 4 FLAGS (\\Seen))\r\n", true),
        ("* 1 FETCH (FLAGS (\\Draft))\r\n", false),
        ("* 1 FETCH (UID 1)\r\n", false),
    ] {
        let (conn, mut server) = driver_pair(&preauth_greeting("IMAP4rev1 UIDPLUS")).await;
        let mut parts = scripted_account_parts(conn, 1);
        parts.capabilities.pim_methods.draft_discard = true;
        let script = tokio::spawn(async move {
            serve_discard_read(&mut server, rows).await;
            server
        });
        // A write would wait for an answer the script never gives, and fail.
        let result =
            crate::account::compose::draft_discard(ImapAccount::new(parts), scripted_draft()).await;
        let _server = script.await.unwrap();
        if done {
            result.expect("nothing is left to discard");
            continue;
        }
        let error = result.expect_err("the draft may still be there");
        assert_eq!(
            error.kind(),
            &AccountErrorKind::Protocol(bifrost_types::ProtocolErrorKind::MissingField),
            "{rows}"
        );
        assert_eq!(error.operation(), Some(AccountOperation::DraftDiscard));
        assert!(error.partial_commit().is_none());
    }
}
