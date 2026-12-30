//! The components of a structured value (N, ADR), kept through a rewrite that
//! touches some of them.

use super::{
    ContentLine, LineWriter, VCardVersion, VCardWriteError, escape_text, raw_components,
    writable_text,
};

#[derive(Debug, Clone, Default)]
pub(super) struct Component {
    pub(super) text: String,
    /// The untouched wire text, where it can be written again as it is. It
    /// keeps a list of values a list.
    wire: Option<String>,
}

impl Component {
    pub(super) fn new(text: String) -> Self {
        Self { text, wire: None }
    }
}

impl AsRef<str> for Component {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

/// The components of a line, padded to `least`.
pub(super) fn components(
    line: &ContentLine,
    version: VCardVersion,
    least: usize,
) -> Vec<Component> {
    let keeps_wire = version != VCardVersion::V21 && !line.is_quoted_printable();
    let mut parts = raw_components(&line.value)
        .into_iter()
        .map(|raw| {
            // A cut-off escape at the end of a component would escape the
            // separator written after it.
            let backslashes = raw.len() - raw.trim_end_matches('\\').len();
            let embeds = backslashes.is_multiple_of(2) && writable_text(raw) == raw;
            Component {
                text: line.text(raw),
                wire: (keeps_wire && embeds).then(|| raw.to_string()),
            }
        })
        .collect::<Vec<_>>();
    if parts.len() < least {
        parts.resize_with(least, Component::default);
    }
    parts
}

/// Write a structured line. Every part is either server text made writable or
/// the caller's, which `check_patch` has already accepted.
pub(super) fn append(
    lines: &mut LineWriter,
    head: &str,
    field: &'static str,
    parts: &[Component],
) -> Result<(), VCardWriteError> {
    let texts = parts
        .iter()
        .map(|part| writable_text(&part.text))
        .collect::<Vec<_>>();
    if lines.version == VCardVersion::V21 {
        let texts = texts.iter().map(String::as_str).collect::<Vec<_>>();
        return lines.text(head, field, &texts);
    }
    let wire = parts
        .iter()
        .zip(&texts)
        .map(|(part, text)| part.wire.clone().unwrap_or_else(|| escape_text(text)))
        .collect::<Vec<_>>();
    lines.line(&format!("{head}:{}", wire.join(";")));
    Ok(())
}
