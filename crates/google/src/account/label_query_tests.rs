use super::tests::scripted_account;
use bifrost_net::test_support::{Canned, ScriptedDispatch, canned};
use bifrost_types::{
    Account, ContainerId, FilterAction, FilterCondition, FilterRuleCreate, LabelId, SearchFilter,
    SearchRequest, ServerFilter, ServerFilterCreate,
};
use http::StatusCode;

fn ok(body: &'static [u8]) -> Canned {
    canned(StatusCode::OK, body)
}

fn labels() -> Canned {
    ok(br#"{"labels":[{"id":"Label_1","name":"Team A/B"},{"id":"Label_2","name":"{OR}:\u00e9"}]}"#)
}

fn collision() -> Canned {
    ok(br#"{"labels":[{"id":"Label_1","name":"A B"},{"id":"Label_2","name":"a-b"}]}"#)
}

fn request() -> SearchRequest {
    let mut request = SearchRequest::default();
    request.filter = Some(SearchFilter::Not(Box::new(SearchFilter::Labeled(LabelId(
        "Label_1".into(),
    )))));
    request
}

fn rule() -> ServerFilterCreate {
    ServerFilterCreate::Rule(FilterRuleCreate {
        name: None,
        is_enabled: true,
        condition: FilterCondition::InContainer(ContainerId("Label_1".into())),
        actions: vec![FilterAction::Delete],
        stop_processing: false,
    })
}

#[tokio::test]
async fn names_in_residual_and_mixed_thread_queries_only() {
    let script = ScriptedDispatch::new([
        ok(b"{}"),
        ok(b"{}"),
        labels(),
        ok(b"{}"),
        labels(),
        ok(b"{}"),
    ]);
    let (account, _net) = scripted_account(&script);
    account
        .search(SearchRequest::provider("budget"))
        .await
        .unwrap();
    let mut mixed = SearchRequest::provider("budget");
    mixed.filter = Some(SearchFilter::In(ContainerId("Label_1".into())));
    account.search_messages(mixed.clone()).await.unwrap();
    account.search(mixed).await.unwrap();
    let mut nested = request();
    nested.filter = Some(SearchFilter::Or(vec![
        nested.filter.take().unwrap(),
        SearchFilter::In(ContainerId("Label_2".into())),
    ]));
    account.search_messages(nested).await.unwrap();
    let requests = script.requests();
    assert_eq!(requests.len(), 6);
    assert!(requests[1].url.as_str().contains("labelIds=Label_1"));
    for (i, term) in [
        (3, "label:Team-A-B (budget)"),
        (5, "((-(label:Team-A-B)) OR (label:\"{OR}:\u{e9}\"))"),
    ] {
        assert!(requests[i - 1].url.as_str().ends_with("/labels"));
        let url = url::Url::parse(requests[i].url.as_str()).unwrap();
        assert!(
            url.query_pairs().any(|(k, v)| k == "q" && v == term),
            "{url}"
        );
    }
}

#[tokio::test]
async fn negation_never_guesses_or_uses_stale_names() {
    for response in [
        collision(),
        ok(br#"{"labels":[]}"#),
        ok(br#"{"labels":[{"id":"Label_1","name":"a\") OR (in:trash"}]}"#),
        canned(StatusCode::SERVICE_UNAVAILABLE, b"{}"),
    ] {
        let script = ScriptedDispatch::new([labels(), response]);
        let (account, _net) = scripted_account(&script);
        account.containers_list().await.unwrap();
        account.search_messages(request()).await.unwrap_err();
        assert!(script.requests()[1].url.as_str().ends_with("/labels"));
    }
}

#[tokio::test]
async fn destructive_filter_refuses_collision_at_validation_and_creation() {
    let script = ScriptedDispatch::new([collision(), collision()]);
    let (account, _net) = scripted_account(&script);
    assert!(
        !account
            .filter_validate(rule())
            .await
            .unwrap()
            .diagnostics
            .is_empty()
    );
    assert!(account.filter_create(rule()).await.is_err());
    assert_eq!(script.requests().len(), 2);
    assert!(
        script
            .requests()
            .iter()
            .all(|r| r.method == http::Method::GET)
    );
}

#[tokio::test]
async fn stored_names_and_legacy_ids_recover_identity_and_detect_reuse() {
    let listed = br#"{"filter":[{"id":"old","criteria":{"query":"label:Label_1"},"action":{}},{"id":"new","criteria":{"query":"label:Team-A-B"},"action":{}}]}"#;
    let script = ScriptedDispatch::new([
        labels(),
        ok(br#"{"id":"new","criteria":{},"action":{}}"#),
        ok(listed),
        labels(),
        ok(listed),
        ok(br#"{"labels":[{"id":"Label_1","name":"New"},{"id":"Label_3","name":"Team-A-B"}]}"#),
    ]);
    let (account, _net) = scripted_account(&script);
    let _created = account.filter_create(rule()).await.unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(script.requests()[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["criteria"]["query"], "label:Team-A-B");
    for reused in [false, true] {
        let rules = account.filters_list().await.unwrap();
        assert_eq!(rules.len(), 2);
        for filter in rules {
            let ServerFilter::Rule(rule) = filter else {
                panic!()
            };
            if reused && rule.id.0 == "new" {
                assert!(matches!(
                    rule.condition,
                    FilterCondition::ProviderExpression { .. }
                ));
            } else {
                assert!(
                    matches!(rule.condition, FilterCondition::InContainer(id) if id.0 == "Label_1")
                );
            }
        }
    }
}

#[tokio::test]
async fn listed_label_groups_preserve_negation_and_leave_unknown_names_raw() {
    let script = ScriptedDispatch::new([
        ok(br#"{"filter":[{"id":"one","criteria":{"query":"((label:Label_1) OR (-(label:Team-A-B)))","negatedQuery":"label:Old"},"action":{}}]}"#),
        labels(),
    ]);
    let (account, _net) = scripted_account(&script);
    let rules = account.filters_list().await.unwrap();
    let ServerFilter::Rule(rule) = &rules[0] else {
        panic!()
    };
    let FilterCondition::And(items) = &rule.condition else {
        panic!()
    };
    let FilterCondition::Or(terms) = &items[0] else {
        panic!()
    };
    assert!(matches!(&terms[0], FilterCondition::InContainer(id) if id.0 == "Label_1"));
    assert!(matches!(&terms[1], FilterCondition::Not(c)
        if matches!(&**c, FilterCondition::InContainer(id) if id.0 == "Label_1")));
    assert!(matches!(&items[1], FilterCondition::Not(c)
        if matches!(&**c, FilterCondition::ProviderExpression { expression, .. } if expression == "label:Old")));
}

#[tokio::test]
async fn deleted_legacy_id_is_not_a_different_labels_name() {
    let script = ScriptedDispatch::new([
        ok(br#"{"filter":[{"id":"one","criteria":{"query":"label:Label_9"},"action":{}}]}"#),
        ok(br#"{"labels":[{"id":"Label_1","name":"Label_9"}]}"#),
    ]);
    let (account, _net) = scripted_account(&script);
    let rules = account.filters_list().await.unwrap();
    let ServerFilter::Rule(rule) = &rules[0] else {
        panic!()
    };
    assert!(
        matches!(&rule.condition, FilterCondition::ProviderExpression { expression, .. }
        if expression == "label:Label_9")
    );
}

#[tokio::test]
async fn label_next_to_body_text_still_reads_as_a_container() {
    let script = ScriptedDispatch::new([
        ok(br#"{"filter":[{"id":"one","criteria":{"query":"label:Team-A-B budget"},"action":{}}]}"#),
        labels(),
    ]);
    let (account, _net) = scripted_account(&script);
    let rules = account.filters_list().await.unwrap();
    let ServerFilter::Rule(rule) = &rules[0] else {
        panic!()
    };
    let FilterCondition::And(items) = &rule.condition else {
        panic!()
    };
    assert!(matches!(&items[0], FilterCondition::InContainer(id) if id.0 == "Label_1"));
}

#[tokio::test]
async fn unicode_whitespace_cannot_trim_to_a_different_filter_target() {
    let script = ScriptedDispatch::new([ok(
        br#"{"labels":[{"id":"Label_1","name":"\u00a0Work"},{"id":"Label_2","name":"Work"}]}"#,
    )]);
    let (account, _net) = scripted_account(&script);
    assert!(
        !account
            .filter_validate(rule())
            .await
            .unwrap()
            .diagnostics
            .is_empty()
    );
}

#[tokio::test]
async fn lost_label_read_before_filter_create_is_retryable() {
    let script = ScriptedDispatch::new([Canned::Error(bifrost_net::Error::Network {
        message: "lost".into(),
        transmission_state: bifrost_types::TransmissionState::InFlight,
        source: None,
    })]);
    let (account, _net) = scripted_account(&script);
    let error = account.filter_create(rule()).await.unwrap_err();
    assert_eq!(
        error.operation(),
        Some(bifrost_types::AccountOperation::FilterCreate)
    );
    assert!(
        matches!(error.recovery(), bifrost_types::RecoveryClass::Retry(_)),
        "{error:?}"
    );
    assert_eq!(script.requests()[0].method, http::Method::GET);
}
