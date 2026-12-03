use alloc::string::String;
use alloc::vec::Vec;

use super::*;

/// Lines from a text, with one line of look-ahead for `$`.
struct Text<'a> {
    lines: Vec<&'a [u8]>,
    next: usize,
}

impl<'a> Text<'a> {
    fn new(t: &'a [u8]) -> Self {
        Text {
            lines: crate::lines::split_keep(t).collect(),
            next: 0,
        }
    }
}

impl Input for Text<'_> {
    fn next_line(&mut self, buf: &mut Vec<u8>) -> Option<bool> {
        let l = *self.lines.get(self.next)?;
        self.next += 1;
        buf.clear();
        let nl = l.last() == Some(&b'\n');
        buf.extend_from_slice(if nl { &l[..l.len() - 1] } else { l });
        Some(nl)
    }
    fn is_last(&mut self) -> bool {
        self.next >= self.lines.len()
    }
}

fn run_opts(script: &str, input: &str, ext: bool, quiet: bool) -> (String, Status) {
    let s = Script::parse(script.as_bytes(), ext).unwrap_or_else(|e| panic!("{script}: {e}"));
    let mut ex = Exec::new(&s, quiet);
    let mut out = Vec::new();
    let st = ex.run(&mut Text::new(input.as_bytes()), &mut |b: &[u8]| {
        out.extend_from_slice(b)
    });
    (String::from_utf8(out).unwrap(), st)
}

fn sed(script: &str, input: &str) -> String {
    run_opts(script, input, false, false).0
}

fn sed_n(script: &str, input: &str) -> String {
    run_opts(script, input, false, true).0
}

fn sed_e(script: &str, input: &str) -> String {
    run_opts(script, input, true, false).0
}

fn err(script: &str) -> String {
    match Script::parse(script.as_bytes(), false) {
        Err(e) => e.msg,
        Ok(_) => panic!("{script} parsed"),
    }
}

const NUMS: &str = "1\n2\n3\n4\n5\n";

#[test]
fn substitute() {
    assert_eq!(sed("s/o/0/", "foo\nboo\n"), "f0o\nb0o\n");
    assert_eq!(sed("s/o/0/g", "foo\n"), "f00\n");
    assert_eq!(sed("s/o/0/2", "fooo\n"), "fo0o\n");
    assert_eq!(sed("s/o/0/2g", "foooo\n"), "fo000\n");
    assert_eq!(sed("s/x*/-/g", "abc\n"), "-a-b-c-\n");
    assert_eq!(sed("s/a*/x/g", "baaac\n"), "xbxcx\n");
    assert_eq!(sed("s/b*/x/2", "abc\n"), "axc\n");
    assert_eq!(sed("s/\\(a\\)\\(b\\)/\\2\\1/", "ab\n"), "ba\n");
    assert_eq!(sed_e("s/(a)(b)/\\2\\1/", "ab\n"), "ba\n");
    assert_eq!(sed("s/[0-9]\\+/<&>/g", "a1b22\n"), "a<1>b<22>\n");
    assert_eq!(sed("s/b/\\&\\n/", "abc\n"), "a&\nc\n");
    assert_eq!(sed("s|/usr|/opt|", "/usr/bin\n"), "/opt/bin\n");
    assert_eq!(sed("s|a\\|b|X|", "a|b\n"), "X\n");
    assert_eq!(sed_e("s|a\\|b|X|", "a|b\n"), "X\n");
    assert_eq!(sed("s/HELLO/bye/I", "Hello\n"), "bye\n");
    assert_eq!(sed("s/[/]/x/", "a/b\n"), "axb\n");
    assert_eq!(sed("s/a.c/X/", "a/c abc\n"), "X abc\n");
    assert_eq!(sed("s/\\./!/g", "a.b.\n"), "a!b!\n");
    assert_eq!(sed("s/é/e/g", "été\n"), "ete\n");
    // Leftmost-longest.
    assert_eq!(sed_e("s/a|ab/X/", "abc\n"), "Xc\n");
    // `\0` is the whole match; `p` prints when replaced.
    assert_eq!(sed_n("s/b/[\\0]/p", "abc\nxyz\n"), "a[b]c\n");
    // The empty regex reuses the last one.
    assert_eq!(sed("/foo/s//bar/", "a foo\nfoo\n"), "a bar\nbar\n");
    assert_eq!(sed("s/x/y/;s//z/", "xx\n"), "yz\n");
}

#[test]
fn addresses() {
    assert_eq!(sed("2d", NUMS), "1\n3\n4\n5\n");
    assert_eq!(sed("$d", NUMS), "1\n2\n3\n4\n");
    assert_eq!(sed("2,4d", NUMS), "1\n5\n");
    assert_eq!(sed("2,+1d", NUMS), "1\n4\n5\n");
    assert_eq!(sed("4,2d", NUMS), "1\n2\n3\n5\n");
    assert_eq!(sed("/3/,$d", NUMS), "1\n2\n");
    assert_eq!(sed("2!d", NUMS), "2\n");
    assert_eq!(sed("2,3!d", NUMS), "2\n3\n");
    assert_eq!(sed_n("/2/,/4/p", NUMS), "2\n3\n4\n");
    assert_eq!(sed_n("/[24]/,/[0-9]/p", NUMS), "2\n3\n4\n5\n");
    assert_eq!(sed_n("$p", NUMS), "5\n");
    assert_eq!(sed_n("\\%3%p", NUMS), "3\n");
    assert_eq!(sed_n("/A/Ip", "a\nb\n"), "a\n");
    // 0,/re/ can end on line 1; 1,/re/ cannot.
    assert_eq!(sed("0,/x/s/x/y/", "x\nx\n"), "y\nx\n");
    assert_eq!(sed("1,/x/s/x/y/", "x\nx\n"), "y\ny\n");
    assert_eq!(sed("0,/x/s//y/", "a\nx\nx\n"), "a\ny\nx\n");
    // An unclosed range runs to the end.
    assert_eq!(sed_n("/4/,/nope/p", NUMS), "4\n5\n");
    // Ranges restart.
    assert_eq!(sed_n("/a/,/b/p", "a\nb\nc\na\nx\n"), "a\nb\na\nx\n");
}

#[test]
fn commands() {
    assert_eq!(sed("p", "a\n"), "a\na\n");
    assert_eq!(sed_n("p", "a\n"), "a\n");
    assert_eq!(sed("2q", NUMS), "1\n2\n");
    assert_eq!(
        run_opts("2q5", NUMS, false, false),
        ("1\n2\n".into(), Status::Quit(5))
    );
    assert_eq!(
        run_opts("2Q", NUMS, false, false),
        ("1\n".into(), Status::Quit(0))
    );
    assert_eq!(sed("2a hello", "1\n2\n3\n"), "1\n2\nhello\n3\n");
    assert_eq!(sed("2i\\\nhello", "1\n2\n"), "1\nhello\n2\n");
    assert_eq!(sed("$a\\\nend\\\nmore", "1\n"), "1\nend\nmore\n");
    assert_eq!(
        sed("1i  spaced; not a command", "x\n"),
        "spaced; not a command\nx\n"
    );
    assert_eq!(sed("2c\\\nTWO", "1\n2\n3\n"), "1\nTWO\n3\n");
    assert_eq!(sed("2,3c X", NUMS), "1\nX\n4\n5\n");
    assert_eq!(sed("2,3!c X", NUMS), "X\n2\n3\nX\nX\n");
    assert_eq!(sed("y/abc/xyz/", "aabbcc\n"), "xxyyzz\n");
    assert_eq!(sed("y/é\\n/e /", "été\n"), "ete\n");
    assert_eq!(sed_n("$=", NUMS), "5\n");
    assert_eq!(sed("=", "a\n"), "1\na\n");
    assert_eq!(sed("n;d", NUMS), "1\n3\n5\n");
    assert_eq!(sed_n("n;p", NUMS), "2\n4\n");
    assert_eq!(sed("$!n;s/^/x/", "1\n2\n3\n"), "1\nx2\nx3\n");
    assert_eq!(sed("2{s/2/X/;p}", "1\n2\n3\n"), "1\nX\nX\n3\n");
    assert_eq!(sed("/a/,/b/{/b/!d}", "a\n1\nb\nc\n"), "b\nc\n");
    assert_eq!(sed("2!{p}", "1\n2\n"), "1\n1\n2\n");
    assert_eq!(sed("2{\n  s/2/X/\n}\n# comment\n", "1\n2\n"), "1\nX\n");
    assert_eq!(sed("1d;a\\\nZ", "1\n2\n"), "2\nZ\n");
    // `a` text is queued even when the line is deleted.
    assert_eq!(sed("a A\nd", "1\n"), "A\n");
}

#[test]
fn missing_final_newline() {
    assert_eq!(sed("p", "a"), "a\na");
    assert_eq!(sed("s/a/b/", "x\na"), "x\nb");
    assert_eq!(sed("$a end", "x"), "x\nend\n");
    assert_eq!(sed("d", "x"), "");
}

#[test]
fn parse_errors() {
    assert_eq!(err("s/a/b"), "unterminated `s' command");
    assert_eq!(err("s/a/b/x"), "unknown option to `s'");
    assert_eq!(
        err("s/a/\\1/"),
        "invalid reference \\1 on `s' command's RHS"
    );
    assert_eq!(err("k"), "unknown command: `k'");
    assert_eq!(err("h"), "command `h' is not supported");
    assert_eq!(err("{p"), "unmatched `{'");
    assert_eq!(err("p}"), "unexpected `}'");
    assert_eq!(err("pq"), "extra characters after command `p'");
    assert_eq!(
        err("y/ab/c/"),
        "strings for `y' command are different lengths"
    );
    assert_eq!(err("0p"), "invalid usage of line address 0");
    assert_eq!(err("1,2q"), "command only uses one address: `q'");
    assert_eq!(err("//p"), "no previous regular expression");
    assert_eq!(
        err("s/a/\\U&/"),
        "case conversion (\\U \\L \\u \\l \\E) is not supported"
    );
    assert!(err("/a\\{1001\\}/p").starts_with("bad regex: repetition count"));
    assert_eq!(err("a"), "expected text after `a', `i' or `c'");
    assert_eq!(err("1"), "missing command");
    assert_eq!(err("s/a/b/w f"), "option `w' to `s' is not supported");
}

#[test]
fn hostile_input_is_bounded() {
    // Binary, invalid UTF-8, a long line, a pathological regex.
    let s = Script::parse(b"s/\\(a*\\)*b/X/g;y/\xFF/x/", false).unwrap();
    let mut ex = Exec::new(&s, false);
    let mut line = std::vec![b'a'; 20_000];
    line.extend_from_slice(b"\xFF\x00\xC3");
    let mut input = Vec::new();
    input.extend_from_slice(&line);
    input.push(b'\n');
    let mut out = Vec::new();
    ex.run(&mut Text::new(&input), &mut |b: &[u8]| {
        out.extend_from_slice(b)
    });
    assert_eq!(out.len(), input.len());
    assert_eq!(&out[20_000..20_001], b"x");
}
