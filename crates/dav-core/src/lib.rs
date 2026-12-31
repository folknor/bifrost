//! Shared WebDAV implementation for `bifrost-caldav` and `bifrost-carddav`.
//!
//! Use the protocol crates to open calendar and contact accounts. Both use
//! [`DavDispatch`] for principal discovery, credential and redirect policy,
//! request dispatch and error classification.
//!
//! [`collection::Dialect`] supplies syntax, parsers and replay policy to
//! [`collection::DavCollectionClient`]. [`collection_account::DavCollectionAccount`]
//! handles cursors, inventory, paging and relocation. The protocol crates
//! implement iCalendar and vCard conversion, CalDAV scheduling and collection
//! sync, and CardDAV directory access and ctag polling.

pub mod collection;
pub mod collection_account;
pub mod content_line;
mod discovery;
mod dispatch;
mod error;
pub mod establish_seeds;
mod etag;
mod multistatus;
mod query;
mod snapshot;
// `test` as well as the feature: this crate's own unit tests script the wire
// seam too (the dispatcher's replay classification is decided here, not in
// either protocol crate), and a crate cannot turn its own feature on for its
// own test build.
#[cfg(any(feature = "test-support", test))]
pub mod test_support;
mod transport;
mod unsupported;
pub mod url;
mod xml;

pub use dispatch::{
    DavByteTally, DavCredentials, DavDispatch, DavRequestGuard, Evidenced,
    delete_target_already_gone,
};

pub use error::{
    DavProtocol, changed_elsewhere_error, filter_unsupported, item_status_error, local_error,
    match_limit_exceeded, missing_field_error, names_dav_condition, not_found_error, parse_error,
    response_read_error, should_fallback_discovery, status_error, transport_error,
    unsupported_error, verify_unwritten_version, worse_recovery,
};
pub use etag::{
    EntityTag, PutCondition, StrongTag, normalize_http_etag, prepare_if_match, response_etag,
};
pub use multistatus::{
    FailedResource, MultiStatusOutcome, MultiStatusSink, MultistatusError, PropSet, ResponseParts,
    classify_207, commit_if_present, extract_href_properties, extract_href_properties_in_namespace,
    extract_href_property, extract_href_property_in_namespace, parse_collection_property,
    parse_collection_property_in_namespace, parse_multistatus,
};
pub use query::{
    FilteredHrefs, HrefQuery, NeedleSpaces, PageCandidates, listing_may_answer, server_text_needle,
    sorted_candidate_hrefs,
};
pub use snapshot::{
    DecodedSnapshot, PageSlice, SnapshotDecodeError, SnapshotDecodeErrorKind, SnapshotEntry,
    decode_snapshot, decode_watermark_cursor, diff_snapshots, encode_snapshot,
    encode_watermark_cursor, inventory_entry, object_change, preserve_unobserved_entries,
    slice_after_watermark, walk_criteria,
};
pub use transport::{
    DAV_CLIENT_TIMEOUT, DavBody, DavRequest, DavResponse, origin_is_secure, settle_body, url_origin,
};
pub use url::DavHref;
pub use xml::{
    APPLE_CALENDAR_NAMESPACE, CALDAV_NAMESPACE, CALENDAR_SERVER_NAMESPACE, CARDDAV_NAMESPACE,
    DAV_NAMESPACE, DavHrefKey, XmlName, append_path, dav_error_conditions, dav_href_key,
    escape_xml, local_name, normalize_etag, push_text, resolve_href, same_dav_url, trimmed,
};

/// DAV request depth, including the recursive capability used by DAV servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Depth {
    Zero,
    One,
    Infinity,
}

impl Depth {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zero => "0",
            Self::One => "1",
            Self::Infinity => "infinity",
        }
    }
}

pub static PROPFIND: std::sync::LazyLock<http::Method> =
    std::sync::LazyLock::new(|| http::Method::from_bytes(b"PROPFIND").expect("valid DAV method"));
pub static REPORT: std::sync::LazyLock<http::Method> =
    std::sync::LazyLock::new(|| http::Method::from_bytes(b"REPORT").expect("valid DAV method"));
pub static MOVE: std::sync::LazyLock<http::Method> =
    std::sync::LazyLock::new(|| http::Method::from_bytes(b"MOVE").expect("valid DAV method"));
