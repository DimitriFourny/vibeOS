//! Host tests of the scripting language: `cargo test -p sh`. One table per feature.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::format;

use crate::expand::{Env, ExpError, Expanded, expand_fields, expand_pattern, expand_word};
use crate::syntax::*;
use crate::{arith, cond, glob, printf, read};

/// Variables, parameters, and substitutions that run `echo` and `printf` (nested ones
/// too): enough to see expansion and splitting.
struct Fake {
    vars: Vec<(String, String)>,
    params: Vec<String>,
    ran: usize,
    strict: bool,
}

impl Fake {
    fn new() -> Fake {
        let v = |k: &str, x: &str| (String::from(k), String::from(x));
        Fake {
            vars: alloc::vec![
                v("X", "x"),
                v("E", ""),
                v("SP", "a b"),
                v("STAR", "*"),
                v("PATH_", "/usr/local/lib/file.tar.gz"),
                v("N", "41"),
                v("BAD", "4x"),
            ],
            params: ["sh", "one", "two words", ""]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
            ran: 0,
            strict: false,
        }
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
}

impl Env for Fake {
    fn var(&mut self, name: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
    fn set_var(&mut self, name: &str, value: &str) -> Result<(), ExpError> {
        match self.vars.iter_mut().find(|(n, _)| n == name) {
            Some(e) => e.1 = String::from(value),
            None => self.vars.push((String::from(name), String::from(value))),
        }
        Ok(())
    }
    fn status(&self) -> i32 {
        7
    }
    fn nounset(&self) -> bool {
        self.strict
    }
    fn params(&self) -> &[String] {
        &self.params
    }
    fn subst(&mut self, body: &List) -> Result<String, ExpError> {
        self.ran += 1;
        let mut out = String::new();
        for a in body {
            let c = &a.first.commands[0];
            let mut f = Vec::new();
            for w in &c.words {
                expand_fields(w, self, &mut f)?;
            }
            let argv: Vec<String> = f
                .into_iter()
                .filter(|e| !e.vanishes)
                .map(|e| e.text)
                .collect();
            match argv.first().map(String::as_str) {
                Some("echo") => {
                    out.push_str(&argv[1..].join(" "));
                    out.push('\n');
                }
                Some("printf") => {
                    let a: Vec<&str> = argv[2..].iter().map(String::as_str).collect();
                    let mut o = Vec::new();
                    printf::printf(&argv[1], &a, &mut o);
                    out.push_str(&String::from_utf8_lossy(&o));
                }
                Some("fail") => return Err(ExpError::msg("failed")),
                _ => {}
            }
        }
        Ok(out)
    }
}

fn one_cmd(text: &str) -> Command {
    let l = parse(text).unwrap_or_else(|e| panic!("{text:?}: {e}"));
    l[0].first.commands[0].clone()
}

/// The words of `text` (a simple command) as arguments.
fn args(text: &str) -> Vec<String> {
    let mut env = Fake::new();
    args_in(text, &mut env)
}

fn args_in(text: &str, env: &mut Fake) -> Vec<String> {
    let c = one_cmd(text);
    let mut out = Vec::new();
    for w in &c.words {
        expand_fields(w, env, &mut out).unwrap();
    }
    out.into_iter()
        .filter(|e| !e.vanishes)
        .map(|e| e.text)
        .collect()
}

/// `text` is `echo WORD`: the word expanded as one word.
fn word1(text: &str) -> Result<Expanded, ExpError> {
    let c = one_cmd(text);
    expand_word(&c.words[1], &mut Fake::new())
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| String::from(*x)).collect()
}

// ---- parsing ---------------------------------------------------------------------------

#[test]
fn compound_commands_parse() {
    let kind = |t: &str| -> Kind {
        let c = one_cmd(t);
        c.compound.expect("compound").kind
    };
    match kind("if a; then b; elif c; then d; else e; fi") {
        Kind::If { arms, otherwise } => {
            assert_eq!(arms.len(), 2);
            assert!(otherwise.is_some());
        }
        k => panic!("{k:?}"),
    }
    match kind("if a\nthen\n  b\nfi") {
        Kind::If { arms, otherwise } => {
            assert_eq!(arms.len(), 1);
            assert!(otherwise.is_none());
        }
        k => panic!("{k:?}"),
    }
    assert!(matches!(
        kind("while a; do b; done"),
        Kind::Loop { until: false, .. }
    ));
    assert!(matches!(
        kind("until a\ndo b\ndone"),
        Kind::Loop { until: true, .. }
    ));
    match kind("for f in a 'b c' $X; do echo $f; done") {
        Kind::For { name, words, body } => {
            assert_eq!(name, "f");
            assert_eq!(words.unwrap().len(), 3);
            assert_eq!(body.len(), 1);
        }
        k => panic!("{k:?}"),
    }
    for t in ["for f; do :; done", "for f do :; done", "for f\ndo :; done"] {
        assert!(matches!(kind(t), Kind::For { words: None, .. }), "{t}");
    }
    assert!(matches!(
        kind("for f\nin a b\ndo :; done"),
        Kind::For { words: Some(_), .. }
    ));
    match kind("case $x in a|b) echo ab;; (c) ;; *) echo other\nesac") {
        Kind::Case { arms, .. } => {
            assert_eq!(arms.len(), 3);
            assert_eq!(arms[0].patterns.len(), 2);
            assert!(arms[1].body.is_empty());
        }
        k => panic!("{k:?}"),
    }
    assert!(matches!(kind("case x in\nesac"), Kind::Case { .. }));
    assert!(matches!(kind("{ a; b; }"), Kind::Group(l) if l.len() == 2));
    match kind("f() { echo hi; }") {
        Kind::Function(f) => {
            assert_eq!(f.name, "f");
            assert!(f.body.compound.is_some());
        }
        k => panic!("{k:?}"),
    }
    match kind("my-func ()\n{\n echo\n} > out") {
        Kind::Function(f) => {
            assert_eq!(f.name, "my-func");
            assert_eq!(f.body.redirs.len(), 1);
        }
        k => panic!("{k:?}"),
    }
    // Redirections and pipes apply to the whole compound command.
    let l = parse("while read l; do echo $l; done < in | sort").unwrap();
    assert_eq!(l[0].first.commands.len(), 2);
    assert_eq!(l[0].first.commands[0].redirs.len(), 1);
    // `!`, nesting.
    let l = parse("! a | b && ! { c; }").unwrap();
    assert!(l[0].first.bang && l[0].rest[0].1.bang);
    let l = parse("for a in 1; do for b in 2; do if x; then y; fi; done; done").unwrap();
    assert_eq!(l.len(), 1);
    // A compound command's source text.
    let c = one_cmd("  while a; do b; done >f");
    assert_eq!(c.compound.unwrap().src.as_str(), "while a; do b; done >f");
    // Lines.
    let l = parse("a\n\nif x\nthen y\nfi\n  z").unwrap();
    let lines: Vec<u32> = l.iter().map(|a| a.first.commands[0].line).collect();
    assert_eq!(lines, [1, 3, 6]);
}

#[test]
fn keywords_are_words_elsewhere() {
    assert_eq!(
        args("echo if then else fi do done case esac in { } ! for while"),
        s(&[
            "echo", "if", "then", "else", "fi", "do", "done", "case", "esac", "in", "{", "}", "!",
            "for", "while"
        ])
    );
    // Quoted keywords are words even where a command starts.
    assert_eq!(args("'if' x"), s(&["if", "x"]));
    // `}` ends a group only where a command could start.
    assert_eq!(parse("{ echo } ; }").unwrap().len(), 1);
    // A command named like a keyword in a pipeline position is a word.
    assert!(parse("echo a | in").is_ok());
    assert_eq!(args("[ a = b ]"), s(&["[", "a", "=", "b", "]"]));
}

#[test]
fn syntax_errors_name_what_was_expected() {
    for (t, e, incomplete) in [
        (
            "if a; then b",
            Error::Expected("'fi'", "end of input"),
            true,
        ),
        ("if a; b; fi", Error::Expected("'then'", "'fi'"), false),
        ("if a; then fi", Error::Expected("a command", "'fi'"), false),
        (
            "while a; do b",
            Error::Expected("'done'", "end of input"),
            true,
        ),
        ("while a; b; done", Error::Expected("'do'", "'done'"), false),
        (
            "for 1 in a; do b; done",
            Error::Expected("a variable name after 'for'", "a word"),
            false,
        ),
        (
            "for x in a b",
            Error::Expected("';' or newline", "end of input"),
            true,
        ),
        (
            "case x in a) b;; c",
            Error::Expected("')'", "end of input"),
            true,
        ),
        (
            "case x a) b;; esac",
            Error::Expected("'in'", "a word"),
            false,
        ),
        ("{ a; ", Error::Expected("'}'", "end of input"), true),
        ("{ a }", Error::Expected("'}'", "end of input"), true),
        ("fi", Error::Unexpected("'fi'"), false),
        ("a; done", Error::Unexpected("'done'"), false),
        ("echo )", Error::Unexpected("')'"), false),
        ("(a)", Error::Subshell, false),
        ("a && (b)", Error::Subshell, false),
        (
            "f() echo",
            Error::Expected("'{' (a function body)", "a word"),
            false,
        ),
        ("echo $(a", Error::Expected("')'", "end of input"), true),
        ("echo $((1 +", Error::Arith("missing '))'"), true),
        (
            "echo $((1 + ))",
            Error::Arith("expected a number, a name or '('"),
            false,
        ),
        ("echo $((09))", Error::Arith("invalid number"), false),
        ("echo $(( (1 ))", Error::Arith("missing '))'"), true),
        ("echo ${x:-a", Error::BadSubstitution, true),
        ("echo `a", Error::UnterminatedQuote, true),
        ("cat <<EOF\nabc", Error::HereDoc, true),
        ("a |", Error::Missing("|"), true),
        ("a &&", Error::Missing("&&"), true),
        ("a | | b", Error::Missing("|"), false),
        ("! ;", Error::Expected("a command after '!'", "';'"), false),
        ("echo 'x", Error::UnterminatedQuote, true),
        ("x=(1 2)", Error::Unsupported(NO_ARRAYS), false),
        ("echo x=(1 2)", Error::Unexpected("'('"), false),
    ] {
        let r = parse_script(t);
        let err = r.as_ref().err().copied();
        assert_eq!(err.map(|e| e.error), Some(e), "{t:?}");
        assert_eq!(err.map(|e| e.incomplete), Some(incomplete), "{t:?}");
        assert!(!format!("{e}").is_empty());
    }
    // The line of the error.
    assert_eq!(parse_script("a\nb\nif x; then\n").unwrap_err().line, 4);
    assert_eq!(parse_script("a\n  fi\nb").unwrap_err().line, 2);
}

#[test]
fn nesting_is_bounded() {
    let deep = |n: usize| "{ ".repeat(n) + "a" + &"; }".repeat(n);
    assert!(parse(&deep(DEPTH_MAX - 1)).is_ok());
    assert_eq!(parse(&deep(DEPTH_MAX + 1)), Err(Error::TooDeep));
    let subst = |n: usize| "echo ".to_string() + &"$(".repeat(n) + &")".repeat(n);
    assert!(parse(&subst(DEPTH_MAX - 1)).is_ok());
    assert_eq!(parse(&subst(DEPTH_MAX + 1)), Err(Error::TooDeep));
    let par = |n: usize| "echo $((".to_string() + &"(".repeat(n) + "1" + &")".repeat(n) + "))";
    assert!(parse(&par(DEPTH_MAX - 2)).is_ok());
    assert_eq!(parse(&par(DEPTH_MAX + 1)), Err(Error::TooDeep));
    assert_eq!(
        parse(&("echo $((".to_string() + &"- ".repeat(100_000) + "1))")),
        Err(Error::TooDeep)
    );
    assert_eq!(
        parse(&("echo ${x:-".to_string() + &"${x:-".repeat(1000) + &"}".repeat(1001))),
        Err(Error::TooDeep)
    );
    // Hostile soup with the new syntax: errors, never panics.
    let alphabet: Vec<char> = "ab $(){}|&;<>'\"\\#\n*=1`!?:-+%[]ifdoneca"
        .chars()
        .collect();
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    for _ in 0..30_000 {
        let mut t = String::new();
        for _ in 0..(x % 48) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            t.push(alphabet[(x % alphabet.len() as u64) as usize]);
        }
        let _ = parse_script(&t);
        let _ = history_line(&t);
    }
}

#[test]
fn here_documents() {
    let l = parse("cat <<EOF\nhello $X\n  `echo hi` \\$X\nEOF\necho after").unwrap();
    assert_eq!(l.len(), 2);
    let r = &l[0].first.commands[0].redirs[0];
    assert_eq!(r.kind, RedirKind::Here);
    let body = r.here.as_ref().unwrap().get().unwrap();
    let mut env = Fake::new();
    assert_eq!(
        expand_word(body, &mut env).unwrap().text,
        "hello x\n  hi $X\n"
    );
    // Quoted end word: literal; `<<-` strips leading tabs; two on one line.
    let l = parse("a <<'E' ; b <<-\"F\"\n$X `x`\nE\n\t\tline\n\tF\n").unwrap();
    let body = |i: usize| {
        let r = &l[i].first.commands[0].redirs[0];
        expand_word(r.here.as_ref().unwrap().get().unwrap(), &mut Fake::new())
            .unwrap()
            .text
    };
    assert_eq!(body(0), "$X `x`\n");
    assert_eq!(body(1), "line\n");
    // In a loop, at the end of the text without a newline, empty.
    assert!(parse("while read l; do echo $l; done <<E\na\nb\nE").is_ok());
    let l = parse("cat <<E\nE").unwrap();
    let r = &l[0].first.commands[0].redirs[0];
    assert_eq!(
        expand_word(r.here.as_ref().unwrap().get().unwrap(), &mut Fake::new()).unwrap(),
        Expanded {
            text: String::new(),
            pattern: None,
            vanishes: false
        }
    );
}

#[test]
fn history_lines() {
    for (t, want) in [
        ("echo a", "echo a"),
        (
            "for x in a b\ndo\n  echo $x\ndone",
            "for x in a b; do echo $x; done",
        ),
        ("if a\nthen b\nelse c\nfi", "if a; then b; else c; fi"),
        (
            "while read l # comment\ndo echo \"$l\"\ndone",
            "while read l; do echo \"$l\"; done",
        ),
        ("a &&\nb |\nc", "a && b | c"),
        ("f() {\n echo\n}", "f() { echo; }"),
        ("case $x in\na) b;;\nesac", "case $x in a) b;; esac"),
        ("echo 'multi\nline'", "echo 'multi\nline'"),
        ("cat <<E\nx\nE", "cat <<E\nx\nE"),
    ] {
        assert_eq!(history_line(t), want, "{t:?}");
    }
}

// ---- expansion -------------------------------------------------------------------------

#[test]
fn parameter_forms() {
    for (t, want) in [
        (
            "echo ${X:-d} ${E:-d} ${U:-d} ${U:-} ",
            &["echo", "x", "d", "d"][..],
        ),
        (
            "echo ${X:+alt} [${E:+alt}] [${U:+alt}]",
            &["echo", "alt", "[]", "[]"],
        ),
        (
            "echo ${#X} ${#SP} ${#U} ${#1} ${#2}",
            &["echo", "1", "3", "0", "3", "9"],
        ),
        (
            "echo ${PATH_#*/} ${PATH_##*/}",
            &["echo", "usr/local/lib/file.tar.gz", "file.tar.gz"],
        ),
        (
            "echo ${PATH_%.*} ${PATH_%%.*}",
            &["echo", "/usr/local/lib/file.tar", "/usr/local/lib/file"],
        ),
        (
            "echo ${PATH_#/usr} ${PATH_%gz} ${PATH_#nope}",
            &[
                "echo",
                "/local/lib/file.tar.gz",
                "/usr/local/lib/file.tar.",
                "/usr/local/lib/file.tar.gz",
            ],
        ),
        (
            "echo ${PATH_#'/usr'*} ${PATH_##*[/.]}",
            &["echo", "/local/lib/file.tar.gz", "gz"],
        ),
        // A quoted `*` in the pattern is literal; a value is never a pattern.
        (
            "echo ${STAR#'*'}x ${PATH_#$STAR}",
            &["echo", "x", "/usr/local/lib/file.tar.gz"],
        ),
        ("echo ${1:-d} ${3:-d} ${9:-d}", &["echo", "one", "d", "d"]),
        // The default word: quoting, expansions, not split, may hold blanks.
        (
            "echo ${U:-a b} \"${U:-$SP c}\" ${U:-'q d'}",
            &["echo", "a b", "a b c", "q d"],
        ),
        ("echo ${U:-$(echo s1 s2)}", &["echo", "s1", "s2"]),
        ("echo \"${U:-$(echo s1 s2)}\"", &["echo", "s1 s2"]),
    ] {
        assert_eq!(args(t), s(want), "{t:?}");
    }
    // `${NAME:=word}` assigns.
    let mut env = Fake::new();
    assert_eq!(
        args_in("echo ${NEW:=v} ${X:=w}", &mut env),
        s(&["echo", "v", "x"])
    );
    assert_eq!(env.get("NEW"), Some("v"));
    assert_eq!(env.get("X"), Some("x"));
    // `${NAME:?message}`: an error when unset or empty.
    assert_eq!(
        word1("echo ${U:?is required}"),
        Err(ExpError::msg("U: is required"))
    );
    assert_eq!(
        word1("echo ${E:?}"),
        Err(ExpError::msg("E: parameter is empty or not set"))
    );
    assert_eq!(word1("echo ${X:?no}").unwrap().text, "x");
    assert!(word1("echo ${3:=x}").is_err());
    // Long values: linear-time matching (a quadratic one would take minutes here).
    let mut env = Fake::new();
    env.vars.push((String::from("L"), "ab".repeat(200_000)));
    assert_eq!(args_in("echo ${L%%b*}", &mut env), s(&["echo", "a"]));
    assert_eq!(args_in("echo ${#L}", &mut env), s(&["echo", "400000"]));
}

#[test]
fn splitting_rule() {
    for (t, want) in [
        // Variables are never split, unquoted or not.
        ("echo $SP \"$SP\"", &["echo", "a b", "a b"][..]),
        // An unquoted substitution is split at blanks (runs, ends trimmed); quoted it is one.
        ("echo $(echo a  b)", &["echo", "a", "b"]),
        ("echo $(printf ' a\\tb\\n\\nc ')", &["echo", "a", "b", "c"]),
        ("echo \"$(printf ' a\\tb\\n')\"", &["echo", " a\tb"]),
        // Trailing newlines go, quoted or not; inner ones stay when quoted.
        (
            "echo \"$(printf 'a\\n\\nb\\n\\n\\n')\"",
            &["echo", "a\n\nb"],
        ),
        // Empty output, or only blanks: no word unquoted, an empty one quoted.
        ("echo $(printf '') x", &["echo", "x"]),
        ("echo $(printf ' \\n\\t ') x", &["echo", "x"]),
        ("echo \"$(printf '')\" x", &["echo", "", "x"]),
        ("echo \"$(printf '\\n\\n')\" x", &["echo", "", "x"]),
        // Text around joins the first and last words.
        ("echo a$(echo 'b c')d", &["echo", "ab", "cd"]),
        ("echo a$(printf ' b ')d", &["echo", "a", "b", "d"]),
        ("echo a$(printf '')d", &["echo", "ad"]),
        // Never a pattern, even with `*` in it or next to it.
        ("echo $(echo '*') $(echo a)*", &["echo", "*", "a*"]),
        // Nested.
        ("echo $(echo $(echo 'x  y') z)", &["echo", "x", "y", "z"]),
        ("echo \"$(echo \"$(echo 'x  y')\")\"", &["echo", "x  y"]),
        ("echo `echo b1 b2`", &["echo", "b1", "b2"]),
        ("echo \"`echo 'b1  b2'`\"", &["echo", "b1  b2"]),
        // A variable holding blanks, substituted: split (it is the substitution's output).
        ("echo $(echo $SP)", &["echo", "a", "b"]),
        // Arithmetic is one word.
        ("echo $((1+2))x", &["echo", "3x"]),
    ] {
        assert_eq!(args(t), s(want), "{t:?}");
    }
    // Where one word is needed (assignments, redirections), nothing is split.
    let c = one_cmd("A=$(echo a  b) cmd > $(echo f g)");
    let mut env = Fake::new();
    assert_eq!(expand_word(&c.assigns[0].1, &mut env).unwrap().text, "a b");
    assert_eq!(
        expand_word(&c.redirs[0].target, &mut env).unwrap().text,
        "f g"
    );
    // Patterns come only from what was typed unquoted.
    let c = one_cmd("echo *.rs $(echo x)*.rs \"$(echo '*')\" $STAR [ab]x [ a[");
    let mut out = Vec::new();
    for w in &c.words {
        expand_fields(w, &mut Fake::new(), &mut out).unwrap();
    }
    let p: Vec<Option<&str>> = out.iter().map(|e| e.pattern.as_deref()).collect();
    assert_eq!(
        p,
        [
            None,
            Some("*.rs"),
            Some("x*.rs"),
            None,
            None,
            Some("[ab]x"),
            None,
            None
        ]
    );
    // A failing substitution is an error of the word.
    assert_eq!(word1("echo $(fail)"), Err(ExpError::msg("failed")));
}

#[test]
fn arithmetic() {
    for (t, want) in [
        ("1 + 2 * 3", 7),
        ("(1 + 2) * 3", 9),
        ("7 / 2", 3),
        ("-7 / 2", -3),
        ("-7 % 3", -1),
        ("2 ** 10", 1024),
        ("2 ** 3 ** 2", 512),
        ("-2 ** 2", 4),
        ("1 << 4 | 1", 17),
        ("0xff & ~0xf", 0xf0),
        ("6 ^ 3", 5),
        ("010 + 0x10", 24),
        ("!0 + !5", 1),
        ("3 > 2 && 2 >= 2 && 1 < 2 && 1 <= 1 && 1 == 1 && 1 != 2", 1),
        ("0 || 0", 0),
        ("5 ? 10 : 20", 10),
        ("0 ? 10 : 1 ? 20 : 30", 20),
        ("N + 1", 42),
        ("$N * 2", 82),
        ("${N} - ${#X}", 40),
        ("$(echo 5) + 1", 6),
        ("U + 1", 1),
        ("E + 1", 1),
        ("9223372036854775807 + 1", i64::MIN),
        ("-9223372036854775807 - 2", i64::MAX),
        ("0x8000000000000000", i64::MIN),
        ("1 << 64", 1),
        ("1, 2, 3", 3),
        ("", 0),
        ("  \n 4 \n ", 4),
    ] {
        let text = format!("echo $(({t}))");
        let got = word1(&text).map(|e| e.text);
        assert_eq!(got, Ok(want.to_string()), "{t:?}");
    }
    // Assignments, increments, short-circuits.
    let mut env = Fake::new();
    let run = |t: &str, env: &mut Fake| args_in(&format!("echo $(({t}))"), env)[1].clone();
    assert_eq!(run("i = 5", &mut env), "5");
    assert_eq!(run("i += 2", &mut env), "7");
    assert_eq!(run("i++", &mut env), "7");
    assert_eq!(run("i", &mut env), "8");
    assert_eq!(run("--i", &mut env), "7");
    assert_eq!(run("i *= 3, i <<= 1", &mut env), "42");
    assert_eq!(run("j = k = 3", &mut env), "3");
    assert_eq!(env.get("k"), Some("3"));
    assert_eq!(run("0 && (z = 1)", &mut env), "0");
    assert_eq!(run("1 || (z = 1)", &mut env), "1");
    assert_eq!(run("1 ? 2 : (z = 1)", &mut env), "2");
    assert_eq!(env.get("z"), None);
    assert_eq!(run("z = 3, z %= 2", &mut env), "1");
    // Errors.
    for (t, e) in [
        ("1 / 0", "arithmetic: division by zero"),
        ("1 % 0", "arithmetic: division by zero"),
        ("2 ** -1", "arithmetic: negative exponent"),
        ("BAD + 1", "BAD: not a number: '4x'"),
        ("SP", "SP: not a number: 'a b'"),
        ("$SP", "arithmetic: not a number: 'a b'"),
    ] {
        assert_eq!(
            word1(&format!("echo $(({t}))")),
            Err(ExpError::Arith(String::from(e))),
            "{t:?}"
        );
    }
    assert_eq!(
        arith::eval_text(&mut Fake::new(), "12a", "[["),
        Err(ExpError::Arith(String::from("[[: not a number: '12a'")))
    );
    // A bare `0x` is 0; an unbound variable under `set -u` is not an arithmetic error.
    assert_eq!(word1("echo $((0x))").unwrap().text, "0");
    assert_eq!(word1("echo $((0x + 2))").unwrap().text, "2");
    let mut strict = Fake::new();
    strict.strict = true;
    let c = one_cmd("echo $((nope + 1))");
    assert_eq!(
        expand_word(&c.words[1], &mut strict),
        Err(ExpError::msg("nope: unbound variable"))
    );
    assert_eq!(arith::value_number(" -12 "), Some(-12));
    assert_eq!(arith::value_number("1 2"), None);
    assert_eq!(arith::parse_number("99999999999999999999"), None);
}

#[test]
fn test_expressions() {
    let mut stat = |p: &str| match p {
        "/d" => Some((true, 3)),
        "/f" => Some((false, 10)),
        "/empty" => Some((false, 0)),
        _ => None,
    };
    for (a, want) in [
        (&[][..], Ok(false)),
        (&["x"], Ok(true)),
        (&[""], Ok(false)),
        (&["-n"], Ok(true)),
        (&["="], Ok(true)),
        (&["-z", ""], Ok(true)),
        (&["-n", ""], Ok(false)),
        (&["!", ""], Ok(true)),
        (&["a", "=", "a"], Ok(true)),
        (&["a", "==", "b"], Ok(false)),
        (&["a", "!=", "b"], Ok(true)),
        (&["a", "<", "b"], Ok(true)),
        (&["10", "-lt", "9"], Ok(false)),
        (&[" 10 ", "-ge", "-3"], Ok(true)),
        (&["1", "-eq", "1", "-a", "2", "-ne", "2"], Ok(false)),
        (&["1", "-eq", "1", "-o", "2", "-ne", "2"], Ok(true)),
        (&["!", "a", "=", "b"], Ok(true)),
        (&["(", "x", ")"], Ok(true)),
        (&["(", "-z", "x", ")"], Ok(false)),
        (&["-d", "/d"], Ok(true)),
        (&["-f", "/d"], Ok(false)),
        (&["-f", "/f"], Ok(true)),
        (&["-e", "/nope"], Ok(false)),
        (&["-s", "/f"], Ok(true)),
        (&["-s", "/empty"], Ok(false)),
        (
            &[
                "!", "-e", "/nope", "-a", "(", "-d", "/d", "-o", "-f", "/d", ")",
            ],
            Ok(true),
        ),
        (&["-z", "", "-a", "!", "-n", ""], Ok(true)),
        (&["a", "-lt", "1"], Err("a: integer expected")),
        (&["-q", "x"], Err("-q: unary operator expected")),
        (&["a", "b", "c"], Err("b: binary operator expected")),
        (&["(", "a", "-a", "b"], Err("')' expected")),
        (&["a", "-a", "b", "c", "d"], Err("c: unexpected argument")),
    ] {
        assert_eq!(
            cond::test(a, &mut stat),
            want.map_err(String::from),
            "{a:?}"
        );
    }
    let many: Vec<&str> = core::iter::repeat_n("!", 100_001).chain(["x"]).collect();
    assert_eq!(cond::test(&many, &mut stat), Ok(false));
    let deep: Vec<&str> = core::iter::repeat_n("(", 1000).collect();
    assert!(cond::test(&deep, &mut stat).is_err());
}

#[test]
fn printf_formats() {
    let p = |f: &str, a: &[&str]| {
        let mut o = Vec::new();
        let e = printf::printf(f, a, &mut o);
        (String::from_utf8(o).unwrap(), e)
    };
    for (f, a, want) in [
        ("%s\\n", &["a"][..], "a\n"),
        ("%s-%s\\n", &["a", "b", "c"], "a-b\nc-\n"),
        (
            "[%5s][%-5s][%.2s]",
            &["ab", "cd", "xyz"],
            "[   ab][cd   ][xy]",
        ),
        ("%d %i %+d % d", &["42", "-7", "3", "4"], "42 -7 +3  4"),
        (
            "%05d|%-4d|%4d|%.3d",
            &["-42", "7", "7", "7"],
            "-0042|7   |   7|007",
        ),
        (
            "%x %X %o %#x %#o",
            &["255", "255", "8", "255", "8"],
            "ff FF 10 0xff 010",
        ),
        ("%u", &["-1"], "18446744073709551615"),
        ("%c%c", &["hello", "\u{e9}t\u{e9}"], "h\u{e9}"),
        ("%d %d", &["0x10", "'A"], "16 65"),
        ("100%%\\t\\\\\\x41\\101\\e", &[], "100%\t\\AA\x1b"),
        ("%b|%s", &["a\\tb\\0101", "a\\tb"], "a\tbA|a\\tb"),
        ("%b%s", &["x\\cy", "never"], "x"),
        ("%*d|%-*s|", &["4", "1", "3", "a"], "   1|a  |"),
        ("no args %s %d.", &[], "no args  0."),
        ("plain", &["extra"], "plain"),
        // Floating point (expected: bash's printf, i.e. the C library's).
        (
            "%.1f %.0f %.0f %.2f|%e|%g|%g|%g|%G|%10.3e|%-8.2f|%+f|%08.2f|%#g|%g",
            &[
                "0.25",
                "0.5",
                "1.5",
                "2.675",
                "1234.5",
                "0.0001",
                "123456789",
                "100",
                "1e-5",
                "-3.14159",
                "2.5",
                "1",
                "-3.5",
                "1",
                "inf",
            ],
            "0.2 0 2 2.67|1.234500e+03|0.0001|1.23457e+08|100|1E-05|-3.142e+00|2.50    |+1.000000|-0003.50|1.00000|inf",
        ),
        (
            "%5.1f|%-7e|%.3g|%g|%g|%.0e|%#.0f|%g|%f",
            &[
                "9.96",
                "1",
                "0.00012345",
                "1e100",
                "0",
                "9.5",
                "3",
                "-0",
                "3",
            ],
            " 10.0|1.000000e+00|0.000123|1e+100|0|1e+01|3.|-0|3.000000",
        ),
        (
            "%.20f|%.17g|%f|%g|%.3f",
            &["0.1", "0.1", "1e400", "4.9e-324", "'A"],
            "0.10000000000000000555|0.10000000000000001|inf|4.94066e-324|65.000",
        ),
        (
            "%ld %lld %hd %Lf %zu",
            &["1", "2", "3", "4", "5"],
            "1 2 3 4.000000 5",
        ),
        (
            "[%q][%q][%q][%q][%q][%q]",
            &["a b", "it's", "", "a=b,c", "#a", "a\tb\u{1}"],
            "[a\\ b][it\\'s][''][a=b\\,c][\\#a][$'a\\tb\\001']",
        ),
        ("%q", &["a\tb"], "$'a\\tb'"),
    ] {
        assert_eq!(p(f, a), (String::from(want), None), "{f:?} {a:?}");
    }
    assert_eq!(
        p("%f|", &["1.5x"]),
        (
            String::from("1.500000|"),
            Some(String::from("printf: 1.5x: not a number"))
        )
    );
    assert_eq!(
        p("%d|", &["12abc", "x"]),
        (
            String::from("12|0|"),
            Some(String::from("printf: 12abc: not a number"))
        )
    );
    assert!(p("%d", &["99999999999999999999"]).1.is_some());
    assert!(p("%y", &[]).1.is_some());
}

#[test]
fn read_fields() {
    for (line, n, raw, ifs, want) in [
        ("  a  b   c  ", 3, false, None, &["a", "b", "c"][..]),
        ("  a  b   c  ", 2, false, None, &["a", "b   c"]),
        ("a b c", 1, false, None, &["a b c"]),
        ("a", 3, false, None, &["a", "", ""]),
        ("", 2, false, None, &["", ""]),
        ("a\\ b c", 2, false, None, &["a b", "c"]),
        ("a\\ b c", 2, true, None, &["a\\", "b c"]),
        ("x::y", 3, false, Some(":"), &["x", "", "y"]),
        ("x : y:z", 2, false, Some(": "), &["x", "y:z"]),
        ("  keep  ", 1, false, Some(""), &["  keep  "]),
        ("a,b,c", 2, false, Some(","), &["a", "b,c"]),
    ] {
        assert_eq!(
            read::fields(line, n, raw, ifs),
            s(want),
            "{line:?} {n} {ifs:?}"
        );
    }
    assert!(read::continues("abc\\"));
    assert!(!read::continues("abc\\\\"));
    assert!(!read::continues("abc"));
}

#[test]
fn pattern_classes_and_removal() {
    let m = glob::matches_name;
    for (p, t, want) in [
        ("[abc]", "b", true),
        ("[abc]", "d", false),
        ("[a-c]x", "bx", true),
        ("[!a-c]", "d", true),
        ("[^a-c]", "a", false),
        ("[[:digit:]][[:alpha:]]", "1z", true),
        ("[[:upper:]]", "a", false),
        ("[]]", "]", true),
        ("[!]]", "a", true),
        ("[a-]", "-", true),
        ("x[", "x[", true),
        ("[ab", "[ab", true),
        ("\\[a]", "[a]", true),
        ("*.[ch]", "main.c", true),
        ("*.[ch]", "main.o", false),
        ("[\\]]", "]", true),
    ] {
        assert_eq!(m(p, t), want, "{p:?} {t:?}");
    }
    assert!(glob::has_wildcards("[ab]"));
    assert!(!glob::has_wildcards("[ab"));
    assert!(!glob::has_wildcards("\\[ab]"));
    assert!(!glob::has_wildcards("["));
    for (p, t, short, long) in [
        ("*/", "a/b/c", Some(2), Some(4)),
        ("a", "abc", Some(1), Some(1)),
        ("x", "abc", None, None),
        ("*", "abc", Some(0), Some(3)),
        ("", "abc", Some(0), Some(0)),
        ("?", "\u{e9}t\u{e9}", Some(2), Some(2)),
    ] {
        assert_eq!(glob::prefix(p, t, false), short, "#{p:?} {t:?}");
        assert_eq!(glob::prefix(p, t, true), long, "##{p:?} {t:?}");
    }
    for (p, t, short, long) in [
        (".*", "a.b.c", Some(3), Some(1)),
        ("c", "abc", Some(2), Some(2)),
        ("x", "abc", None, None),
        ("*", "abc", Some(3), Some(0)),
        ("?", "a\u{e9}", Some(1), Some(1)),
    ] {
        assert_eq!(glob::suffix(p, t, false), short, "%{p:?} {t:?}");
        assert_eq!(glob::suffix(p, t, true), long, "%%{p:?} {t:?}");
    }
    let mut env = Fake::new();
    let c = one_cmd("echo 'a*'[xy]$X");
    assert_eq!(expand_pattern(&c.words[1], &mut env).unwrap(), "a\\*[xy]x");
}

#[test]
fn substitutions_run_once_per_expansion() {
    let l = parse("echo $(echo a) \"$(echo b)\" ${U:-$(echo c)} ${X:-$(echo d)}").unwrap();
    let mut env = Fake::new();
    let mut out = Vec::new();
    for w in &l[0].first.commands[0].words {
        expand_fields(w, &mut env, &mut out).unwrap();
    }
    // The default word of a set variable is not expanded.
    assert_eq!(env.ran, 3);
}

// ---- bash forms ---------------------------------------------------------------------------

#[test]
fn bash_parameter_forms() {
    for (t, want) in [
        (
            "echo ${PATH_/lib/LIB} ${PATH_//l/L}",
            &[
                "echo",
                "/usr/local/LIB/file.tar.gz",
                "/usr/LocaL/Lib/fiLe.tar.gz",
            ][..],
        ),
        (
            "echo ${PATH_/#\\/usr/U} ${PATH_/%gz/GZ} ${PATH_/#nope/x}",
            &[
                "echo",
                "U/local/lib/file.tar.gz",
                "/usr/local/lib/file.tar.GZ",
                "/usr/local/lib/file.tar.gz",
            ],
        ),
        (
            "echo ${PATH_/l*b/_} ${PATH_//[aeiou]} ${PATH_/.tar}",
            &[
                "echo",
                "/usr/_/file.tar.gz",
                "/sr/lcl/lb/fl.tr.gz",
                "/usr/local/lib/file.gz",
            ],
        ),
        (
            "echo ${SP/ /_} \"${SP/a/x y}\" ${X/x/$SP}",
            &["echo", "a_b", "x y b", "a b"],
        ),
        ("echo ${STAR/'*'/s} ${X/$STAR/s}", &["echo", "s", "x"]),
        (
            "echo ${X^^} ${SP^} ${PATH_^^}",
            &["echo", "X", "A b", "/USR/LOCAL/LIB/FILE.TAR.GZ"],
        ),
        ("echo ${X,,}", &["echo", "x"]),
        (
            "echo ${PATH_:5:5} ${PATH_: -6} ${PATH_:1:-3} ${PATH_:100} ${X:0:9}",
            &["echo", "local", "tar.gz", "usr/local/lib/file.tar", "x"],
        ),
        (
            "echo ${PATH_:N-38:2} ${PATH_:(1+1)*2:3}",
            &["echo", "r/", "/lo"],
        ),
        (
            "echo ${@} ${#} ${?}",
            &["echo", "one", "two words", "3", "7"],
        ),
    ] {
        assert_eq!(args(t), s(want), "{t:?}");
    }
    assert_eq!(
        args("echo $'a\\tb\\n' $'\\x41\\101\\'q' \"$'x'\""),
        s(&["echo", "a\tb\n", "AA'q", "$'x'"])
    );
    assert_eq!(args("echo $'it''s' x$'\\\\'y"), s(&["echo", "its", "x\\y"]));
    assert_eq!(parse("echo $'open"), Err(Error::UnterminatedQuote));
    for (t, e) in [
        ("a=(1 2)", NO_ARRAYS),
        ("echo ${a[0]}", NO_ARRAYS),
        ("echo \"${a[@]}\"", NO_ARRAYS),
        ("echo ${!x}", NO_INDIRECT),
        ("[[ $a =~ ^x ]]", NO_REGEX),
        ("case a in a) echo 1;& b) echo 2;; esac", NO_FALLTHROUGH),
        ("case a in a) echo 1;;& *) echo 2;; esac", NO_FALLTHROUGH),
        ("if false; then case a in a) :;& esac; fi", NO_FALLTHROUGH),
    ] {
        assert_eq!(parse(t), Err(Error::Unsupported(e)), "{t:?}");
    }
    // `time PIPELINE` (a keyword at the start of a pipeline only).
    let l = parse("time ! a | b && time c; echo time").unwrap();
    assert!(l[0].first.time && l[0].first.bang && l[0].first.commands.len() == 2);
    assert!(l[0].rest[0].1.time);
    assert!(!l[1].first.time);
    assert_eq!(args("echo time"), s(&["echo", "time"]));
    assert!(parse("time").is_err());
    assert!(parse("time;").is_err());
    assert_eq!(parse("echo ${X:1:2:3}"), Err(Error::BadSubstitution));
    assert_eq!(parse("echo ${X^x}"), Err(Error::BadSubstitution));
    // Helpers.
    assert_eq!(crate::expand::slice("hello", -3, Some(2)), "ll");
    assert_eq!(crate::expand::slice("hello", -9, None), "");
    assert_eq!(crate::expand::slice("héllo", 1, Some(2)), "él");
    use crate::syntax::Anchor;
    assert_eq!(
        crate::expand::replace("aaa", "a", "b", true, Anchor::Any),
        "bbb"
    );
    assert_eq!(
        crate::expand::replace("aaa", "*", "b", true, Anchor::Any),
        "b"
    );
    assert_eq!(
        crate::expand::replace("abc", "", "x", true, Anchor::Any),
        "abc"
    );
}

/// `${x//pattern/text}` against the obvious definition (the longest match at the leftmost
/// position that has one), and its cost on long values.
#[test]
fn replace_matches_the_definition_in_linear_time() {
    use crate::syntax::Anchor;
    fn reference(v: &str, pat: &str, rep: &str, all: bool) -> String {
        let mut out = String::new();
        let mut i = 0;
        let mut done = false;
        while i < v.len() {
            if !done && let Some(n) = glob::prefix(pat, &v[i..], true).filter(|&n| n > 0) {
                out.push_str(rep);
                i += n;
                done = !all;
                continue;
            }
            let c = v[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
        out
    }
    let pats = [
        "a*", "*a", "a*b", "*", "?", "a?", "[ab]*c", "b*a*", "*b*", "ab", "a[!a]", "é*", "??*b",
    ];
    // Every string over {a, b, c, é} up to length 6.
    let alphabet = ['a', 'b', 'c', 'é'];
    let mut texts = alloc::vec![String::new()];
    for len in 1..=6 {
        let mut n = 1;
        for _ in 0..len {
            n *= alphabet.len();
        }
        for mut k in 0..n {
            let mut t = String::new();
            for _ in 0..len {
                t.push(alphabet[k % alphabet.len()]);
                k /= alphabet.len();
            }
            texts.push(t);
        }
    }
    for p in pats {
        for t in &texts {
            for all in [false, true] {
                assert_eq!(
                    crate::expand::replace(t, p, "<>", all, Anchor::Any),
                    reference(t, p, "<>", all),
                    "{t:?} {p:?} {all}"
                );
            }
        }
    }
    // Quadratic before: a long value where every position starts a match attempt that runs on.
    let long = "a".repeat(200_000);
    let t = std::time::Instant::now();
    assert_eq!(
        crate::expand::replace(&long, "a*b", "x", true, Anchor::Any),
        long
    );
    let r = crate::expand::replace(&"ab".repeat(100_000), "a?", "x", true, Anchor::Any);
    assert_eq!(r, "x".repeat(100_000));
    assert!(t.elapsed().as_millis() < 2000, "{:?}", t.elapsed());
}

#[test]
fn nounset() {
    let mut env = Fake::new();
    env.strict = true;
    let w = |t: &str, env: &mut Fake| {
        let c = one_cmd(t);
        expand_word(&c.words[1], env).map(|e| e.text)
    };
    assert_eq!(
        w("echo $U", &mut env),
        Err(ExpError::msg("U: unbound variable"))
    );
    assert_eq!(
        w("echo ${#U}", &mut env),
        Err(ExpError::msg("U: unbound variable"))
    );
    assert_eq!(
        w("echo $5", &mut env),
        Err(ExpError::msg("$5: unbound variable"))
    );
    assert_eq!(w("echo ${U:-d}${U:+a}$E$X", &mut env).unwrap(), "dx");
    assert_eq!(w("echo \"$@\"", &mut env).unwrap(), "one two words ");
}

#[test]
fn bash_commands_parse() {
    let kind = |t: &str| -> Kind {
        let c = one_cmd(t);
        c.compound
            .unwrap_or_else(|| panic!("{t:?}: not compound"))
            .kind
    };
    assert!(matches!(kind("((i++))"), Kind::Arith(_)));
    assert!(matches!(kind("(( x = 1 + 2 )) > f"), Kind::Arith(_)));
    match kind("for ((i=0; i<3; i++)); do echo $i; done") {
        Kind::ArithFor {
            init,
            cond,
            step,
            body,
        } => {
            assert!(init.is_some() && cond.is_some() && step.is_some());
            assert_eq!(body.len(), 1);
        }
        k => panic!("{k:?}"),
    }
    match kind("for (( ; ; ))\ndo break; done") {
        Kind::ArithFor {
            init: None,
            cond: None,
            step: None,
            ..
        } => {}
        k => panic!("{k:?}"),
    }
    assert!(matches!(
        kind("for ((i=0;i<2;i++)) { echo; }"),
        Kind::ArithFor { .. }
    ));
    match kind("[[ -n $x && ( a == b* || ! -f /x ) ]]") {
        Kind::Test(w) => assert_eq!(w.len(), 12),
        k => panic!("{k:?}"),
    }
    match kind("[[ a < b\n  && c > d ]]") {
        Kind::Test(w) => assert_eq!(w.len(), 7),
        k => panic!("{k:?}"),
    }
    for t in [
        "function f { echo; }",
        "function f() { echo; }",
        "function f\n{ echo; }",
    ] {
        match kind(t) {
            Kind::Function(f) => assert_eq!(f.name, "f", "{t:?}"),
            k => panic!("{t:?}: {k:?}"),
        }
    }
    // Only in command position.
    assert_eq!(
        args("echo function [[ ]] ((x))".split(" ((").next().unwrap()),
        s(&["echo", "function", "[[", "]]"])
    );
    assert!(matches!(parse("[[ ]]"), Err(Error::Expected(..))));
    assert!(matches!(
        parse("[[ a"),
        Err(Error::Expected("']]'", "end of input"))
    ));
    assert!(matches!(parse("((1+))"), Err(Error::Arith(_))));
    assert!(matches!(
        parse("for ((i=0; i<3)); do :; done"),
        Err(Error::Arith(_))
    ));
    // `( ... )` is still refused; `$((` and `((` are not subshells.
    assert_eq!(parse("( echo )"), Err(Error::Subshell));
    assert_eq!(parse("x=$((1)); ((x))").map(|l| l.len()), Ok(2));
}

/// `[[ ]]`'s words for the tests: an operator is written as itself, any other word as `'text'`
/// (expanded to `text`, logged); `n` is 7 in arithmetic, `bad` fails to expand.
struct Dbl {
    words: Vec<&'static str>,
    expanded: Vec<usize>,
}

impl cond::Double for Dbl {
    fn word(&mut self, k: usize, pattern: bool) -> Option<(String, Option<String>)> {
        self.expanded.push(k);
        let t = self.words[k].trim_matches('\'');
        if t == "bad" {
            return None;
        }
        Some((String::from(t), pattern.then(|| String::from(t))))
    }

    fn stat(&mut self, p: &str) -> Option<(bool, u64)> {
        match p {
            "/d" => Some((true, 0)),
            "/f" => Some((false, 3)),
            _ => None,
        }
    }

    fn number(&mut self, t: &str) -> Result<i64, Option<String>> {
        match t {
            "" => Ok(0),
            "n" => Ok(7),
            t => t.parse().map_err(|_| Some(format!("{t}: bad"))),
        }
    }
}

fn dbl(words: &str) -> (Result<bool, Option<String>>, Vec<usize>) {
    let words: Vec<&'static str> = String::from(words).leak().split(' ').collect();
    let ops: Vec<Option<&str>> = words
        .iter()
        .map(|w| (!w.starts_with('\'')).then_some(*w))
        .collect();
    let mut d = Dbl {
        words: words.clone(),
        expanded: Vec::new(),
    };
    let r = cond::double(&ops, &mut d);
    (r, d.expanded)
}

#[test]
fn double_bracket_tests() {
    let run = |w: &str| dbl(w).0;
    assert_eq!(run("'abc' == 'a*'"), Ok(true));
    assert_eq!(run("'abc' != 'a?c'"), Ok(false));
    assert_eq!(run("-f '/f' && ! -d '/f'"), Ok(true));
    assert_eq!(run("( '' || -z '' ) && '10' -gt '9'"), Ok(true));
    assert_eq!(run("'b' < 'a'"), Ok(false));
    assert_eq!(run("-n"), Ok(true));
    // Arithmetic operands: empty is 0, names are variables.
    assert_eq!(run("'' -eq '0'"), Ok(true));
    assert_eq!(run("'n' -eq '7'"), Ok(true));
    assert!(run("'x' -eq '1'").is_err());
    assert!(run("'a' 'b'").is_err());
    // `&&` and `||` expand only what they need.
    assert_eq!(dbl("'' && 'bad'"), (Ok(false), alloc::vec![0]));
    assert_eq!(dbl("'x' || 'bad' == 'y'"), (Ok(true), alloc::vec![0]));
    assert_eq!(dbl("'' || 'bad'"), (Err(None), alloc::vec![0, 2]));
    assert_eq!(dbl("-f 'a' && ( 'bad' || 'c' )").1, alloc::vec![1]);
    assert!(cond::is_double_op("-f") && cond::is_double_op("&&") && !cond::is_double_op("-a"));
}

#[test]
fn small_tool_helpers() {
    use crate::util::{basename, dirname, duration};
    use core::time::Duration;
    for (p, b, d) in [
        ("/a/b/c.txt", "c.txt", "/a/b"),
        ("c.txt", "c.txt", "."),
        ("/a/b/", "b", "/a"),
        ("/", "/", "/"),
        ("/a", "a", "/"),
        ("a//b", "b", "a"),
        ("", "", "."),
    ] {
        assert_eq!((basename(p), dirname(p)), (b, d), "{p:?}");
    }
    assert_eq!(duration("2"), Some(Duration::from_secs(2)));
    assert_eq!(duration("0.25"), Some(Duration::from_millis(250)));
    assert_eq!(duration(".5s"), Some(Duration::from_millis(500)));
    assert_eq!(duration("1.5m"), Some(Duration::from_secs(90)));
    assert_eq!(duration("1h"), Some(Duration::from_secs(3600)));
    for bad in ["", "x", "-1", "1.2.3", "s", "1e3"] {
        assert_eq!(duration(bad), None, "{bad:?}");
    }
}

#[test]
fn brace_and_tilde_expansion() {
    for (t, want) in [
        (
            "echo {a,b,c}x p{1..3} {a..e} {1..10..3} {05..1..2}",
            &[
                "echo", "ax", "bx", "cx", "p1", "p2", "p3", "a", "b", "c", "d", "e", "1", "4", "7",
                "10", "05", "03", "01",
            ][..],
        ),
        (
            "echo {x} {} a{b,{c,d}}e '{a,b}' \"{1..2}\" {a,}",
            &[
                "echo", "{x}", "{}", "abe", "ace", "ade", "{a,b}", "{1..2}", "a",
            ],
        ),
        (
            "echo {$X,b} {$SP,c}d {3..1} {e..a..2} {-1..1} {1..2}{a,b}",
            &[
                "echo", "x", "b", "a bd", "cd", "3", "2", "1", "e", "c", "a", "-1", "0", "1", "1a",
                "1b", "2a", "2b",
            ],
        ),
        (
            "echo {a,b {1..x} {a..} x,y}",
            &["echo", "{a,b", "{1..x}", "{a..}", "x,y}"],
        ),
        (
            "echo ~ ~/x a~ \"~\" '~' ~x",
            &["echo", "/h", "/h/x", "a~", "~", "~", "~x"],
        ),
        // Arguments that look like assignments (`export`, `local`), as bash outside POSIX
        // mode; quoted, or not a name before `=`: as written.
        (
            "export P=~/bin:~/x:~ v=~ w+=~ x='~' y=\"~\" 1a=~ =~ a=b~ $X=~",
            &[
                "export",
                "P=/h/bin:/h/x:/h",
                "v=/h",
                "w+=/h",
                "x=~",
                "y=~",
                "1a=~",
                "=~",
                "a=b~",
                "x=~",
            ],
        ),
        (
            "echo ${E:-~} ${E:-~/z} \"${E:-~}\" ${X:+~} ${E:=~}x",
            &["echo", "/h", "/h/z", "~", "/h", "/hx"],
        ),
    ] {
        let mut env = Fake::new();
        env.vars.push((String::from("HOME"), String::from("/h")));
        assert_eq!(args_in(t, &mut env), s(want), "{t:?}");
    }
    // In an assignment, after `=` and each `:`.
    let c = one_cmd("P=~/a:~/b:c~ cmd");
    let mut env = Fake::new();
    env.vars.push((String::from("HOME"), String::from("/h")));
    assert_eq!(
        expand_word(&c.assigns[0].1, &mut env).unwrap().text,
        "/h/a:/h/b:c~"
    );
    // Sequences at the ends of `i64` (no overflow past the last one) and their signs.
    for (t, want) in [
        (
            "echo {9223372036854775806..9223372036854775807}",
            &["echo", "9223372036854775806", "9223372036854775807"][..],
        ),
        (
            "echo {0..9223372036854775807..9223372036854775807}",
            &["echo", "0", "9223372036854775807"],
        ),
        (
            "echo {-9223372036854775808..-9223372036854775807}",
            &["echo", "-9223372036854775808", "-9223372036854775807"],
        ),
        (
            "echo {9223372036854775807..-9223372036854775808..9223372036854775807}",
            &["echo", "9223372036854775807", "0", "-9223372036854775807"],
        ),
        (
            "echo {-3..3..-2} {-05..5..5}",
            &["echo", "-3", "-1", "1", "3", "-05", "000", "005"],
        ),
    ] {
        assert_eq!(args(t), s(want), "{t:?}");
    }
    // Bounded, with a clear error: words, and bytes (`{A,b}` fourteen times with a 200-character
    // `A` would be 23 MB; refused before it is made, quickly, also in a branch never taken;
    // twelve times is 5 MB, made in runs of 8 bytes instead of 50 bytes a character).
    for t in [
        "echo {-9223372036854775808..9223372036854775807}",
        "echo {9223372036854775807..-9223372036854775808}",
        "echo {-9223372036854775808..9223372036854775807..1}",
    ] {
        assert_eq!(parse(t), Err(Error::Unsupported(BRACE_TOO_MANY)), "{t}");
    }
    let a = "A".repeat(200);
    let bomb = |n| {
        std::format!(
            "if false; then : {}; fi",
            std::format!("{{{a},b}}").repeat(n)
        )
    };
    let t = std::time::Instant::now();
    assert_eq!(
        parse(&bomb(14)).map(|_| ()),
        Err(Error::Unsupported(BRACE_TOO_BIG))
    );
    assert!(parse(&bomb(12)).is_ok());
    assert!(t.elapsed().as_millis() < 500, "{:?}", t.elapsed());
    let wide = std::format!("echo {{{}1..65536}}", "0".repeat(200));
    assert_eq!(
        parse(&wide).map(|_| ()),
        Err(Error::Unsupported(BRACE_TOO_BIG))
    );
    // The budget is the script's: many words that each fit add up.
    let many = "echo {1..60000}\n".repeat(10);
    assert_eq!(
        parse(&many).map(|_| ()),
        Err(Error::Unsupported(BRACE_TOO_BIG))
    );
    assert!(parse(&"echo {1..60000}\n".repeat(2)).is_ok());
    assert!(matches!(
        parse("echo {1..70000}"),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        parse(
            "echo {a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}"
        ),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn expansions_are_bounded() {
    use crate::expand::{EXPAND_MAX, expand_fields_in, try_replace};
    let mut env = Fake::new();
    let mb = "x".repeat(1 << 20);
    env.set_var("M", &mb).unwrap();
    // 16 copies fit, 17 do not: in one word, across words, quoted or not.
    let fits = format!("echo {}", "$M".repeat(16));
    assert_eq!(args_in(&fits, &mut env)[1].len(), EXPAND_MAX);
    for text in [
        format!("echo {}", "$M".repeat(17)),
        format!("echo \"{}\"", "$M".repeat(17)),
        format!("echo {}", "$M ".repeat(17)),
        String::from("echo ${M//?/$M}"),
    ] {
        let c = one_cmd(&text);
        let mut out = Vec::new();
        let mut used = 0;
        let r = c
            .words
            .iter()
            .try_for_each(|w| expand_fields_in(w, &mut env, &mut out, &mut used));
        match r {
            Err(ExpError::Msg(m)) => assert!(m.contains("longer than 16 MiB"), "{m}"),
            _ => panic!("{text:.40}: not refused"),
        }
    }
    let one = expand_word(&one_cmd("echo ${M//?/$M}").words[1], &mut env);
    assert!(one.is_err());
    // The replacement is refused before it is built.
    let t = std::time::Instant::now();
    assert!(try_replace(&mb, "x", &mb, true, Anchor::Any).is_none());
    assert!(try_replace(&mb, "?", &mb, true, Anchor::Any).is_none());
    assert!(t.elapsed().as_millis() < 2000);
    assert_eq!(
        try_replace("abc", "b", "XY", true, Anchor::Any).as_deref(),
        Some("aXYc")
    );
    // printf: widths and precisions stop at 4096, the output at 16 MiB.
    let mut o = Vec::new();
    assert_eq!(printf::printf("%999999999d", &["1"], &mut o), None);
    assert_eq!(o.len(), 4096);
    o.clear();
    assert_eq!(printf::printf("%.999999999f", &["1"], &mut o), None);
    assert_eq!(o.len(), 4098);
    o.clear();
    let many = alloc::vec!["1"; 5000];
    let e = printf::printf("%4000d", &many, &mut o);
    assert_eq!(e.as_deref(), Some("printf: output longer than 16 MiB"));
    assert_eq!(o.len(), printf::OUT_MAX);
    o.clear();
    let f = "%4000d".repeat(5000);
    assert!(printf::printf(&f, &[], &mut o).is_some());
    assert_eq!(o.len(), printf::OUT_MAX);
}
