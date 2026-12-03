//! The shell as a scripting language: compound commands, functions, command substitution,
//! arithmetic, parameter forms, `test`/`read`/`printf`, here-documents, `set -e`, Ctrl-C of
//! builtin-only loops, the limits, and the speed of all that (`bench shell_*` lines).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::signals;
use vibe_rt::process::Command;
use vibe_rt::session::{Capture, READ_BUDGET, Session, capture};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::WinSize;
use vibe_rt::{AsHandle, fs, println};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "shlang::control_flow",
        f: control_flow,
    },
    Test {
        name: "shlang::functions",
        f: functions,
    },
    Test {
        name: "shlang::substitution",
        f: substitution,
    },
    Test {
        name: "shlang::expansions",
        f: expansions,
    },
    Test {
        name: "shlang::builtins",
        f: builtins,
    },
    Test {
        name: "shlang::read_loops",
        f: read_loops,
    },
    Test {
        name: "shlang::here_documents",
        f: here_documents,
    },
    Test {
        name: "shlang::errexit_xtrace",
        f: errexit_xtrace,
    },
    Test {
        name: "shlang::script_with_functions",
        f: script_with_functions,
    },
    Test {
        name: "shlang::errors_and_limits",
        f: errors_and_limits,
    },
    Test {
        name: "shlang::ctrl_c_builtin_loops",
        f: ctrl_c_builtin_loops,
    },
    Test {
        name: "shlang::interactive_continuation",
        f: interactive_continuation,
    },
    Test {
        name: "shlang::bash_habits",
        f: bash_habits,
    },
    Test {
        name: "shlang::review_fixes",
        f: review_fixes,
    },
    Test {
        name: "shlang::bounds",
        f: bounds,
    },
    Test {
        name: "shlang::long_inputs",
        f: long_inputs,
    },
    Test {
        name: "shlang::ctrl_c_pipelines",
        f: ctrl_c_pipelines,
    },
    Test {
        name: "shlang::error_stream",
        f: error_stream,
    },
    Test {
        name: "shlang::bash_corpus",
        f: bash_corpus,
    },
    Test {
        name: "shlang::error_corpus",
        f: error_corpus,
    },
    Test {
        name: "shlang::bench",
        f: bench,
    },
];

const SH: &str = "/bin/sh";

fn deadline(secs: u64) -> Option<Instant> {
    Some(Instant::after(Duration::from_secs(secs)))
}

fn sh_in(line: &str, input: &[u8]) -> Capture {
    let c = capture(
        Command::new(SH).arg("-c").arg(line),
        input,
        16 << 20,
        deadline(60),
    )
    .unwrap();
    check!(!c.timed_out, "sh -c {:?} timed out: {:?}", line, text(&c));
    c
}

fn sh(line: &str) -> Capture {
    sh_in(line, b"")
}

fn text(c: &Capture) -> &str {
    core::str::from_utf8(&c.output).unwrap_or("<not utf-8>")
}

/// The third review: limits that end in a message (never in an allocation failure), and what
/// came with them.
fn bounds() {
    table(&[
        // Brace sequences at the ends of `i64`.
        (
            "echo {9223372036854775806..9223372036854775807} {0..9223372036854775807..9223372036854775807} {-9223372036854775808..-9223372036854775807}",
            "9223372036854775806 9223372036854775807 0 9223372036854775807 -9223372036854775808 -9223372036854775807\n",
            0,
        ),
        // A variable holds at most 4 MiB: doubling it ends with a message, the script goes on.
        (
            "x=aaaaaaaaaaaaaaaa; for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19; do x+=$x; done; echo ${#x}",
            "sh: x: value longer than 4 MiB\n4194304\n",
            0,
        ),
        (
            "printf -v y '%4000d' $(seq 1 1100); echo st=$? ${#y}",
            "printf: -v y: value longer than 4 MiB\nst=1 0\n",
            0,
        ),
        // printf: widths stop at 4096, the output at 16 MiB.
        (
            "printf '%999999999d|%.999999999f' 1 1 | wc -c",
            "   8195\n",
            0,
        ),
        // Arithmetic errors fail `[[ ]]` and `(( ))` (status 1), not the script; in `$(( ))`
        // they end it, as in bash.
        (
            "a=12a; if [[ $a -eq 1 ]]; then echo y; else echo n $?; fi; (( 1/0 )); echo st=$?; for ((i=0; i<1/0; i++)); do :; done; echo st=$?",
            "sh: [[: not a number: '12a'\nn 1\nsh: arithmetic: division by zero\nst=1\nsh: arithmetic: division by zero\nst=1\n",
            0,
        ),
        (
            "echo $((1/0)); echo after",
            "sh: arithmetic: division by zero\n",
            1,
        ),
        ("echo $((0x)) $((0x + 1))", "0 1\n", 0),
        ("exit abc", "exit: abc: numeric argument required\n", 255),
        (
            "f() { return x; echo no; }; f; echo st=$?",
            "return: x: numeric argument required\nst=255\n",
            0,
        ),
        (". /dev/null; echo st=$?", "st=0\n", 0),
        // Tilde in assignment-like arguments and in `${u:-~}`.
        (
            "export P=~/bin:~/x; echo $P a=~ \"b=~\"; f() { local v=~; echo $v; }; f; echo ${u:-~} ${u:-~/y} \"${u:-~}\"",
            "/data/bin:/data/x a=/data b=~\n/data\n/data /data/y ~\n",
            0,
        ),
        // The defaults are variables once touched.
        (
            "HOME+=/x; echo $HOME; unset HOME; echo ${HOME-unset}; cd; echo st=$?",
            "/data/x\nunset\ncd: HOME not set\nst=1\n",
            0,
        ),
        (
            "x=$(unset USER; echo ${USER-u}); echo $x $USER; unset PWD; echo ${PWD-u}; cd /bin; echo $PWD",
            "u vibe\nu\n/bin\n",
            0,
        ),
        // Unquoted `${@:2}` and `${@:-w}` drop empty arguments, as `$@` does.
        (
            "set -- a '' b ''; printf '<%s>' ${@:2} ${@:-w}; echo",
            "<b><a><b>\n",
            0,
        ),
    ]);
    expect_start(
        "case a in a) echo 1;& b) echo 2;; esac",
        "sh: case's ;& and ;;& (fall through, test the next patterns) are not supported",
        2,
    );
    let c = sh("time sleep 0.2; echo st=$?");
    let t = text(&c);
    check!(
        t.starts_with("\nreal\t0m0.") && t.ends_with("s\nst=0\n") && c.code == 0,
        "time: {t:?}"
    );
    // Brace expansion is bounded in bytes too, at parse time (also in a branch never taken).
    let a = "A".repeat(200);
    let bomb = format!(
        "if false; then : {}; fi; echo ran",
        format!("{{{a},b}}").repeat(14)
    );
    expect_start(
        &bomb,
        "sh: brace expansion makes more than 8 MiB of words in one script",
        2,
    );
}

/// Runs each `(script, output, status)`; every mismatch is printed before the test fails.
fn table(cases: &[(&str, &str, i64)]) {
    let mut bad = 0;
    for (l, w, code) in cases {
        let c = sh(l);
        if text(&c) != *w || c.code != *code {
            println!(
                "shlang mismatch: sh -c {:?}: got {:?} (exit {}), want {:?} (exit {})",
                l,
                text(&c),
                c.code,
                w,
                code
            );
            bad += 1;
        }
    }
    check!(bad == 0, "{} of {} cases differ", bad, cases.len());
}

/// `sh -c line`'s output starts with `prefix` and it exits with `code`.
fn expect_start(line: &str, prefix: &str, code: i64) {
    let c = sh(line);
    check!(
        text(&c).starts_with(prefix) && c.code == code,
        "sh -c {:?}: got {:?} (exit {}), want {:?}... (exit {})",
        line,
        text(&c),
        c.code,
        prefix,
        code
    );
}

fn scratch(name: &str) -> String {
    let d = format!("/data/shlang-{name}");
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn control_flow() {
    table(&[
        ("if true; then echo y; fi", "y\n", 0),
        ("if false; then echo y; else echo n; fi", "n\n", 0),
        (
            "x=2; if [ $x = 1 ]; then echo one; elif [ $x = 2 ]; then echo two; else echo many; fi",
            "two\n",
            0,
        ),
        ("if false; then echo y; fi; echo $?", "0\n", 0),
        ("if ! false; then echo neg; fi", "neg\n", 0),
        ("! true; echo $?", "1\n", 0),
        (
            "i=0; while [ $i -lt 3 ]; do echo $i; i=$((i+1)); done",
            "0\n1\n2\n",
            0,
        ),
        (
            "i=3; until [ $i -eq 0 ]; do i=$((i-1)); done; echo $i",
            "0\n",
            0,
        ),
        (
            "for x in a 'b c' d; do echo \"[$x]\"; done",
            "[a]\n[b c]\n[d]\n",
            0,
        ),
        ("for x in; do echo no; done; echo $?", "0\n", 0),
        ("set -- p q; for a; do echo $a; done", "p\nq\n", 0),
        (
            "for i in 1 2 3 4 5; do [ $i = 2 ] && continue; [ $i = 4 ] && break; echo $i; done",
            "1\n3\n",
            0,
        ),
        (
            "for i in 1 2; do for j in a b; do [ $j = b ] && continue 2; echo $i$j; done; done",
            "1a\n2a\n",
            0,
        ),
        (
            "for i in 1 2; do while true; do break 2; done; echo no; done; echo out",
            "out\n",
            0,
        ),
        (
            "for f in x.rs y.txt Z9 '' -; do case $f in *.rs|*.c) echo src;; [A-Z]*) echo up;; '') echo empty;; *) echo other;; esac; done",
            "src\nother\nup\nempty\nother\n",
            0,
        ),
        ("case abc in a*c) echo m;; esac", "m\n", 0),
        ("case 'a*' in 'a*') echo lit;; esac", "lit\n", 0),
        (
            "p='*'; case xyz in $p) echo var-not-pattern;; *) echo ok;; esac",
            "ok\n",
            0,
        ),
        ("case x in (x) echo paren;; esac", "paren\n", 0),
        ("{ echo a; echo b; } | cat", "a\nb\n", 0),
        ("echo if then fi done", "if then fi done\n", 0),
        ("x=1; { x=2; }; echo $x", "2\n", 0),
        // Redirections apply to a compound command as a whole.
        (
            "for i in 1 2; do echo $i; done > /data/shlang-o; cat /data/shlang-o",
            "1\n2\n",
            0,
        ),
        (
            "while read l; do echo \"<$l>\"; done < /data/shlang-o",
            "<1>\n<2>\n",
            0,
        ),
        ("if true; then echo ok; fi | cat", "ok\n", 0),
        // A loop's output into a program, the program's into a loop.
        ("for i in 3 1 2; do echo $i; done | grep -v 1", "3\n2\n", 0),
        (
            "n=0; echo 'a\nb\nc' | while read l; do n=$((n+1)); done; echo $n",
            "3\n",
            0,
        ),
        // `true`, `false` and `:` are builtins.
        (": ; true; echo $?; false; echo $?", "0\n1\n", 0),
    ]);
    let _ = fs::remove_file("/data/shlang-o");
}

fn functions() {
    table(&[
        ("f() { echo \"f:$1:$#\"; }; f a b", "f:a:2\n", 0),
        ("f() { echo $0; }; f", "sh\n", 0),
        ("f() { return 3; }; f; echo $?", "3\n", 0),
        ("f() { false; return; }; f; echo $?", "1\n", 0),
        (
            "set -- outer; f() { shift; echo [$1]; }; f a b; echo $1",
            "[b]\nouter\n",
            0,
        ),
        ("x=g; f() { local x=l; echo $x; }; f; echo $x", "l\ng\n", 0),
        (
            "x=g; f() { local x; echo [$x]; x=2; }; f; echo $x",
            "[]\ng\n",
            0,
        ),
        ("f() { y=set; }; f; echo $y", "set\n", 0),
        (
            "fib() { if [ $1 -lt 2 ]; then echo $1; return; fi; echo $(( $(fib $(($1-1))) + $(fib $(($1-2))) )); }; fib 10",
            "55\n",
            0,
        ),
        (
            "f() { echo in; } > /data/shlang-f; f; cat /data/shlang-f",
            "in\n",
            0,
        ),
        ("f() { cat; }; echo piped | f", "piped\n", 0),
        ("f() { echo a; echo b; }; f | grep b", "b\n", 0),
        ("count() { echo $#; }; count \"$@\"", "0\n", 0),
        // As in bash: a definition takes no assignments.
        (
            "X=1 f() { :; }; echo ok",
            "sh: syntax error: unexpected '('\n",
            2,
        ),
        ("f() { echo $X; }; X=tmp f; echo [$X]", "tmp\n[]\n", 0),
        (
            "f() { tests child:shell.env | grep XV=; }; XV=exp f",
            "XV=exp\n",
            0,
        ),
        (
            "f() { for i in 1 2 3; do [ $i = 2 ] && return 7; done; }; f; echo $?",
            "7\n",
            0,
        ),
        (
            "unset -f nope; f() { echo 1; }; unset -f f; f",
            "f: command not found\n",
            127,
        ),
        // A function wins over a builtin; `run` reaches the program.
        (
            "true() { echo mine; }; true; run true && echo prog",
            "mine\nprog\n",
            0,
        ),
        ("return", "return: only in a function or a . file\n", 1),
        ("break; echo $?", "break: only in a loop\n1\n", 0),
    ]);
    let _ = fs::remove_file("/data/shlang-f");
}

fn substitution() {
    table(&[
        ("echo $(echo hi)", "hi\n", 0),
        ("echo \"[$(printf 'a\\n\\n\\n')]\"", "[a]\n", 0),
        ("echo $(echo $(echo nested))", "nested\n", 0),
        ("echo `echo back`", "back\n", 0),
        // The splitting rule: unquoted $(...) splits on blanks, "$(...)" is one word,
        // variables never split, substituted text is never a pattern.
        (
            "tests child:shell.args $(printf 'a b\\tc\\nd')",
            "a\nb\nc\nd\n",
            0,
        ),
        ("tests child:shell.args \"$(printf 'a b')\"", "a b\n", 0),
        ("v=$(printf 'a b'); tests child:shell.args $v", "a b\n", 0),
        ("tests child:shell.args x$(echo 'a b')y", "xa\nby\n", 0),
        ("tests child:shell.args $(echo '*')", "*\n", 0),
        ("tests child:shell.args $(echo '   ')", "", 0),
        ("tests child:shell.args \"$(echo)\"", "\n", 0),
        // Programs inside, and their status.
        ("x=$(tests child:shell.args p q); echo \"$x\"", "p\nq\n", 0),
        ("x=$(tests child:exit 4); echo $?", "4\n", 0),
        ("x=$(false); echo $?; x=$(true); echo $?", "1\n0\n", 0),
        ("echo $(tests child:shell.args p q | grep q)", "q\n", 0),
        // Isolated like a subshell: variables, cd, functions, exit.
        ("x=1; y=$(x=2; echo $x); echo $x $y", "1 2\n", 0),
        ("cd /; d=$(cd /bin; pwd); echo $d; pwd", "/bin\n/\n", 0),
        ("y=$(f() { :; }); f", "f: command not found\n", 127),
        ("y=$(exit 3); echo $? [$y]", "3 []\n", 0),
        (
            "export SHLANG_E=1; y=$(export SHLANG_E=2); tests child:shell.env | grep SHLANG_E=",
            "SHLANG_E=1\n",
            0,
        ),
        // Big output from a program inside: drained while it runs.
        (
            "x=$(tests child:yes 100000); [ ${#x} -gt 100000 ] && echo big",
            "big\n",
            0,
        ),
    ]);
}

fn expansions() {
    table(&[
        (
            "echo $((1+2*3)) $(((1+2)*3)) $((7/2)) $((7%3)) $((-7/2))",
            "7 9 3 1 -3\n",
            0,
        ),
        (
            "echo $((2**10)) $((1<<4)) $((0xff)) $((010)) $((~0))",
            "1024 16 255 8 -1\n",
            0,
        ),
        (
            "echo $((3>2 && 2>3)) $((0 || 5)) $((1?2:3)) $((5==5)) $((!0))",
            "0 1 2 1 1\n",
            0,
        ),
        (
            "x=5; echo $((x+=2)) $x $((x++)) $x $((--x))",
            "7 7 7 8 7\n",
            0,
        ),
        (
            "echo $((9223372036854775807+1))",
            "-9223372036854775808\n",
            0,
        ),
        ("x=' 12 '; echo $((x*2))", "24\n", 0),
        ("echo $((u+1))", "1\n", 0),
        (
            "unset X; echo ${X:-def} ${X:+alt}x; X=v; echo ${X:-def} ${X:+alt}",
            "def x\nv alt\n",
            0,
        ),
        ("unset X; echo ${X:=new}; echo $X", "new\nnew\n", 0),
        ("X=hello; echo ${#X}", "5\n", 0),
        (
            "p=/a/b/c.tar.gz; echo ${p#*/} ${p##*/} ${p%.*} ${p%%.*}",
            "a/b/c.tar.gz c.tar.gz /a/b/c.tar /a/b/c\n",
            0,
        ),
        ("f=x.rs; echo ${f%.[a-z]s}", "x\n", 0),
        ("X='a b'; tests child:shell.args ${X:-}", "a b\n", 0),
        ("case $$ in [1-9]*) echo pid;; esac", "pid\n", 0),
    ]);
    expect_start(
        "echo ${UNSET_X:?is needed}; echo no",
        "sh: UNSET_X: is needed\n",
        1,
    );
    expect_start(
        "echo $((1/0)); echo no",
        "sh: arithmetic: division by zero\n",
        1,
    );
    // A value that is not a number is an expression (bash): `abc` is the unset variable `abc`.
    expect_start("x=abc; echo $((x+1))", "1\n", 0);
    expect_start("x='1 +'; echo $((x+1))", "sh: x: not a number: '1 +'\n", 1);
    let c = sh("tests child:exit 0 & echo $!");
    check!(text(&c).trim().parse::<u64>().is_ok(), "{:?}", text(&c));
}

fn builtins() {
    table(&[
        (
            "[ a = a ] && [ a != b ] && [ -n x ] && [ -z '' ] && echo ok",
            "ok\n",
            0,
        ),
        (
            "test 3 -lt 10 && test 10 -ge 10 && ! test 2 -gt 3 && echo ok",
            "ok\n",
            0,
        ),
        (
            "[ -d /bin ] && [ -f /bin/sh ] && [ -e /bin ] && [ ! -e /nope ] && echo ok",
            "ok\n",
            0,
        ),
        (
            "[ -s /bin/sh -a -d /fonts ] && [ -f /bin -o -d /bin ] && echo ok",
            "ok\n",
            0,
        ),
        ("[ \\( 1 -eq 1 \\) ]; echo $?", "0\n", 0),
        ("[ x -eq 1 ]; echo $?", "[: x: integer expected\n2\n", 0),
        ("[ a = a; echo $?", "[: missing ']'\n2\n", 0),
        (
            "printf '%s-%d-%x-%c-%%\\n' str 42 255 char",
            "str-42-ff-c-%\n",
            0,
        ),
        (
            "printf '[%5s][%-5s][%05d][%.2s]\\n' ab ab 42 abc",
            "[   ab][ab   ][00042][ab]\n",
            0,
        ),
        ("printf '%s\\n' a b c", "a\nb\nc\n", 0),
        ("printf 'tab\\there\\n'", "tab\there\n", 0),
        (
            "printf '%d\\n' x; echo $?",
            "0\nprintf: x: not a number\n1\n",
            0,
        ),
        ("set -- a b c; echo $# $2; set --; echo $#", "3 b\n0\n", 0),
        ("set x y; echo $1$2", "xy\n", 0),
        ("exit 4", "", 4),
        ("f() { exit 5; }; f; echo no", "", 5),
        ("for i in 1; do exit 6; done", "", 6),
        ("tests child:exit 2 & wait $!; echo $?", "2\n", 0),
        (
            "tests child:exit 0 & tests child:exit 0 & wait; echo $?",
            "0\n",
            0,
        ),
    ]);
}

fn read_loops() {
    let d = scratch("read");
    fs::write(&format!("{d}/in"), "one 1\ntwo  2\n\nlast 3").unwrap();
    let run = |l: &str| sh(&format!("cd {d}; {l}"));
    // Over a file: the last line without a newline is read too.
    let c = run("while read w n; do echo \"$n:$w\"; done < in");
    check_eq!(text(&c), "1:one\n2:two\n:\n");
    let c = run("while read w n || [ -n \"$w\" ]; do echo \"$n:$w\"; done < in");
    check_eq!(text(&c), "1:one\n2:two\n:\n3:last\n");
    // Over a pipe, keeping variables (the loop runs in the shell).
    let c = run("n=0; cat in | while read l; do n=$((n+1)); done; echo $n");
    check_eq!(text(&c), "3\n");
    let c = run("tests child:shell.args a b c | while read x; do printf '%s,' $x; done");
    check_eq!(text(&c), "a,b,c,");
    // IFS, -r, REPLY, the rest in the last name.
    let c = sh_in("IFS=: read a b c; echo \"$a|$b|$c\"", b"x::y:z\n");
    check_eq!(text(&c), "x||y:z\n");
    let c = sh_in("IFS= read -r l; echo \"[$l]\"", b"  a\\b  \n");
    check_eq!(text(&c), "[  a\\b  ]\n");
    let c = sh_in("read l; echo \"[$l]\"", b"a\\\nb\n");
    check_eq!(text(&c), "[ab]\n");
    let c = sh_in("read; echo $REPLY; read x; echo $?", b"r\n");
    check_eq!(text(&c), "r\n1\n");
    // A program after `read` gets the rest of a file.
    let c = run("{ read first; cat; } < in");
    check_eq!(text(&c), "two  2\n\nlast 3");
    // The shell's own input: lines for `read`, the rest for a program.
    let c = sh_in("read a; read b; echo $b$a", b"1\n2\n");
    check_eq!(text(&c), "21\n");
    let _ = fs::remove_dir_all(&d);
}

fn here_documents() {
    table(&[
        ("cat <<EOF\nhello\nworld\nEOF", "hello\nworld\n", 0),
        (
            "x=v; cat <<EOF\n$x ${x}! $(echo s) $((1+1)) \\$x\nEOF",
            "v v! s 2 $x\n",
            0,
        ),
        ("x=v; cat <<'EOF'\n$x `no` \\$\nEOF", "$x `no` \\$\n", 0),
        (
            "cat <<-EOF\n\t\tindented\n\tEOF\necho after",
            "indented\nafter\n",
            0,
        ),
        (
            "while read l; do echo \"<$l>\"; done <<EOF\na\nb\nEOF",
            "<a>\n<b>\n",
            0,
        ),
        (
            "tests child:shell.args x < /dev/nope <<EOF\nEOF",
            "sh: line 1: /dev/nope: no such file or directory\n",
            1,
        ),
        ("grep b <<E1; grep c <<E2\nab\nE1\nac\nE2", "ab\nac\n", 0),
        ("f() { cat <<EOF\nin $1\nEOF\n}; f fn", "in fn\n", 0),
        ("cat <<EOF | grep 2\n1\n2\nEOF", "2\n", 0),
        ("read a b <<EOF\nx y\nEOF\necho $b$a", "yx\n", 0),
    ]);
}

fn errexit_xtrace() {
    table(&[
        ("set -e; echo a; false; echo b", "a\n", 1),
        ("set -e; tests child:exit 3; echo b", "", 3),
        ("set -e; false || echo or; echo c", "or\nc\n", 0),
        ("set -e; false && echo no; echo c", "c\n", 0),
        (
            "set -e; if false; then :; fi; while false; do :; done; ! true; echo c",
            "c\n",
            0,
        ),
        (
            "set -e; f() { false; echo in-f; }; f || echo caught; echo c",
            "in-f\nc\n",
            0,
        ),
        ("set -e; x=$(false); echo no", "", 1),
        ("set -e; true | false; echo no", "", 1),
        ("set -e; set +e; false; echo yes", "yes\n", 0),
        ("set -e; { false; echo no; }", "", 1),
        (
            "set -x; x=1; echo $x 'a b'",
            "+ x=1\n+ echo 1 'a b'\n1 a b\n",
            0,
        ),
    ]);
}

fn script_with_functions() {
    let d = scratch("script");
    for (n, t) in [
        ("a.rs", "fn a() {}\nfn b() {}\n"),
        ("b.rs", "fn c() {}\n"),
        ("c.txt", "x\n"),
    ] {
        fs::write(&format!("{d}/{n}"), t).unwrap();
    }
    fs::write(
        &format!("{d}/count.sh"),
        "#!/bin/sh\n\
         # Counts the functions in each .rs file.\n\
         count() {\n\
         \x20   local n=0\n\
         \x20   while read -r line; do\n\
         \x20       case $line in\n\
         \x20           fn*) n=$((n + 1)) ;;\n\
         \x20       esac\n\
         \x20   done < \"$1\"\n\
         \x20   echo $n\n\
         }\n\
         total=0\n\
         for f in *.rs; do\n\
         \x20   c=$(count \"$f\")\n\
         \x20   printf '%s: %d\\n' \"$f\" \"$c\"\n\
         \x20   total=$((total + c))\n\
         done\n\
         echo \"total $total in $# args: $*\"\n\
         [ $total -gt 0 ] || exit 1\n",
    )
    .unwrap();
    fs::write(
        &format!("{d}/lib.sh"),
        "greet() { echo \"hi $1\"; }\nLIBVAR=yes\nreturn 4\necho never\n",
    )
    .unwrap();
    let c = sh(&format!("cd {d}; ./count.sh x y"));
    check_eq!(text(&c), "a.rs: 2\nb.rs: 1\ntotal 3 in 2 args: x y\n");
    check_eq!(c.code, 0);
    let c = sh(&format!(
        "cd {d}; . ./lib.sh; echo $?; greet you; source lib.sh; echo $LIBVAR"
    ));
    check_eq!(text(&c), "4\nhi you\nyes\n");
    let _ = fs::remove_dir_all(&d);
}

fn errors_and_limits() {
    let d = scratch("errors");
    // Script errors say where; syntax errors say what was expected; nothing runs.
    fs::write(
        &format!("{d}/bad.sh"),
        "echo start\nif true; then\n  echo x\nfi fi\n",
    )
    .unwrap();
    let c = sh(&format!("sh {d}/bad.sh"));
    check!(
        c.code == 2 && text(&c).starts_with(&format!("{d}/bad.sh: line 4: syntax error")),
        "{:?}",
        text(&c)
    );
    fs::write(
        &format!("{d}/err.sh"),
        "echo a\n\necho ${NOPE:?missing}\necho b\n",
    )
    .unwrap();
    let c = sh(&format!("sh {d}/err.sh"));
    check_eq!(text(&c), format!("a\n{d}/err.sh: line 3: NOPE: missing\n"));
    check_eq!(c.code, 1);
    fs::write(&format!("{d}/nf.sh"), "\nnothere\n").unwrap();
    let c = sh(&format!("sh {d}/nf.sh"));
    check_eq!(
        text(&c),
        format!("{d}/nf.sh: line 2: nothere: command not found\n")
    );
    expect_start(
        "if true; then echo",
        "sh: syntax error: expected 'fi', found end of input",
        2,
    );
    expect_start(
        "while true; do echo; od",
        "sh: syntax error: expected 'done'",
        2,
    );
    expect_start(
        "for 1x in a; do :; done",
        "sh: syntax error: expected a variable name",
        2,
    );
    expect_start(
        "case x in a) echo",
        "sh: syntax error: expected ';;' or 'esac'",
        2,
    );
    expect_start("echo $((1+))", "sh: arithmetic syntax error", 2);
    expect_start("( echo sub )", "sh: subshells ( ... ) are not supported", 2);
    expect_start("f() { f; }; f", "sh: f: nested too deeply", 1);
    // The limit stops the function or the substitution, whichever reaches it.
    let c = sh("f() { x=$(f); }; f");
    check!(
        text(&c).contains("nested too deeply") && c.code == 1,
        "{:?} {}",
        text(&c),
        c.code
    );
    expect_start(
        "x=$(tests child:yes 2000000)",
        "sh: $(...): output longer than 1024 KiB",
        1,
    );
    expect_start(
        "x=$(while :; do echo yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy; done)",
        "sh: $(...): output longer than 1024 KiB",
        1,
    );
    let mut deep = String::new();
    for _ in 0..70 {
        deep.push_str("if true; then ");
    }
    expect_start(&deep, "sh: nested deeper than 64 levels", 2);
    // Past the limit only through expansion (the text itself is bounded by the script's).
    let c = sh("x=$(tests child:yes 600000); cat <<EOF\n$x$x\nEOF");
    check!(
        text(&c).starts_with("sh: line 1: here-document longer than 1024 KiB"),
        "{:?}",
        &text(&c)[..80.min(c.output.len())]
    );
    fs::write(&format!("{d}/huge.sh"), "#".repeat(1100 * 1024)).unwrap();
    let c = sh(&format!("sh {d}/huge.sh"));
    check!(
        text(&c).contains("script larger than 1 MiB") && c.code == 126,
        "{:?}",
        text(&c)
    );
    expect_start(
        "echo a | { cat; } | while read x; do :; done",
        "sh: a pipeline runs at most one compound",
        2,
    );
    expect_start("{ echo; } &", "sh: & runs programs", 2);
    let _ = fs::remove_dir_all(&d);
}

/// Reads the session's output until `want` appears.
fn until(s: &mut Session, acc: &mut Vec<u8>, want: &str) {
    let end = Instant::after(Duration::from_secs(20));
    loop {
        s.read_output(READ_BUDGET, |b| acc.extend_from_slice(b));
        if let Some(i) = acc.windows(want.len()).position(|w| w == want.as_bytes()) {
            acc.drain(..i + want.len());
            return;
        }
        if acc.len() > 64 * 1024 {
            acc.drain(..acc.len() - 4096);
        }
        check!(
            Instant::now() < end,
            "waiting for {:?}: {:?}",
            want,
            String::from_utf8_lossy(&acc[acc.len().saturating_sub(300)..])
        );
        let _ = s.output().as_handle().wait(
            signals::READABLE | signals::PEER_CLOSED,
            Some(Instant::after(Duration::from_millis(200))),
        );
    }
}

const WS: WinSize = WinSize {
    cols: 200,
    rows: 24,
    width_px: 0,
    height_px: 0,
};

/// Ctrl-C stops a loop of builtins at once (no program to kill): at the prompt, in `sh -c`,
/// in a function, and a `read` waiting for input.
fn ctrl_c_builtin_loops() {
    let mut s = Session::spawn(Command::new(SH).env("TERM", "dumb"), Some(WS)).unwrap();
    let mut acc = Vec::new();
    until(&mut s, &mut acc, "$ ");
    s.send(b"i=0; while true; do i=$((i+1)); done; echo never\r");
    vibe_rt::time::sleep(Duration::from_millis(100));
    let t = Instant::now();
    s.interrupt();
    until(&mut s, &mut acc, "^C\n");
    s.send(b"echo st=$? big=$((i > 100))\r");
    until(&mut s, &mut acc, "st=130 big=1\n");
    println!("  ctrl-c of a builtin loop: {} us", t.elapsed().as_micros());
    s.send(b"f() { while :; do :; done; }; f; echo never\r");
    vibe_rt::time::sleep(Duration::from_millis(50));
    s.interrupt();
    until(&mut s, &mut acc, "^C\n");
    s.send(b"read x; echo never\r");
    vibe_rt::time::sleep(Duration::from_millis(50));
    s.interrupt();
    until(&mut s, &mut acc, "^C\n");
    s.send(b"echo alive $?\r");
    until(&mut s, &mut acc, "alive 130\n");
    s.close_input();
    check_eq!(s.wait().unwrap(), 0);

    // `sh -c` in a session: the shell catches Ctrl-C, stops and exits with 130.
    let mut s = Session::spawn(
        Command::new(SH)
            .arg("-c")
            .arg("echo go; while :; do :; done; echo never"),
        Some(WS),
    )
    .unwrap();
    until(&mut s, &mut acc, "go\n");
    s.interrupt();
    check_eq!(s.wait().unwrap(), 130);
}

/// An unfinished construct continues on a `> ` prompt; the history keeps it as one line.
fn interactive_continuation() {
    let mut s = Session::spawn(Command::new(SH).env("TERM", "dumb"), Some(WS)).unwrap();
    let mut acc = Vec::new();
    until(&mut s, &mut acc, "$ ");
    s.send(b"for i in 1 2\r");
    until(&mut s, &mut acc, "> ");
    s.send(b"do\r");
    until(&mut s, &mut acc, "> ");
    s.send(b"  echo \"n$i\"   # comment\r");
    until(&mut s, &mut acc, "> ");
    s.send(b"done\r");
    until(&mut s, &mut acc, "n1\nn2\n");
    s.send(b"if true\r");
    until(&mut s, &mut acc, "> ");
    s.interrupt();
    until(&mut s, &mut acc, "$ ");
    s.send(b"echo 'open\r");
    until(&mut s, &mut acc, "> ");
    s.send(b"close'\r");
    until(&mut s, &mut acc, "open\nclose\n");
    s.send(b"history\r");
    until(&mut s, &mut acc, "for i in 1 2; do echo \"n$i\"; done\n");
    until(&mut s, &mut acc, "echo 'open\nclose'\n");
    s.send(b"fi\r");
    until(&mut s, &mut acc, "syntax error: unexpected 'fi'\n");
    s.close_input();
    check_eq!(s.wait().unwrap(), 0);
}

/// What a script written for bash finds here: the common forms work, the rest fail with a
/// message naming the construct.
fn bash_habits() {
    let d = scratch("habits");
    fs::write(&format!("{d}/f"), "line one\nline two\n").unwrap();
    let cd = |l: &str| format!("cd {d}; {l}");
    let works = [
        // Error-stream forms: accepted, one stream.
        (
            "echo a 2>/dev/null; echo b 2>&1; echo c >&2; echo d 1>&2; tests child:exit 3 2>err; echo $?",
            "a\nb\nc\nd\n3\n",
        ),
        (
            "echo gone >/dev/null; echo gone &>/dev/null; echo gone > /dev/null 2>&1; tests child:shell.args x y >/dev/null; echo $?",
            "0\n",
        ),
        (
            "{ echo in; tests child:yes 300000; } >/dev/null; read x </dev/null; echo $?",
            "1\n",
        ),
        ("x=$(< f); echo \"$x\"", "line one\nline two\n"),
        (
            "x=$(< nope); echo \"[$x]\" $?",
            "sh: nope: no such file or directory\n[] 1\n",
        ),
        ("echo `echo back` $(echo new)", "back new\n"),
        (
            "function f { echo fn $1; }; function g() { echo g; }; f 1; g",
            "fn 1\ng\n",
        ),
        ("echo -n a; echo -e 'b\\tc'", "ab\tc\n"),
        (
            "export SHLANG_N=value; tests child:shell.env | grep SHLANG_N=",
            "SHLANG_N=value\n",
        ),
        ("set -euo pipefail; echo ok", "ok\n"),
        (
            "true | false | true; echo $?; set -o pipefail; true | false | true; echo $?",
            "0\n1\n",
        ),
        (
            "set -o pipefail; tests child:exit 4 | cat; echo $?; set +o pipefail; tests child:exit 4 | cat; echo $?",
            "4\n0\n",
        ),
        (
            "x=Hello; echo ${x,,} ${x^^} ${x^} ${x/l/L} ${x//l/L} ${x:1:3} ${x: -2}",
            "hello HELLO Hello HeLlo HeLLo ell lo\n",
        ),
        (
            "f=dir/name.tar.gz; echo ${f##*/} ${f%%.*} ${f/#dir/top} ${f/%gz/xz}",
            "name.tar.gz dir/name top/name.tar.gz dir/name.tar.xz\n",
        ),
        (
            "[ $RANDOM -ge 0 ] && [ $RANDOM -le 32767 ] && [ $RANDOM != $RANDOM$RANDOM ] && echo ok",
            "ok\n",
        ),
        ("for ((i=0; i<3; i++)); do echo $i; done", "0\n1\n2\n"),
        ("for ((i=10; i>0; i-=4)) { echo $i; }", "10\n6\n2\n"),
        (
            "i=0; ((i++)); ((i+=2)); echo $i; ((0)); echo $?; ((i > 2)); echo $?",
            "3\n1\n0\n",
        ),
        (
            "x='a b'; [[ $x == 'a b' && $x == a* && ! -z $x ]] && echo same",
            "same\n",
        ),
        (
            "[[ -d /bin && ( -f /nope || 10 -gt 9 ) ]] && [[ abc != *d ]] && [[ b > a ]] && echo yes",
            "yes\n",
        ),
        (
            "p='*'; [[ abc == $p ]]; echo $?; [[ abc == \"a\"* ]]; echo $?",
            "1\n0\n",
        ),
        ("printf -v x '%03d' 7; echo $x", "007\n"),
        ("echo $'a\\tb' $'it\\'s'", "a\tb it's\n"),
        (
            "while IFS= read -r line; do echo \"[$line]\"; done < f",
            "[line one]\n[line two]\n",
        ),
        ("read -p 'name? ' n <<EOF\nbob\nEOF\necho $n", "bob\n"),
        ("command -v cd grep nothere; echo $?", "cd\n/bin/grep\n1\n"),
        (
            "command -v grep >/dev/null && echo have-grep",
            "have-grep\n",
        ),
        (
            "echo() { printf 'fn\\n'; }; echo a; command echo b",
            "fn\nb\n",
        ),
        (
            "which grep; type cd; type grep",
            "/bin/grep\ncd is a shell builtin\ngrep is /bin/grep\n",
        ),
        (
            "seq 3; seq 5 -2 1; for i in $(seq 2 3); do echo n$i; done",
            "1\n2\n3\n5\n3\n1\nn2\nn3\n",
        ),
        (
            "basename /a/b.txt .txt; dirname /a/b.txt; basename dir/",
            "b\n/a\ndir\n",
        ),
        ("sleep 0.01 && sleep 0 && echo slept", "slept\n"),
        (
            "echo hi | tee t | cat; cat t; echo more | tee -a t >/dev/null; cat t",
            "hi\nhi\nhi\nmore\n",
        ),
        (
            "t=$(mktemp); [ -f $t ] && echo made; case $t in /data/tmp/tmp.*) echo named;; esac; rm $t",
            "made\nnamed\n",
        ),
        ("t=$(mktemp -d); [ -d $t ] && echo dir; rmdir $t", "dir\n"),
        (
            "[ $(date +%s) -gt 1000000 ] && echo s; case $(date -u +%F) in [0-9]*-[0-9][0-9]-[0-9][0-9]) echo f;; esac",
            "s\nf\n",
        ),
        ("echo $LINENO", "1\n"),
        (
            "local -r x=1 2>/dev/null; f() { local -r y=2; echo $y; }; f",
            "2\n",
        ),
    ];
    let mut bad = 0;
    for (l, want) in works {
        let c = sh(&cd(l));
        if text(&c) != want {
            println!(
                "shlang mismatch: {:?}: got {:?} (exit {}), want {:?}",
                l,
                text(&c),
                c.code,
                want
            );
            bad += 1;
        }
    }
    // Left out: an error naming the construct (and what to use), status 2.
    let refused = [
        (
            "a=(1 2 3)",
            "arrays (NAME=(...), ${NAME[i]}) are not supported",
        ),
        (
            "echo \"${a[@]}\"",
            "arrays (NAME=(...), ${NAME[i]}) are not supported",
        ),
        ("read -a parts", "read: -a: arrays"),
        ("declare -i n=1", "declare: not supported"),
        ("trap 'rm -f x' EXIT", "trap: not supported"),
        ("eval echo x", "eval: not supported"),
        ("( cd /bin && ls )", "subshells ( ... ) are not supported"),
        (
            "[[ abc =~ ^a ]]",
            "[[ ... =~ ... ]] (regular expressions) is not supported",
        ),
        ("echo ${!name}", "${!NAME} (indirection) is not supported"),
        (
            "tests child:exit 0 3>x",
            "syntax error: 3> is not supported",
        ),
        (
            "echo x >&3",
            "syntax error: of N>&M and <&N, only 2>&1 and >&2",
        ),
        ("set -o posix", "set: -o posix: not supported"),
        ("let i=1", "let: not supported"),
        ("alias ll='ls -l'", "alias: not supported"),
        ("read -t 1 x", "read: -t: not supported"),
        ("date +%Q", "date: %Q: not supported"),
    ];
    for (l, want) in refused {
        let c = sh(&cd(l));
        if !text(&c).contains(want) || c.code == 0 {
            println!(
                "shlang mismatch: {:?}: got {:?} (exit {}), want ...{:?}...",
                l,
                text(&c),
                c.code,
                want
            );
            bad += 1;
        }
    }
    // `set -u`, and `set -e` with `((` and `[[`.
    let strict = [
        (
            "set -u; echo ${U:-d}; echo $U; echo no",
            "d\nsh: U: unbound variable\n",
            1,
        ),
        ("set -e; i=0; ((i++)); echo no", "", 1),
        ("set -e; [[ a == b ]]; echo no", "", 1),
        (
            "set -e; [[ a == b ]] || echo or; ((0)) || echo or2",
            "or\nor2\n",
            0,
        ),
    ];
    for (l, want, code) in strict {
        let c = sh(l);
        if text(&c) != want || c.code != code {
            println!(
                "shlang mismatch: {:?}: got {:?} (exit {}), want {:?} (exit {})",
                l,
                text(&c),
                c.code,
                want,
                code
            );
            bad += 1;
        }
    }
    // Ctrl-C ends a `sleep` at once.
    let mut s = Session::spawn(
        Command::new(SH)
            .arg("-c")
            .arg("echo go; sleep 30; echo never"),
        Some(WS),
    )
    .unwrap();
    let mut acc = Vec::new();
    until(&mut s, &mut acc, "go\n");
    let t = Instant::now();
    s.interrupt();
    check_eq!(s.wait().unwrap(), 130);
    check!(
        t.elapsed() < Duration::from_secs(5),
        "sleep took {:?} to stop",
        t.elapsed()
    );
    let _ = fs::remove_dir_all(&d);
    check!(bad == 0, "{} bash habits differ", bad);
}

/// What a review against bash found (expected outputs are bash's unless said otherwise).
fn review_fixes() {
    table(&[
        // An empty `case` arm, an `if` with no branch taken, loops that never run: status 0.
        ("false; case x in x) ;; esac; echo st=$?", "st=0\n", 0),
        (
            "f() { case $1 in a) ;; esac; }; false; f a; echo st=$?",
            "st=0\n",
            0,
        ),
        (
            "false; if false; then :; fi; echo $?; false; while false; do :; done; echo $?",
            "0\n0\n",
            0,
        ),
        (
            "set --; false; for i in \"$@\"; do :; done; echo $?",
            "0\n",
            0,
        ),
        // Brace expansion (bash 4+), before the other expansions, not in quotes.
        (
            "echo {a,b,c}x p{1..3} {a..e} {1..10..3} {05..1..2} {x} {} a{b,{c,d}}e '{a,b}' \"{1..2}\"",
            "ax bx cx p1 p2 p3 a b c d e 1 4 7 10 05 03 01 {x} {} abe ace ade {a,b} {1..2}\n",
            0,
        ),
        (
            "x=1; echo {$x,b} {3..1} {e..a..2} {-1..1}",
            "1 b 3 2 1 e c a -1 0 1\n",
            0,
        ),
        // Variables a script expects (here: defaults unless inherited), `~`, `cd -`.
        (
            "echo $HOME $SHELL $USER $TMPDIR; [ -d $TMPDIR ] && echo tmp",
            "/data /bin/sh vibe /data/tmp\ntmp\n",
            0,
        ),
        (
            "cd /bin; echo $PWD; cd /data; echo $PWD $OLDPWD; cd -; echo $PWD; cd; pwd",
            "/bin\n/data /bin\n/bin\n/bin\n/data\n",
            0,
        ),
        (
            "echo ~ ~/x a~ \"~\" '~'; x=~/y:~/z; echo $x; HOME=/bin; echo ~; cd; pwd",
            "/data /data/x a~ ~ ~\n/data/y:/data/z\n/bin\n/bin\n",
            0,
        ),
        ("cd -", "cd: OLDPWD not set\n", 1),
        // `+=`.
        (
            "x=A; x+=B; x+=\"C D\"; echo \"$x\"; f() { local y=1; local y+=2; local z+=3; echo $y$z; }; f; export e=1; export e+=2; echo $e",
            "ABC D\n123\n12\n",
            0,
        ),
        // `${x-d}` and the other forms without a colon; `$@` and `$*` with the forms.
        (
            "e=; echo \"[${u-d}][${e-d}][${e:-d}][${u+p}][${e+p}][${e:+p}]\"; echo ${v=set} $v",
            "[d][][d][][p][]\nset set\n",
            0,
        ),
        (
            "set -- a b c d; printf '<%s>' \"${@:2}\" \"${@:2:1}\" \"${*:3}\" ${@:-x} \"${@: -2}\"; echo; set --; printf '<%s>' ${@:-none} \"${*-dflt}\" \"${*:-e}\"; echo",
            "<b><c><d><b><c d><a><b><c><d><c><d>\n<none><dflt><e>\n",
            0,
        ),
        // Bases; a variable's value is an expression.
        (
            "n=08; echo $((16#ff)) $((2#1010)) $((10#$n + 1)) $((36#z)) $((64#_)); x=2+3; echo $((x*2)) $((x))",
            "255 10 9 35 63\n10 5\n",
            0,
        ),
        (
            "echo $((10-3-2)) $((2**3**2)) $((100/10/5)) $((7-2+1)) $((2-3-4*2))",
            "5 512 2 6 -9\n",
            0,
        ),
        (
            "a=a; echo $((a))",
            "sh: a: expression nested too deeply (at most 32 levels)\n",
            1,
        ),
        // `exit`/`return` modulo 256.
        (
            "f() { return 300; }; f; echo $?; sh -c 'exit 256'; echo $?; sh -c 'exit -1'; echo $?",
            "44\n0\n255\n",
            0,
        ),
        // Here-strings.
        (
            "read -r a b <<< \"x y z\"; echo \"[$a][$b]\"; cat <<< hs; v=q; tr q Q <<<$v",
            "[x][y z]\nhs\nQ\n",
            0,
        ),
        // printf: floating point, `%q`, length modifiers.
        (
            "printf '%.2f|%5.1f|%e|%g|%q|%ld\\n' 3.14159 2.25 1234.5 0.0001 'a b' 7",
            "3.14|  2.2|1.234500e+03|0.0001|a\\ b|7\n",
            0,
        ),
        // `[[ ]]`: arithmetic comparisons, `&&`/`||` expand only what they need.
        (
            "x=3; [[ x -eq 3 ]] && echo name; [[ $x+1 -eq 4 ]] && echo expr; [[ $u -eq 0 ]] && echo empty; x=1; [[ $x == 2 && ${y:=assigned} ]]; echo \"[${y:-unset}]\"",
            "name\nexpr\nempty\n[unset]\n",
            0,
        ),
        (
            "set -u; echo $((u + 1)); echo no",
            "sh: u: unbound variable\n",
            1,
        ),
        // `$?` right after a substitution.
        (
            "echo $(exit 3) $?; false; echo \"$(exit 3)\" \"$?\"; x=$(exit 4); echo $?",
            "3\n 3\n4\n",
            0,
        ),
        (
            "echo -e 'x\\c'; echo y; echo -e 'a\\0101\\\\b'",
            "xy\naA\\b\n",
            0,
        ),
        // A NUL ends `$'...'`; an empty argument in unquoted `$@` vanishes.
        (
            "x=$'a\\0b'; echo ${#x}; f() { echo $#; }; set -- '' a; f $@; f \"$@\"",
            "1\n1\n2\n",
            0,
        ),
        // bash 5 (3.2 refuses `! !`).
        ("! ! true; echo $?; ! ! false; echo $?", "0\n1\n", 0),
        ("v=abc; echo \"${v/b/$'\\t'}\" | tr '\\t' T", "aTc\n", 0),
        (
            "f() { echo f; }; unset f; f; echo $?",
            "f: command not found\n127\n",
            0,
        ),
        // pipefail: the rightmost failure, an in-shell stage's too; `exit` ends only its stage.
        (
            "f() { return 3; }; set -o pipefail; sh -c 'exit 2' | f | true; echo $?",
            "3\n",
            0,
        ),
        (
            "f() { exit 3; }; echo a | f; echo \"after st=$?\"",
            "after st=3\n",
            0,
        ),
        // `set -e` does not apply inside a function run as an `||` condition.
        (
            "set -e; f() { false; echo in; }; f || echo or; echo after",
            "in\nafter\n",
            0,
        ),
    ]);
    expect_start(
        "echo {1..70000}",
        "sh: brace expansion makes more than 65536 words",
        2,
    );
    expect_start(
        "cat <(echo x)",
        "sh: process substitution <(...) and >(...) is not supported",
        2,
    );
    expect_start("echo ${u?gone}; echo no", "sh: u: gone\n", 1);

    // `${x//pattern/text}` is linear: 128 Ki characters, a pattern that starts everywhere.
    let t = Instant::now();
    let c = sh(
        "x=a; for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17; do x=$x$x; done; y=${x//a*b/r}; z=${y//a/b}; echo ${#y} ${z%%b*}.",
    );
    check_eq!(text(&c), "131072 .\n");
    println!(
        "  ${{x//a*b/r}} over 128 KiB: {} ms",
        t.elapsed().as_millis()
    );
    check!(
        t.elapsed() < Duration::from_secs(5),
        "replace took {:?}",
        t.elapsed()
    );

    // A script over 1 MiB cannot be run (126), and says why.
    let d = scratch("review");
    let big = format!("{d}/big.sh");
    fs::write(&big, alloc::vec![b'#'; (1 << 20) + 1]).unwrap();
    let c = sh(&format!("{big}; echo st=$?; sh {big}; echo st=$?"));
    check!(
        text(&c).matches("larger than 1 MiB").count() == 2 && text(&c).ends_with("st=126\n"),
        "big script: {:?}",
        text(&c)
    );
    let _ = fs::remove_dir_all(&d);
}

/// The review's bash corpus, the cases this shell matches (`t_shlang_corpus.in`: script, bash
/// 3.2's output and status), each in an empty directory: what a script written for bash gets.
fn bash_corpus() {
    static CASES: &[(&str, &str, i64)] = &include!("t_shlang_corpus.in");
    let t = Instant::now();
    let mut bad = 0;
    for (i, (script, want, code)) in CASES.iter().enumerate() {
        let d = format!("/data/shlang-corpus/{i}");
        fs::create_dir_all(&d).unwrap();
        // Bash's output is its standard output: messages go to an error stream (dropped).
        let (w, _) = vibe_rt::channel::Channel::create().unwrap();
        let c = capture(
            Command::new(SH)
                .arg("-c")
                .arg(script)
                .arg("sh")
                .current_dir(&d)
                .stderr(w.into_handle()),
            b"",
            1 << 20,
            deadline(10),
        )
        .unwrap();
        if text(&c) != *want || c.code != *code {
            println!(
                "shlang corpus mismatch: {:?}: got {:?} (exit {}), want {:?} (exit {})",
                script,
                text(&c),
                c.code,
                want,
                code
            );
            bad += 1;
        }
    }
    let _ = fs::remove_dir_all("/data/shlang-corpus");
    println!(
        "  bash corpus: {} cases in {} ms",
        CASES.len(),
        t.elapsed().as_millis()
    );
    check!(bad == 0, "{} of {} corpus cases differ", bad, CASES.len());
}

/// The review's bash 3.2 cases for the two streams: output, error stream and status, each
/// apart (`loose`: the error stream compared by its number of lines, its wording being
/// bash's own).
fn error_corpus() {
    static CASES: &[(&str, &str, &str, i32, bool)] = include!("t_shlang_errcorpus.in");
    let t = Instant::now();
    let mut bad = 0;
    for (i, (script, out, err, code, loose)) in CASES.iter().enumerate() {
        let d = format!("/data/shlang-errcorpus/{i}");
        fs::create_dir_all(&d).unwrap();
        let (o, e, c) = two_streams(
            Command::new(SH)
                .arg("-c")
                .arg(script)
                .arg("sh")
                .current_dir(&d),
        );
        let lines = |b: &[u8]| b.iter().filter(|&&c| c == b'\n').count();
        let err_ok = if *loose {
            lines(&e) == lines(err.as_bytes())
        } else {
            e == err.as_bytes()
        };
        if o != out.as_bytes() || !err_ok || c != *code as i64 {
            println!(
                "shlang error corpus mismatch: {:?}: got {:?} / {:?} (exit {}), want {:?} / {:?} (exit {})",
                script,
                String::from_utf8_lossy(&o),
                String::from_utf8_lossy(&e),
                c,
                out,
                err,
                code
            );
            bad += 1;
        }
    }
    let _ = fs::remove_dir_all("/data/shlang-errcorpus");
    println!(
        "  error corpus: {} cases in {} ms",
        CASES.len(),
        t.elapsed().as_millis()
    );
    check!(
        bad == 0,
        "{} of {} error corpus cases differ",
        bad,
        CASES.len()
    );
}

/// Runs `cmd` with its input at its end and its output and error stream apart, both read
/// to their end (10 s at most, then killed): (output, errors, exit code).
fn two_streams(cmd: Command) -> (Vec<u8>, Vec<u8>, i64) {
    use vibe_rt::channel::Channel;
    use vibe_rt::handle::{wait_item, wait_many};
    let (in_w, in_r) = Channel::create().unwrap();
    drop(in_w);
    let (out_r, out_w) = Channel::create().unwrap();
    let (err_r, err_w) = Channel::create().unwrap();
    let p = cmd
        .handle(in_r.into_handle())
        .handle(out_w.into_handle())
        .stderr(err_w.into_handle())
        .spawn()
        .unwrap();
    let end = deadline(10);
    let (mut got, mut open) = ([Vec::new(), Vec::new()], [true, true]);
    let mut buf = Vec::new();
    while open[0] || open[1] {
        for (k, ch) in [&out_r, &err_r].into_iter().enumerate() {
            while open[k] {
                match ch.read(&mut buf, &mut Vec::new()) {
                    Ok(()) => got[k].extend_from_slice(&buf),
                    Err(vibe_rt::Error::SHOULD_WAIT) => break,
                    Err(_) => open[k] = false,
                }
            }
        }
        let sig = signals::READABLE | signals::PEER_CLOSED;
        let mut items: Vec<_> = [&out_r, &err_r]
            .into_iter()
            .zip(open)
            .filter(|(_, o)| *o)
            .map(|(ch, _)| wait_item(ch, sig))
            .collect();
        if !items.is_empty() && wait_many(&mut items, end).is_err() {
            let _ = p.kill();
            break;
        }
    }
    let code = p.wait_deadline(deadline(5)).unwrap_or(-1);
    let [o, e] = got;
    (o, e, code)
}

/// Inputs whose trees grow with their length: long arithmetic chains (5000 and 50000 terms),
/// through a script file and `.`.
fn long_inputs() {
    let d = scratch("long");
    for (name, body, want) in [
        ("plus", "1+".repeat(5000), "5001"),
        ("mul", "1*".repeat(50_000), "1"),
        ("comma", "1,".repeat(50_000), "1"),
        ("minus", "1-".repeat(50_000), "-49999"),
        ("or", "0||".repeat(50_000), "1"),
    ] {
        let f = format!("{d}/{name}.sh");
        fs::write(&f, format!("echo $(({body}1)); echo after\n").as_bytes()).unwrap();
        let want = format!("{want}\nafter\n");
        let c = sh(&f);
        check_eq!(text(&c), want.as_str(), "{name}");
        let c = sh(&format!(". {f}; echo st=$?"));
        let want = format!("{want}st=0\n");
        check_eq!(text(&c), want.as_str(), "{name} through .");
    }
    let f = format!("{d}/andand.sh");
    fs::write(
        &f,
        format!("true{}; echo st=$?\n", " && true".repeat(50_000)).as_bytes(),
    )
    .unwrap();
    let c = sh(&f);
    check_eq!(text(&c), "st=0\n");
    let _ = fs::remove_dir_all(&d);
}

/// Ctrl-C stops a pipeline whose in-shell stage writes to a stage that does not read (a loop,
/// a function, `{ }`, inside `$(...)`): the shell gives up the output it was blocked on, the
/// status is 130 and `^C` goes to the terminal, not into the pipe.
fn ctrl_c_pipelines() {
    let d = scratch("ctrlc");
    let mut s = Session::spawn(Command::new(SH).env("TERM", "dumb"), Some(WS)).unwrap();
    let mut acc = Vec::new();
    until(&mut s, &mut acc, "$ ");
    for line in [
        "while :; do echo yyyyyyyyyyyyyyyy; done | sleep 100",
        "f() { while :; do echo yyyy; done; }; f | sleep 100",
        "{ while :; do echo yyyy; done; } | sleep 100",
        "x=$(while :; do echo yyyy; done | sleep 100); echo never",
        "f() { while :; do :; done; }; f | cat",
    ] {
        s.send(format!("{line}; echo never\r").as_bytes());
        vibe_rt::time::sleep(Duration::from_millis(300));
        let t = Instant::now();
        s.interrupt();
        until(&mut s, &mut acc, "^C\n");
        s.send(b"echo st=$?\r");
        until(&mut s, &mut acc, "st=130\n");
        println!("  ctrl-c of {:?}: {} us", line, t.elapsed().as_micros());
        // Output into a pipe is abandoned at once (`out.rs`, `write_chan`), without the 2 s
        // the shell's own output gets (a few ms under TCG).
        check!(
            t.elapsed() < Duration::from_secs(1),
            "{:?} took {:?} to stop",
            line,
            t.elapsed()
        );
    }
    // The `^C` is not written into the pipe.
    s.send(format!("f() {{ while :; do :; done; }}; f | cat > {d}/out\r").as_bytes());
    vibe_rt::time::sleep(Duration::from_millis(300));
    s.interrupt();
    until(&mut s, &mut acc, "^C\n");
    s.send(format!("echo st=$?; cat {d}/out; echo end\r").as_bytes());
    until(&mut s, &mut acc, "st=130\nend\n");
    s.close_input();
    check_eq!(s.wait().unwrap(), 0);
    let _ = fs::remove_dir_all(&d);
}

/// The error stream: bash's habits with their exact results (the test's own `sh -c` has none,
/// so what reaches it is merged in order: messages that went apart show where they landed).
fn error_stream() {
    let d = scratch("stderr");
    let cd = |l: &str| format!("cd {d}; {l}");
    let say = "tests child:say o e";
    let cases: Vec<(String, &str, i64)> = [
        // Discarded, not captured; captured only with 2>&1.
        ("x=$(cat /missing 2>/dev/null); [ -z \"$x\" ] && echo empty", "empty\n", 0),
        ("x=$(grep a /missing 2>/dev/null); echo \"[$x] $?\"", "[] 2\n", 0),
        (&format!("x=$({say}); echo \"[$x]\""), "e\n[o]\n", 0),
        (&format!("x=$({say} 2>&1); echo \"[$x]\""), "[o\ne]\n", 0),
        (&format!("{say} 2>err.txt; echo ---; cat err.txt"), "o\n---\ne\n", 0),
        (&format!("{say} 2>>err2.txt; {say} 2>>err2.txt >/dev/null; cat err2.txt"), "o\ne\ne\n", 0),
        // A pipeline: errors go to the shell's error stream, not into the pipe.
        (&format!("{say} 2>&1 | grep -cE ."), "2\n", 0),
        (&format!("{say} | sort"), "e\no\n", 0),
        (&format!("{say} |& sort -r"), "o\ne\n", 0),
        ("x=$(echo e >&2 | grep -cE .); echo \"[$x]\"", "e\n[0]\n", 0),
        ("x=$(echo e 1>&2); echo \"[$x]\"", "e\n[]\n", 0),
        // Compound commands, functions, `.` files: the redirection covers all of it.
        (&format!("{{ echo a; {say}; echo b >&2; }} 2>f; echo ---; cat f"), "a\no\n---\ne\nb\n", 0),
        ("f() { echo out; echo err >&2; }; x=$(f 2>&1); echo \"[$x]\"; x=$(f); echo \"[$x]\"", "[out\nerr]\nerr\n[out]\n", 0),
        ("f() { echo out; echo err >&2; } 2>/dev/null; f; f 2>&1 | sort -r", "out\nout\n", 0),
        ("printf 'echo out; echo err >&2\\n' > s.sh; x=$(. ./s.sh); echo \"[$x]\"; . ./s.sh 2>/dev/null", "err\n[out]\nout\n", 0),
        ("if true; then echo a; echo b >&2; fi 2>&1 >f; echo ---; cat f", "b\n---\na\n", 0),
        // Order: `>f 2>&1` sends both to f, `2>&1 >f` errors to where the output was.
        (&format!("{say} >f1 2>&1; {say} 2>&1 >f2; echo ---; cat f1; echo ---; cat f2"), "e\n---\no\ne\n---\no\n", 0),
        (&format!("{say} &>f; {say} &>>f; cat f"), "o\ne\no\ne\n", 0),
        // The shell's own messages: not found, builtins, expansions, `time`, traces.
        ("nosuch 2>/dev/null; echo $?", "127\n", 0),
        ("x=$(nosuch); echo \"[$x] $?\"", "nosuch: command not found\n[] 127\n", 0),
        ("cd /missing 2>/dev/null; echo $?; x=$(cd /missing); echo \"[$x]\"", "1\ncd: /missing: no such file or directory\n[]\n", 0),
        ("sh -c 'echo ${u:?gone}' 2>/dev/null; echo $?", "1\n", 0),
        ("x=$( { time true; } 2>&1 ); echo \"$x\" | grep -c real; { time true; } 2>/dev/null; x=$( { time true; } 2>/dev/null ); echo \"[$x]\"", "1\n[]\n", 0),
        ("{ set -x; echo hi; set +x; } 2>t; echo ---; cat t", "hi\n---\n+ echo hi\n+ set +x\n", 0),
        ("x=$(set -x; echo hi); echo \"[$x]\"", "+ echo hi\n[hi]\n", 0),
        ("read -p 'name? ' v 2>/dev/null <<< joe; echo $v", "joe\n", 0),
        // A plain command keeps one stream; one that needs another gets it, declared.
        ("tests child:streams; tests child:streams 2>/dev/null; tests child:streams | cat", "one\nerr\nerr\n", 0),
        ("tests child:streams 2>&1 | cat; x=$(tests child:streams); echo $x", "one\nerr\n", 0),
        // A builtin as a pipeline stage (`sh --builtin`) gets it too.
        ("cd /missing | cat; ls /missing 2>/dev/null | cat; echo ${PIPESTATUS:-ok}", "cd: /missing: no such file or directory\nok\n", 0),
        // A lot of messages into /dev/null, and back to one stream.
        ("tests child:say o e 20000 2>/dev/null | grep -c o", "20000\n", 0),
        ("for i in $(seq 1 3000); do echo e$i >&2; done 2>/dev/null; echo done", "done\n", 0),
        ("tests child:say o e 3 2>&1 | uniq -c | grep -cE .", "6\n", 0),
        // Background jobs.
        (&format!("{say} 2>/dev/null & wait; echo done"), "o\ndone\n", 0),
        // A redirection that fails: its message goes where those before it sent errors.
        ("echo hi 2>/dev/null >/nonexistent/x; echo $?", "1\n", 0),
        ("cd / 2>/dev/null >/nonexistent/y; echo $?", "1\n", 0),
        ("f() { echo in; }; f 2>/dev/null >/nonexistent/x; echo $?", "1\n", 0),
        ("{ echo hi; } 2>/dev/null >/nonexistent/x; echo $?", "1\n", 0),
        ("nosuch 2>/dev/null >/nonexistent/x; echo $?", "1\n", 0),
        ("sh -c 'echo hi' 2>/dev/null </nonexistent/x; echo $?", "1\n", 0),
        ("echo hi >/nonexistent/x 2>/dev/null; echo $?", "sh: /nonexistent/x: no such file or directory\n1\n", 0),
        ("echo hi 2>e3.txt >/nonexistent/x; cat e3.txt", "sh: /nonexistent/x: no such file or directory\n", 0),
        ("x=$(echo hi 2>&1 >/nonexistent/x); echo \"[$x]\"", "[sh: /nonexistent/x: no such file or directory]\n", 0),
        // A fatal error inside `$(...)` ends the substitution only; its text is kept.
        ("echo \"[$(echo hi; ${u:?boom}; echo no)]\"; echo after", "sh: u: boom\n[hi]\nafter\n", 0),
        ("x=$(echo hi; ${u:?boom}); echo \"[$x] $?\"", "sh: u: boom\n[hi] 1\n", 0),
        // Too long for a program, in any position: said so.
        ("a=$(printf '%05000d' 0); /bin/true $a; echo $?; /bin/true $a | cat; /bin/true $a 2>/dev/null; echo $?", "/bin/true: argument list too long (arguments and exported variables: at most 4081 bytes)\n126\n/bin/true: argument list too long (arguments and exported variables: at most 4081 bytes)\n126\n", 0),
    ]
    .iter()
    .map(|(l, w, c)| (cd(l), *w, *c))
    .collect();
    let refs: Vec<(&str, &str, i64)> = cases.iter().map(|(l, w, c)| (l.as_str(), *w, *c)).collect();
    table(&refs);
    // A program started without an error stream: its messages with its output, in order,
    // byte for byte (two tools).
    fs::write(&format!("{d}/f"), "line\n").unwrap();
    let run = |cmd: Command| capture(cmd.current_dir(&d), b"", 1 << 16, deadline(20)).unwrap();
    let c = run(Command::new("/bin/grep").arg("-Q"));
    check_eq!(
        text(&c),
        "grep: unknown option -Q\nusage: grep [-EFGinvrlcqowx] [-e PATTERN]... [PATTERN] [FILE...]\n"
    );
    check_eq!(c.code, 2);
    let c = run(Command::new("/bin/grep").args(["line", "f", "/missing", "f"]));
    let t = text(&c);
    check!(
        t.starts_with("f:line\ngrep: /missing: ")
            && t.ends_with("\nf:line\n")
            && t.lines().count() == 3,
        "grep's message out of order: {:?}",
        t
    );
    let c = run(Command::new("/bin/head").arg("-x"));
    check_eq!(text(&c), "usage: head [-n N | -N] [FILE...]\n");
    check_eq!(c.code, 2);
    // Two streams apart, on one channel (two handles): the channel shows the order of the
    // writes, which is the order the script produced them; a message is one write, a
    // `set -x` loop one write per line.
    for (script, want) in [
        (
            "cd /x; echo a; cd /y; echo b",
            "cd: /x: no such file or directory\na\ncd: /y: no such file or directory\nb\n",
        ),
        ("set -x; echo a; echo b", "+ echo a\na\n+ echo b\nb\n"),
        (
            "for i in 1 2; do echo o$i; echo e$i >&2; done",
            "o1\ne1\no2\ne2\n",
        ),
        ("echo a; head /no/such; echo b", "a\nhead: "),
    ] {
        let (t, _) = one_channel(script);
        check!(t.starts_with(want), "{:?}: {:?}", script, t);
    }
    let (t, _) = one_channel("echo a; head /no/such; echo b");
    check!(t.ends_with("\nb\n") && t.lines().count() == 3, "{:?}", t);
    let (t, writes) = one_channel("set -x; for i in 1 2 3 4 5 6 7 8; do echo $i; done");
    check!(
        t.lines().count() == 16 && writes <= 17,
        "{} writes: {:?}",
        writes,
        t
    );
    // Output only: batched as before (the shell also flushes when it looks for a Ctrl-C).
    let (t, writes) = one_channel("for i in $(seq 1 2000); do echo $i; done");
    check!(
        t.lines().count() == 2000 && writes <= 250,
        "{} writes",
        writes
    );
    // The declaration cannot be forged by arguments, variables or the working directory.
    for c in [
        Command::new("/bin/tests").args(["child:streams", "\x1d", "stderr=1"]),
        Command::new("/bin/tests")
            .arg("child:streams")
            .env("A", "\x1d")
            .env("stderr", "1"),
        Command::new("/bin/tests")
            .arg("child:streams")
            .current_dir("/")
            .env("stderr", "0"),
    ] {
        let c = capture(c, b"", 4096, deadline(10)).unwrap();
        check_eq!(text(&c), "one\n");
    }
    // The room an error stream's declaration needs is kept always: a command fits in every
    // position or in none.
    let fits = |n: usize, err: bool| {
        let mut c = Command::new("/bin/true")
            .env_clear()
            .current_dir("/")
            .arg(&"x".repeat(n));
        if err {
            c = c.stderr(vibe_rt::channel::Channel::create().unwrap().0.into_handle());
        }
        match c.spawn() {
            Ok(p) => p.wait().is_ok(),
            Err(e) => {
                check_eq!(e, vibe_rt::Error::TOO_BIG);
                false
            }
        }
    };
    let room = vibe_rt::process::ARGS_ROOM;
    let max = (room - 64..room).rev().find(|&n| fits(n, false));
    check!(max.is_some_and(|n| fits(n, true) && !fits(n + 1, true) && !fits(n + 1, false)));
    // Syntax: only 0, 1 and 2, and only 2>&1 and >&2.
    expect_start("echo a 3>f", "sh: syntax error: 3> is not supported", 2);
    expect_start("echo a 2>&3", "sh: syntax error: of N>&M", 2);
    // Ctrl-C while a stage writes to an error stream nobody reads.
    let mut s = Session::spawn(Command::new(SH).env("TERM", "dumb"), Some(WS)).unwrap();
    let mut acc = Vec::new();
    until(&mut s, &mut acc, "$ ");
    for line in [
        "sh -c 'while :; do echo eeeeeeeeeeeeeeee >&2; done' 2>&1 >/dev/null | sleep 100",
        "{ while :; do echo eeeeeeee >&2; done; } 2>&1 >/dev/null | sleep 100",
        "tests child:say o eeeeeeeeeeeeeeee 100000000 2>&1 >/dev/null | sleep 100",
    ] {
        s.send(format!("{line}; echo never\r").as_bytes());
        vibe_rt::time::sleep(Duration::from_millis(300));
        let t = Instant::now();
        s.interrupt();
        until(&mut s, &mut acc, "^C\n");
        // The job is over at the prompt (input sent before it is type-ahead, dropped).
        until(&mut s, &mut acc, "$ ");
        let took = t.elapsed();
        s.send(b"echo st=$?\r");
        until(&mut s, &mut acc, "st=130\n");
        println!(
            "  ctrl-c, unread error stream: {:?}: {} us",
            line,
            took.as_micros()
        );
        // A child shell's declared error stream is its own: at most its 2 s.
        check!(
            took < Duration::from_secs(3),
            "{:?} took {:?} to stop",
            line,
            took
        );
    }
    s.close_input();
    check_eq!(s.wait().unwrap(), 0);
    let _ = fs::remove_dir_all(&d);
}

/// `sh -c script` with its output and error stream apart but on one channel (two handles):
/// what came out, in the order it was written, and the number of writes.
fn one_channel(script: &str) -> (String, usize) {
    use vibe_rt::channel::Channel;
    let (r, w) = Channel::create().unwrap();
    let e = w.as_handle().duplicate(vibe_rt::abi::rights::SAME).unwrap();
    let (in_w, in_r) = Channel::create().unwrap();
    drop(in_w);
    let p = Command::new(SH)
        .arg("-c")
        .arg(script)
        .handle(in_r.into_handle())
        .handle(w.into_handle())
        .stderr(e)
        .spawn()
        .unwrap();
    let mut all = Vec::new();
    let mut writes = 0;
    let mut buf = Vec::new();
    loop {
        match r.read(&mut buf, &mut Vec::new()) {
            Ok(()) => {
                all.extend_from_slice(&buf);
                writes += 1;
            }
            Err(vibe_rt::Error::SHOULD_WAIT) => {
                let sig = signals::READABLE | signals::PEER_CLOSED;
                if r.as_handle().wait(sig, deadline(20)).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = p.wait_deadline(deadline(5));
    (String::from_utf8_lossy(&all).into_owned(), writes)
}

/// Mean time of `sh -c line` over `n` runs, in microseconds.
fn startup(line: &str, n: u32) -> u64 {
    let t = Instant::now();
    for _ in 0..n {
        let c = capture(
            Command::new(SH).arg("-c").arg(line),
            b"",
            1 << 16,
            deadline(10),
        )
        .unwrap();
        check!(c.code == 0 && !c.timed_out, "{line}: {}", c.code);
    }
    (t.elapsed().as_micros() / n as u128) as u64
}

fn timed(line: &str, want: &str) -> u64 {
    let t = Instant::now();
    let c = sh(line);
    let us = t.elapsed().as_micros() as u64;
    check!(
        text(&c) == want && c.code == 0,
        "{line}: {:?} {}",
        text(&c),
        c.code
    );
    us
}

fn bench() {
    let n = 200;
    println!("bench shell_startup_true: {} us", startup("true", n));
    println!("bench shell_startup_echo: {} us", startup("echo x", n));
    let us = timed(
        "i=0; while [ $i -lt 1000000 ]; do i=$((i+1)); done; echo $i",
        "1000000\n",
    );
    println!(
        "bench shell_loop_1M: {} ms ({} ns per iteration)",
        us / 1000,
        us / 1000
    );
    let us = timed(
        "i=0; while [ $i -lt 10000 ]; do echo $i | read x; i=$((i+1)); done; echo $x",
        "9999\n",
    );
    println!(
        "bench shell_builtin_pipeline_10k: {} ms ({} us each)",
        us / 1000,
        us / 10000
    );
    let us = timed(
        "i=0; while [ $i -lt 10000 ]; do x=$(echo $i); i=$((i+1)); done; echo $x",
        "9999\n",
    );
    println!(
        "bench shell_subst_10k: {} ms ({} us each)",
        us / 1000,
        us / 10000
    );
    let us = timed(
        "f() { r=$(($1+1)); }; i=0; while [ $i -lt 100000 ]; do f $i; i=$r; done; echo $i",
        "100000\n",
    );
    println!(
        "bench shell_function_100k: {} ms ({} ns each)",
        us / 1000,
        us * 10 / 1000
    );
}
