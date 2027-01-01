/// Caps that keep parsing hostile messages bounded.
#[derive(Debug, Clone, Copy)]
pub struct MimeLimits {
    /// Keep message/rfc822 as a transfer-decoded leaf. Its contents use
    /// none of the enclosing message's depth or part budget.
    pub opaque_rfc822: bool,
    pub max_input_bytes: usize,
    pub max_depth: usize,
    pub max_parts: usize,
    pub max_header_bytes: usize,
    pub max_text_bytes: usize,
}

impl Default for MimeLimits {
    fn default() -> Self {
        Self {
            opaque_rfc822: false,
            max_input_bytes: 64 * 1024 * 1024,
            max_depth: 20,
            max_parts: 1000,
            max_header_bytes: 1024 * 1024,
            max_text_bytes: 4 * 1024 * 1024,
        }
    }
}

/// Advisory information about a lenient MIME parse.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Defect {
    /// The message exceeded max_input_bytes.
    Truncated,
    /// The parser found no closing delimiter for this multipart.
    UnclosedMultipart,
    /// Transfer encoding fields that decode the body differently.
    ConflictingTransferEncoding,
    /// A continuation line resembles a transfer encoding field. The list of
    /// signed fields in a DKIM signature does not count.
    FoldedTransferEncoding,
    DepthExceeded,
    PartCountExceeded,
    HeaderBlockTooLarge,
    TextTruncated,
    MissingBoundary,
    UnknownTransferEncoding,
    MalformedBase64,
    MalformedQuotedPrintable,
    UnknownCharset,
    /// Some bytes of the text are invalid in its charset. The text has a
    /// replacement character in their place.
    UndecodableText,
    /// Text of the message is a [`crate::PartBody::External`] nobody loaded, or
    /// a [`crate::PartBody::Unavailable`].
    MissingBody,
    MissingHeaderSeparator,
    MalformedHeaderLine,
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
