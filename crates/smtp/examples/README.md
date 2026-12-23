# Bifrost SMTP examples

This directory contains runnable examples for `bifrost-smtp`. The
message-builder, synchronous SMTP, and LMTP examples compile with default
crate features; the async Tokio examples require the `tokio` feature. TLS
runs on `straumr-tls` with the operating system certificate store, and all
SMTP and LMTP transports use connection pooling.

## Message builder examples

Build an RFC 5322 / MIME message without opening a network connection:

- [basic_html.rs]: build a multipart/alternative message with plain-text and
  HTML bodies and print the formatted bytes to stdout.

## SMTP examples

Send through blocking `SmtpTransport` connections:

- [smtp.rs]: send through a local unencrypted SMTP daemon on port 25.
- [smtp_tls.rs]: send through a TLS-wrapped SMTP submission server with
  password authentication.
- [smtp_starttls.rs]: send through a STARTTLS SMTP submission server with
  password authentication.
- [smtp_oauth2.rs]: send through a STARTTLS SMTP submission server with
  OAuth2 bearer-token authentication.
- [smtp_selfsigned.rs]: send through a TLS-wrapped SMTP server on port 465
  using a custom PEM root certificate from `certificate.pem`.
- [autoconfigure.rs]: take an SMTP host as a command-line argument and probe
  TLS-wrapped, STARTTLS, and plaintext connection modes with
  `test_connection()`.

## Async Tokio examples

Send through `AsyncSmtpTransport` with `--features tokio`:

- [tokio_smtp_tls.rs]: async TLS-wrapped SMTP submission with password
  authentication.
- [tokio_smtp_starttls.rs]: async STARTTLS SMTP submission with password
  authentication.

## LMTP examples

Deliver through `LmtpTransport` and inspect per-recipient replies:

- [lmtp.rs]: send to two recipients through a local LMTP TCP listener on
  port 24 and print the per-recipient responses.

## Running and error handling

Replace the placeholder relay hostnames, addresses, and credentials in the
transport examples with values for your mail server before running them. Run
a synchronous example with `cargo run -p bifrost-smtp --example smtp_tls`,
or an async example with
`cargo run -p bifrost-smtp --example tokio_smtp_tls --features tokio`.

For error handling, SMTP reply failures expose the server response through
`transport::smtp::Error::smtp_response()`, alongside `status()` for the SMTP
status code and `enhanced_status_code()` for the RFC 3463 enhanced code.

[basic_html.rs]: ./basic_html.rs
[smtp.rs]: ./smtp.rs
[smtp_tls.rs]: ./smtp_tls.rs
[smtp_starttls.rs]: ./smtp_starttls.rs
[smtp_oauth2.rs]: ./smtp_oauth2.rs
[smtp_selfsigned.rs]: ./smtp_selfsigned.rs
[autoconfigure.rs]: ./autoconfigure.rs
[tokio_smtp_tls.rs]: ./tokio_smtp_tls.rs
[tokio_smtp_starttls.rs]: ./tokio_smtp_starttls.rs
[lmtp.rs]: ./lmtp.rs
