//! Extraction rules, one small hand-written fixture each.

use vibe_html::url::request;
use vibe_html::{Kind, Mode, Options, Page, extract};

fn page(html: &str) -> Page {
    extract(
        Kind::Html,
        html.as_bytes(),
        Options {
            base: Some(request("http://site.test/dir/index.html").unwrap()),
            ..Options::default()
        },
        None,
    )
}

fn text(html: &str) -> String {
    page(html).text
}

fn all(html: &str) -> Page {
    extract(
        Kind::Html,
        html.as_bytes(),
        Options {
            mode: Mode::All,
            base: Some(request("http://site.test/dir/index.html").unwrap()),
            ..Options::default()
        },
        None,
    )
}

/// The same page whatever the pieces the bytes arrive in.
fn pieces(html: &[u8], size: usize) -> Page {
    let mut x = vibe_html::Extractor::new(Kind::Html, Options::default(), None);
    for c in html.chunks(size) {
        x.push(c);
    }
    x.finish()
}

#[test]
fn title_and_head() {
    let p = page(
        "<!doctype html><html><head><title> My\n  Page </title><meta charset=utf-8>\
         <style>p{color:red}</style><script>var x = '<p>no</p>';</script>\
         <link rel=stylesheet href=a.css></head><body><p>Hello</p></body></html>",
    );
    assert_eq!(p.title.as_deref(), Some("My Page"));
    assert_eq!(p.text, "Hello");
}

#[test]
fn head_without_end_tag() {
    // No </head>: the body content still shows (head is never a dropping element).
    assert_eq!(text("<head><title>t</title><p>Body text"), "Body text");
}

#[test]
fn whitespace_collapsing() {
    assert_eq!(
        text("<p>  a   b\n\tc <b> d </b>e</p>\n\n<p>f</p>"),
        "a b c d e\n\nf"
    );
    assert_eq!(text("x<span> </span>y"), "x y");
    assert_eq!(text("x&nbsp;&nbsp;y"), "x y");
    assert_eq!(
        text("soft\u{AD}hy\u{200B}phen \u{202E}bidi\u{1B}[31m"),
        "softhyphen bidi[31m"
    );
}

#[test]
fn headings_paragraphs_breaks() {
    assert_eq!(
        text("<h1>Title</h1><p>one<br>two<br><br>three</p><h2>Sub</h2><div>a</div><div>b</div>"),
        "# Title\n\none\ntwo\n\nthree\n\n## Sub\n\na\nb"
    );
    assert_eq!(text("<h3></h3><p>x"), "x");
    assert_eq!(text("a<hr>b"), "a\n\n---\n\nb");
    assert_eq!(text("<p>a</p></p>b"), "a\n\nb");
    assert_eq!(text("a</br>b"), "a\nb");
}

#[test]
fn lists() {
    assert_eq!(
        text("<ul><li>a<li>b<ul><li>b1</li><li>b2<ol start=3><li>x<li>y</ol></ul><li>c</ul>"),
        "- a\n- b\n  - b1\n  - b2\n    3. x\n    4. y\n- c"
    );
    assert_eq!(text("<ol><li>one<br>more</li></ol>"), "1. one\n  more");
    assert_eq!(
        text("<dl><dt>term<dd>definition<dt>t2<dd>d2</dl>"),
        "term\n  definition\nt2\n  d2"
    );
    // Deep nesting: indentation stops growing.
    let deep: String = "<ul><li>x".repeat(40);
    let t = text(&deep);
    let widest = t.lines().map(|l| l.len()).max().unwrap();
    assert!(widest <= 2 * 8 + 3, "{widest}: {t:?}");
}

#[test]
fn pre_and_code() {
    assert_eq!(
        text(
            "<p>Run <code>make  all</code>:</p><pre>\nfn main() {\n    x  =  1;\n}\n</pre><p>after"
        ),
        "Run `make all`:\n\n```\nfn main() {\n    x  =  1;\n}\n```\n\nafter"
    );
    assert_eq!(
        text("<pre><b>bold</b>  <i>i</i></pre>"),
        "```\nbold  i\n```"
    );
    assert_eq!(text("<xmp><b>raw</b></xmp>"), "```\n<b>raw</b>\n```");
}

#[test]
fn tables() {
    assert_eq!(
        text(
            "<table><caption>Cap</caption><tr><th>Name<th>Value</tr><tr><td>a<td><p>1</p><td>x</table>after"
        ),
        "Cap\nName | Value\na | 1 | x\n\nafter"
    );
    // Unclosed cells and rows, a table in a cell.
    assert_eq!(
        text("<table><tr><td>a<td><table><tr><td>i1<td>i2</table><tr><td>b</table>"),
        "a | i1 | i2\nb"
    );
}

#[test]
fn quotes_and_images() {
    assert_eq!(
        text("<blockquote><p>q1</p><p>q2</p></blockquote>x"),
        "> q1\n>\n> q2\n\nx"
    );
    assert_eq!(
        text("a<img src=x.png alt=\"A cat\">b<img src=y.png>c"),
        "a A cat bc"
    );
}

#[test]
fn links_numbered_and_resolved() {
    let p = page(
        "<p>See <a href=\"guide.html\">the guide</a>, <a href='/abs'>abs</a>, \
         <a href=\"https://other.test/x?a=1&amp;b=2\">other</a>, again <a href=guide.html>guide</a>,\
         <a href=\"#top\">top</a> <a href=\"mailto:a@b.test\">mail</a> \
         <a href=\"javascript:alert(1)\">js</a> <a href=\"x.html\"><img src=i.png></a>.</p>",
    );
    assert_eq!(
        p.text,
        "See the guide [1], abs [2], other [3], again guide [1],top mail js ."
    );
    assert_eq!(
        p.links,
        vec![
            (1, "http://site.test/dir/guide.html".to_string()),
            (2, "http://site.test/abs".to_string()),
            (3, "https://other.test/x?a=1&b=2".to_string()),
        ]
    );
}

#[test]
fn base_href() {
    let p = page("<head><base href=\"https://cdn.test/docs/\"></head><a href=\"a.html\">a</a>");
    assert_eq!(
        p.links,
        vec![(1, "https://cdn.test/docs/a.html".to_string())]
    );
    // Without a document URL relative links are not numbered; absolute ones are.
    let p = extract(
        Kind::Html,
        b"<a href=rel.html>r</a> <a href=http://x.test/>x</a>",
        Options::default(),
        None,
    );
    assert_eq!(p.text, "r x [1]");
}

#[test]
fn nested_anchors_close() {
    let p = page("<a href=a>one<a href=b>two</a>three");
    assert_eq!(p.text, "one [1]two [2]three");
    // A space ending the link's text stays between the marker and what follows.
    assert_eq!(
        text("<a href=a>back </a>next <a href=b>x\n</a>y"),
        "back [1] next x [2] y"
    );
}

#[test]
fn dropped_elements() {
    let t = text(
        "<p>keep</p><noscript>enable JS</noscript><template><p>tpl</p></template>\
         <svg><text>svg text</text><p>breaks out</p></svg><iframe>frame</iframe>\
         <select><option>opt</select><button>Click</button><textarea>ta</textarea>\
         <div hidden>h1</div><div aria-hidden=\"true\">h2</div><div style=\"color:red; DISPLAY : none\">h3</div>\
         <span style=\"visibility:hidden\">h4</span><dialog>dlg</dialog><dialog open>open dialog</dialog>\
         <video>vid</video><object>obj</object><p>end",
    );
    assert_eq!(t, "keep\n\nbreaks out\n\nopen dialog\n\nend");
}

#[test]
fn main_content_preferred() {
    let html = format!(
        "<header><nav><a href=/a>Home</a> <a href=/b>About</a></nav></header>\
         <aside>Sidebar junk</aside><main><h1>Article</h1><p>{}</p><nav>in-main nav</nav>\
         <form>search form</form><footer>main footer</footer></main><footer>Copyright</footer>",
        "Real content. ".repeat(20)
    );
    let p = page(&html);
    assert!(p.main);
    assert!(
        p.text.starts_with("# Article\n\nReal content."),
        "{:?}",
        p.text
    );
    for junk in [
        "Home",
        "Sidebar",
        "in-main nav",
        "search form",
        "main footer",
        "Copyright",
    ] {
        assert!(!p.text.contains(junk), "{junk}: {:?}", p.text);
    }
    let w = all(&html);
    assert!(!w.main);
    for kept in ["Home [1]", "Sidebar junk", "Copyright", "Real content."] {
        assert!(w.text.contains(kept), "{kept}: {:?}", w.text);
    }
}

#[test]
fn main_content_fallback_when_nearly_empty() {
    let html = format!(
        "<nav>menu</nav><article>tiny</article><div>{}</div>",
        "The real text lives outside. ".repeat(20)
    );
    let p = page(&html);
    assert!(!p.main);
    assert!(p.text.contains("The real text lives outside."));
    // role=main counts; an article inside an aside does not.
    let p = page(&format!(
        "<aside><article>related</article></aside><div role=main>{}</div>",
        "Body. ".repeat(50)
    ));
    assert!(p.main && !p.text.contains("related"));
}

#[test]
fn paging() {
    let html = format!(
        "<p>{}</p>",
        (0..200)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let whole = page(&html).text;
    let mut got = String::new();
    let mut off = 0;
    let mut n = 0;
    loop {
        let p = extract(
            Kind::Html,
            html.as_bytes(),
            Options {
                offset: off,
                max: 100,
                ..Options::default()
            },
            None,
        );
        assert_eq!(p.total, whole.chars().count());
        got.push_str(&p.text);
        n += 1;
        match p.next {
            Some(next) => off = next,
            None => break,
        }
    }
    assert_eq!(got, whole);
    assert_eq!(n, whole.len().div_ceil(100));
    // Links listed are those whose marker is in the window.
    let html = "<a href=http://a.test/>aaaa</a> <a href=http://b.test/>bbbb</a>";
    let p = extract(
        Kind::Html,
        html.as_bytes(),
        Options {
            offset: 9,
            max: 100,
            ..Options::default()
        },
        None,
    );
    assert_eq!(p.text, "bbbb [2]");
    assert_eq!(p.links, vec![(2, "http://b.test/".to_string())]);
    let p = extract(
        Kind::Html,
        b"short",
        Options {
            offset: 99,
            max: 10,
            ..Options::default()
        },
        None,
    );
    assert!(p.text.is_empty() && p.notes.iter().any(|n| n.contains("past the end")));
}

#[test]
fn tag_soup() {
    assert_eq!(
        text(
            "<p>one<p>two<div>three</p>four</div></span></b><li>five<li>six</ul></ol></table>seven"
        ),
        "one\n\ntwo\n\nthree\n\nfour\n- five\n- sixseven"
    );
    assert_eq!(
        text("<b>bold <i>both</b> italic?</i> plain"),
        "bold both italic? plain"
    );
    assert_eq!(
        text("<td>cell outside a table<tr>row"),
        "cell outside a table\nrow"
    );
    assert_eq!(text("<h1>a<h2>b</h1>c"), "# a\n\n## b\n\nc");
    assert_eq!(text("<<p>>x <3 & y < z"), "<\n\n>x <3 & y < z");
}

#[test]
fn split_anywhere() {
    let html = "<html><head><title>T &amp; U</title></head><body><h1 class=\"x y\">Hé &eacute; \
                &#x1F600;</h1><script>if(a<b)</script><p>a <a href=\"/q?x=1&amp;y=2\">l</a>\
                <!-- c --></p><pre>\n  x\n</pre></body></html>";
    let whole = pieces(html.as_bytes(), html.len());
    for size in [1, 2, 3, 5, 7, 64] {
        assert_eq!(pieces(html.as_bytes(), size), whole, "pieces of {size}");
    }
}

#[test]
fn encodings() {
    // windows-1252 from the HTTP header.
    let p = extract(
        Kind::Html,
        b"<p>caf\xe9 \x93q\x94 \x80</p>",
        Options::default(),
        Some("ISO-8859-1"),
    );
    assert_eq!((p.text.as_str(), p.charset), ("café “q” €", "windows-1252"));
    // From <meta>.
    let p = extract(
        Kind::Html,
        b"<meta charset=windows-1252><p>\xe9",
        Options::default(),
        None,
    );
    assert_eq!(p.text, "é");
    let p = extract(
        Kind::Html,
        b"<meta http-equiv=content-type content='text/html;charset=latin1'><p>\xe9",
        Options::default(),
        None,
    );
    assert_eq!(p.text, "é");
    // BOM wins over the header.
    let p = extract(
        Kind::Html,
        "\u{FEFF}<p>é".as_bytes(),
        Options::default(),
        Some("latin1"),
    );
    assert_eq!(p.text, "é");
    // UTF-16 with a BOM.
    let mut b = vec![0xFF, 0xFE];
    b.extend(
        "<p>héllo 😀</p>"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes()),
    );
    let p = extract(Kind::Html, &b, Options::default(), None);
    assert_eq!((p.text.as_str(), p.charset), ("héllo 😀", "utf-16le"));
    // Invalid UTF-8 declared as UTF-8: replaced.
    let p = extract(Kind::Html, b"<p>a\xffb", Options::default(), Some("utf-8"));
    assert_eq!(p.text, "a\u{FFFD}b");
    // Undeclared and invalid UTF-8: windows-1252.
    let p = extract(Kind::Html, b"<p>na\xefve", Options::default(), None);
    assert_eq!(p.text, "naïve");
    // Unsupported: decoded as windows-1252, said in the notes.
    let p = extract(Kind::Html, b"<p>x", Options::default(), Some("shift_jis"));
    assert_eq!(p.charset, "windows-1252");
    assert!(p.notes[0].contains("shift_jis"), "{:?}", p.notes);
}

#[test]
fn plain_text_kinds() {
    let p = extract(
        Kind::Text,
        b"{\"a\": \"<b>x</b>\"}\r\n\x1b[2Jline2\x07",
        Options::default(),
        None,
    );
    assert_eq!(p.text, "{\"a\": \"<b>x</b>\"}\n[2Jline2");
    assert!(p.title.is_none() && p.links.is_empty());
    let p = extract(
        Kind::Source,
        b"<meta charset=latin1><p>\xe9",
        Options {
            max: 10,
            ..Options::default()
        },
        None,
    );
    assert_eq!(p.text, "<meta char");
    assert_eq!(p.next, Some(10));
}
