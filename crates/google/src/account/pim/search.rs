//! Gmail search operations.

use super::super::error;
use super::super::page_cursor::{self, PageOwner};
use super::super::query::{PendingSearch, PlanShape, SearchPlan, search_plan};
use super::super::{query_labels, scopes::ScopeCache};
use super::{account_error_for, non_negative_i64};
use crate::client::GmailClient;
use bifrost_types::{
    AccountError, AccountFuture, ObjectId, Page, SearchFilter, SearchRequest, ThreadId,
};
use std::sync::Arc;

const MAX_GMAIL_PAGE_SIZE: u32 = 500;

pub(crate) fn search(
    client: Arc<GmailClient>,
    cache: ScopeCache,
    owner: PageOwner,
    request: SearchRequest,
) -> AccountFuture<Result<Page<ThreadId>, AccountError>> {
    Box::pin(async move {
        let plan = resolved_query(
            &client,
            &cache,
            &request,
            bifrost_types::AccountOperation::Search,
            PlanShape::Threads,
        )
        .await?;
        let binding = &plan.binding();
        let page_token = page_token(
            &request,
            &owner,
            bifrost_types::AccountOperation::Search,
            binding,
        )?;
        let max = request
            .limit
            .unwrap_or(MAX_GMAIL_PAGE_SIZE)
            .min(MAX_GMAIL_PAGE_SIZE);
        // Gmail treats maxResults=0 as "use the default page size", so a
        // zero limit must short-circuit locally to mean "return nothing".
        if max == 0 {
            return Ok(page_cursor::empty_terminal_page());
        }
        let (threads, next) = client
            .list_threads(
                plan.q.as_deref(),
                &plan.label_ids,
                Some(max),
                page_token.as_deref(),
            )
            .await
            .map_err(|e| account_error_for(e, error::GmailErrorContext::search()))?;
        Ok(Page {
            truncated: false,
            items: threads
                .into_iter()
                .map(|thread| ThreadId(thread.id))
                .collect(),
            next_cursor: next.map(|token| {
                page_cursor::encode(
                    &owner,
                    bifrost_types::AccountOperation::Search,
                    binding,
                    &token,
                )
            }),
            estimated_total: None,
            failed_ids: Vec::new(),
            skipped_scopes: Vec::new(),
        })
    })
}

pub(crate) fn search_messages(
    client: Arc<GmailClient>,
    cache: ScopeCache,
    owner: PageOwner,
    request: SearchRequest,
) -> AccountFuture<Result<Page<ObjectId>, AccountError>> {
    Box::pin(async move {
        let plan = resolved_query(
            &client,
            &cache,
            &request,
            bifrost_types::AccountOperation::SearchMessages,
            PlanShape::Messages,
        )
        .await?;
        let binding = &plan.binding();
        let page_token = page_token(
            &request,
            &owner,
            bifrost_types::AccountOperation::SearchMessages,
            binding,
        )?;
        let max = request
            .limit
            .unwrap_or(MAX_GMAIL_PAGE_SIZE)
            .min(MAX_GMAIL_PAGE_SIZE);
        // Gmail treats maxResults=0 as "use the default page size", so a
        // zero limit must short-circuit locally to mean "return nothing".
        if max == 0 {
            return Ok(page_cursor::empty_terminal_page());
        }
        let response = client
            .list_messages(
                plan.q.as_deref(),
                &plan.label_ids,
                Some(max),
                page_token.as_deref(),
            )
            .await
            .map_err(|e| account_error_for(e, error::GmailErrorContext::search_messages()))?;
        Ok(Page {
            truncated: false,
            items: response
                .messages
                .into_iter()
                .map(|message| ObjectId(message.id))
                .collect(),
            next_cursor: response.next_page_token.map(|token| {
                page_cursor::encode(
                    &owner,
                    bifrost_types::AccountOperation::SearchMessages,
                    binding,
                    &token,
                )
            }),
            estimated_total: response.result_size_estimate.and_then(non_negative_i64),
            failed_ids: Vec::new(),
            skipped_scopes: Vec::new(),
        })
    })
}

async fn resolved_query(
    client: &GmailClient,
    cache: &ScopeCache,
    request: &SearchRequest,
    op: bifrost_types::AccountOperation,
    shape: PlanShape,
) -> Result<SearchPlan, AccountError> {
    let pending = gmail_query(request, op, shape)?;
    let labels = query_labels::fetch(client, cache, op, pending.needs_labels()).await?;
    pending.finish(op, &labels)
}

fn gmail_query(
    request: &SearchRequest,
    operation: bifrost_types::AccountOperation,
    shape: PlanShape,
) -> Result<PendingSearch, AccountError> {
    let provider = request
        .provider_query
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty());
    match (&request.filter, provider) {
        // Conjoined, the raw query is a `ProviderQuery` leaf: checked and
        // grouped so it cannot close or join a term of the structured part,
        // even when label hoisting leaves it the only text in `q`.
        (Some(filter), Some(raw)) => search_plan(
            &SearchFilter::And(vec![
                filter.clone(),
                SearchFilter::ProviderQuery(raw.to_string()),
            ]),
            operation,
            shape,
        ),
        (Some(filter), None) => search_plan(filter, operation, shape),
        // Alone it is the whole query and goes to Gmail as typed: refusing a
        // stray quote in a user's own search would be hostile.
        (None, Some(raw)) => Ok(PendingSearch::ready(SearchPlan::raw(Some(raw.to_string())))),
        (None, None) => Ok(PendingSearch::ready(SearchPlan::raw(None))),
    }
}

/// The resumed provider token, refused unless the cursor was minted by this
/// account for this surface and exactly this `q` (`binding`, the query this
/// request sends).
fn page_token(
    request: &SearchRequest,
    owner: &PageOwner,
    operation: bifrost_types::AccountOperation,
    binding: &str,
) -> Result<Option<String>, AccountError> {
    page_cursor::decode(request.page_cursor.as_ref(), owner, operation, binding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn search_query_combines_structured_and_provider_terms() {
        let mut request = SearchRequest::default();
        request.filter = Some(SearchFilter::From("ada@example.com".to_string()));
        request.provider_query = Some("larger:5M".to_string());
        let op = bifrost_types::AccountOperation::Search;
        let q = |request: &SearchRequest| {
            gmail_query(request, op, PlanShape::Threads).and_then(|pending| pending.finish(op, &[]))
        };
        let query = q(&request).expect("query").q.expect("some query");
        assert_eq!(query, "from:ada@example.com (larger:5M)");

        request.provider_query = Some("a) OR (b".to_string());
        assert!(q(&request).is_err());

        request.filter = None;
        assert_eq!(q(&request).unwrap().q.as_deref(), Some("a) OR (b"));
        request.provider_query = Some("  ".to_string());
        assert_eq!(q(&request).unwrap(), SearchPlan::raw(None));
    }

    #[test]
    fn a_raw_leaf_stays_grouped_when_labels_hoist_out_of_q() {
        let mut request = SearchRequest::default();
        request.filter = Some(SearchFilter::Labeled(bifrost_types::LabelId(
            "Label_1".into(),
        )));
        request.provider_query = Some("from:a OR from:b".to_string());
        let plan = gmail_query(
            &request,
            bifrost_types::AccountOperation::SearchMessages,
            PlanShape::Messages,
        )
        .unwrap()
        .finish(bifrost_types::AccountOperation::SearchMessages, &[])
        .unwrap();
        assert_eq!(plan.q.as_deref(), Some("(from:a OR from:b)"));
        assert_eq!(plan.label_ids, vec!["Label_1".to_string()]);
    }

    #[test]
    fn date_query_uses_gmail_epoch_seconds() {
        let time = UNIX_EPOCH + Duration::from_secs(86_400);
        assert_eq!(
            super::super::super::query::gmail_date(
                time,
                super::super::super::query::BoundSide::After,
                bifrost_types::AccountOperation::Search,
            )
            .unwrap(),
            "86400",
        );
    }
}
