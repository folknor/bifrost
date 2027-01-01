use super::html_text;
use crate::{parse_message, select_excerpt};

#[test]
fn html_reads_as_words_and_lines() {
    for (html, text) in [
        ("Do<span>n't</span> <b>go</b>", "Don't go"),
        ("<p>One</p>\r\n  <p>Two<br>Three</p>", "One\nTwo\nThree"),
        ("<table><tr><td>A</td><td>B</td></tr><tr><td>C", "A B\nC"),
        ("a &lt;b&gt; &amp;&nbsp;&nbsp; c", "a <b> & c"),
        (
            "<title>T</title><style>p > a {}</style><script>if (a<b) x()</script><!-- no --><p>Yes",
            "Yes",
        ),
        ("<template>no<p>no</p></template>yes", "yes"),
        // Cut inside a tag, as in the start of a longer document.
        ("Hello <a href=\"https://example.org/?a", "Hello"),
        ("<style>p { color: re", ""),
    ] {
        assert_eq!(html_text(html, usize::MAX), text, "{html}");
    }
}

#[test]
fn padding_takes_no_room_and_joiners_stay_in_a_word() {
    let padding = "&zwnj;&nbsp;".repeat(50);
    let run = format!("Sale{}Approved", "&zwnj;".repeat(50));
    assert_eq!(html_text(&run, usize::MAX), "SaleApproved");
    let html = format!("<div>Sale</div><div>{padding}&zwnj;&#847;Approved</div>");
    assert_eq!(html_text(&html, usize::MAX), "Sale\nApproved");
    assert_eq!(
        html_text("\u{645}\u{6cc}\u{200c}\u{62e}", usize::MAX),
        "\u{645}\u{6cc}\u{200c}\u{62e}"
    );
}

fn excerpt(raw: &str, limit: usize) -> Option<String> {
    select_excerpt(&parse_message(raw.as_bytes()), limit)
}

#[test]
fn an_excerpt_has_the_text_of_every_section() {
    let mixed = "Content-Type: multipart/mixed; boundary=x\r\n\r\n\
                 --x\r\n\r\nExternal mail\r\n\
                 --x\r\nContent-Type: text/html\r\n\r\n<p>Hello <b>you</b>\r\n--x--\r\n";
    assert_eq!(
        excerpt(mixed, 200).as_deref(),
        Some("External mail\nHello you")
    );
    assert_eq!(excerpt(mixed, 19).as_deref(), Some("External mail\nHello"));
    assert_eq!(excerpt(mixed, 0).as_deref(), Some(""));

    let alternative = |plain: &str| {
        format!(
            "Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\n\r\n{plain}\r\n\
             --x\r\nContent-Type: text/html\r\n\r\n<p>rich\r\n--x--\r\n"
        )
    };
    assert_eq!(excerpt(&alternative("plain"), 9).as_deref(), Some("plain"));
    assert_eq!(excerpt(&alternative(" \r\n"), 9).as_deref(), Some("rich"));
}

#[test]
fn an_excerpt_never_ends_inside_a_character() {
    let html = "Content-Type: text/html; charset=utf-8\r\n\r\n<p>a\u{e6}";
    assert_eq!(excerpt(html, 2).as_deref(), Some("a"));

    // Nor does it go on with a later section that would fit.
    let plain =
        |text: &str| format!("--x\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{text}\r\n");
    let mixed = format!(
        "Content-Type: multipart/mixed; boundary=x\r\n\r\n{}{}{}--x--\r\n",
        plain("A"),
        plain("\u{674e}"),
        plain("B")
    );
    assert_eq!(excerpt(&mixed, 3).as_deref(), Some("A"));
    assert_eq!(excerpt(&mixed, 5).as_deref(), Some("A\n\u{674e}"));
    assert_eq!(excerpt(&mixed, 7).as_deref(), Some("A\n\u{674e}\nB"));
}

#[test]
fn a_message_without_text_has_no_excerpt() {
    assert_eq!(excerpt("Content-Type: image/png\r\n\r\nx", 9), None);
}
