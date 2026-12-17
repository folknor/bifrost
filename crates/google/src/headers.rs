pub(crate) fn find_header_value_case_insensitive<T, FName, FValue>(
    headers: &[T],
    name: &str,
    header_name: FName,
    header_value: FValue,
) -> Option<String>
where
    FName: Fn(&T) -> &str,
    FValue: Fn(&T) -> &str,
{
    headers
        .iter()
        .find(|header| header_name(header).eq_ignore_ascii_case(name))
        .map(|header| header_value(header).to_string())
}

/// The bare ids of a References header, read by the shared reader so every
/// id handed out can be written back as a References entry (a quoted local
/// part with a space in it stays one id). Bare `a@b` words outside brackets
/// are still yielded, as Gmail callers have always seen them.
pub(crate) fn references_from_header(value: Option<&str>) -> Vec<String> {
    value.map_or_else(
        Vec::new,
        bifrost_types::message_id::parse_references_allowing_bare,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn references_ignore_empty_bracket_tokens() {
        assert_eq!(
            super::references_from_header(Some(
                "<> <first@example>  <> <\"case 42\"@example> bare@example"
            )),
            vec!["first@example", "\"case 42\"@example", "bare@example"]
        );
        assert!(super::references_from_header(None).is_empty());
    }

    use super::find_header_value_case_insensitive;

    #[derive(Clone)]
    struct Header {
        name: &'static str,
        value: &'static str,
    }

    #[test]
    fn finds_case_insensitive_header() {
        let headers = vec![Header {
            name: "Message-ID",
            value: "<id@example.com>",
        }];
        let value =
            find_header_value_case_insensitive(&headers, "message-id", |h| h.name, |h| h.value);
        assert_eq!(value.as_deref(), Some("<id@example.com>"));
    }
}
