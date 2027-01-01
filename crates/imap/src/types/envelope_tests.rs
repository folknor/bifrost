#![allow(clippy::unwrap_used)]

use super::*;

#[test]
fn address_email_both_parts() {
    let addr = EnvelopeAddress {
        name: Some("Alice".into()),
        adl: None,
        mailbox: Some("alice".into()),
        host: Some("example.com".into()),
    };
    assert_eq!(addr.email(), Some("alice@example.com".into()));
    assert!(addr.is_address());
    assert!(!addr.is_group_start());
    assert!(!addr.is_group_end());
}

#[test]
fn address_email_missing_host() {
    let addr = EnvelopeAddress {
        name: None,
        adl: None,
        mailbox: Some("alice".into()),
        host: None,
    };
    assert_eq!(addr.email(), None);
}

#[test]
fn address_email_missing_mailbox() {
    let addr = EnvelopeAddress {
        name: None,
        adl: None,
        mailbox: None,
        host: Some("example.com".into()),
    };
    assert_eq!(addr.email(), None);
}

#[test]
fn default_envelope_is_empty() {
    let env = Envelope::default();
    assert!(env.date.is_none());
    assert!(env.subject.is_none());
    assert!(env.from.is_empty());
    assert!(env.message_id.is_none());
}

// --- Group marker tests (RFC 3501 Section 7.4.2) ---

#[test]
fn group_start_marker() {
    let addr = EnvelopeAddress {
        name: None,
        adl: None,
        mailbox: Some("Friends".into()),
        host: None,
    };
    assert!(addr.is_group_start());
    assert!(!addr.is_group_end());
    assert!(!addr.is_address());
    assert_eq!(addr.email(), None);
}

#[test]
fn group_end_marker() {
    let addr = EnvelopeAddress {
        name: None,
        adl: None,
        mailbox: None,
        host: None,
    };
    assert!(addr.is_group_end());
    assert!(!addr.is_group_start());
    assert!(!addr.is_address());
}

// --- Envelope convenience methods ---

#[test]
fn bare_message_id_strips_brackets() {
    let env = Envelope {
        message_id: Some("<abc@example.com>".into()),
        ..Default::default()
    };
    assert_eq!(env.bare_message_id(), Some("abc@example.com"));
}

#[test]
fn bare_message_id_no_brackets() {
    let env = Envelope {
        message_id: Some("abc@example.com".into()),
        ..Default::default()
    };
    assert_eq!(env.bare_message_id(), Some("abc@example.com"));
}

#[test]
fn bare_message_id_nil() {
    let env = Envelope::default();
    assert_eq!(env.bare_message_id(), None);
}

#[test]
fn first_in_reply_to_single() {
    let env = Envelope {
        in_reply_to: Some("<parent@example.com>".into()),
        ..Default::default()
    };
    assert_eq!(env.first_in_reply_to(), Some("parent@example.com"));
}

#[test]
fn first_in_reply_to_multiple() {
    let env = Envelope {
        in_reply_to: Some("<first@a.com> <second@b.com>".into()),
        ..Default::default()
    };
    assert_eq!(env.first_in_reply_to(), Some("first@a.com"));
}

#[test]
fn first_in_reply_to_no_brackets() {
    let env = Envelope {
        in_reply_to: Some("bare-id@example.com".into()),
        ..Default::default()
    };
    assert_eq!(env.first_in_reply_to(), Some("bare-id@example.com"));
}

#[test]
fn first_in_reply_to_nil() {
    let env = Envelope::default();
    assert_eq!(env.first_in_reply_to(), None);
}

/// `first_in_reply_to()` must return `None` for empty angle brackets `<>`
/// (RFC 5322 Section 3.6.4: msg-id requires non-empty id-left "@" id-right).
#[test]
fn first_in_reply_to_empty_angle_brackets() {
    let env = Envelope {
        in_reply_to: Some("<>".into()),
        ..Default::default()
    };
    assert_eq!(
        env.first_in_reply_to(),
        None,
        "first_in_reply_to() must return None for empty angle brackets <> \
         (RFC 5322 Section 3.6.4)"
    );
}

/// `first_in_reply_to()` must return `None` for whitespace-only content
/// inside angle brackets `<  >` (RFC 5322 Section 3.6.4: msg-id requires
/// id-left "@" id-right, so whitespace alone is never a valid message-id).
#[test]
fn first_in_reply_to_whitespace_only_in_brackets() {
    let env = Envelope {
        in_reply_to: Some("<  >".into()),
        ..Default::default()
    };
    assert_eq!(
        env.first_in_reply_to(),
        None,
        "first_in_reply_to() must return None for whitespace-only angle brackets <  > \
         (RFC 5322 Section 3.6.4)"
    );
}

/// `first_in_reply_to()` must return `None` for a single space inside
/// angle brackets `< >` (RFC 5322 Section 3.6.4).
#[test]
fn first_in_reply_to_single_space_in_brackets() {
    let env = Envelope {
        in_reply_to: Some("< >".into()),
        ..Default::default()
    };
    assert_eq!(
        env.first_in_reply_to(),
        None,
        "first_in_reply_to() must return None for single-space angle brackets < > \
         (RFC 5322 Section 3.6.4)"
    );
}

/// `first_in_reply_to()` must trim surrounding whitespace from the
/// extracted message-id (RFC 5322 Section 3.6.4: CFWS around msg-id).
#[test]
fn first_in_reply_to_trims_whitespace() {
    let env = Envelope {
        in_reply_to: Some("< real@example.com >".into()),
        ..Default::default()
    };
    assert_eq!(
        env.first_in_reply_to(),
        Some("real@example.com"),
        "first_in_reply_to() must trim whitespace inside angle brackets \
         (RFC 5322 Section 3.6.4)"
    );
}

/// `first_in_reply_to()` returns the valid id for a normal bracketed input.
#[test]
fn first_in_reply_to_normal_bracketed() {
    let env = Envelope {
        in_reply_to: Some("<real@example.com>".into()),
        ..Default::default()
    };
    assert_eq!(env.first_in_reply_to(), Some("real@example.com"));
}

/// RFC 5322 Section 3.6.4: quoted explanatory text is not a msg-id.
/// `first_in_reply_to()` must ignore `<...>` that appears inside quotes
/// or comments and return the real identifier token.
#[test]
fn first_in_reply_to_ignores_quoted_and_commented_angle_brackets() {
    let env = Envelope {
        in_reply_to: Some(
            "\"quoted <quoted@example.com>\" (comment <comment@example.com>) <real@example.com>"
                .into(),
        ),
        ..Default::default()
    };
    assert_eq!(env.first_in_reply_to(), Some("real@example.com"));
}

/// `bare_message_id()` must return `None` for empty angle brackets `<>`.
#[test]
fn bare_message_id_empty_angle_brackets() {
    let env = Envelope {
        message_id: Some("<>".into()),
        ..Default::default()
    };
    assert_eq!(
        env.bare_message_id(),
        None,
        "bare_message_id() must return None for empty angle brackets <>"
    );
}

/// `bare_message_id()` must return `None` for whitespace-only content
/// inside angle brackets `< >` (RFC 5322 Section 3.6.4: msg-id requires
/// id-left "@" id-right, so whitespace alone is never a valid message-id).
#[test]
fn bare_message_id_whitespace_only_in_brackets() {
    let env = Envelope {
        message_id: Some("< >".into()),
        ..Default::default()
    };
    assert_eq!(
        env.bare_message_id(),
        None,
        "bare_message_id() must return None for whitespace-only angle brackets < > \
         (RFC 5322 Section 3.6.4)"
    );
}

/// `bare_message_id()` must return `None` for multi-space content
/// inside angle brackets `<   >` (RFC 5322 Section 3.6.4).
#[test]
fn bare_message_id_multi_space_in_brackets() {
    let env = Envelope {
        message_id: Some("<   >".into()),
        ..Default::default()
    };
    assert_eq!(
        env.bare_message_id(),
        None,
        "bare_message_id() must return None for multi-space angle brackets <   > \
         (RFC 5322 Section 3.6.4)"
    );
}

/// `email()` must return `None` when mailbox or host is an empty string,
/// because `@host` / `mailbox@` / `@` are not valid addr-spec values
/// (RFC 5322 Section 3.4.1).
#[test]
fn address_email_rejects_empty_strings() {
    let both_empty = EnvelopeAddress {
        name: None,
        adl: None,
        mailbox: Some(String::new()),
        host: Some(String::new()),
    };
    assert_eq!(
        both_empty.email(),
        None,
        "email() must return None when both mailbox and host are empty strings \
         (RFC 5322 Section 3.4.1: addr-spec = local-part '@' domain)"
    );

    let empty_mailbox = EnvelopeAddress {
        name: None,
        adl: None,
        mailbox: Some(String::new()),
        host: Some("example.com".into()),
    };
    assert_eq!(
        empty_mailbox.email(),
        None,
        "email() must return None when mailbox is empty \
         (RFC 5322 Section 3.4.1)"
    );

    let empty_host = EnvelopeAddress {
        name: None,
        adl: None,
        mailbox: Some("alice".into()),
        host: Some(String::new()),
    };
    assert_eq!(
        empty_host.email(),
        None,
        "email() must return None when host is empty \
         (RFC 5322 Section 3.4.1)"
    );
}

/// `bare_message_id()` must trim surrounding whitespace from the
/// extracted message-id (RFC 5322 Section 3.6.4: CFWS around msg-id).
#[test]
fn bare_message_id_trims_whitespace() {
    let env = Envelope {
        message_id: Some("< real@example.com >".into()),
        ..Default::default()
    };
    assert_eq!(
        env.bare_message_id(),
        Some("real@example.com"),
        "bare_message_id() must trim whitespace inside angle brackets \
         (RFC 5322 Section 3.6.4)"
    );
}

/// RFC 5322 Section 3.6.4: malformed leading quoted/commented `<...>` text
/// must not displace the actual Message-ID token for this convenience
/// accessor.
#[test]
fn bare_message_id_ignores_quoted_and_commented_angle_brackets() {
    let env = Envelope {
        message_id: Some(
            "\"quoted <quoted@example.com>\" (comment <comment@example.com>) <real@example.com>"
                .into(),
        ),
        ..Default::default()
    };
    assert_eq!(env.bare_message_id(), Some("real@example.com"));
}
