use super::charset::hex_digit;
use super::limits::Defect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum TransferEncoding {
    #[default]
    SevenBit,
    EightBit,
    Binary,
    Base64,
    QuotedPrintable,
    Unknown,
}

impl TransferEncoding {
    pub fn from_token(token: &str) -> Self {
        match token.trim().to_ascii_lowercase().as_str() {
            "7bit" => Self::SevenBit,
            "8bit" => Self::EightBit,
            "binary" => Self::Binary,
            "base64" => Self::Base64,
            "quoted-printable" => Self::QuotedPrintable,
            _ => Self::Unknown,
        }
    }

    /// Whether the body is the content as it stands.
    pub(crate) fn is_identity(self) -> bool {
        matches!(self, Self::SevenBit | Self::EightBit | Self::Binary)
    }
}

/// `ended` says that a line break follows `body`. Below a multipart, that one
/// belongs to the next delimiter and not to the body.
pub(super) fn decode_transfer<'a>(
    encoding: TransferEncoding,
    body: &'a [u8],
    ended: bool,
    defects: &mut Vec<Defect>,
) -> std::borrow::Cow<'a, [u8]> {
    match encoding {
        TransferEncoding::SevenBit
        | TransferEncoding::EightBit
        | TransferEncoding::Binary
        | TransferEncoding::Unknown => {
            if matches!(encoding, TransferEncoding::Unknown) {
                defects.push(Defect::UnknownTransferEncoding);
            }
            body.into()
        }
        TransferEncoding::Base64 => decode_base64(body, defects).into(),
        TransferEncoding::QuotedPrintable => decode_quoted_printable(body, ended, defects).into(),
    }
}

/// Decode base64 leniently: any octet outside the alphabet is skipped,
/// padding is optional, and a trailing group of a single character (which
/// encodes no whole octet) is dropped. A malformed run never costs the rest
/// of the payload, which a strict decoder would discard wholesale.
fn decode_base64(body: &[u8], defects: &mut Vec<Defect>) -> Vec<u8> {
    use base64::Engine;
    let mut clean = Vec::with_capacity(body.len());
    let mut malformed = false;
    let mut padding = 0;
    for byte in body {
        match *byte {
            b'=' => padding += 1,
            byte if byte.is_ascii_whitespace() => {}
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/') => {
                malformed |= padding != 0;
                clean.push(byte);
            }
            _ => malformed = true,
        }
    }
    let remainder = clean.len() % 4;
    if remainder == 1 {
        malformed = true;
        clean.pop();
    } else if padding != 0 && padding != (4 - remainder) % 4 {
        malformed = true;
    }
    let decoded = FORGIVING_BASE64.decode(&clean).unwrap_or_else(|_| {
        malformed = true;
        Vec::new()
    });
    if malformed {
        defects.push(Defect::MalformedBase64);
    }
    decoded
}

/// Unpadded standard alphabet, tolerating the non-zero trailing bits real
/// encoders emit on a final partial group.
const FORGIVING_BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Decode quoted-printable line by line (RFC 2045 section 6.7).
///
/// Blanks at the end of an encoded line were added on the way, so they go (rule
/// 3). This comes first: a relay that pads the line `USD 1,200=` must not turn
/// its soft break into a line break in the middle of the amount. An `=` that is
/// last then joins the line with the next one, and blanks before it are text.
///
/// Without a line break after it, as in a body that was cut, an `=` at the very
/// end can be the start of an escape or the end of a URL. It is kept and reported
/// like any other malformed escape. Only LF and CRLF end a line.
fn decode_quoted_printable(body: &[u8], ended: bool, defects: &mut Vec<Defect>) -> Vec<u8> {
    let mut output = Vec::with_capacity(body.len());
    let mut malformed = false;
    for line in body.split_inclusive(|byte| *byte == b'\n') {
        let text = line
            .strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
            .unwrap_or(line);
        let line_break = &line[text.len()..];
        let blanks = text
            .iter()
            .rev()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        let text = &text[..text.len() - blanks];
        match text.strip_suffix(b"=") {
            Some(text) if ended || !line_break.is_empty() => {
                malformed |= decode_escapes(text, &mut output);
            }
            _ => {
                malformed |= decode_escapes(text, &mut output);
                output.extend_from_slice(line_break);
            }
        }
    }
    if malformed {
        defects.push(Defect::MalformedQuotedPrintable);
    }
    output
}

/// Keeps a malformed escape as it is written, and returns whether there was one.
fn decode_escapes(text: &[u8], output: &mut Vec<u8>) -> bool {
    let mut malformed = false;
    let mut rest = text;
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte != b'=' {
            output.push(byte);
        } else if let [high, low, tail @ ..] = tail
            && let (Some(high), Some(low)) = (hex_digit(*high), hex_digit(*low))
        {
            output.push(high << 4 | low);
            rest = tail;
        } else {
            malformed = true;
            output.push(byte);
        }
    }
    malformed
}

#[cfg(test)]
#[path = "transfer_tests.rs"]
mod tests;
