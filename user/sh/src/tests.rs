//! Host tests: `cargo test -p sh`.

use alloc::string::String;
use alloc::vec::Vec;
use std::format;

use crate::glob;
use crate::syntax::*;

/// The words of a parsed command, expanded with `X=x`, `E=` (empty), `SP="a b"`, `$?` = 3.
fn words(c: &Command) -> Vec<String> {
    c.words.iter().map(|w| exp(w).text).collect()
}

fn exp(w: &Word) -> Expanded {
    let mut look = |n: &str| match n {
        "X" => Some(String::from("x")),
        "E" => Some(String::new()),
        "SP" => Some(String::from("a b")),
        "STAR" => Some(String::from("*")),
        _ => None,
    };
    w.expand(&mut look, 3, &[])
}

/// The words `text` expands to as a command (vanishing ones dropped) with `$0` = `params[0]`
/// and the arguments after it; `X=x`, `E=` (empty).
fn argv(text: &str, params: &[&str]) -> Vec<String> {
    fields(text, params).into_iter().map(|e| e.text).collect()
}

fn fields(text: &str, params: &[&str]) -> Vec<Expanded> {
    let params: Vec<String> = params.iter().map(|p| String::from(*p)).collect();
    let mut look = |n: &str| match n {
        "X" => Some(String::from("x")),
        "E" => Some(String::new()),
        _ => None,
    };
    let mut out = Vec::new();
    for w in &one(text).words {
        w.fields(&mut look, 0, &params, &mut out);
    }
    out.retain(|e| !e.vanishes);
    out
}

fn one(text: &str) -> Command {
    let l = parse(text).unwrap();
    assert_eq!(l.len(), 1, "{text}");
    assert!(l[0].rest.is_empty());
    assert_eq!(l[0].first.commands.len(), 1);
    l[0].first.commands[0].clone()
}

#[test]
fn words_and_quotes() {
    let c = one(r#"echo  a "b c" 'd "e"' f\ g "h\"i" '' x"y"z \$X"#);
    assert_eq!(
        words(&c),
        [
            "echo", "a", "b c", "d \"e\"", "f g", "h\"i", "", "xyz", "$X"
        ]
    );
    assert_eq!(c.words[0].plain(), Some("echo"));
    assert_eq!(c.words[2].plain(), None);
    // A trailing backslash vanishes but makes a word.
    assert_eq!(words(&one("echo a\\")), ["echo", "a"]);
    assert_eq!(words(&one("echo \\")), ["echo", ""]);
}

#[test]
fn variables() {
    let c = one("echo $X ${X}y \"$X $SP\" '$X' $? a$?b $E $UNSET $ x$ $1");
    assert_eq!(
        words(&c),
        [
            "echo", "x", "xy", "x a b", "$X", "3", "a3b", "", "", "$", "x$", ""
        ]
    );
    // Unquoted and empty: the word vanishes; quoted, it stays.
    assert!(exp(&c.words[7]).vanishes);
    assert!(exp(&c.words[8]).vanishes);
    assert!(!exp(&one("echo \"$E\"").words[1]).vanishes);
    assert_eq!(parse("echo ${X"), Err(Error::BadSubstitution));
    assert_eq!(parse("echo ${1X}"), Err(Error::BadSubstitution));
    assert_eq!(parse("echo ${}"), Err(Error::BadSubstitution));
    assert_eq!(parse("echo ${X~y}"), Err(Error::BadSubstitution));
}

#[test]
fn positional_parameters() {
    let p = ["./s.sh", "a", "b c", "*", "", "e", "f", "g", "h", "i", "j"];
    // Next to text; one digit without braces (`$10` is `$1` then `0`), any number with.
    assert_eq!(
        argv("echo $0 $1x ${1}x $10 ${10} ${010} ${99} x$9", &p),
        ["echo", "./s.sh", "ax", "ax", "a0", "j", "j", "xi"]
    );
    assert_eq!(
        argv("echo $# \"$#\" ${1}$#", &p),
        ["echo", "10", "10", "a10"]
    );
    // Single quotes and `\` keep them literal; double quotes expand.
    assert_eq!(
        argv("echo '$1' \\$1 \"$1\" '$@' \"\\$#\"", &p),
        ["echo", "$1", "$1", "a", "$@", "$#"]
    );
    // Like a variable: one word, never split nor a pattern, gone when empty unless quoted.
    assert_eq!(
        argv("echo $2 $3 $4 \"$4\" ${20}", &p),
        ["echo", "b c", "*", ""]
    );
    let f = fields("echo $3 $3* \"$3\"", &p);
    assert_eq!(f[1].pattern, None);
    assert_eq!(f[2].pattern.as_deref(), Some("\\**"));
    assert_eq!(f[3].pattern, None);
    // `$@`: one word per argument, as given (quoted, empty ones too; unquoted, an empty one
    // vanishes like an empty variable).
    let q = ["sh", "a", "b c", "", "*"];
    assert_eq!(argv("x \"$@\" y", &q), ["x", "a", "b c", "", "*", "y"]);
    assert_eq!(argv("x $@ y", &q), ["x", "a", "b c", "*", "y"]);
    // Text around it joins the first and the last word.
    assert_eq!(argv("x \"<$@>\"", &q), ["x", "<a", "b c", "", "*>"]);
    assert_eq!(argv("x pre$@", &["sh", "a"]), ["x", "prea"]);
    // Its values are never patterns, even next to an unquoted `*`.
    let f = fields("x $@*", &q);
    assert_eq!(f[1].pattern, None);
    assert_eq!(f[3].pattern.as_deref(), Some("\\**"));
    // `$*`: joined by spaces, one word.
    assert_eq!(
        argv("x $* \"$*\" [$*]", &q),
        ["x", "a b c  *", "a b c  *", "[a b c  *]"]
    );
    // No arguments: `$@` and `"$@"` make no word, `"$*"` an empty one, `""$@` too.
    let none = ["sh"];
    assert_eq!(argv("x $@ \"$@\" $* $1 $#", &none), ["x", "0"]);
    assert_eq!(
        argv("x \"$*\" \"$1\" ''$@ \"\"\"$@\"", &none),
        ["x", "", "", "", ""]
    );
    assert_eq!(argv("x \"a$@\"", &none), ["x", "a"]);
    assert_eq!(argv("x $@", &[]), ["x"]);
    // Where one word is needed, `$@` is joined like `$*`.
    let c = one("A=$@ cat > \"$@\"");
    let params: Vec<String> = q.iter().map(|p| String::from(*p)).collect();
    let mut look = |_: &str| None;
    assert_eq!(
        c.assigns[0].1.expand(&mut look, 0, &params).text,
        "a b c  *"
    );
    assert_eq!(
        c.redirs[0].target.expand(&mut look, 0, &params).text,
        "a b c  *"
    );
    // `$#` is not a comment; `${#}` and `${@}` are `$#` and `$@`; `${1a}` is not a
    // substitution.
    assert_eq!(argv("echo $# ${#}", &p), ["echo", "10", "10"]);
    assert_eq!(argv("echo \"${@}\"", &p).len(), 11);
    assert_eq!(argv("echo ${@}", &p).len(), 10);
    for bad in ["echo ${1a}", "echo ${-1}"] {
        assert_eq!(parse(bad), Err(Error::BadSubstitution), "{bad}");
    }
    // A huge index is just unset.
    assert_eq!(argv("x ${99999999999999999999999} y", &p), ["x", "y"]);
}

#[test]
fn assignments() {
    let c = one("A=1 B=\"x y\" C= D=$X cmd E=2");
    let a: Vec<(String, String)> = c
        .assigns
        .iter()
        .map(|(n, w)| (n.clone(), exp(w).text))
        .collect();
    assert_eq!(
        a,
        [
            ("A".into(), "1".into()),
            ("B".into(), "x y".into()),
            ("C".into(), "".into()),
            ("D".into(), "x".into())
        ]
    );
    assert_eq!(words(&c), ["cmd", "E=2"]);
    // Not names: plain words.
    assert_eq!(words(&one("1A=2 x")), ["1A=2", "x"]);
    assert_eq!(words(&one("'A'=2")), ["A=2"]);
    assert_eq!(one("=x").words.len(), 1);
    let c = one("X=1");
    assert!(c.words.is_empty());
    assert_eq!(c.assigns.len(), 1);
}

#[test]
fn operators() {
    let l = parse("a | b | c && d || e; f & g\nh").unwrap();
    assert_eq!(l.len(), 4);
    assert_eq!(l[0].first.commands.len(), 3);
    assert_eq!(l[0].rest.len(), 2);
    assert_eq!(l[0].rest[0].0, Connector::And);
    assert_eq!(l[0].rest[1].0, Connector::Or);
    assert!(!l[0].background);
    assert!(l[1].background);
    assert_eq!(words(&l[1].first.commands[0]), ["f"]);
    assert_eq!(words(&l[3].first.commands[0]), ["h"]);
    // Glued operators.
    let l = parse("a|b&&c||d;e&").unwrap();
    assert_eq!(l.len(), 2);
    assert!(l[1].background);
    // Quoted operators are text.
    assert_eq!(
        words(&one("echo '|' \"&&\" \\; \\>")),
        ["echo", "|", "&&", ";", ">"]
    );
    // Newline after && and ||, blank lines, trailing ;.
    assert_eq!(parse("a &&\n\n b\n\n\nc;").unwrap().len(), 2);
    assert_eq!(parse("").unwrap().len(), 0);
    assert_eq!(parse(" \n\t\n").unwrap().len(), 0);
}

#[test]
fn redirections() {
    let c = one("cat <in >out x >>log");
    assert_eq!(words(&c), ["cat", "x"]);
    let r: Vec<(RedirKind, String)> = c
        .redirs
        .iter()
        .map(|r| (r.kind, exp(&r.target).text))
        .collect();
    assert_eq!(
        r,
        [
            (RedirKind::In, "in".into()),
            (RedirKind::Out, "out".into()),
            (RedirKind::Append, "log".into())
        ]
    );
    // Redirection only.
    let c = one("> f");
    assert!(c.words.is_empty());
    assert_eq!(c.redirs.len(), 1);
    assert_eq!(parse("echo >"), Err(Error::NoTarget(">")));
    assert_eq!(parse("echo > | x"), Err(Error::NoTarget(">")));
    assert_eq!(parse("cat <"), Err(Error::NoTarget("<")));
    // The error stream's forms, in order, each with its file name (none for 2>&1, >&2);
    // `0<` and `1>` are `<` and `>`; `1>&1`, `2>&2` do nothing; any other number is
    // refused, not misread.
    use RedirKind as R;
    for (t, kinds, targets) in [
        ("cmd 2>err a", &[R::ErrOut][..], &["err"][..]),
        ("cmd 2> err a", &[R::ErrOut], &["err"]),
        ("cmd 2>>err a", &[R::ErrAppend], &["err"]),
        ("cmd a 2>&1", &[R::ErrToOut], &[""]),
        ("cmd >&2 a", &[R::OutToErr], &[""]),
        ("cmd 1>&2 a", &[R::OutToErr], &[""]),
        ("cmd a >&1 2>&2 1>&1", &[], &[]),
        (
            "cmd 2>/dev/null a 2>&1",
            &[R::ErrOut, R::ErrToOut],
            &["/dev/null", ""],
        ),
        // Order is kept: `>f 2>&1` and `2>&1 >f` differ.
        ("cmd >f 2>&1 a", &[R::Out, R::ErrToOut], &["f", ""]),
        ("cmd 2>&1 >f a", &[R::ErrToOut, R::Out], &["", "f"]),
        ("cmd &>f a", &[R::BothOut], &["f"]),
        ("cmd &>>f a", &[R::BothAppend], &["f"]),
        ("cmd 1>o 0<i a", &[R::Out, R::In], &["o", "i"]),
    ] {
        let c = one(t);
        assert_eq!(words(&c), ["cmd", "a"], "{t}");
        let k: Vec<RedirKind> = c.redirs.iter().map(|r| r.kind).collect();
        assert_eq!(k, kinds, "{t}");
        let w: Vec<String> = c.redirs.iter().map(|r| exp(&r.target).text).collect();
        assert_eq!(w, targets, "{t}");
    }
    // `|&` is `2>&1 |`, after the command's own redirections.
    let l = parse("a 2>e |& b").unwrap();
    let p = &l[0].first.commands;
    assert_eq!(p.len(), 2);
    let k: Vec<RedirKind> = p[0].redirs.iter().map(|r| r.kind).collect();
    assert_eq!(k, [R::ErrOut, R::ErrToOut]);
    assert!(p[1].redirs.is_empty());
    let l = parse("a 2>&1 | b").unwrap();
    assert_eq!(words(&l[0].first.commands[0]), ["a"]);
    assert_eq!(l[0].first.commands.len(), 2);
    // On compound commands and functions too.
    let c = one("{ a; b; } 2>f");
    assert_eq!(c.redirs[0].kind, R::ErrOut);
    let c = one("if a; then b; fi 2>&1 >o");
    let k: Vec<RedirKind> = c.redirs.iter().map(|r| r.kind).collect();
    assert_eq!(k, [R::ErrToOut, R::Out]);
    assert_eq!(parse("cmd 3>err"), Err(Error::NumberedRedirection(3, '>')));
    assert_eq!(parse("cmd 2<in"), Err(Error::NumberedRedirection(2, '<')));
    assert_eq!(parse("cmd 1<in"), Err(Error::NumberedRedirection(1, '<')));
    assert_eq!(parse("cmd 0>o"), Err(Error::NumberedRedirection(0, '>')));
    assert_eq!(parse("cmd >&3"), Err(Error::Duplication));
    assert_eq!(parse("cmd 2>&-"), Err(Error::Duplication));
    assert_eq!(parse("cmd 2>&3"), Err(Error::Duplication));
    assert_eq!(parse("cmd 3>&1"), Err(Error::NumberedRedirection(3, '>')));
    assert_eq!(parse("cmd <&0"), Err(Error::Duplication));
    assert_eq!(parse("cmd >&2x"), Err(Error::Duplication));
    assert_eq!(parse("cmd >&f"), Err(Error::Duplication));
    assert_eq!(parse("cmd 2>"), Err(Error::NoTarget("2>")));
    assert_eq!(parse("cmd 2>>"), Err(Error::NoTarget("2>>")));
    assert_eq!(parse("cmd &>"), Err(Error::NoTarget("&>")));
    assert_eq!(parse("cmd 2> | x"), Err(Error::NoTarget("2>")));
    assert_eq!(parse("a |&"), Err(Error::Missing("|")));
    assert!(
        format!("{}", Error::NumberedRedirection(3, '>'))
            .starts_with("syntax error: 3> is not supported: the streams are 0 (input)")
    );
    // ... but a quoted or spaced 2 is an argument.
    assert_eq!(words(&one("echo 2 >f")), ["echo", "2"]);
    assert_eq!(words(&one("echo '2'>f")), ["echo", "2"]);
}

#[test]
fn comments() {
    assert_eq!(words(&one("echo a # b c")), ["echo", "a"]);
    assert_eq!(
        words(&one("echo a#b '#c' \\#d")),
        ["echo", "a#b", "#c", "#d"]
    );
    let l = parse("# only a comment\necho x # more\n#").unwrap();
    assert_eq!(l.len(), 1);
}

#[test]
fn syntax_errors() {
    for (t, e) in [
        ("| a", Error::Missing("|")),
        ("a |", Error::Missing("|")),
        ("a | | b", Error::Missing("|")),
        ("a &&", Error::Missing("&&")),
        ("a || ;", Error::Missing("||")),
        ("&& a", Error::Missing("&&")),
        (";", Error::Missing(";")),
        ("a ;; b", Error::Missing(";")),
        ("&", Error::Missing("&")),
        ("a & & b", Error::Missing("&")),
        ("echo 'x", Error::UnterminatedQuote),
        ("echo \"x", Error::UnterminatedQuote),
        ("echo \"x\\", Error::UnterminatedQuote),
    ] {
        assert_eq!(parse(t), Err(e), "{t:?}");
        // Every error has a message.
        assert!(!format!("{e}").is_empty());
    }
}

#[test]
fn hostile_input_never_panics() {
    // Huge lines.
    let big = "x".repeat(TEXT_MAX);
    assert_eq!(words(&one(&big))[0].len(), TEXT_MAX);
    assert_eq!(parse(&format!("{big}y")), Err(Error::TooLong));
    let many = "a ".repeat(100_000);
    assert_eq!(one(&many).words.len(), 100_000);
    // Deep pipelines: refused past the limit, fine up to it.
    let deep = |n: usize| {
        let mut s = String::from("a");
        for _ in 1..n {
            s.push_str(" | a");
        }
        s
    };
    assert_eq!(
        parse(&deep(PIPELINE_MAX)).unwrap()[0].first.commands.len(),
        PIPELINE_MAX
    );
    assert_eq!(parse(&deep(PIPELINE_MAX + 1)), Err(Error::PipelineTooLong));
    assert!(parse(&"|".repeat(100_000)).is_err());
    assert!(parse(&"a && ".repeat(50_000)).is_err());
    assert_eq!(parse(&"a;".repeat(50_000)).unwrap().len(), 50_000);
    assert!(parse(&"${".repeat(10_000)).is_err());
    assert!(parse(&"\"".repeat(10_001)).is_err());
    assert!(parse(&"'".repeat(10_000)).is_ok());
    // Every byte pattern: pseudo-random soup of shell metacharacters.
    let alphabet: Vec<char> = "ab $?{}|&;<>'\"\\#\n\t*=21@é".chars().collect();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..20_000 {
        let mut s = String::new();
        for _ in 0..(x % 40) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push(alphabet[(x % alphabet.len() as u64) as usize]);
        }
        if let Ok(l) = parse(&s) {
            for a in &l {
                for p in core::iter::once(&a.first).chain(a.rest.iter().map(|r| &r.1)) {
                    assert!(!p.commands.is_empty() && p.commands.len() <= PIPELINE_MAX);
                    for c in &p.commands {
                        assert!(
                            !c.words.is_empty() || !c.assigns.is_empty() || !c.redirs.is_empty()
                        );
                        for w in &c.words {
                            let _ = exp(w);
                            let mut out = Vec::new();
                            w.fields(
                                &mut |_| None,
                                0,
                                &[String::from("a"), String::new()],
                                &mut out,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn glob_patterns_in_words() {
    let c = one("ls *.rs 'a*' \"?\" \\* $STAR x?y");
    let p: Vec<Option<String>> = c.words.iter().map(|w| exp(w).pattern).collect();
    assert_eq!(
        p,
        [
            None,
            Some("*.rs".into()),
            None,
            None,
            None,
            None,
            Some("x?y".into())
        ]
    );
    // Quoted metacharacters in a pattern are escaped.
    assert_eq!(exp(&one("a'*'*").words[0]).pattern, Some("a\\**".into()));
    assert_eq!(
        exp(&one("\"$STAR\"?").words[0]).pattern,
        Some("\\*?".into())
    );
}

#[test]
fn glob_matching() {
    let m = glob::matches;
    assert!(m("*", "abc"));
    assert!(m("*.rs", "main.rs"));
    assert!(!m("*.rs", "main.rsx"));
    assert!(m("a?c", "abc"));
    assert!(!m("a?c", "ac"));
    assert!(m("*a*b*c*", "xxaxxbxxcxx"));
    assert!(!m("*a*b*c*", "xxaxxcxxbxx"));
    assert!(m("a\\*", "a*"));
    assert!(!m("a\\*", "ab"));
    assert!(m("**", ""));
    assert!(m("", ""));
    assert!(!m("", "a"));
    assert!(m("é?", "éé"));
    // Hidden files need an explicit dot.
    assert!(!m("*", ".hidden"));
    assert!(!m("?hidden", ".hidden"));
    assert!(m(".*", ".hidden"));
    assert!(m("\\.h*", ".hidden"));
    assert!(glob::matches_name("*", ".hidden"));
    assert!(glob::matches_name("*.rs", ".h.rs"));
    // A dangling escape matches nothing, never panics.
    assert!(!m("a\\", "a"));
    // Pathological patterns stay fast.
    let long = "a".repeat(5000);
    assert!(!m(&"*a".repeat(50).replace("a", "b"), &long));
    assert!(glob::has_wildcards("a*"));
    assert!(!glob::has_wildcards("a\\*"));
    assert_eq!(glob::unescape("a\\*\\\\b"), "a*\\b");
}

/// A fake tree: /data/{a.rs, b.rs, .h.rs, sub/{c.rs, d.txt}, src/{e.rs}}.
fn fake(dir: &str) -> Option<Vec<(String, bool)>> {
    let e = |n: &str, d: bool| (String::from(n), d);
    Some(match dir {
        "/data" => alloc::vec![
            e("b.rs", false),
            e("a.rs", false),
            e(".h.rs", false),
            e("sub", true),
            e("src", true)
        ],
        "/data/sub" => alloc::vec![e("d.txt", false), e("c.rs", false)],
        "/data/src" => alloc::vec![e("e.rs", false)],
        _ => return None,
    })
}

#[test]
fn glob_expansion() {
    let x = |p: &str| glob::expand(p, "/data", &mut fake);
    assert_eq!(x("*.rs"), ["a.rs", "b.rs"]);
    assert_eq!(x("/data/*.rs"), ["/data/a.rs", "/data/b.rs"]);
    assert_eq!(x("*/*.rs"), ["src/e.rs", "sub/c.rs"]);
    assert_eq!(x("s*/"), ["src/", "sub/"]);
    assert_eq!(x("*/d.txt"), ["sub/d.txt"]);
    assert_eq!(x("*/missing"), Vec::<String>::new());
    assert_eq!(x("sub/*"), ["sub/c.rs", "sub/d.txt"]);
    assert_eq!(x("./s?b/../*.rs"), ["./sub/../a.rs", "./sub/../b.rs"]);
    assert_eq!(x(".*"), [".h.rs"]);
    assert_eq!(x("nope/*"), Vec::<String>::new());
    assert_eq!(x("*.none"), Vec::<String>::new());
}

#[test]
fn script_interpreter_line() {
    use crate::script::{LINE_MAX, PROBE, Script, classify};
    assert_eq!(
        classify(b"#!/bin/sh\necho hi\n"),
        Script::Interpreter("/bin/sh", None)
    );
    // Spaces, a CR, one argument (the rest of the line, as on Unix).
    assert_eq!(
        classify(b"#! /bin/sh \r\n"),
        Script::Interpreter("/bin/sh", None)
    );
    assert_eq!(
        classify(b"#!/bin/tool  -x  y z\t\nbody"),
        Script::Interpreter("/bin/tool", Some("-x  y z"))
    );
    // The whole file is the line.
    assert_eq!(classify(b"#!/bin/sh"), Script::Interpreter("/bin/sh", None));
    // Not absolute, empty, not UTF-8, too long.
    assert_eq!(classify(b"#!sh\n"), Script::BadLine);
    assert_eq!(classify(b"#!\n"), Script::BadLine);
    assert_eq!(classify(b"#!  \n"), Script::BadLine);
    assert_eq!(classify(b"#!/bin/\xff\n"), Script::BadLine);
    let mut long = format!("#!/{}", "a".repeat(LINE_MAX - 1)).into_bytes();
    assert_eq!(long.len() - 2, LINE_MAX);
    long.push(b'\n');
    assert!(matches!(classify(&long), Script::Interpreter(..)));
    long.insert(3, b'a');
    assert_eq!(classify(&long), Script::BadLine);
    let mut probe = b"#!/".to_vec();
    probe.resize(PROBE, b'a');
    assert_eq!(classify(&probe), Script::BadLine);
}

#[test]
fn script_text_or_binary() {
    use crate::script::{PROBE, Script, classify};
    assert_eq!(classify(b"echo hello\nexit 3\n"), Script::Shell);
    assert_eq!(classify(b""), Script::Shell);
    assert_eq!(classify("echo h\u{e9}\n".as_bytes()), Script::Shell);
    assert_eq!(classify(b"\x7fELF\x02\x01\x01\0\0"), Script::Binary);
    assert_eq!(classify(b"text then \0 nul"), Script::Binary);
    assert_eq!(classify(b"\xff\xfe junk"), Script::Binary);
    // A character cut by the end of the probe is text; at the end of a short file it is not.
    let mut cut = b"echo ".to_vec();
    cut.resize(PROBE - 1, b'a');
    cut.push(0xc3);
    assert_eq!(classify(&cut), Script::Shell);
    assert_eq!(classify(b"echo \xc3"), Script::Binary);
    // `#` alone, or `# !`, is a comment: a shell script.
    assert_eq!(classify(b"# comment\necho\n"), Script::Shell);
}
