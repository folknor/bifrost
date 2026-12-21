//! Recover the label subset of the encoder's grammar. Never scan and
//! substitute inside arbitrary Gmail expressions.

use std::collections::HashMap;

use bifrost_types::{ContainerId, FilterCondition};

use super::{GmailFilterCriteria, GmailLabel, query_labels, raw_condition};

pub(super) fn needs_labels(criteria: &GmailFilterCriteria) -> bool {
    [&criteria.query, &criteria.negated_query]
        .into_iter()
        .flatten()
        .any(|text| text.contains("label:"))
}

// A Gmail filter has no metadata slot for its original label id. Remember
// even unresolved tokens for this open account. Outlook users expect a
// renamed folder to leave a visibly native rule, never a silent reassignment
// to a new folder that inherited its name. After reopening, only the current
// vocabulary is available and name reuse before first observation is unknowable.
pub(crate) type History = HashMap<String, Option<String>>;

pub(super) fn query(text: String, labels: &[GmailLabel], history: &mut History) -> FilterCondition {
    if text.contains("label:")
        && let Some(condition) = parse(&text, labels, history, 0)
    {
        return condition;
    }
    raw_condition(text)
}

// Split only at the current depth. Quoted braces and parentheses are data.
// Raw expressions with undocumented escapes stay byte-for-byte native.
fn terms(text: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        match ch {
            '\\' => return None,
            '"' => quoted = !quoted,
            _ if quoted => {}
            '{' | '}' => return None,
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            ' ' if depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    (depth == 0 && !quoted && parts.iter().all(|part| !part.is_empty())).then_some(parts)
}

fn parse(
    text: &str,
    labels: &[GmailLabel],
    history: &mut History,
    depth: usize,
) -> Option<FilterCondition> {
    if depth > 64 {
        return None;
    }
    let parts = terms(text)?;
    let mut child = |part: &str| parse(part, labels, history, depth + 1);
    if parts.len() > 1 {
        if parts.contains(&"OR") {
            // Only the encoder's fully grouped alternatives are separable.
            if parts.len().is_multiple_of(2) || parts.iter().skip(1).step_by(2).any(|p| *p != "OR")
            {
                return None;
            }
            let items = parts
                .iter()
                .step_by(2)
                .map(|part| child(part.strip_prefix('(')?.strip_suffix(')')?))
                .collect::<Option<Vec<_>>>()?;
            return Some(FilterCondition::Or(items));
        }
        let items = parts.into_iter().map(child).collect::<Option<Vec<_>>>()?;
        return Some(FilterCondition::And(items));
    }
    if let Some(inner) = text.strip_prefix("-(").and_then(|s| s.strip_suffix(')')) {
        return Some(FilterCondition::Not(Box::new(child(inner)?)));
    }
    if let Some(inner) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return child(inner);
    }
    if let Some(token) = text.strip_prefix("label:") {
        let current = query_labels::read_id(labels, token);
        let original = history
            .entry(token.to_owned())
            .or_insert_with(|| current.clone());
        if *original != current {
            return None;
        }
        return Some(FilterCondition::InContainer(ContainerId(current?)));
    }
    // A single body term can accompany a label. Keep it native so that a
    // quoted phrase does not get a second pair of quotes on recreation.
    // Never split an infix keyword or an incomplete operator from its operand.
    if text.contains("label:")
        || matches!(text, "AND" | "OR" | "AROUND")
        || text.ends_with(':')
        || text.contains(['(', ')'])
    {
        return None;
    }
    if text.contains(':')
        || super::super::query::query_term(text) == text
        || (text.starts_with('"') && text.ends_with('"') && text.matches('"').count() == 2)
    {
        return Some(raw_condition(text.to_owned()));
    }
    None
}
