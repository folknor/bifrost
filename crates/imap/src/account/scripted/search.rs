use super::test_support::*;

/// Every page call re-runs the search. Resuming by offset into the fresh
/// result skipped the boundary survivor when an earlier result was expunged
/// between pages; the cursor is a position, so the survivor is returned.
#[tokio::test]
async fn search_messages_returns_the_boundary_survivor_after_an_earlier_expunge() {
    use bifrost_types::{SearchFilter, SearchRequest};
    let inbox = crate::types::MailboxName::new("INBOX").unwrap();
    let request = |cursor: Option<bifrost_types::PageCursor>| {
        let mut request = SearchRequest::filter(SearchFilter::In(ContainerId("INBOX".to_owned())));
        request.limit = Some(2);
        request.page_cursor = cursor;
        request
    };
    let ids = |uids: &[u32]| {
        uids.iter()
            .map(|uid| {
                crate::account::encode_object_id(
                    &inbox,
                    crate::types::UidValidity::new(7).expect("nonzero epoch"),
                    crate::types::Uid::new(*uid).expect("nonzero test UID"),
                )
            })
            .collect::<Vec<_>>()
    };

    let first = search_page_against("* SEARCH 101 102 103 104", |account| {
        crate::account::search::search_messages(account, request(None))
    })
    .await;
    assert_eq!(first.items, ids(&[101, 102]));

    // 101 is expunged before page two, whose window starts above 102.
    let cursor = first.next_cursor.clone();
    let second = search_page_against("* SEARCH 103 104", move |account| {
        crate::account::search::search_messages(account, request(cursor))
    })
    .await;
    assert_eq!(second.items, ids(&[103, 104]));
    assert_eq!(second.next_cursor, None);
}

/// An ESEARCH answer carrying a result option the client does not model
/// (here an unrequested `PARTIAL`) may omit matches. The decoded hits stay on
/// the page, and the folder is a skipped scope with no total, so a consumer
/// proving absence (a reply reconciled against Sent) is not told the folder
/// was covered. The gap rides the cursor of a page that fills mid-folder.
#[tokio::test]
async fn search_messages_keeps_hits_and_discloses_an_answer_that_may_omit_matches() {
    use bifrost_types::{AccountErrorKind, ErrorScope, ProtocolErrorKind, SearchFilter};
    use bifrost_types::{PageCursor, SearchRequest};
    let inbox = crate::types::MailboxName::new("INBOX").unwrap();
    let request = |limit: u32, cursor: Option<PageCursor>| {
        let mut request = SearchRequest::filter(SearchFilter::In(ContainerId("INBOX".to_owned())));
        request.provider_query = Some("HEADER Message-ID \"<a@b>\"".to_owned());
        request.limit = Some(limit);
        request.page_cursor = cursor;
        request
    };
    let id = |uid: u32| {
        crate::account::encode_object_id(
            &inbox,
            crate::types::UidValidity::new(7).unwrap(),
            crate::types::Uid::new(uid).unwrap(),
        )
    };
    let flagged = "* ESEARCH UID ALL 101:102 PARTIAL (1:1 103)";
    let assert_gap = |page: &bifrost_types::page::Page<bifrost_types::ids::ObjectId>| {
        assert_eq!(page.skipped_scopes.len(), 1, "{page:?}");
        assert_eq!(
            page.skipped_scopes[0].scope,
            ErrorScope::Cursor(crate::account::folder_scope(&inbox))
        );
        assert_eq!(
            page.skipped_scopes[0].error.kind(),
            &AccountErrorKind::Protocol(ProtocolErrorKind::MissingField)
        );
        assert_eq!(page.estimated_total, None);
    };

    let whole = search_page_against(flagged, move |account| {
        crate::account::search::search_messages(account, request(10, None))
    })
    .await;
    assert_eq!(whole.items, [id(101), id(102)]);
    assert_eq!(whole.next_cursor, None);
    assert_gap(&whole);

    let first = search_page_against(flagged, move |account| {
        crate::account::search::search_messages(account, request(1, None))
    })
    .await;
    assert_eq!(first.items, [id(101)]);
    assert_gap(&first);
    // The resumed folder now answers cleanly, but the earlier answer may
    // have omitted a match below the cursor: the gap stays.
    let cursor = first.next_cursor.clone();
    assert!(cursor.is_some());
    let second = search_page_against("* SEARCH 102", move |account| {
        crate::account::search::search_messages(account, request(1, cursor))
    })
    .await;
    assert_eq!(second.items, [id(102)]);
    assert_gap(&second);

    let clean = search_page_against("* SEARCH 101 102", move |account| {
        crate::account::search::search_messages(account, request(10, None))
    })
    .await;
    assert!(clean.skipped_scopes.is_empty());
    assert_eq!(clean.estimated_total, Some(2));
}

/// Thread search pages by each thread's lowest member UID, not by the
/// server's thread order, so the same expunge cannot skip a thread.
#[tokio::test]
async fn thread_search_pages_by_lowest_member_uid() {
    use bifrost_types::{SearchFilter, SearchRequest};
    let inbox = crate::types::MailboxName::new("INBOX").unwrap();
    let request = |cursor: Option<bifrost_types::PageCursor>| {
        let mut request = SearchRequest::filter(SearchFilter::In(ContainerId("INBOX".to_owned())));
        request.limit = Some(1);
        request.page_cursor = cursor;
        request
    };

    let first = search_page_against("* THREAD (104)(102 105)(101)(103)", |account| {
        crate::account::search::search(account, request(None))
    })
    .await;
    assert_eq!(
        first.items,
        vec![crate::account::encode_thread_id(
            &inbox,
            crate::types::UidValidity::new(7).expect("nonzero epoch"),
            &crate::types::set::UidSet::from_numbers([101])
        )]
    );

    // Thread 101 is expunged; an offset of 1 would land past thread 102.
    let cursor = first.next_cursor.clone();
    let second = search_page_against("* THREAD (104)(102 105)(103)", move |account| {
        crate::account::search::search(account, request(cursor))
    })
    .await;
    assert_eq!(
        second.items,
        vec![crate::account::encode_thread_id(
            &inbox,
            crate::types::UidValidity::new(7).expect("nonzero epoch"),
            &crate::types::set::UidSet::from_numbers([102, 105])
        )]
    );
}

#[tokio::test]
async fn account_wide_search_reconciles_stale_folders_before_selecting() {
    use bifrost_types::{Account, SearchRequest};

    for op in [AccountOperation::Search, AccountOperation::SearchMessages] {
        let folders = FolderRegistry::from_list(vec![crate::types::MailboxInfo {
            name: crate::types::MailboxName::new("Old").unwrap(),
            ..Default::default()
        }]);
        folders.mark_personal_stale();
        let (conn, mut server) =
            driver_pair(&preauth_greeting("IMAP4rev1 THREAD=REFERENCES")).await;
        let mut parts = scripted_account_parts(conn, 1);
        parts.folders = Arc::new(folders);
        parts.capabilities.pim_methods.search = true;
        parts.capabilities.pim_methods.search_messages = true;
        let account = ImapAccount::new(parts);
        let script = async {
            let list = read_line(&mut server).await;
            assert!(list.contains("LIST \"\" \"*\""), "{list}");
            respond(
                &mut server,
                &format!("{} NO refresh refused\r\n", tag_of(&list)),
            )
            .await;
        };
        let search = async {
            match op {
                AccountOperation::Search => {
                    account.search(SearchRequest::default()).await.unwrap_err()
                }
                _ => account
                    .search_messages(SearchRequest::default())
                    .await
                    .unwrap_err(),
            }
        };
        tokio::pin!(search);
        let error = tokio::select! {
            error = &mut search => error,
            () = script => search.await,
        };
        assert_eq!(error.operation(), Some(op));
        assert_eq!(
            error.recovery(),
            &bifrost_types::RecoveryClass::ProviderRefused
        );
        assert!(account.folders.personal_stale());
    }
}

#[tokio::test]
async fn folder_search_missing_response_keeps_healthy_results() {
    use bifrost_types::{
        Account, AccountErrorKind, AttachmentFilter, ErrorScope, ProtocolErrorKind, SearchFilter,
        SearchRequest,
    };

    for op in [AccountOperation::Search, AccountOperation::SearchMessages] {
        let (conn, mut server) =
            driver_pair(&preauth_greeting("IMAP4rev1 UNSELECT THREAD=REFERENCES")).await;
        let bad = crate::types::MailboxName::new("Broken").unwrap();
        let healthy = crate::types::MailboxName::new("Healthy").unwrap();
        let mut parts = scripted_account_parts(conn, 1);
        parts.folders = Arc::new(FolderRegistry::from_list(
            [bad.clone(), healthy.clone()]
                .into_iter()
                .map(|name| crate::types::MailboxInfo {
                    name,
                    ..Default::default()
                })
                .collect(),
        ));
        parts.capabilities.pim_methods.search = true;
        parts.capabilities.pim_methods.search_messages = true;
        let account = ImapAccount::new(parts);

        let script = async {
            let (command, answer) = if op == AccountOperation::Search {
                ("UID THREAD", "* THREAD (1)\r\n")
            } else {
                ("UID SEARCH", "* SEARCH 1\r\n")
            };
            for folder in [&bad, &healthy] {
                if folder == &healthy {
                    let unselect = read_line(&mut server).await;
                    assert!(unselect.contains("UNSELECT"), "{unselect}");
                    respond(&mut server, &format!("{} OK done\r\n", tag_of(&unselect))).await;
                }
                let select = read_line(&mut server).await;
                assert!(
                    select.contains("EXAMINE") && select.contains(folder.as_str()),
                    "{select}"
                );
                respond(
                    &mut server,
                    &format!(
                        "* FLAGS (\\Seen)\r\n* 1 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 1] valid\r\n{} OK [READ-ONLY] selected\r\n",
                        tag_of(&select)
                    ),
                )
                .await;
                let search = read_line(&mut server).await;
                assert!(search.contains(command), "{search}");
                respond(
                    &mut server,
                    &format!("{answer}{} OK done\r\n", tag_of(&search)),
                )
                .await;
                let fetch = read_line(&mut server).await;
                assert!(fetch.contains("BODYSTRUCTURE"), "{fetch}");
                let data = if folder == &bad {
                    "FLAGS (\\Seen)"
                } else {
                    r#"BODYSTRUCTURE ("TEXT" "PLAIN" NIL NIL NIL "7BIT" 5 1)"#
                };
                respond(
                    &mut server,
                    &format!("* 1 FETCH (UID 1 {data})\r\n{} OK done\r\n", tag_of(&fetch)),
                )
                .await;
                if folder == &healthy && op == AccountOperation::Search {
                    let thread = read_line(&mut server).await;
                    assert!(thread.contains("UID THREAD"), "{thread}");
                    respond(
                        &mut server,
                        &format!("{answer}{} OK done\r\n", tag_of(&thread)),
                    )
                    .await;
                }
            }
        };
        let search = async {
            let request = SearchRequest::filter(SearchFilter::Not(Box::new(
                SearchFilter::Attachment(AttachmentFilter::Any),
            )));
            if op == AccountOperation::Search {
                let page = account.search(request).await.unwrap();
                assert!(page.unplaced.is_empty());
                let page = page.page;
                assert_eq!(
                    page.items,
                    [crate::account::encode_thread_id(
                        &healthy,
                        crate::types::UidValidity::new(1).unwrap(),
                        &crate::types::set::UidSet::from_numbers([1]),
                    )]
                );
                (page.skipped_scopes, page.estimated_total)
            } else {
                let page = account.search_messages(request).await.unwrap();
                assert_eq!(
                    page.items,
                    [crate::account::encode_object_id(
                        &healthy,
                        crate::types::UidValidity::new(1).unwrap(),
                        crate::types::Uid::new(1).unwrap(),
                    )]
                );
                (page.skipped_scopes, page.estimated_total)
            }
        };
        tokio::pin!(search);
        let (skips, total) = tokio::select! {
            page = &mut search => page,
            () = script => search.await,
        };
        assert_eq!(total, None);
        assert_eq!(skips.len(), 1);
        assert_eq!(
            skips[0].scope,
            ErrorScope::Cursor(crate::account::folder_scope(&bad))
        );
        assert_eq!(
            skips[0].error.kind(),
            &AccountErrorKind::Protocol(ProtocolErrorKind::MissingField)
        );
        assert_eq!(skips[0].error.operation(), Some(op));
    }
}

/// Run one INBOX `search_messages` page against a server advertising `caps`
/// whose EXAMINE reports `uid_next` (when given), then answers each expected
/// command (`{tag}` in an answer is the command's tag) in order.
async fn windowed_page(
    caps: &str,
    uid_next: Option<u32>,
    limit: u32,
    exchanges: Vec<(&'static str, &'static str)>,
) -> bifrost_types::page::Page<bifrost_types::ids::ObjectId> {
    use bifrost_types::{SearchFilter, SearchRequest};
    let (conn, mut server) = driver_pair(&preauth_greeting(caps)).await;
    let mut parts = scripted_account_parts(conn, 1);
    parts.capabilities.pim_methods.search_messages = true;
    let account = ImapAccount::new(parts);
    let script = tokio::spawn(async move {
        let select = read_line(&mut server).await;
        assert!(select.contains("EXAMINE \"INBOX\""), "{select}");
        let uid_next = uid_next
            .map(|next| format!("* OK [UIDNEXT {next}] ok\r\n"))
            .unwrap_or_default();
        respond(
            &mut server,
            &format!(
                "* FLAGS (\\Seen)\r\n* 4 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 7] ok\r\n{uid_next}{} OK [READ-ONLY] done\r\n",
                tag_of(&select)
            ),
        )
        .await;
        for (expected, answer) in exchanges {
            let line = read_line(&mut server).await;
            assert!(line.contains(expected), "expected {expected:?}, got {line}");
            let tag = tag_of(&line).to_owned();
            let answer = answer.replace("{tag}", &tag);
            respond(&mut server, &format!("{answer}{tag} OK done\r\n")).await;
        }
        server
    });
    let mut request = SearchRequest::filter(SearchFilter::In(ContainerId("INBOX".to_owned())));
    request.limit = Some(limit);
    let page = tokio::time::timeout(
        Duration::from_secs(5),
        crate::account::search::search_messages(account, request),
    )
    .await
    .expect("the search call must not hang")
    .expect("the search page");
    let _server = script.await.unwrap();
    page
}

fn inbox_ids(uids: &[u32]) -> Vec<bifrost_types::ids::ObjectId> {
    let inbox = crate::types::MailboxName::new("INBOX").unwrap();
    uids.iter()
        .map(|uid| {
            crate::account::encode_object_id(
                &inbox,
                crate::types::UidValidity::new(7).unwrap(),
                crate::types::Uid::new(*uid).unwrap(),
            )
        })
        .collect()
}

/// Every message-search command is guarded to one window of at most 65,536
/// UIDs, walked upward to UIDNEXT, so a page holds at most its items plus
/// one window's answer however large the folder's result is. The walk stops
/// once the page holds one item past its limit.
#[tokio::test]
async fn message_search_walks_bounded_uid_windows_up_to_uidnext() {
    let page = windowed_page(
        "IMAP4rev1",
        Some(140_000),
        2,
        vec![
            ("UID SEARCH UID 1:65536 (ALL)\r\n", "* SEARCH\r\n"),
            (
                "UID SEARCH UID 65537:131072 (ALL)\r\n",
                "* SEARCH 70000\r\n",
            ),
            (
                "UID SEARCH UID 131073:139999 (ALL)\r\n",
                "* SEARCH 131073 131074\r\n",
            ),
        ],
    )
    .await;
    assert_eq!(page.items, inbox_ids(&[70_000, 131_073]));
    assert!(page.next_cursor.is_some());
    assert!(page.skipped_scopes.is_empty());
}

/// With ESEARCH, a MIN probe jumps over empty space to the next match, so a
/// selection without UIDNEXT can still be windowed up to the top of the UID
/// space; a MIN-less answer ends the folder. A window that found mail is
/// followed by the next window directly, an empty one by another probe.
#[tokio::test]
async fn message_search_probes_for_the_next_match_with_esearch() {
    let page = windowed_page(
        "IMAP4rev1 ESEARCH",
        None,
        10,
        vec![
            (
                "UID SEARCH RETURN (MIN) UID 1:4294967295 (ALL)\r\n",
                "* ESEARCH (TAG \"{tag}\") UID MIN 500000\r\n",
            ),
            (
                "UID SEARCH UID 500000:565535 (ALL)\r\n",
                "* SEARCH 500000 500001\r\n",
            ),
            ("UID SEARCH UID 565536:631071 (ALL)\r\n", "* SEARCH\r\n"),
            (
                "UID SEARCH RETURN (MIN) UID 631072:4294967295 (ALL)\r\n",
                "* ESEARCH (TAG \"{tag}\") UID\r\n",
            ),
        ],
    )
    .await;
    assert_eq!(page.items, inbox_ids(&[500_000, 500_001]));
    assert_eq!(page.next_cursor, None);
    assert_eq!(page.estimated_total, Some(2));
}

/// A UID outside the requested window shows the server did not apply the
/// guard, so the window is not known to be covered: the hits inside stay and
/// the folder is disclosed as not fully searched.
#[tokio::test]
async fn an_answer_outside_its_window_keeps_its_hits_and_discloses_the_folder() {
    use bifrost_types::{AccountErrorKind, ProtocolErrorKind};
    let page = windowed_page(
        "IMAP4rev1",
        Some(200),
        10,
        vec![("UID SEARCH UID 1:199 (ALL)\r\n", "* SEARCH 5 900\r\n")],
    )
    .await;
    assert_eq!(page.items, inbox_ids(&[5]));
    assert_eq!(page.estimated_total, None);
    assert_eq!(page.skipped_scopes.len(), 1);
    assert_eq!(
        page.skipped_scopes[0].error.kind(),
        &AccountErrorKind::Protocol(ProtocolErrorKind::MissingField)
    );
}

/// Without ESEARCH or UIDNEXT there is nothing to bound the windows with, so
/// the folder takes one unguarded search.
#[tokio::test]
async fn message_search_without_a_ceiling_or_esearch_searches_unguarded() {
    let page = windowed_page(
        "IMAP4rev1",
        None,
        10,
        vec![("UID SEARCH ALL\r\n", "* SEARCH 3 9\r\n")],
    )
    .await;
    assert_eq!(page.items, inbox_ids(&[3, 9]));
}

/// An empty folder (UIDNEXT 1) still gets one command carrying the query,
/// guarded to match nothing, so a query the server refuses is not answered
/// with a clean empty page.
#[tokio::test]
async fn an_empty_interval_still_sends_the_query_guarded_to_nothing() {
    let page = windowed_page(
        "IMAP4rev1",
        Some(1),
        10,
        vec![(
            "UID SEARCH UID 4294967295 NOT (ALL) (ALL)\r\n",
            "* SEARCH\r\n",
        )],
    )
    .await;
    assert!(page.items.is_empty());
    assert_eq!(page.estimated_total, Some(0));
}
