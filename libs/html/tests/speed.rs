//! Extraction throughput on a large, realistic page (ignored by default; numbers, not checks):
//! `cargo test -p vibe-html --release --test speed -- --ignored --nocapture`. The guest
//! measures the same page through `/bin/web` (`web::speed` in `user/tests/src/t_web.rs`).

use std::time::Instant;

use vibe_html::{Extractor, Kind, Options};

/// One section of an ordinary article page: markup, attributes, links, entities, a list, a
/// table, a script. `user/tests/src/t_web.rs` repeats the same section.
pub const SECTION: &str = r#"<div class="section" id="s"><h2 class="title">A heading &amp; more</h2>
<p class="lead">Some <b>bold</b> and <i>italic</i> text with <a href="/wiki/Link_one" title="Link one">a link</a>, another <a href="https://example.test/path?q=1&amp;r=2#frag">external one</a> and an entity &mdash; or two &copy; 2026.</p>
<ul class="list"><li><a href="/a">First</a> item</li><li>Second item with <code>code</code></li><li>Third &lt;item&gt;</li></ul>
<table class="wikitable"><tr><th>Name</th><th>Value</th></tr><tr><td>alpha</td><td>1</td></tr><tr><td>beta</td><td>2</td></tr></table>
<script>var x = "<p>not text</p>"; function f(a, b) { return a < b; }</script>
<p>Plain text   with   spaces
and line breaks, long enough to look like prose in an encyclopedia article about something.</p></div>
"#;

pub fn page(bytes: usize) -> Vec<u8> {
    let mut s = String::from("<!DOCTYPE html><html><head><title>Speed</title></head><body><main>");
    while s.len() < bytes {
        s.push_str(SECTION);
    }
    s.push_str("</main></body></html>");
    s.into_bytes()
}

#[test]
#[ignore]
fn throughput() {
    let doc = page(4 << 20);
    let mut best = f64::MAX;
    let mut chars = 0;
    for _ in 0..5 {
        let t = Instant::now();
        let mut x = Extractor::new(
            Kind::Html,
            Options {
                max: 100,
                base: vibe_html::url::request("http://site.test/").ok(),
                ..Options::default()
            },
            None,
        );
        for c in doc.chunks(16 * 1024) {
            x.push(c);
        }
        let p = x.finish();
        chars = p.total;
        best = best.min(t.elapsed().as_secs_f64());
    }
    println!(
        "extraction: {} KiB of HTML -> {} characters in {:.1} ms: {:.1} MiB/s",
        doc.len() / 1024,
        chars,
        best * 1e3,
        doc.len() as f64 / best / (1 << 20) as f64
    );
}
