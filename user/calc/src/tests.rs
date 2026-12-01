//! Host tests: `cargo test -p calc`.

use alloc::string::String;
use std::format;

use crate::*;

fn d(s: &str) -> Decimal {
    Decimal::parse(s).unwrap()
}

/// Evaluates in degrees and formats with the display precision (ASCII, no grouping).
fn ev(s: &str) -> String {
    ev_in(s, Angle::Degrees)
}

fn ev_in(s: &str, a: Angle) -> String {
    match evaluate(s, d("42"), a) {
        Ok(v) => v.to_text(DISPLAY_DIGITS),
        Err(e) => format!("error: {e:?}"),
    }
}

fn err(s: &str) -> Error {
    evaluate(s, Decimal::ZERO, Angle::Degrees).unwrap_err()
}

/// Full 19-digit text.
fn full(v: Decimal) -> String {
    v.to_text(PRECISION)
}

// ---- decimal ---------------------------------------------------------------------------------

#[test]
fn no_binary_artefacts() {
    assert_eq!(ev("0.1+0.2"), "0.3");
    assert_eq!(full(d("0.1").try_add(d("0.2")).unwrap()), "0.3");
    assert!(d("0.1").try_add(d("0.2")).unwrap() == d("0.3"));
    assert_eq!(ev("1.1*1.1"), "1.21");
    assert_eq!(ev("0.3-0.1"), "0.2");
    assert_eq!(ev("1-0.9"), "0.1");
    assert_eq!(ev("4.35*100"), "435");
    assert_eq!(ev("1.15*3"), "3.45");
    assert_eq!(ev("0.7+0.1"), "0.8");
    assert_eq!(ev("3*1.1"), "3.3");
    assert_eq!(ev("100*1.1"), "110");
}

#[test]
fn parse_and_format_round_trip() {
    for s in [
        "0",
        "1",
        "-1",
        "0.5",
        "123456789",
        "0.000001",
        "1.5E+20",
        "-2.25E-9",
        "1234567890123456",
    ] {
        assert_eq!(d(s).to_text(19), s, "{s}");
    }
    assert_eq!(d(".5").to_text(19), "0.5");
    assert_eq!(d("5.").to_text(19), "5");
    assert_eq!(d("007.500").to_text(19), "7.5");
    assert_eq!(d("1e3").to_text(19), "1000");
    assert_eq!(d("1E-3").to_text(19), "0.001");
    assert_eq!(d("0.00000001").to_text(19), "1E-8");
    assert_eq!(d("12345678901234567").to_text(16), "1.234567890123457E+16");
    assert_eq!(d("-0").to_text(19), "0");
    assert!(Decimal::parse("1.2.3").is_err());
    assert!(Decimal::parse("").is_err());
    assert!(Decimal::parse("abc").is_err());
}

#[test]
fn literals_beyond_precision_round_half_even() {
    // 20 digits: the 20th decides.
    assert_eq!(full(d("12345678901234567894")), "1.234567890123456789E+19");
    assert_eq!(full(d("12345678901234567896")), "1.23456789012345679E+19");
    assert_eq!(full(d("12345678901234567885")), "1.234567890123456788E+19"); // tie, even
    assert_eq!(full(d("12345678901234567875")), "1.234567890123456788E+19"); // tie, to even
    assert_eq!(
        full(d("123456789012345678750001")),
        "1.234567890123456788E+23"
    );
    assert_eq!(full(d("0.99999999999999999999")), "1");
    assert_eq!(full(d("0.0000000000000000000000012345")), "1.2345E-24");
}

#[test]
fn rounding_of_operations_is_half_even_at_19_digits() {
    // 1 + 5e-19: exactly half an ulp of 1.000000000000000000 -> stays (even).
    assert_eq!(full(d("1").try_add(d("5e-19")).unwrap()), "1");
    assert_eq!(
        full(d("1").try_add(d("5.1e-19")).unwrap()),
        "1.000000000000000001"
    );
    assert_eq!(
        full(d("1.000000000000000001").try_add(d("5e-19")).unwrap()),
        "1.000000000000000002"
    );
    // Tiny addend far below the last digit.
    assert_eq!(full(d("1e30").try_add(d("1")).unwrap()), "1E+30");
    assert_eq!(
        full(d("1e18").try_add(d("1")).unwrap()),
        "1000000000000000001"
    );
    assert_eq!(full(d("1e19").try_add(d("1")).unwrap()), "1E+19");
    assert_eq!(full(d("1e30").try_sub(d("1")).unwrap()), "1E+30");
    // Cancellation is exact.
    assert_eq!(
        full(d("1.000000000000000001").try_sub(d("1")).unwrap()),
        "1E-18"
    );
    assert!(d("123.456").try_sub(d("123.456")).unwrap().is_zero());
}

#[test]
fn division() {
    assert_eq!(ev("1/3"), "0.3333333333333333");
    assert_eq!(
        full(d("1").try_div(d("3")).unwrap()),
        "0.3333333333333333333"
    );
    assert_eq!(
        full(d("2").try_div(d("3")).unwrap()),
        "0.6666666666666666667"
    );
    assert_eq!(ev("2/3"), "0.6666666666666667");
    assert_eq!(ev("1/3*3"), "1");
    assert_eq!(ev("10/4"), "2.5");
    assert_eq!(ev("1/8"), "0.125");
    assert_eq!(ev("22/7"), "3.142857142857143");
    assert_eq!(ev("-7/2"), "-3.5");
    assert_eq!(ev("1/1024"), "0.0009765625");
    assert_eq!(
        full(
            d("9999999999999999999")
                .try_div(d("9999999999999999999"))
                .unwrap()
        ),
        "1"
    );
    assert_eq!(err("1/0"), Error::DivisionByZero);
    assert_eq!(err("0/0"), Error::DivisionByZero);
    assert_eq!(err("5/(2-2)"), Error::DivisionByZero);
    assert_eq!(ev("0/5"), "0");
}

#[test]
fn large_and_small_numbers() {
    assert_eq!(ev("9999999999999999*10"), "9.999999999999999E+16");
    assert_eq!(ev("999999999999999*10"), "9999999999999990");
    assert_eq!(ev("10^15"), "1000000000000000");
    assert_eq!(ev("10^16"), "1E+16");
    assert_eq!(ev("2^64"), "1.844674407370955E+19");
    assert_eq!(full(d("2").powi(64).unwrap()), "1.844674407370955162E+19");
    assert_eq!(ev("1e9999*9"), "9E+9999");
    assert_eq!(err("1e9999*10"), Error::Overflow);
    assert_eq!(err("10^10000"), Error::Overflow);
    assert_eq!(err("9e9999+9e9999"), Error::Overflow);
    assert_eq!(ev("1e-9999/10"), "0"); // underflow flushes to zero
    assert_eq!(ev("1e-9999"), "1E-9999");
    assert_eq!(ev("0.0000001"), "0.0000001");
    assert_eq!(ev("0.00000001"), "1E-8");
    assert_eq!(ev("0.000001"), "0.000001");
    assert_eq!(ev("123456.7*1000"), "123456700");
    assert_eq!(err("1e10000"), Error::Overflow);
    assert_eq!(err("2^100000"), Error::Overflow);
    assert_eq!(ev("2^-100000"), "0");
}

#[test]
fn display_rounding_and_grouping() {
    assert_eq!(d("0.12345678901234565").to_text(16), "0.1234567890123457"); // half away
    assert_eq!(d("9.9999999999999999").to_text(16), "10");
    assert_eq!(d("-2.5").to_text(1), "-3");
    assert_eq!(display_text(&d("1234567.25")), "1,234,567.25");
    assert_eq!(display_text(&d("-1234")), "\u{2212}1,234");
    assert_eq!(display_text(&d("123")), "123");
    assert_eq!(display_text(&d("1e20")), "1E+20");
    assert_eq!(group_thousands("1000000"), "1,000,000");
    assert_eq!(group_thousands("100000.5"), "100,000.5");
}

#[test]
fn comparison_and_integers() {
    assert!(d("1.50") == d("1.5"));
    assert!(d("-2").cmp(&d("1")).is_lt());
    assert!(d("-2").cmp(&d("-3")).is_gt());
    assert!(d("100").cmp(&d("99.999")).is_gt());
    assert!(d("0.001").cmp(&d("0.0001")).is_gt());
    assert_eq!(d("120").to_i64(), Some(120));
    assert_eq!(d("1.5").to_i64(), None);
    assert_eq!(d("1e19").to_i64(), None);
    assert!(d("1e5").is_integer() && !d("0.5").is_integer());
}

#[test]
fn square_roots_are_correctly_rounded() {
    assert_eq!(ev("sqrt(16)"), "4");
    assert_eq!(ev("\u{221a}2"), "1.414213562373095");
    assert_eq!(full(d("2").sqrt().unwrap()), "1.414213562373095049");
    assert_eq!(full(d("0.01").sqrt().unwrap()), "0.1");
    assert_eq!(full(d("1e-20").sqrt().unwrap()), "1E-10");
    assert_eq!(full(d("10").sqrt().unwrap()), "3.162277660168379332");
    assert_eq!(ev("\u{221a}2*\u{221a}2"), "2");
    assert_eq!(ev("sqrt(2)^2"), "2");
    assert_eq!(
        full(d("1e9999").sqrt().unwrap()),
        "3.162277660168379332E+4999"
    );
    assert!(matches!(err("\u{221a}(0-4)"), Error::Domain(_)));
    assert_eq!(ev("4^0.5"), "2");
}

fn factorial_of(n: i64) -> Decimal {
    evaluate(&format!("{n}!"), Decimal::ZERO, Angle::Degrees).unwrap()
}

// ---- expressions -----------------------------------------------------------------------------

#[test]
fn precedence_and_associativity() {
    assert_eq!(ev("2+3*4"), "14");
    assert_eq!(ev("(2+3)*4"), "20");
    assert_eq!(ev("10-4-3"), "3");
    assert_eq!(ev("100/10/5"), "2");
    assert_eq!(ev("2^3^2"), "512");
    assert_eq!(ev("-2^2"), "-4");
    assert_eq!(ev("(-2)^2"), "4");
    assert_eq!(ev("2^-1"), "0.5");
    assert_eq!(ev("2*-3"), "-6");
    assert_eq!(ev("--3"), "3");
    assert_eq!(ev("+5"), "5");
    assert_eq!(ev("1-(-1)"), "2");
    assert_eq!(ev("8/2*4"), "16");
    assert_eq!(ev("2 + 3 \u{d7} 4 \u{2212} 6 \u{f7} 2"), "11");
}

#[test]
fn percent() {
    assert_eq!(ev("50%"), "0.5");
    assert_eq!(ev("200+10%"), "220");
    assert_eq!(ev("50-20%"), "40");
    assert_eq!(ev("50*10%"), "5");
    assert_eq!(ev("50/10%"), "500");
    assert_eq!(ev("200+10%*2"), "200.2"); // 10% is a factor here, not "of 200"
    assert_eq!(ev("100+(10)%"), "110");
    assert_eq!(ev("100+-10%"), "90");
    assert_eq!(ev("10%+5"), "5.1");
    assert_eq!(ev("1+2+10%"), "3.3");
    assert_eq!(ev("12.5%"), "0.125");
}

#[test]
fn parentheses_and_implicit_multiplication() {
    assert_eq!(ev("(1+2"), "3"); // auto-closed
    assert_eq!(ev("((2"), "2");
    assert_eq!(ev("2(3+4)"), "14");
    assert_eq!(ev("(1+2)(3+4)"), "21");
    assert_eq!(ev("2\u{3c0}"), "6.283185307179586");
    assert_eq!(ev("3\u{221a}4"), "6");
    assert_eq!(ev("2pi"), "6.283185307179586");
    assert_eq!(ev("ans+1"), "43");
    assert_eq!(ev("2ans"), "84");
    assert_eq!(err("(1+2))"), Error::Syntax(Syntax::UnmatchedClose));
    assert_eq!(err(")"), Error::Syntax(Syntax::MissingOperand));
    assert_eq!(err("()"), Error::Syntax(Syntax::MissingOperand));
}

#[test]
fn syntax_errors() {
    assert_eq!(err(""), Error::Syntax(Syntax::Empty));
    assert_eq!(err("   "), Error::Syntax(Syntax::Empty));
    assert_eq!(err("2+"), Error::Syntax(Syntax::Incomplete));
    assert_eq!(err("2*"), Error::Syntax(Syntax::Incomplete));
    assert_eq!(err("*2"), Error::Syntax(Syntax::MissingOperand));
    assert_eq!(err("2**3"), Error::Syntax(Syntax::MissingOperand));
    assert_eq!(err("1.2.3"), Error::Syntax(Syntax::BadNumber));
    assert_eq!(ev("1 000 + 2"), "1002"); // spaces are ignored (digit groups)
    assert_eq!(err("foo(2)"), Error::Syntax(Syntax::UnknownName));
    assert_eq!(err("2#3"), Error::Syntax(Syntax::Unexpected('#')));
    assert_eq!(err("sin"), Error::Syntax(Syntax::Incomplete));
    let deep: String = "(".repeat(500) + "1";
    assert_eq!(err(&deep), Error::Syntax(Syntax::TooDeep));
    let deep: String = "-".repeat(1000) + "1";
    assert_eq!(err(&deep), Error::Syntax(Syntax::TooDeep));
    for e in [
        Error::DivisionByZero,
        Error::Overflow,
        Error::Syntax(Syntax::Incomplete),
    ] {
        assert!(!e.message().is_empty());
    }
}

#[test]
fn factorial() {
    assert_eq!(ev("0!"), "1");
    assert_eq!(ev("5!"), "120");
    assert_eq!(ev("20!"), "2.43290200817664E+18");
    assert_eq!(full(factorial_of(20)), "2432902008176640000");
    assert_eq!(ev("3!!"), "720");
    assert_eq!(ev("-3!"), "-6");
    assert_eq!(ev("170!"), "7.257415615307999E+306");
    assert!(
        ev("3248!").starts_with("1.97") && ev("3248!").ends_with("E+9997"),
        "{}",
        ev("3248!")
    );
    assert_eq!(err("3249!"), Error::Overflow);
    assert_eq!(err("1e30!"), Error::Overflow);
    assert!(matches!(err("2.5!"), Error::Domain(_)));
    assert!(matches!(err("(0-1)!"), Error::Domain(_)));
}

#[test]
fn powers() {
    assert_eq!(ev("2^10"), "1024");
    assert_eq!(ev("0.1^3"), "0.001");
    assert_eq!(ev("1.5^2"), "2.25");
    assert_eq!(ev("(-2)^3"), "-8");
    assert_eq!(ev("0^0"), "1");
    assert_eq!(ev("0^5"), "0");
    assert_eq!(err("0^-1"), Error::DivisionByZero);
    assert_eq!(err("0^-0.5"), Error::DivisionByZero);
    assert_eq!(ev("10^-3"), "0.001");
    assert_eq!(ev("2^0.5"), "1.414213562373095");
    assert_eq!(ev("8^(1/3)"), "2");
    assert_eq!(ev("27^(1/3)"), "3");
    assert_eq!(ev("2^1.5"), "2.82842712474619");
    assert_eq!(ev("1.0001^10000"), "2.718145926825225"); // 2.71814592682522486…
    assert_eq!(ev("1.000001^1000000"), "2.718280469319377"); // 2.71828046931937688…
    assert_eq!(ev("10^300"), "1E+300");
    // Large exponents go through exp/ln: about log10(693) digits of the 19 are lost.
    assert!(
        ev("0.5^1000").starts_with("9.33263618503218"),
        "{}",
        ev("0.5^1000")
    );
    assert_eq!(ev("2^256"), "1.157920892373162E+77"); // still square-and-multiply
    assert_eq!(ev("1^1e30"), "1");
    assert_eq!(ev("(-1)^1e30"), "1");
    assert!(matches!(err("(-8)^(1/3)"), Error::Domain(_)));
    assert_eq!(err("10^99999.5"), Error::Overflow);
    assert_eq!(ev("10^-99999.5"), "0");
}

#[test]
fn logarithms_and_exponential() {
    assert_eq!(ev("log(1000)"), "3");
    assert_eq!(ev("log(0.001)"), "-3");
    assert_eq!(ev("log(1)"), "0");
    assert_eq!(ev("log(2)"), "0.3010299956639812");
    assert_eq!(ev("ln(e)"), "1");
    assert_eq!(ev("ln(1)"), "0");
    assert_eq!(ev("ln(2)"), "0.6931471805599453");
    assert_eq!(ev("ln(10)"), "2.302585092994046");
    assert_eq!(ev("ln(0.5)"), "-0.6931471805599453");
    assert_eq!(ev("ln(1e100)"), "230.2585092994046");
    assert_eq!(ev("ln(0.9999)"), "-0.0001000050003333583");
    assert_eq!(ev("ln(1.0000001)"), "9.999999500000033E-8");
    assert_eq!(ev("exp(1)"), "2.718281828459045");
    assert_eq!(ev("exp(0)"), "1");
    assert_eq!(ev("exp(-1)"), "0.3678794411714423");
    assert_eq!(ev("exp(10)"), "22026.46579480672");
    assert_eq!(ev("exp(ln(7))"), "7");
    assert_eq!(ev("e^2"), "7.38905609893065");
    assert_eq!(ev("exp(230.2585092994045684)"), "1E+100");
    assert_eq!(err("exp(30000)"), Error::Overflow);
    assert_eq!(ev("exp(-30000)"), "0");
    assert!(matches!(err("ln(0)"), Error::Domain(_)));
    assert!(matches!(err("log(0-5)"), Error::Domain(_)));
}

#[test]
fn trigonometry_in_degrees() {
    assert_eq!(ev("sin 0"), "0");
    assert_eq!(ev("sin(30)"), "0.5");
    assert_eq!(ev("sin(90)"), "1");
    assert_eq!(ev("sin(180)"), "0");
    assert_eq!(ev("sin(270)"), "-1");
    assert_eq!(ev("sin(360)"), "0");
    assert_eq!(ev("sin(-30)"), "-0.5");
    assert_eq!(ev("sin(390)"), "0.5");
    assert_eq!(ev("sin(30)*2-1"), "0");
    assert_eq!(ev("cos(60)"), "0.5");
    assert_eq!(ev("cos(90)"), "0");
    assert_eq!(ev("cos(180)"), "-1");
    assert_eq!(ev("cos(120)"), "-0.5");
    assert_eq!(ev("tan(45)"), "1");
    assert_eq!(ev("tan(135)"), "-1");
    assert_eq!(ev("sin(45)"), "0.7071067811865475"); // √2/2 = 0.70710678118654752440
    assert_eq!(ev("sin(60)"), "0.8660254037844386");
    assert_eq!(ev("sin(1)"), "0.01745240643728351");
    assert_eq!(ev("cos(89.9)"), "0.001745328365898309");
    assert_eq!(ev("sin(1e6)"), "-0.9848077530122081"); // 1e6 mod 360 = 280
    assert_eq!(ev("sin(30)^2"), "0.25");
    assert_eq!(ev("sin(30)^2+cos(30)^2"), "1");
    assert!(matches!(err("tan(90)"), Error::Domain(_)));
    assert!(matches!(err("tan(-270)"), Error::Domain(_)));
    assert!(matches!(err("sin(1e10)"), Error::Domain(_)));
}

#[test]
fn trigonometry_in_radians() {
    let r = |s| ev_in(s, Angle::Radians);
    assert_eq!(r("sin(\u{3c0})"), "0");
    assert_eq!(r("cos(\u{3c0})"), "-1");
    assert_eq!(r("sin(\u{3c0}/2)"), "1");
    assert_eq!(r("cos(\u{3c0}/2)"), "0");
    assert_eq!(r("sin(\u{3c0}/6)"), "0.5");
    assert_eq!(r("sin(1)"), "0.8414709848078965");
    assert_eq!(r("cos(1)"), "0.5403023058681397");
    assert_eq!(r("tan(1)"), "1.557407724654902");
    assert_eq!(r("sin(100)"), "-0.5063656411097588");
    assert_eq!(r("sin(1e-10)"), "1E-10");
    assert_eq!(r("sin(-2)"), "-0.9092974268256817");
    assert!(matches!(
        evaluate("tan(\u{3c0}/2)", Decimal::ZERO, Angle::Radians),
        Err(Error::Domain(_))
    ));
}
