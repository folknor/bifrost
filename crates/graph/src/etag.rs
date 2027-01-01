//! Graph validators retain their provenance until serialized at the wire.

/// A validator Graph stated that this crate can send back in `If-Match`.
///
/// Both constructors refuse a string that is no HTTP entity tag, so an empty
/// annotation, `*` or an empty change key can neither be cached nor guard a
/// write: `*` would match any version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GraphETag(bifrost_types::EntityTag);

impl GraphETag {
    /// A tag in its HTTP spelling: an `@odata.etag` annotation or an `ETag`
    /// header.
    pub(crate) fn from_odata_annotation(value: &str) -> Option<Self> {
        Self::admit(value.into())
    }

    /// Graph's opaque change key as the weak tag `If-Match` takes.
    pub(crate) fn from_change_key(value: &str) -> Option<Self> {
        if value.is_empty() {
            return None;
        }
        Self::admit(format!("W/\"{value}\"").into())
    }

    /// The guard of a write that carries the caller's version.
    pub(crate) fn from_expected(
        version: &bifrost_types::ServerVersion,
        operation: bifrost_types::AccountOperation,
    ) -> Result<Self, bifrost_types::AccountError> {
        let graph = bifrost_types::Protocol::Graph;
        let tag = version.expected_etag(graph, operation, false)?;
        Self::from_odata_annotation(tag)
            .ok_or_else(|| bifrost_types::AccountError::unsupported(operation, graph))
    }

    fn admit(tag: bifrost_types::EntityTag) -> Option<Self> {
        tag.valid_http(false).then_some(Self(tag))
    }

    /// The validator of a fixture whose change key is `key`.
    #[cfg(test)]
    pub(crate) fn for_tests(key: &str) -> Self {
        Self::from_change_key(key).expect("usable change key")
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub(crate) fn into_entity_tag(self) -> bifrost_types::EntityTag {
        self.0
    }

    pub(crate) fn into_string(self) -> String {
        self.0.into_string()
    }
}

impl std::ops::Deref for GraphETag {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::GraphETag;

    #[test]
    fn change_keys_are_wrapped_and_annotations_are_preserved() {
        let key = GraphETag::from_change_key("CK1").unwrap();
        assert_eq!(key.as_str(), "W/\"CK1\"");
        assert_eq!(GraphETag::from_odata_annotation(key.as_str()), Some(key));
        assert_eq!(
            GraphETag::from_odata_annotation("\"strong\"").as_deref(),
            Some("\"strong\"")
        );
    }

    #[test]
    fn a_string_that_cannot_guard_a_write_is_no_validator() {
        for annotation in [
            "",
            "*",
            "bare",
            "W/",
            "W/bare",
            " W/\"padded\"",
            "W/\"a\"b\"",
        ] {
            assert_eq!(
                GraphETag::from_odata_annotation(annotation),
                None,
                "{annotation:?}"
            );
        }
        for key in ["", "a b", "a\"b", "a\r\nb"] {
            assert_eq!(GraphETag::from_change_key(key), None, "{key:?}");
        }
    }
}

#[cfg(test)]
mod wire_tests {
    use super::GraphETag;
    use crate::client::{GraphClient, Resource, ScriptedRestResponse};

    #[tokio::test]
    async fn conditional_patch_serializes_a_typed_change_key_as_an_entity_tag() {
        let client = GraphClient::new("token");
        client.script_rest([ScriptedRestResponse::empty(http::StatusCode::NO_CONTENT)]);
        let validator = GraphETag::for_tests("CK1");
        client
            .patch_if_match(
                Resource::Outlook,
                "/me/messages/m1",
                &validator,
                &serde_json::json!({"isRead": true}),
                bifrost_net::ReplayPolicy::Never,
            )
            .await
            .expect("conditional PATCH");
        let requests = client.take_rest_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].if_match.as_deref(), Some("W/\"CK1\""));
    }
}
