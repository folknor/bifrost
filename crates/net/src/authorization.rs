//! Framing of the two `Authorization` values HTTP clients here send.
//!
//! One owner for both rules, so that the request pipeline, DAV, JMAP over HTTP
//! and the JMAP WebSocket upgrade refuse the same credentials. Refusing is
//! the point: a credential left out of a request draws a 401 that reads as the
//! server rejecting it, and a user would be sent to sign in over a login the
//! server never saw.
//!
//! The returned values own storage that is wiped when the last clone is
//! dropped, and are marked sensitive.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::header::HeaderValue;
use zeroize::Zeroizing;

use crate::{AccessToken, Error};

/// The [`Error::InvalidRequest`] field of a token that cannot be framed, and
/// so the argument its account error names.
pub const AUTHORIZATION_FIELD: &str = "authorization";

/// `Bearer <token>`, or [`Error::InvalidRequest`] for a token that an HTTP
/// field cannot carry as it is: an empty one, one with whitespace at either
/// end, or one with a control or non-ASCII character.
///
/// The application and its token source supply the token, so this is a
/// malformed request. It is no evidence that the grant is lost. The check is
/// for what HTTP can carry, not for the narrower RFC 6750 token syntax: an
/// opaque token outside that syntax is for the server to judge.
pub fn bearer_authorization(token: &AccessToken) -> Result<HeaderValue, Error> {
    const SCHEME: &str = "Bearer ";
    let refused = || Error::InvalidRequest {
        field: AUTHORIZATION_FIELD,
        detail: "the access token cannot be sent in an HTTP header".to_owned(),
    };
    // A server reads leading spaces as part of the separator, and would be
    // shown another token than the one this request records as sent. At the
    // other end the field rule refuses them. That rule allows a tab inside a
    // value, which no token syntax does.
    if token.as_str().starts_with(' ') || token.as_str().contains('\t') {
        return Err(refused());
    }
    // Sized up front, since growing would leave an unwiped copy behind.
    let mut text = Zeroizing::new(String::with_capacity(SCHEME.len() + token.as_str().len()));
    text.push_str(SCHEME);
    text.push_str(token.as_str());
    field_value(text).ok_or_else(refused)
}

/// `Basic <base64 of username:password>`, or [`Error::CredentialUnusable`] for
/// a login that Basic cannot express.
///
/// RFC 7617 section 2 forbids a colon in the username and control characters
/// in both. A server splits the pair at its first colon, so it would read the
/// username `a:b` as the user `a` with another password: an enterprise user
/// expects to be told to check the saved login, not to have another account
/// name judged. An empty username or password stays allowed, as services take
/// an API key in one with nothing in the other.
pub fn basic_authorization(username: &str, password: &str) -> Result<HeaderValue, Error> {
    const SCHEME: &str = "Basic ";
    let control = |text: &str| text.contains(|c: char| c.is_ascii_control());
    if username.contains(':') {
        return Err(Error::CredentialUnusable {
            detail: "HTTP Basic cannot send a username with a colon",
        });
    }
    if control(username) || control(password) {
        return Err(Error::CredentialUnusable {
            detail: "HTTP Basic cannot send a login with control characters",
        });
    }
    let mut pair = Zeroizing::new(String::with_capacity(username.len() + 1 + password.len()));
    pair.push_str(username);
    pair.push(':');
    pair.push_str(password);
    // Four characters for every three bytes begun.
    let encoded = pair.len().div_ceil(3) * 4;
    let mut text = Zeroizing::new(String::with_capacity(SCHEME.len() + encoded));
    text.push_str(SCHEME);
    STANDARD.encode_string(pair.as_bytes(), &mut text);
    Ok(field_value(text).expect("base64 is a valid field value"))
}

/// The HTTP engine's own field rule is applied here too. Without it the engine
/// refuses surrounding whitespace only when it writes the request, after the
/// connection is made, and names no field. That rule lets the bytes of
/// non-ASCII text through, which servers decode in different ways.
fn field_value(text: Zeroizing<String>) -> Option<HeaderValue> {
    if !text.is_ascii() {
        return None;
    }
    straumr_http_core::fields::validate_field(AUTHORIZATION_FIELD, text.as_bytes()).ok()?;
    let mut value = HeaderValue::from_maybe_shared(Bytes::from_owner(text)).ok()?;
    value.set_sensitive(true);
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bearer(token: &str) -> Result<HeaderValue, Error> {
        bearer_authorization(&AccessToken::new(token, None))
    }

    #[test]
    fn a_token_that_no_header_can_carry_is_refused_without_quoting_it() {
        for token in [
            "secret\n",
            "secret\r\nX-Injected: 1",
            "sec\0ret",
            "secret\x7f",
            "secr\u{e9}t",
            "secret ",
            "secret\t",
            " secret",
            "\tsecret",
            "sec\tret",
            "",
        ] {
            let error = bearer(token).expect_err(token);
            assert!(
                matches!(
                    error,
                    Error::InvalidRequest {
                        field: AUTHORIZATION_FIELD,
                        ..
                    }
                ),
                "{token:?}: {error:?}"
            );
            let Error::InvalidRequest { detail, .. } = error else {
                unreachable!();
            };
            assert!(!detail.contains("secret"));
        }
        // Opaque tokens outside RFC 6750 are for the server to judge.
        for token in ["abc.DEF-123_~+/==", "12|opaque", "two words"] {
            let value = bearer(token).expect(token);
            assert_eq!(value, format!("Bearer {token}").as_str());
            assert!(value.is_sensitive());
        }
    }

    #[test]
    fn basic_refuses_what_the_server_would_read_as_another_login() {
        for (username, password) in [
            ("a:b", "c"),
            (":", ""),
            ("user\n", "pass"),
            ("us\0er", "pass"),
            ("user\x7f", "pass"),
            ("user", "pass\n"),
            ("user", "\tpass"),
        ] {
            assert!(
                matches!(
                    basic_authorization(username, password),
                    Err(Error::CredentialUnusable { .. })
                ),
                "{username:?} {password:?}"
            );
        }
        for (username, password, expected) in [
            ("user", "pass", "Basic dXNlcjpwYXNz"),
            // Only the first colon separates.
            ("user", "a:b", "Basic dXNlcjphOmI="),
            ("apikey", "", "Basic YXBpa2V5Og=="),
            ("", "token", "Basic OnRva2Vu"),
            ("j\u{f8}rn", "p\u{e5}ss", "Basic asO4cm46cMOlc3M="),
        ] {
            let value = basic_authorization(username, password).expect(username);
            assert_eq!(value, expected, "{username:?} {password:?}");
            assert!(value.is_sensitive());
        }
    }
}
