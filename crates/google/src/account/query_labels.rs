//! Gmail's label: operand is a name. Only labelIds accepts stable ids.

use bifrost_types::{AccountError, AccountOperation, FilterCondition};

use super::error::{GmailErrorContext, into_account_error};
use super::flags::container_search_operator;
use super::scopes::{ScopeCache, refresh_scope_snapshot};
use crate::client::GmailClient;
use crate::types::GmailLabel;

pub(super) fn needed(condition: &FilterCondition) -> bool {
    match condition {
        FilterCondition::InContainer(id) => container_search_operator(&id.0).is_none(),
        FilterCondition::And(items) | FilterCondition::Or(items) => items.iter().any(needed),
        FilterCondition::Not(child) => needed(child),
        _ => false,
    }
}

pub(super) async fn fetch(
    client: &GmailClient,
    cache: &ScopeCache,
    op: AccountOperation,
    required: bool,
) -> Result<Vec<GmailLabel>, AccountError> {
    if !required {
        return Ok(Vec::new());
    }
    // The ordinary five-minute cache can fall back to arbitrarily old names.
    // A rename can turn a stale negative into a match for every message.
    refresh_scope_snapshot(client, cache)
        .await
        .map(|snapshot| snapshot.labels)
        .map_err(|err| {
            // Classify the labels GET with its own OAuth scope. Keep the
            // caller's operation, but a lost read before filter creation is
            // safe to retry. No filter POST could have reached Gmail yet.
            into_account_error(err, GmailErrorContext::containers_list())
                .into_builder()
                .operation(op)
                .idempotency_override(true)
                .try_build()
                .expect("valid Gmail label lookup failure")
        })
}

// Gmail Help shows label:friends and quoted phrases, but no literal quote
// escape or complete label grammar. Use the Gmail UI convention for nested
// paths and spaces. Keep braces, operators and Unicode inside a phrase via
// query_term. Refuse delimiters we can't quote without guessing an escape.
fn spelling(name: &str) -> String {
    name.replace([' ', '/'], "-")
}

fn safe(name: &str) -> bool {
    !name.trim().is_empty()
        && !name.contains(['"', '\\'])
        && !name.chars().any(char::is_control)
        && !name.eq_ignore_ascii_case("encryptedmail")
}

// Treat the old id spelling and the current name as one namespace. Outlook
// users expect exact results even under Not, and a destructive rule must
// never select a sibling. Never break a tie by list order or id precedence.
fn unique<'a>(labels: &'a [GmailLabel], value: &str) -> Option<&'a GmailLabel> {
    let key = value.to_lowercase();
    let mut matches = labels
        .iter()
        .filter(|label| label.id == value || spelling(&label.name).to_lowercase() == key);
    let label = matches.next()?;
    matches.next().is_none().then_some(label)
}

// Reserve bare Label_N for legacy ids even after deletion. A newly written
// name of this form gets quotes so it can never be mistaken for that id.
fn legacy_id(value: &str) -> bool {
    value
        .strip_prefix("Label_")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn read_id(labels: &[GmailLabel], token: &str) -> Option<String> {
    let value = token
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(token);
    let label = unique(labels, value)?;
    if label.id == token || (!legacy_id(token) && operand(labels, &label.id)? == token) {
        return Some(label.id.clone());
    }
    None
}

pub(super) fn operand(labels: &[GmailLabel], id: &str) -> Option<String> {
    let label = labels.iter().find(|label| label.id == id)?;
    let value = spelling(&label.name);
    // query_term trims its input. Reject any remaining outer whitespace
    // before it can turn a distinct Unicode name into a sibling's name.
    if !safe(&label.name) || value.trim() != value || unique(labels, &value)?.id != id {
        return None;
    }
    if legacy_id(&value) || value == "AROUND" {
        return Some(format!("\"{value}\""));
    }
    Some(super::query::query_term(&value))
}
