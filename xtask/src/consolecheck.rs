//! What only the host can check about the serial console: the console tests' lines arrived
//! whole, once and in order, kernel lines and userspace bytes in the order they were queued
//! (`user/tests/src/t_console.rs`, `kernel/src/console/tests.rs`). Each test line carries its
//! source and number and a payload derived from them (`payload`, the guest's rule).

use std::collections::HashMap;

fn payload(t: usize, seq: usize) -> String {
    (0..48)
        .map(|i| (b'a' + ((t * 31 + seq * 7 + i) % 26) as u8) as char)
        .collect()
}

/// The text of a kernel log line (after its `[    s.us LC] ` header).
fn kernel_text(l: &str) -> Option<&str> {
    let rest = l.strip_prefix('[')?;
    let (_, text) = rest.split_once("] ")?;
    Some(text)
}

/// Problems found in the serial output `lines` (none when the tests did not run). `whole_suite`:
/// the userspace suite was not filtered, so its console test must have run if the suite passed.
pub fn problems(lines: &[String], whole_suite: bool) -> Vec<String> {
    let mut p = Vec::new();
    fill(lines, whole_suite, &mut p);
    flood(lines, &mut p);
    irqflood(lines, &mut p);
    p
}

/// `console::full_ring_at_power_off`: 320 lines queued just before the power off, then the
/// kernel's power-off line. Required once the whole userspace suite reported its result (it
/// prints that after the test).
fn fill(lines: &[String], whole_suite: bool, p: &mut Vec<String>) {
    let mut next = 0;
    let mut end = None;
    for (i, l) in lines.iter().enumerate() {
        if let Some(rest) = l.strip_prefix("CONSOLE-FILL ") {
            if rest == "END 320" {
                end = Some(i);
            } else if end.is_some() || *l != format!("CONSOLE-FILL {next:05} {}", payload(1, next))
            {
                p.push(format!("console fill: line {next} expected, got {l:?}"));
                return;
            } else {
                next += 1;
            }
        } else if l.contains("CONSOLE-FILL") {
            p.push(format!("console fill: damaged line {l:?}"));
            return;
        }
    }
    match end {
        None if next == 0 => {
            if whole_suite && lines.iter().any(|l| l.starts_with("VIBEOS-UTEST: PASS")) {
                p.push("console fill: the userspace suite passed without its lines".into());
            }
        }
        None => p.push(format!(
            "console fill: {next} lines, then nothing (lost at power off?)"
        )),
        Some(_) if next != 320 => p.push(format!("console fill: {next} lines of 320")),
        Some(e) => {
            if !lines[e..]
                .iter()
                .any(|l| kernel_text(l).is_some_and(|t| t.starts_with("proc: power off")))
            {
                p.push("console fill: the kernel's power-off line is not after the fill".into());
            }
        }
    }
}

/// `kernel_lines_from_every_cpu_during_a_full_ring`: per attempt, kernel lines from each thread
/// and user lines each numbered in order, every marker after the user line it follows.
fn flood(lines: &[String], p: &mut Vec<String>) {
    let mut kernel: HashMap<(usize, usize), usize> = HashMap::new();
    let mut user: HashMap<usize, usize> = HashMap::new();
    for l in lines {
        if let Some(rest) = l.strip_prefix("console-uflood ") {
            let f: Vec<&str> = rest.split(' ').collect();
            let (a, seq) = match (f.first(), f.get(1)) {
                (Some(a), Some(s)) => (a.parse().unwrap_or(usize::MAX), s.parse().unwrap_or(0)),
                _ => (usize::MAX, 0),
            };
            let next = user.entry(a).or_insert(0);
            if *l != format!("console-uflood {a} {:05} {}", *next, payload(99, *next))
                || seq != *next
            {
                p.push(format!(
                    "console flood: user line {next} of attempt {a} expected, got {l:?}"
                ));
                return;
            }
            *next += 1;
        } else if let Some(t) = kernel_text(l).and_then(|t| t.strip_prefix("console-flood ")) {
            let f: Vec<usize> = t
                .split(' ')
                .take(3)
                .map(|x| x.parse().unwrap_or(usize::MAX))
                .collect();
            let (a, th) = (f[0], f.get(1).copied().unwrap_or(usize::MAX));
            let next = kernel.entry((a, th)).or_insert(0);
            if t != format!("{a} {th} {:04} {}", *next, payload(th, *next)) {
                p.push(format!(
                    "console flood: kernel line {next} of thread {th} expected, got {l:?}"
                ));
                return;
            }
            *next += 1;
        } else if let Some(t) = kernel_text(l).and_then(|t| t.strip_prefix("console-mark ")) {
            let f: Vec<usize> = t
                .split(' ')
                .map(|x| x.parse().unwrap_or(usize::MAX))
                .collect();
            let (a, seq) = (f[0], f.get(1).copied().unwrap_or(usize::MAX));
            if user.get(&a).copied() != Some(seq + 1) {
                p.push(format!(
                    "console flood: marker after user line {seq} came after {:?} user lines",
                    user.get(&a)
                ));
                return;
            }
        } else if let Some(s) = l.strip_prefix("console flood ") {
            // `A: T threads x N kernel lines, U user lines; ...`
            let n: Vec<usize> = s
                .split(|c: char| !c.is_ascii_digit())
                .filter(|x| !x.is_empty())
                .take(4)
                .map(|x| x.parse().unwrap_or(0))
                .collect();
            if n.len() < 4 {
                p.push(format!("console flood: bad summary {l:?}"));
                return;
            }
            let (a, threads, per, u) = (n[0], n[1], n[2], n[3]);
            for th in 0..threads {
                let got = kernel.get(&(a, th)).copied().unwrap_or(0);
                if got != per {
                    p.push(format!(
                        "console flood: attempt {a} thread {th}: {got} lines of {per}"
                    ));
                }
            }
            if user.get(&a).copied().unwrap_or(0) != u {
                p.push(format!(
                    "console flood: attempt {a}: {:?} user lines of {u}",
                    user.get(&a)
                ));
            }
        } else if l.contains("console-flood")
            || l.contains("console-uflood")
            || l.contains("console-mark")
        {
            p.push(format!("console flood: damaged line {l:?}"));
            return;
        }
    }
}

/// `kernel_lines_dropped_in_irq_context_are_counted_and_reported`: per attempt (each ends with
/// its summary), the lines that were not dropped, in order, and the count of the others reported
/// after the first of them.
fn irqflood(lines: &[String], p: &mut Vec<String>) {
    let mut last: Option<usize> = None;
    let mut seen = 0;
    let mut reported = None;
    for l in lines {
        let text = kernel_text(l);
        if let Some(t) = text.and_then(|t| t.strip_prefix("console-irqflood ")) {
            let seq: usize = t
                .split(' ')
                .next()
                .and_then(|x| x.parse().ok())
                .unwrap_or(usize::MAX);
            if last.is_some_and(|x| seq <= x) || t != format!("{seq:04} {}", payload(77, seq)) {
                p.push(format!("console irqflood: damaged or out of order {l:?}"));
                return;
            }
            last = Some(seq);
            seen += 1;
        } else if let Some(t) = text.and_then(|t| t.strip_prefix("console: ")) {
            // Reports may come between the lines too (the drain thread reports as soon as
            // there is room, from another CPU).
            if seen > 0
                && let Some(n) = t.split(' ').next().and_then(|x| x.parse::<usize>().ok())
            {
                reported = Some(reported.unwrap_or(0) + n);
            }
        } else if let Some(s) = l.strip_prefix("console irqflood: ") {
            // `L lines, D dropped`
            let n: Vec<usize> = s
                .split(|c: char| !c.is_ascii_digit())
                .filter(|x| !x.is_empty())
                .map(|x| x.parse().unwrap_or(0))
                .collect();
            let (total, dropped) = (
                n.first().copied().unwrap_or(0),
                n.get(1).copied().unwrap_or(0),
            );
            if seen + dropped != total {
                p.push(format!(
                    "console irqflood: {seen} lines arrived, {dropped} dropped, of {total}"
                ));
            }
            if reported != Some(dropped) {
                p.push(format!(
                    "console irqflood: {dropped} dropped, reported {reported:?}"
                ));
            }
            (last, seen, reported) = (None, 0, None);
        } else if l.contains("console-irqflood") {
            p.push(format!("console irqflood: damaged line {l:?}"));
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problems_all(lines: &[String]) -> Vec<String> {
        problems(lines, true)
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn fill_in_order_passes_and_a_gap_fails() {
        let mut ok: Vec<String> = (0..320)
            .map(|n| format!("CONSOLE-FILL {n:05} {}", payload(1, n)))
            .collect();
        ok.push("CONSOLE-FILL END 320".into());
        ok.push("[   3.1 I0] proc: power off requested by pid 1 'init'".into());
        assert!(problems_all(&ok).is_empty(), "{:?}", problems_all(&ok));
        let mut gap = ok.clone();
        gap.remove(100);
        assert!(!problems_all(&gap).is_empty());
        let mut cut = ok.clone();
        cut[5].truncate(30);
        assert!(!problems_all(&cut).is_empty());
        let lost = ok[..200].to_vec();
        assert!(!problems_all(&lost).is_empty());
        // All of it lost, the suite's verdict through.
        let none = s(&["VIBEOS-UTEST: PASS (99/99) in 1000 ms"]);
        assert!(!problems_all(&none).is_empty());
        assert!(problems(&none, false).is_empty());
        assert!(problems_all(&[]).is_empty());
    }

    #[test]
    fn flood_checks_counts_order_and_markers() {
        let mut v = Vec::new();
        for seq in 0..3 {
            v.push(format!("console-uflood 0 {seq:05} {}", payload(99, seq)));
            v.push(format!(
                "[   1.0 I1] console-flood 0 1 {seq:04} {}",
                payload(1, seq)
            ));
        }
        v.push("[   1.0 I0] console-mark 0 00002".into());
        v.push(
            "console flood 0: 2 threads x 3 kernel lines, 3 user lines; IRQs masked at most 5 us"
                .into(),
        );
        let p = problems_all(&v);
        assert_eq!(p.len(), 1, "{p:?}"); // thread 0 sent nothing
        assert!(p[0].contains("thread 0"), "{p:?}");
        let mut bad = v.clone();
        bad.swap(0, 2);
        assert!(!problems_all(&bad).is_empty());
        let early = s(&["[   1.0 I0] console-mark 0 00000"]);
        assert!(!problems_all(&early).is_empty());
    }

    #[test]
    fn irqflood_needs_the_report() {
        let mut v: Vec<String> = (0..5)
            .map(|n| format!("[   1.0 I0] console-irqflood {n:04} {}", payload(77, n)))
            .collect();
        v.push(
            "[   1.0 W0] console: 3 kernel log lines dropped (output faster than the serial line)"
                .into(),
        );
        v.push("console irqflood: 8 lines, 3 dropped".into());
        assert!(problems_all(&v).is_empty(), "{:?}", problems_all(&v));
        // Reported in two parts, one between the lines.
        let mut split = v.clone();
        split[5] = split[5].replace(": 3 ", ": 2 ");
        split.insert(2, split[5].replace(": 2 ", ": 1 "));
        assert!(
            problems_all(&split).is_empty(),
            "{:?}",
            problems_all(&split)
        );
        // A second attempt starts again from line 0.
        let mut twice = v.clone();
        twice.extend(v.clone());
        assert!(
            problems_all(&twice).is_empty(),
            "{:?}",
            problems_all(&twice)
        );
        v.remove(5);
        assert!(!problems_all(&v).is_empty());
    }
}
