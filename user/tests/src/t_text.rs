//! The text tools end to end through `sh -c`, on real files and pipes: `sort`, `uniq`,
//! `cut`, `tr`, `sed` (also `-i`), `diff`, `patch` (also refusing `../x`), `grep -E` and its
//! new options; binary input, a pathological regex under a time bound, input limits.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::fs;
use vibe_rt::process::Command;
use vibe_rt::session::{Capture, capture};
use vibe_rt::time::{Duration, Instant};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "text::sort_uniq",
        f: sort_uniq,
    },
    Test {
        name: "text::cut_tr",
        f: cut_tr,
    },
    Test {
        name: "text::sed",
        f: sed,
    },
    Test {
        name: "text::sed_in_place",
        f: sed_in_place,
    },
    Test {
        name: "text::diff",
        f: diff,
    },
    Test {
        name: "text::patch",
        f: patch,
    },
    Test {
        name: "text::patch_refuses_escapes",
        f: patch_refuses_escapes,
    },
    Test {
        name: "text::grep_regex",
        f: grep_regex,
    },
    Test {
        name: "text::pathological_regex",
        f: pathological_regex,
    },
    Test {
        name: "text::binary_input",
        f: binary_input,
    },
    Test {
        name: "text::input_limits",
        f: input_limits,
    },
];

fn sh_for(line: &str, secs: u64) -> Capture {
    let c = capture(
        Command::new("/bin/sh").arg("-c").arg(line),
        b"",
        16 << 20,
        Some(Instant::after(Duration::from_secs(secs))),
    )
    .unwrap();
    check!(!c.timed_out, "sh -c {:?} timed out", line);
    c
}

fn sh(line: &str) -> Capture {
    sh_for(line, 30)
}

fn text(c: &Capture) -> &str {
    core::str::from_utf8(&c.output).unwrap_or("<not utf-8>")
}

/// `sh -c "cd DIR; line"` prints `want` and exits with `code`.
fn expect(dir: &str, line: &str, want: &str, code: i64) {
    let full = format!("cd {dir}; {line}");
    let c = sh(&full);
    check!(
        text(&c) == want && c.code == code,
        "sh -c {:?}: got {:?} (exit {}), want {:?} (exit {})",
        line,
        text(&c),
        c.code,
        want,
        code
    );
}

fn scratch(name: &str) -> String {
    let d = format!("/data/texttest-{name}");
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn put(dir: &str, name: &str, data: &[u8]) {
    fs::write(&format!("{dir}/{name}"), data).unwrap();
}

fn get(dir: &str, name: &str) -> Vec<u8> {
    fs::read(&format!("{dir}/{name}")).unwrap_or_default()
}

fn names(dir: &str) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.name)
        .collect();
    v.sort_unstable();
    v
}

fn sort_uniq() {
    let d = scratch("sort");
    put(&d, "f", b"pear 3\napple 10\nfig 2\napple 10\nBanana 7\n");
    expect(
        &d,
        "sort f",
        "Banana 7\napple 10\napple 10\nfig 2\npear 3\n",
        0,
    );
    expect(&d, "sort -u f", "Banana 7\napple 10\nfig 2\npear 3\n", 0);
    expect(&d, "sort -f f | head -1", "apple 10\n", 0);
    expect(&d, "sort -r f | head -2", "pear 3\nfig 2\n", 0);
    expect(
        &d,
        "sort -k2 -n f | cut -d' ' -f1",
        "fig\npear\nBanana\napple\napple\n",
        0,
    );
    expect(&d, "sort -k2,2nr f | head -1", "apple 10\n", 0);
    put(&d, "csv", b"b,2\na,2\nc,1\n");
    // Stable: equal keys keep their order.
    expect(&d, "sort -t, -k2,2 csv", "c,1\nb,2\na,2\n", 0);
    expect(&d, "cat csv | sort -t , -k 1,1", "a,2\nb,2\nc,1\n", 0);
    expect(&d, "sort nope", "sort: nope: NOT_FOUND\n", 2);
    expect(
        &d,
        "sort -k0 f",
        "sort: 0: field and character numbers start at 1\n",
        2,
    );
    // Several files, the last line of one without a newline.
    put(&d, "g", b"z\ny");
    expect(&d, "sort g csv", "a,2\nb,2\nc,1\ny\nz\n", 0);
    // uniq
    put(&d, "u", b"a\na\nb\nA\na\nc\nc\n");
    expect(&d, "uniq u", "a\nb\nA\na\nc\n", 0);
    expect(
        &d,
        "uniq -c u",
        "      2 a\n      1 b\n      1 A\n      1 a\n      2 c\n",
        0,
    );
    expect(&d, "uniq -d u", "a\nc\n", 0);
    expect(&d, "uniq -u u", "b\nA\na\n", 0);
    expect(&d, "uniq -i u", "a\nb\nA\nc\n", 0);
    expect(
        &d,
        "sort u | uniq -c | sort -rn | head -1",
        "      3 a\n",
        0,
    );
    let _ = fs::remove_dir_all(&d);
}

fn cut_tr() {
    let d = scratch("cut");
    put(
        &d,
        "p",
        b"root:x:0:0:/root\nuser:x:1000:1000:/home/user\nnodelim\n",
    );
    expect(&d, "cut -d: -f1,3 p", "root:0\nuser:1000\nnodelim\n", 0);
    expect(
        &d,
        "cut -d : -f 3- -s p",
        "0:0:/root\n1000:1000:/home/user\n",
        0,
    );
    expect(&d, "cut -c1-4 p", "root\nuser\nnode\n", 0);
    expect(&d, "echo héllo | cut -c2", "é\n", 0);
    expect(&d, "echo héllo | cut -b1-2 | wc -c", "      3\n", 0);
    expect(&d, "echo a b c | cut -d' ' -f2 --complement", "a c\n", 0);
    expect(&d, "cut -f1-3,2 p | head -1", "root:x:0:0:/root\n", 0);
    expect(
        &d,
        "cut p",
        "usage: cut -b LIST | -c LIST | -f LIST [-d DELIM] [-s] [--complement] [FILE...]\n",
        1,
    );
    expect(
        &d,
        "cut -f 0 p",
        "cut: 0: positions are numbered from 1\n",
        1,
    );
    // tr
    expect(&d, "echo Hello World | tr a-z A-Z", "HELLO WORLD\n", 0);
    expect(
        &d,
        "echo Hello World | tr '[:upper:]' '[:lower:]'",
        "hello world\n",
        0,
    );
    expect(&d, "echo 'a1b22c333' | tr -d 0-9", "abc\n", 0);
    expect(&d, "echo 'a   b    c' | tr -s ' '", "a b c\n", 0);
    expect(
        &d,
        "echo 'one, two;  three' | tr -cs '[:alpha:]' '\\n'",
        "one\ntwo\nthree\n",
        0,
    );
    expect(&d, "echo café | tr é e", "cafe\n", 0);
    expect(&d, "cat p | tr : '\\t' | cut -f2 | head -1", "x\n", 0);
    expect(
        &d,
        "echo x | tr a",
        "tr: missing SET2 (or use -d / -s)\n",
        1,
    );
    let _ = fs::remove_dir_all(&d);
}

fn sed() {
    let d = scratch("sed");
    put(&d, "n", b"1\n2\n3\n4\n5\n");
    put(&d, "t", b"hello world\nfoo bar\nhello again\n");
    expect(
        &d,
        "sed s/hello/bye/ t",
        "bye world\nfoo bar\nbye again\n",
        0,
    );
    expect(&d, "sed -n /foo/p t", "foo bar\n", 0);
    expect(&d, "sed -n 2,4p n", "2\n3\n4\n", 0);
    expect(&d, "sed '$d' n | tail -1", "4\n", 0);
    expect(&d, "sed -n '/2/,/4/!p' n", "1\n5\n", 0);
    expect(
        &d,
        "sed 's/\\(hello\\) \\(.*\\)/\\2 \\1/' t | head -1",
        "world hello\n",
        0,
    );
    expect(
        &d,
        "sed -E 's/(\\w+) (\\w+)/\\2 \\1/' t | tail -1",
        "again hello\n",
        0,
    );
    expect(&d, "sed -E 's/o+/0/g' t | head -1", "hell0 w0rld\n", 0);
    expect(
        &d,
        "cat t | sed -e 's/o/O/2' -e 2d",
        "hello wOrld\nhello again\n",
        0,
    );
    expect(&d, "sed '1i\\\nstart' n | head -2", "start\n1\n", 0);
    expect(&d, "sed '$a end' n | tail -2", "5\nend\n", 0);
    expect(&d, "sed '2,4c gone' n", "1\ngone\n5\n", 0);
    expect(&d, "sed 'y/abc/xyz/' t | tail -1", "hello xgxin\n", 0);
    expect(&d, "sed -n '$=' n", "5\n", 0);
    expect(&d, "sed 3q n", "1\n2\n3\n", 0);
    expect(&d, "sed 2q7 n", "1\n2\n", 7);
    expect(&d, "sed -n '/[24]/{s/$/!/;p}' n", "2!\n4!\n", 0);
    expect(&d, "sed 'n;d' n", "1\n3\n5\n", 0);
    expect(
        &d,
        "sed '0,/hello/s//HI/' t",
        "HI world\nfoo bar\nhello again\n",
        0,
    );
    // Several files are one stream; errors.
    expect(&d, "sed -n '$p' n t", "hello again\n", 0);
    expect(
        &d,
        "sed 's/a/b' n",
        "sed: -e expression, char 5: unterminated `s' command\n",
        1,
    );
    expect(
        &d,
        "sed h n",
        "sed: -e expression, char 1: command `h' is not supported\n",
        1,
    );
    expect(&d, "sed p nope", "sed: can't read nope: NOT_FOUND\n", 2);
    let _ = fs::remove_dir_all(&d);
}

fn sed_in_place() {
    let d = scratch("sedi");
    put(&d, "a.txt", b"one\ntwo\nthree");
    put(&d, "b.txt", b"two\ntwo\n");
    expect(&d, "sed -i s/two/2/ a.txt b.txt", "", 0);
    check_eq!(get(&d, "a.txt"), b"one\n2\nthree".to_vec());
    check_eq!(get(&d, "b.txt"), b"2\n2\n".to_vec());
    // Line numbers and `$` are per file.
    expect(&d, "sed -i '1d;$s/$/ (end)/' a.txt b.txt", "", 0);
    check_eq!(get(&d, "a.txt"), b"2\nthree (end)".to_vec());
    check_eq!(get(&d, "b.txt"), b"2 (end)\n".to_vec());
    // A backup suffix; no temporary file left behind.
    expect(&d, "sed -i.bak s/2/two/ b.txt", "", 0);
    check_eq!(get(&d, "b.txt.bak"), b"2 (end)\n".to_vec());
    check_eq!(get(&d, "b.txt"), b"two (end)\n".to_vec());
    check_eq!(names(&d), ["a.txt", "b.txt", "b.txt.bak"]);
    // A bad script changes nothing.
    expect(
        &d,
        "sed -i 's/x/' a.txt",
        "sed: -e expression, char 4: unterminated `s' command\n",
        1,
    );
    check_eq!(get(&d, "a.txt"), b"2\nthree (end)".to_vec());
    expect(&d, "sed -i p", "sed: -i needs files to edit\n", 1);
    let _ = fs::remove_dir_all(&d);
}

fn diff() {
    let d = scratch("diff");
    put(&d, "a", b"one\ntwo\nthree\nfour\n");
    put(&d, "b", b"one\n2\nthree\nfour\nfive");
    expect(&d, "diff a a", "", 0);
    expect(
        &d,
        "diff a b",
        "--- a\n+++ b\n@@ -1,4 +1,5 @@\n one\n-two\n+2\n three\n four\n+five\n\\ No newline at end of file\n",
        1,
    );
    expect(&d, "diff -q a b", "Files a and b differ\n", 1);
    expect(
        &d,
        "diff -U0 a b | head -3",
        "--- a\n+++ b\n@@ -2 +2 @@\n",
        0,
    );
    expect(
        &d,
        "cat b | diff a - | tail -1",
        "\\ No newline at end of file\n",
        0,
    );
    expect(&d, "diff a nope", "diff: nope: NOT_FOUND\n", 2);
    fs::write(&format!("{d}/bin1"), b"x\0y").unwrap();
    fs::write(&format!("{d}/bin2"), b"x\0z").unwrap();
    expect(
        &d,
        "diff bin1 bin2",
        "Binary files bin1 and bin2 differ\n",
        1,
    );
    // Directories.
    fs::create_dir_all(&format!("{d}/x/sub")).unwrap();
    fs::create_dir_all(&format!("{d}/y/sub")).unwrap();
    put(&d, "x/same", b"s\n");
    put(&d, "y/same", b"s\n");
    put(&d, "x/sub/f", b"1\n");
    put(&d, "y/sub/f", b"2\n");
    put(&d, "x/onlyx", b"");
    expect(
        &d,
        "diff -r x y",
        "Only in x: onlyx\ndiff -u x/sub/f y/sub/f\n--- x/sub/f\n+++ y/sub/f\n@@ -1 +1 @@\n-1\n+2\n",
        1,
    );
    expect(
        &d,
        "diff x y",
        "Only in x: onlyx\nCommon subdirectories: x/sub and y/sub\n",
        1,
    );
    let _ = fs::remove_dir_all(&d);
}

fn patch() {
    let d = scratch("patch");
    let lines: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    let changed = lines
        .replace("line 5\n", "line five\n")
        .replace("line 30\n", "line thirty\nextra\n");
    put(&d, "f.txt", lines.as_bytes());
    put(&d, "new.txt", changed.as_bytes());
    // diff | patch round trip (names: base names, no -p).
    expect(&d, "diff -u f.txt new.txt > d.diff; echo $?", "1\n", 0);
    expect(
        &d,
        "patch --dry-run f.txt < d.diff",
        "checking file f.txt\n",
        0,
    );
    check_eq!(get(&d, "f.txt"), lines.as_bytes().to_vec());
    expect(&d, "patch f.txt < d.diff", "patching file f.txt\n", 0);
    check_eq!(get(&d, "f.txt"), changed.as_bytes().to_vec());
    // Applying again fails, leaves the file alone and says why; -R undoes it.
    let c = sh(&format!("cd {d}; patch f.txt < d.diff"));
    check!(
        c.code == 1 && text(&c).contains("hunk #1 FAILED") && text(&c).contains("already there"),
        "{:?}",
        text(&c)
    );
    check_eq!(get(&d, "f.txt"), changed.as_bytes().to_vec());
    expect(&d, "patch -R f.txt < d.diff", "patching file f.txt\n", 0);
    check_eq!(get(&d, "f.txt"), lines.as_bytes().to_vec());
    // A git-style multi-file diff with -p1: an offset, a created file, a deleted file.
    let shifted = format!("added on top\n{lines}");
    put(&d, "f.txt", shifted.as_bytes());
    put(&d, "gone.txt", b"bye\n");
    let mut git = String::from("diff --git a/f.txt b/f.txt\nindex 0..1 100644\n");
    let body = core::str::from_utf8(&get(&d, "d.diff"))
        .unwrap()
        .replace("--- f.txt\n+++ new.txt\n", "--- a/f.txt\n+++ b/f.txt\n");
    git.push_str(&body);
    git.push_str("--- /dev/null\n+++ b/dir/made.txt\n@@ -0,0 +1,2 @@\n+made\n+here\n");
    git.push_str("--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n");
    put(&d, "g.diff", git.as_bytes());
    expect(
        &d,
        "patch -p1 < g.diff",
        "patching file f.txt\nHunk #1 succeeded at 3 (offset 1 line).\nHunk #2 succeeded at 28 (offset 1 line).\npatching file dir/made.txt\npatching file gone.txt\n",
        0,
    );
    check_eq!(
        get(&d, "f.txt"),
        format!("added on top\n{changed}").into_bytes()
    );
    check_eq!(get(&d, "dir/made.txt"), b"made\nhere\n".to_vec());
    check!(fs::metadata(&format!("{d}/gone.txt")).is_err());
    // A file whose second hunk fails is not touched at all; others still are.
    put(&d, "f.txt", lines.replace("line 29\n", "LINE\n").as_bytes());
    let c = sh(&format!("cd {d}; patch f.txt < d.diff"));
    check!(
        c.code == 1 && text(&c).contains("hunk #2 FAILED"),
        "{:?}",
        text(&c)
    );
    check_eq!(
        get(&d, "f.txt"),
        lines.replace("line 29\n", "LINE\n").into_bytes()
    );
    // No temporary files left behind.
    check_eq!(names(&d), ["d.diff", "dir", "f.txt", "g.diff", "new.txt"]);
    expect(
        &d,
        "echo nothing | patch",
        "patch: no unified diff found in the input\n",
        2,
    );
    expect(
        &d,
        "echo x | patch -i nope",
        "patch: reading the patch: NOT_FOUND\n",
        2,
    );
    let _ = fs::remove_dir_all(&d);
}

fn patch_refuses_escapes() {
    let d = scratch("patchesc");
    fs::create_dir_all(&format!("{d}/w")).unwrap();
    let outside = format!("{d}/x");
    let evil = "--- /dev/null\n+++ ../x\n@@ -0,0 +1 @@\n+owned\n";
    put(&d, "evil.diff", evil.as_bytes());
    let c = sh(&format!("cd {d}/w; patch -p0 < ../evil.diff"));
    check!(
        c.code == 1 && text(&c).contains("refusing ../x") && text(&c).contains(".."),
        "{:?} {}",
        text(&c),
        c.code
    );
    check!(fs::metadata(&outside).is_err(), "../x was written");
    // Absolute names, and `..` reached after -p stripping.
    put(
        &d,
        "abs.diff",
        b"--- /dev/null\n+++ /data/texttest-patchesc/y\n@@ -0,0 +1 @@\n+owned\n",
    );
    let c = sh(&format!("cd {d}/w; patch -p0 < ../abs.diff"));
    check!(
        c.code == 1 && text(&c).contains("absolute"),
        "{:?}",
        text(&c)
    );
    check!(fs::metadata(&format!("{d}/y")).is_err());
    put(
        &d,
        "dd.diff",
        b"--- a/../../x\n+++ b/../../x\n@@ -1 +1 @@\n-a\n+b\n",
    );
    let c = sh(&format!("cd {d}/w; patch -p1 < ../dd.diff"));
    check!(c.code == 1 && text(&c).contains(".."), "{:?}", text(&c));
    // Without -p only the base name is used: it stays inside.
    let c = sh(&format!("cd {d}/w; patch < ../evil.diff"));
    check_eq!(c.code, 0);
    check_eq!(get(&d, "w/x"), b"owned\n".to_vec());
    check!(fs::metadata(&outside).is_err());
    let _ = fs::remove_dir_all(&d);
}

fn grep_regex() {
    let d = scratch("grep");
    put(
        &d,
        "f",
        b"error: disk 42 full\nwarning: cpu\nError 7\nok\nfoo.bar\nfooxbar\n",
    );
    expect(&d, "grep -E 'err(or)?' f", "error: disk 42 full\n", 0);
    expect(&d, "grep -Ei '^err' f", "error: disk 42 full\nError 7\n", 0);
    expect(&d, "grep -E '[0-9]+' -o f", "42\n7\n", 0);
    expect(
        &d,
        "grep -En '\\d' f",
        "1:error: disk 42 full\n3:Error 7\n",
        0,
    );
    expect(&d, "grep -c -E 'o' f", "5\n", 0);
    expect(&d, "grep -q warning f; echo $?", "0\n", 0);
    expect(&d, "grep -q nothing f; echo $?", "1\n", 0);
    expect(&d, "grep -e ok -e cpu f", "warning: cpu\nok\n", 0);
    expect(&d, "grep -E -e '^ok$' -e '^E' f", "Error 7\nok\n", 0);
    expect(&d, "grep -w ok f", "ok\n", 0);
    expect(&d, "grep -w -o -E 'f[a-z]+' f", "full\nfoo\nfooxbar\n", 0);
    expect(&d, "grep -x -E 'ok|cpu' f", "ok\n", 0);
    // The default stays a fixed string: `.` is a dot.
    expect(&d, "grep foo.bar f", "foo.bar\n", 0);
    expect(&d, "grep -E foo.bar f", "foo.bar\nfooxbar\n", 0);
    expect(
        &d,
        "grep -G 'foo\\(x\\|\\.\\)bar' f",
        "foo.bar\nfooxbar\n",
        0,
    );
    expect(&d, "grep -cv -E 'o' f", "1\n", 0);
    expect(
        &d,
        "grep -E 'a(' f",
        "grep: bad pattern: unmatched ( or \\( at offset 1\n",
        2,
    );
    expect(
        &d,
        "grep -E 'x{2000}' f",
        "grep: bad pattern: repetition count above 1000 at offset 5\n",
        2,
    );
    expect(
        &d,
        "cat f | grep -E -o 'o+' | uniq -c | head -1",
        "      3 o\n",
        0,
    );
    let _ = fs::remove_dir_all(&d);
}

fn pathological_regex() {
    let d = scratch("patho");
    let mut line = alloc::vec![b'a'; 100_000];
    line.push(b'\n');
    put(&d, "a", &line);
    let t0 = Instant::now();
    expect(&d, "grep -cE '(a*)*b' a", "0\n", 1);
    expect(&d, "grep -cE '(a|aa)+$' a", "1\n", 0);
    expect(&d, "grep -cE '((a{1,4}){1,4}){1,4}b' a", "0\n", 1);
    expect(&d, "sed -E 's/(a*)*b/x/g' a | wc -c", "  100001\n", 0);
    let ms = t0.elapsed().as_millis();
    // Linear: each run is ~10^6 VM steps; backtracking would never finish.
    check!(ms < 20_000, "pathological patterns took {} ms", ms);
    vibe_rt::println!("  pathological regexes over 100 KB: {} ms", ms);
    let _ = fs::remove_dir_all(&d);
}

fn binary_input() {
    let d = scratch("bin");
    let mut data: Vec<u8> = (0..=255u8).collect();
    data.extend_from_slice(b"\n\xC3\n\xF0\x9F\x98\n\xFF\xFE\n\x00\x00\n");
    data.extend_from_slice(&(0..=255u8).rev().collect::<Vec<u8>>());
    put(&d, "b", &data);
    for cmd in [
        "sort b",
        "sort -n b",
        "sort -f -k2 -t x b",
        "uniq -c b",
        "cut -c2-5 b",
        "cut -b3 b",
        "cut -d x -f2 b",
        "tr -d '[:alpha:]' < b",
        "tr -cs a-z '\\n' < b",
        "tr '\\000-\\377' x < b",
        "sed -E 's/./X/g' b",
        "sed 'y/a/b/' b",
        "sed -n '/\\x/p' b",
        "grep -E -o '[[:alpha:]]+' b",
        "grep -c -E '.' b",
        "grep -a b",
        "diff b b",
        "cp b c; sed -i s/a/b/ c; diff -q b c",
        "diff -u b /dev/null",
        "patch b < b",
    ] {
        let c = sh(&format!("cd {d}; {cmd}"));
        check!(
            c.code < 128 && !text_lossy(&c).contains("panic"),
            "{} -> exit {}: {:?}",
            cmd,
            c.code,
            text_lossy(&c)
        );
    }
    let _ = fs::remove_dir_all(&d);
}

fn text_lossy(c: &Capture) -> String {
    String::from_utf8_lossy(&c.output).into_owned()
}

fn input_limits() {
    // An endless producer: sort and diff stop at their limit with a message, not a crash.
    let t0 = Instant::now();
    let c = sh_for("tests child:yes 0 | sort", 120);
    check!(
        c.code == 2 && text(&c).contains("larger than 64 MiB"),
        "{} {:?}",
        c.code,
        text(&c)
    );
    let sort_ms = t0.elapsed().as_millis();
    let t0 = Instant::now();
    let c = sh_for("tests child:yes 0 | diff - /bin/sh", 120);
    check!(
        c.code == 2 && text(&c).contains("larger than 32 MiB"),
        "{} {:?}",
        c.code,
        text(&c)
    );
    vibe_rt::println!(
        "  endless input refused: sort {} ms, diff {} ms",
        sort_ms,
        t0.elapsed().as_millis()
    );
}
