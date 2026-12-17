//! The href-only filtered query lanes, shared by both protocol crates.
//!
//! A filtered listing lane (CalDAV `calendar-query`, CardDAV
//! `addressbook-query`) asks the server to decide membership and to answer with
//! `getetag` only. The account layer then sorts the candidate hrefs, slices the
//! page that follows the cursor watermark, and multigets ONLY that page - which
//! is what keeps a page bounded by the page size rather than by the size of the
//! collection.
//!
//! Everything here is protocol-neutral: the two crates differ only in the query
//! body and in which parser turns the 207 into hrefs.

use bifrost_types::AccountError;

use crate::DavHrefKey;

/// What a filtered, href-only query answered.
pub enum FilteredHrefs {
    /// The server ran the filter and named these resources.
    Matched(HrefQuery),
    /// The filter produced no complete answer, so the caller lists the
    /// collection and matches locally over the page, which is what these lanes
    /// did unconditionally before the filter was pushed to the server. Reached
    /// when the server will not run the filter (both specs leave the grammar a
    /// server must support largely open, and plenty support none of it), when
    /// it hit a result limit, when a text leg failed in a way the listing may
    /// answer instead ([`listing_may_answer`]), and when a needle-less query
    /// has nothing to send.
    ListInstead,
}

/// The candidate hrefs one filtered query produced, plus the per-resource
/// failures its 207 carried.
///
/// There is no whole-leg failure lane: a candidate set is only ever served
/// complete. A watermark cursor slices the page out of the candidates and
/// never revisits what sorts before it, so a set missing one leg's matches
/// would strand them behind the watermark for the rest of the walk, even
/// after the leg recovers, with no repair a consumer could run (re-issuing
/// the page lets the recovered leg move the page's upper bound too).
#[derive(Clone, Default)]
pub struct HrefQuery {
    pub hrefs: Vec<String>,
    /// Resources the server named but refused inside the 207. They feed
    /// `Page::failed_ids` even though nothing was hydrated for them.
    pub failed_hrefs: Vec<String>,
}

impl HrefQuery {
    pub fn extend(
        &mut self,
        hrefs: impl IntoIterator<Item = String>,
        failed_hrefs: impl IntoIterator<Item = String>,
    ) {
        self.hrefs.extend(hrefs);
        self.failed_hrefs.extend(failed_hrefs);
    }
}

/// Whether a text leg's failure may be answered by listing the collection
/// instead, rather than failing the search.
///
/// Only failures that say nothing about the caller or the server's pacing
/// qualify: an unhinted, unscoped transport failure or 5xx, an unparseable
/// 207 (the listing must pass its own parser before it supplies anything),
/// and a 413 on the REPORT payload (the PROPFIND is a different request).
/// Everything else is answered by the failure itself: cancellation, lost or
/// proxy authentication, access and policy refusals (a PROPFIND that lists
/// names proves nothing about reading the bodies, and an Outlook user refused
/// a calendar expects to be told, not shown an empty or partial search), any
/// retry carrying a server wait or a throttle scope (an immediate PROPFIND
/// would defeat the wait), a 404 or other generic refusal, and local faults.
#[must_use]
pub fn listing_may_answer(error: &AccountError) -> bool {
    use bifrost_types::{AccountErrorKind, RecoveryClass, RequestErrorKind, RetryReason};
    match error.recovery() {
        RecoveryClass::Retry(advice) => {
            matches!(
                advice.reason,
                RetryReason::Transport | RetryReason::ServerUnavailable
            ) && advice.retry_hint.is_none()
                && advice.throttle_scope.is_none()
        }
        RecoveryClass::ProviderContractViolation => true,
        RecoveryClass::ProviderRefused => matches!(
            error.kind(),
            AccountErrorKind::Request(RequestErrorKind::PayloadTooLarge)
        ),
        _ => false,
    }
}

/// Whether a space counts as an inert character for one text leg.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NeedleSpaces {
    /// The local projection of this property never inserts a space.
    Inert,
    /// The local projection joins the raw value's components with spaces
    /// (CardDAV's display name built from a structured `N`), so a needle
    /// spanning a space may span a component boundary the raw value does not
    /// have.
    Structural,
}

/// The needle one server-side `text-match` leg is sent: the longest run of the
/// user's query made only of characters no projection step can rewrite, or
/// `None` when there is no such run and the lane must fall back to listing.
///
/// The server-side filter is a PREFILTER and the local match over the hydrated
/// page is the authority, which is only sound while every resource the local
/// match accepts is among the candidates. Sending the query as typed does not
/// guarantee that: the server compares the property value it stores, while the
/// local match reads TEXT unescaped (`\,` `\;` `\\` `\n`), structured values
/// split or re-joined, and case folded by Rust's full Unicode lowercasing,
/// which no server collation promises to reproduce. A query spanning any of
/// those seams found a resource locally that the server never named.
///
/// The inert characters are ASCII letters and digits, ASCII punctuation other
/// than the TEXT escape and separator characters (backslash, `;`, `,`, `:`),
/// and, where [`NeedleSpaces::Inert`], the space. A local match of the query
/// inside a projected field contains every inert run of the query, and an
/// inert run is never produced by unescaping and never spans a component
/// boundary, so it occurs contiguously in the stored value too. Its case is
/// folded identically by every collation (Rust's lowercasing maps only ASCII
/// letters, KELVIN SIGN and LATIN CAPITAL I WITH DOT onto ASCII, and
/// `i;unicode-casemap` folds those two to the same letters). So against a
/// server applying RFC 5051 `i;unicode-casemap` substring matching to the
/// property value it hydrates, the run's candidates cover every local match. A
/// non-ASCII query keeps its ASCII stretches ("Odegard" spelled with an o-slash
/// is sent as "degard"): a looser prefilter, still complete. A query with no
/// inert character at all (all non-ASCII, or only separators) returns `None`.
///
/// Not covered, because no client-side spelling can cover it: a server whose
/// `text-match` is not a substring test, or which hydrates a property in a
/// different spelling from the one it matched (a vCard 4.0 `TEL` URI returned
/// as vCard 3.0 text). The second is why CardDAV's `TEL` and `ADR` legs are
/// presence tests, as CalDAV's `ATTENDEE` leg is.
#[must_use]
pub fn server_text_needle(query: &str, spaces: NeedleSpaces) -> Option<String> {
    let inert = |ch: char| {
        ch.is_ascii_alphanumeric()
            || (ch.is_ascii_punctuation() && !matches!(ch, '\\' | ';' | ',' | ':'))
            || (ch == ' ' && spaces == NeedleSpaces::Inert)
    };
    query
        .split(|ch: char| !inert(ch))
        .map(|run| run.trim_matches(' '))
        .fold(None::<&str>, |best, run| match best {
            Some(best) if best.len() >= run.len() => Some(best),
            _ if run.is_empty() => best,
            _ => Some(run),
        })
        .map(str::to_owned)
}

/// Put candidate hrefs into the one order the page cursor is valid in.
///
/// The sort is the load-bearing half of the cursor contract: the cursor is
/// local and every continuation re-runs the remote request, while DAV
/// guarantees no ordering on a multistatus, so slicing raw response order lets
/// an unchanged result set come back permuted between pages - skipping the
/// members the permutation moved behind the cursor and serving twice the ones it
/// moved past. The dedup matters for the text lanes, whose per-property REPORTs
/// name the same resource once per property it matched.
#[must_use]
pub fn sorted_candidate_hrefs(hrefs: Vec<String>) -> Vec<String> {
    keyed_candidates(hrefs)
        .into_iter()
        .map(|(_, href)| href)
        .collect()
}

/// The candidate hrefs keyed once, in identity order, one per resource.
fn keyed_candidates(hrefs: Vec<String>) -> Vec<(DavHrefKey, String)> {
    let mut keyed: Vec<_> = hrefs
        .into_iter()
        .map(|href| (crate::dav_href_key(&href), href))
        .collect();
    // Outlook users expect one row per resource, including when REPORT legs
    // disagree only on URL spelling. Ordering ties by the native spelling
    // keeps a deterministic one: the lexically first.
    keyed.sort_unstable();
    keyed.dedup_by(|right, left| left.0 == right.0);
    keyed
}

/// One walk's candidates, put into cursor order ONCE.
///
/// A walk that hydrates several pages of the same candidate set (autocomplete
/// walking batches until it holds enough matches) borrows this per page
/// instead of re-keying and re-sorting every candidate for every batch; a page
/// is then a binary search for the watermark plus a copy of the page's own
/// hrefs. The per-resource failure evidence rides along, since every page
/// reports it.
#[derive(Clone, Default)]
pub struct PageCandidates {
    keyed: Vec<(DavHrefKey, String)>,
    failed_hrefs: Vec<String>,
}

impl From<HrefQuery> for PageCandidates {
    fn from(query: HrefQuery) -> Self {
        Self {
            keyed: keyed_candidates(query.hrefs),
            failed_hrefs: query.failed_hrefs,
        }
    }
}

impl PageCandidates {
    /// The number of distinct candidate resources.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keyed.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keyed.is_empty()
    }

    /// Hrefs the candidate legs refused inside their 207.
    #[must_use]
    pub fn failed_hrefs(&self) -> &[String] {
        &self.failed_hrefs
    }

    /// The page after `watermark`, under the same rule as
    /// [`crate::slice_after_watermark`].
    #[must_use]
    pub fn slice_after(
        &self,
        watermark: Option<&str>,
        page_size: usize,
    ) -> crate::PageSlice<String> {
        let start = watermark.map_or(0, |mark| {
            let mark = crate::dav_href_key(mark);
            self.keyed.partition_point(|(key, _)| *key <= mark)
        });
        crate::snapshot::page_from(
            self.keyed[start..].iter().map(|(_, href)| href.clone()),
            page_size,
            String::as_str,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DavProtocol, local_error};
    use bifrost_types::AccountOperation;

    fn failure() -> AccountError {
        local_error(
            AccountOperation::EventSearch,
            "refused",
            DavProtocol::CalDav,
        )
    }

    #[test]
    fn equivalent_url_spellings_are_one_candidate_in_identity_order() {
        let hrefs = sorted_candidate_hrefs(vec![
            "https://dav.test/c/b".into(),
            "https://dav.test/c/a".into(),
            "https://DAV.test:443/c/%61".into(),
        ]);
        assert_eq!(hrefs.len(), 2);
        assert!(crate::same_dav_url(&hrefs[0], "https://dav.test/c/a"));
        assert!(crate::same_dav_url(&hrefs[1], "https://dav.test/c/b"));
        assert_eq!(hrefs, sorted_candidate_hrefs(hrefs.clone()));
    }

    #[test]
    fn the_server_needle_is_the_longest_run_no_projection_rewrites() {
        let needle = |query, spaces| server_text_needle(query, spaces);
        assert_eq!(
            needle("Plan review", NeedleSpaces::Inert).as_deref(),
            Some("Plan review")
        );
        // A space may span the components a structured N is joined from.
        assert_eq!(
            needle("john doe", NeedleSpaces::Structural).as_deref(),
            Some("john")
        );
        // Escapes and separators split the needle; the longer side is sent.
        assert_eq!(
            needle("Oslo, Norway", NeedleSpaces::Inert).as_deref(),
            Some("Norway")
        );
        assert_eq!(
            needle("a;bc\\d", NeedleSpaces::Inert).as_deref(),
            Some("bc")
        );
        // Non-ASCII is never sent; its ASCII stretches are.
        assert_eq!(
            needle("\u{d8}degard", NeedleSpaces::Inert).as_deref(),
            Some("degard")
        );
        assert_eq!(
            needle("a.b@example.test", NeedleSpaces::Inert).as_deref(),
            Some("a.b@example.test")
        );
        // Nothing inert left: the lane must list.
        assert_eq!(needle("\u{65e5}\u{672c}", NeedleSpaces::Inert), None);
        assert_eq!(needle(" ; , ", NeedleSpaces::Inert), None);
    }

    #[test]
    fn candidates_are_sorted_and_deduped() {
        let hrefs = sorted_candidate_hrefs(vec![
            "b".to_string(),
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
        ]);
        assert_eq!(hrefs, vec!["a", "b", "c"]);
    }

    /// Paging a set sorted once walks the same pages, with the same
    /// continuations and the same native spelling, as re-sorting it for every
    /// page through `slice_after_watermark`, including across an alias and
    /// when the watermark is a spelling the set does not hold.
    #[test]
    fn candidates_sorted_once_page_like_the_per_page_sort() {
        let hrefs: Vec<String> = [
            "https://dav.test/c/d",
            "https://dav.test/c/b",
            "https://DAV.test/c/%61",
            "https://dav.test/c/a",
            "https://dav.test/c/c",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let candidates = PageCandidates::from(HrefQuery {
            hrefs: hrefs.clone(),
            ..HrefQuery::default()
        });
        assert_eq!(candidates.len(), 4);
        for watermark in [
            None,
            Some("https://dav.test/c/a"),
            Some("https://dav.test/c/%62"),
            Some("https://dav.test/c/bb"),
            Some("https://dav.test/c/d"),
        ] {
            for page_size in [0, 1, 2, 4, 9] {
                let expected = crate::slice_after_watermark(
                    sorted_candidate_hrefs(hrefs.clone()),
                    watermark,
                    page_size,
                    String::as_str,
                );
                assert_eq!(
                    candidates.slice_after(watermark, page_size),
                    expected,
                    "{watermark:?} {page_size}"
                );
            }
        }
        assert_eq!(
            candidates.slice_after(None, 1).items,
            vec!["https://DAV.test/c/%61"],
            "the lexically first spelling of an alias is the one served"
        );
    }

    /// Only a failure that says nothing about the caller or the server's
    /// pacing lets a listing answer for a failed text leg.
    #[test]
    fn only_unhinted_server_and_wire_faults_let_the_listing_answer() {
        let status = |code: u16, hint: Option<bifrost_types::RetryHint>| {
            crate::status_error(
                hint,
                AccountOperation::EventSearch,
                reqwest::StatusCode::from_u16(code).expect("valid status"),
                String::new(),
                DavProtocol::CalDav,
            )
        };
        let hint = bifrost_types::RetryHint::After(std::time::Duration::from_secs(30));
        for (code, listable) in [
            (500, true),
            (502, true),
            (413, true),
            (401, false),
            (403, false),
            (404, false),
            (409, false),
            (429, false),
        ] {
            assert_eq!(
                listing_may_answer(&status(code, None)),
                listable,
                "HTTP {code}"
            );
        }
        assert!(
            !listing_may_answer(&status(503, Some(hint))),
            "a server wait is honoured, not answered with an immediate PROPFIND"
        );
        assert!(listing_may_answer(&crate::parse_error(
            AccountOperation::EventSearch,
            "query: truncated body",
            DavProtocol::CalDav,
        )));
        assert!(!listing_may_answer(&failure()), "a local fault is ours");
    }
}
