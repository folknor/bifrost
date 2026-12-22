//! RFC 3986 section 6.2.2 comparison for non-mailbox scheduling addresses.
//! Keep the event's spelling for routing. DAV resource URL equality also
//! applies scheme-specific rules that could conflate distinct invitees.

pub(super) fn equivalent(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (Some((left, a)), Some((right, b))) = (a.split_once(':'), b.split_once(':')) else {
        return false;
    };
    left.eq_ignore_ascii_case(right)
        && normalize_percent(a)
            .zip(normalize_percent(b))
            .is_some_and(|(a, b)| components(&a) == components(&b))
}

fn components(rest: &str) -> (Option<String>, String, &str) {
    let (hierarchy, suffix) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
    let Some(host_path) = hierarchy.strip_prefix("//") else {
        return (None, remove_dot_segments(hierarchy), suffix);
    };
    let (authority, path) = host_path.split_at(host_path.find('/').unwrap_or(host_path.len()));
    let mut authority = authority.to_owned();
    let start = authority.rfind('@').map_or(0, |index| index + 1);
    // A port contains only digits. Folding host and port together also
    // keeps bracketed IPv6 literals intact and leaves userinfo untouched.
    authority[start..].make_ascii_lowercase();
    (Some(authority), remove_dot_segments(path), suffix)
}

// Decode only unreserved octets. In particular, %2F cannot become a path
// separator and %3F cannot start a query.
fn normalize_percent(text: &str) -> Option<String> {
    let mut parts = text.split('%');
    let mut out = String::with_capacity(text.len());
    out.push_str(parts.next()?);
    for part in parts {
        let (hex, tail) = part.split_at_checked(2)?;
        let byte = u8::from_str_radix(hex, 16).ok()?;
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push_str(&hex.to_ascii_uppercase());
        }
        out.push_str(tail);
    }
    Some(out)
}

/// RFC 3986 section 5.2.4. Keep empty segments, including a trailing slash.
fn remove_dot_segments(mut input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    while !input.is_empty() {
        if let Some(rest) = input
            .strip_prefix("../")
            .or_else(|| input.strip_prefix("./"))
        {
            input = rest;
        } else if input.starts_with("/./") || input == "/." {
            input = if input == "/." { "/" } else { &input[2..] };
        } else if input.starts_with("/../") || input == "/.." {
            input = if input == "/.." { "/" } else { &input[3..] };
            output.truncate(output.rfind('/').unwrap_or(0));
        } else if matches!(input, "." | "..") {
            break;
        } else {
            let start = usize::from(input.starts_with('/'));
            let end = input[start..]
                .find('/')
                .map_or(input.len(), |end| start + end);
            output.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    output
}
