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
    /// The server will not run this filter. Both specs leave the filter grammar
    /// a server must support largely open, and plenty support none of it, so a
    /// refusal is a capability answer rather than a failure: the caller degrades
    /// to listing the collection and matching locally over the page, which is
    /// what these lanes did unconditionally before the filter was pushed to the
    /// server.
    FilterUnsupported,
}

/// The candidate hrefs one filtered query produced, plus the per-resource and
/// whole-leg failures its 207 carried.
#[derive(Clone, Default)]
pub struct HrefQuery {
    pub hrefs: Vec<String>,
    /// Resources the server named but refused inside the 207. They feed
    /// `Page::failed_ids` even though nothing was hydrated for them.
    pub failed_hrefs: Vec<String>,
    /// The worst classified failure of a leg that did not answer, kept so a
    /// partially-refused walk reaches the consumer as a skipped scope rather
    /// than as a silently short result.
    pub degraded: Option<AccountError>,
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

    /// Same rule as the multiget lanes: a query whose every leg failed and which
    /// observed nothing at all is still a failed call, while a leg that failed
    /// beside legs that answered keeps its classification in `degraded` and lets
    /// the page be served.
    ///
    /// # Errors
    ///
    /// The degraded classification, when nothing was observed anywhere.
    pub fn settle(self) -> Result<Self, AccountError> {
        let no_observations = self.hrefs.is_empty() && self.failed_hrefs.is_empty();
        match self.degraded {
            Some(error) if no_observations => Err(error),
            degraded => Ok(Self { degraded, ..self }),
        }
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
/// hrefs. The per-resource and whole-leg failure evidence rides along, since
/// every page reports it.
#[derive(Clone, Default)]
pub struct PageCandidates {
    keyed: Vec<(DavHrefKey, String)>,
    failed_hrefs: Vec<String>,
    degraded: Option<AccountError>,
}

impl From<HrefQuery> for PageCandidates {
    fn from(query: HrefQuery) -> Self {
        Self {
            keyed: keyed_candidates(query.hrefs),
            failed_hrefs: query.failed_hrefs,
            degraded: query.degraded,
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

    /// The worst classified failure of a candidate leg that did not answer.
    #[must_use]
    pub fn degraded(&self) -> Option<&AccountError> {
        self.degraded.as_ref()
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

    /// A leg that failed beside legs that answered must not throw their answers
    /// away; a lane that observed nothing at all is still a failure.
    #[test]
    fn a_failed_leg_beside_an_answering_one_still_serves_the_page() {
        let mut query = HrefQuery {
            degraded: Some(failure()),
            ..HrefQuery::default()
        };
        query.extend(["a".to_string()], []);
        let settled = query.settle().expect("an observed href survives a bad leg");
        assert!(settled.degraded.is_some());

        let empty = HrefQuery {
            degraded: Some(failure()),
            ..HrefQuery::default()
        };
        assert!(empty.settle().is_err());

        // A leg that observed only a REFUSED resource has still answered for
        // it, so the caller is not sent back to re-walk it.
        let mut only_failed = HrefQuery {
            degraded: Some(failure()),
            ..HrefQuery::default()
        };
        only_failed.extend([], ["a".to_string()]);
        assert!(only_failed.settle().is_ok());
    }
}
