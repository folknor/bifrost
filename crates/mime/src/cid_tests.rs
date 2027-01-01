use super::*;

/// Which of `known` the HTML shows, in the order of `known`.
fn of(html: &str, known: &[&'static str]) -> Vec<&'static str> {
    let ids = known.iter().copied().collect();
    let found = shown(&[BodyPart::Html(html.into())], &ids);
    known
        .iter()
        .copied()
        .filter(|id| found.contains(id))
        .collect()
}

#[test]
fn an_id_counts_only_as_a_whole() {
    let known = ["logo", "logo-large", "logo@corp", "o'brien@corp", "my logo"];
    for (html, expected) in [
        ("<img src=\"cid:logo-large\">", "logo-large"),
        ("<img src='cid:logo@corp'>", "logo@corp"),
        ("<img src=CID:logo>", "logo"),
        ("<img src=\" cid:lo\r\n\tgo \">", "logo"),
        ("<img src=\"cid:o'brien@corp\">", "o'brien@corp"),
        ("<img src=\"cid:my logo\">", "my logo"),
        ("<img src=\"cid:logo#top\">", "logo"),
    ] {
        assert_eq!(of(html, &known), [expected], "{html}");
    }
    for html in [
        "<img src=\"cid:logo-small\">",
        "<img src=\"cid:Logo\">",
        "<img src=\"acid:logo\">",
        "<img src=\"cid\">",
        // A cut at the display limit leaves half a reference.
        "<img src=\"cid:logo",
    ] {
        assert_eq!(of(html, &known), [""; 0], "{html}");
    }
}

#[test]
fn an_encoded_reference_is_the_decoded_id_if_a_part_has_it() {
    let html = "<img src=\"cid:logo%40corp\">";
    assert_eq!(of(html, &["logo@corp"]), ["logo@corp"]);
    assert_eq!(of(html, &["logo%40corp"]), ["logo%40corp"]);
    assert_eq!(of(html, &["logo%40corp", "logo@corp"]), ["logo@corp"]);
    let html = "<img src=\"cid:a%23b+c%2541\">";
    assert_eq!(of(html, &["a#b+c%41"]), ["a#b+c%41"]);
    // Invalid escapes, and bytes that are no text, leave the literal id.
    for id in ["50%", "a%FF"] {
        assert_eq!(of(&format!("<img src=cid:{id}>"), &[id]), [id]);
    }
    assert_eq!(of("<img src=\"cid:a&#64;b&amp;c\">", &["a@b&c"]), ["a@b&c"]);
}

#[test]
fn only_what_the_html_shows_counts() {
    for html in [
        "<td background=\"cid:a\">",
        "<video poster=\"cid:a\">",
        "<object data=\"cid:a\"></object>",
        "<v:imagedata src=\"cid:a\"/>",
        "<LINK REL=\"Stylesheet\" HREF=\"cid:a\">",
        "<svg><image xlink:href=\"cid:a\"/></svg>",
        "<img srcset=\"cid:b,c 1x, cid:a 2x\">",
        "<svg><image href=\"cid:a\" xlink:href=\"cid:b\"/></svg>",
        "<img srcset=\"cid:a, other\">",
        "<img srcset=\"cid:a .5x, cid:b 1.x, cid:b 1.e2x\">",
        "<img srcset=\"cid:a 100w 50h, cid:b -1x\">",
        "<input type=Image src=cid:a>",
        "<template><textarea></template></textarea><img src=cid:b></template><img src=cid:a>",
    ] {
        assert_eq!(of(html, &["a", "b"]), ["a"], "{html}");
    }
    for html in [
        "cid:a",
        "<!-- <img src=\"cid:a\"> -->",
        "<a href=\"cid:a\">report</a>",
        "<img alt=\"cid:a\" src=\"cid:b\">",
        "<div src=\"cid:a\" data=\"cid:a\">",
        "<script src=\"cid:a\"></script>",
        "<script>\"<img src=cid:a>\"</script>",
        "<link rel=canonical href=\"cid:a\">",
        "<textarea><img src=cid:a></textarea>",
        "<template><textarea></template></textarea><img src=cid:a></template>",
        "<img srcset=\"cid:a 1x 2x\">",
        "<img srcset=\"cid:a,c 1x\">",
        "<img srcset=\"cid:b bad(x, cid:a 2x, y)\">",
        "<img srcset=\"cid:a +1w, cid:a 0w, cid:a infx, cid:a NaNx, cid:a +1x\">",
        "<input type=text src=cid:a>",
        "<input src=cid:a>",
        "<svg><use href=\"\" xlink:href=\"cid:a\"/></svg>",
    ] {
        assert_eq!(of(html, &["a"]), [""; 0], "{html}");
    }
}

#[test]
fn a_stylesheet_counts_by_its_url_tokens() {
    for css in [
        "background: url(cid:a)",
        "background: URL( 'cid:a' )",
        "background: u\\72 l(cid:\\61 )",
        "background: url(cid:x) no-repeat, url(cid:a)",
        "content: '/*'; background: url(cid:a)",
        "content: 'it\\'s'; background: url(cid:a)",
        "/* ' */ background: url(cid:a)",
        "content: 'open\n; background: url(cid:a)",
    ] {
        let sheet = format!("<style>p {{ {css} }}</style>");
        assert_eq!(of(&sheet, &["a"]), ["a"], "{sheet}");
    }
    // The end of the attribute ends an open URL.
    assert_eq!(of("<p style=\"background:url(cid:a\">", &["a"]), ["a"]);
    let attribute = "<p style=\"background:url(&quot;cid:a&quot;)\">";
    assert_eq!(of(attribute, &["a"]), ["a"]);
    for css in [
        "/* url(cid:a) */",
        "content: 'url(cid:a)'",
        "background: myurl(cid:a)",
        "background: my-url(cid:a)",
        "background: url(cid:a b)",
        "background: url(cid:a'b)",
        "background: url(cid:\\\na)",
        "background: url(bad\" url(cid:a) tail)",
        "background: cid:a",
    ] {
        let sheet = format!("<style>p {{ {css} }}</style>");
        assert_eq!(of(&sheet, &["a"]), [""; 0], "{sheet}");
    }
    // An entity is text in a style element.
    let sheet = "<style>p { background: url(cid:a&amp;b) }</style>";
    assert_eq!(of(sheet, &["a&b", "a&amp;b"]), ["a&amp;b"]);
}
