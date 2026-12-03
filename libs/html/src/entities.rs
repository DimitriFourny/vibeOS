//! Character references (`&amp;`, `&#233;`, `&#x20AC;`): the compact named table and the
//! numeric rules.
//!
//! **Named references shipped**: the 252 entities of HTML 4.01 (Latin-1, symbols and Greek,
//! special characters; `lang`/`rang` at their HTML5 code points U+27E8/U+27E9), `apos`, and
//! 45 common HTML5 names (ASCII punctuation such as `colon`, `lpar`, `excl`; `Tab`, `NewLine`;
//! `check`, `cross`, `star`, `starf`, `hyphen`, `dash`; the upper-case legacy `AMP`, `LT`,
//! `GT`, `QUOT`, `COPY`, `REG`, `TRADE`): 298 entries of 10 bytes (a NUL-padded 8-byte name
//! and a 16-bit code point), about 3 KiB, no pointers, binary-searched. The full HTML5 list
//! (2,231 names, some mapping to two code points) is not shipped: an unknown name stays
//! literal text (`&foo;`), which is what a reader expects anyway.
//!
//! As in the WHATWG tokenizer, only the legacy names (the Latin-1 block and
//! `amp`/`lt`/`gt`/`quot`, upper-case variants included) are recognised without their `;`
//! (`&copy 2024`, `&ampx` -> `&x`); in an attribute value such a name followed by an
//! alphanumeric or `=` stays literal (`?a=1&copy=2` is a URL, not a copyright sign).
//! Numeric references: decimal or hexadecimal, `;` optional; 0, surrogates and values above
//! U+10FFFF become U+FFFD; 0x80..=0x9F are taken as windows-1252 (as browsers do).

/// Longest entity name looked up (longer names are not references).
pub const MAX_NAME: usize = 32;

const fn n(s: &[u8]) -> [u8; 8] {
    let mut out = [0u8; 8];
    let mut i = 0;
    while i < s.len() {
        out[i] = s[i];
        i += 1;
    }
    out
}

pub(crate) static ENTITIES: [([u8; 8], u16); 298] = [
    (n(b"AElig"), 198),
    (n(b"AMP"), 38),
    (n(b"Aacute"), 193),
    (n(b"Acirc"), 194),
    (n(b"Agrave"), 192),
    (n(b"Alpha"), 913),
    (n(b"Aring"), 197),
    (n(b"Atilde"), 195),
    (n(b"Auml"), 196),
    (n(b"Beta"), 914),
    (n(b"COPY"), 169),
    (n(b"Ccedil"), 199),
    (n(b"Chi"), 935),
    (n(b"Dagger"), 8225),
    (n(b"Delta"), 916),
    (n(b"ETH"), 208),
    (n(b"Eacute"), 201),
    (n(b"Ecirc"), 202),
    (n(b"Egrave"), 200),
    (n(b"Epsilon"), 917),
    (n(b"Eta"), 919),
    (n(b"Euml"), 203),
    (n(b"GT"), 62),
    (n(b"Gamma"), 915),
    (n(b"Hat"), 94),
    (n(b"Iacute"), 205),
    (n(b"Icirc"), 206),
    (n(b"Igrave"), 204),
    (n(b"Iota"), 921),
    (n(b"Iuml"), 207),
    (n(b"Kappa"), 922),
    (n(b"LT"), 60),
    (n(b"Lambda"), 923),
    (n(b"Mu"), 924),
    (n(b"NewLine"), 10),
    (n(b"Ntilde"), 209),
    (n(b"Nu"), 925),
    (n(b"OElig"), 338),
    (n(b"Oacute"), 211),
    (n(b"Ocirc"), 212),
    (n(b"Ograve"), 210),
    (n(b"Omega"), 937),
    (n(b"Omicron"), 927),
    (n(b"Oslash"), 216),
    (n(b"Otilde"), 213),
    (n(b"Ouml"), 214),
    (n(b"Phi"), 934),
    (n(b"Pi"), 928),
    (n(b"Prime"), 8243),
    (n(b"Psi"), 936),
    (n(b"QUOT"), 34),
    (n(b"REG"), 174),
    (n(b"Rho"), 929),
    (n(b"Scaron"), 352),
    (n(b"Sigma"), 931),
    (n(b"THORN"), 222),
    (n(b"TRADE"), 8482),
    (n(b"Tab"), 9),
    (n(b"Tau"), 932),
    (n(b"Theta"), 920),
    (n(b"Uacute"), 218),
    (n(b"Ucirc"), 219),
    (n(b"Ugrave"), 217),
    (n(b"Upsilon"), 933),
    (n(b"Uuml"), 220),
    (n(b"Xi"), 926),
    (n(b"Yacute"), 221),
    (n(b"Yuml"), 376),
    (n(b"Zeta"), 918),
    (n(b"aacute"), 225),
    (n(b"acirc"), 226),
    (n(b"acute"), 180),
    (n(b"aelig"), 230),
    (n(b"agrave"), 224),
    (n(b"alefsym"), 8501),
    (n(b"alpha"), 945),
    (n(b"amp"), 38),
    (n(b"and"), 8743),
    (n(b"ang"), 8736),
    (n(b"apos"), 39),
    (n(b"aring"), 229),
    (n(b"ast"), 42),
    (n(b"asymp"), 8776),
    (n(b"atilde"), 227),
    (n(b"auml"), 228),
    (n(b"bdquo"), 8222),
    (n(b"beta"), 946),
    (n(b"brvbar"), 166),
    (n(b"bsol"), 92),
    (n(b"bull"), 8226),
    (n(b"cap"), 8745),
    (n(b"ccedil"), 231),
    (n(b"cedil"), 184),
    (n(b"cent"), 162),
    (n(b"check"), 10003),
    (n(b"chi"), 967),
    (n(b"circ"), 710),
    (n(b"clubs"), 9827),
    (n(b"colon"), 58),
    (n(b"comma"), 44),
    (n(b"commat"), 64),
    (n(b"cong"), 8773),
    (n(b"copy"), 169),
    (n(b"crarr"), 8629),
    (n(b"cross"), 10007),
    (n(b"cup"), 8746),
    (n(b"curren"), 164),
    (n(b"dArr"), 8659),
    (n(b"dagger"), 8224),
    (n(b"darr"), 8595),
    (n(b"dash"), 8208),
    (n(b"deg"), 176),
    (n(b"delta"), 948),
    (n(b"diams"), 9830),
    (n(b"divide"), 247),
    (n(b"dollar"), 36),
    (n(b"eacute"), 233),
    (n(b"ecirc"), 234),
    (n(b"egrave"), 232),
    (n(b"empty"), 8709),
    (n(b"emsp"), 8195),
    (n(b"ensp"), 8194),
    (n(b"epsilon"), 949),
    (n(b"equals"), 61),
    (n(b"equiv"), 8801),
    (n(b"eta"), 951),
    (n(b"eth"), 240),
    (n(b"euml"), 235),
    (n(b"euro"), 8364),
    (n(b"excl"), 33),
    (n(b"exist"), 8707),
    (n(b"fnof"), 402),
    (n(b"forall"), 8704),
    (n(b"frac12"), 189),
    (n(b"frac14"), 188),
    (n(b"frac34"), 190),
    (n(b"frasl"), 8260),
    (n(b"gamma"), 947),
    (n(b"ge"), 8805),
    (n(b"grave"), 96),
    (n(b"gt"), 62),
    (n(b"hArr"), 8660),
    (n(b"harr"), 8596),
    (n(b"hearts"), 9829),
    (n(b"hellip"), 8230),
    (n(b"hyphen"), 8208),
    (n(b"iacute"), 237),
    (n(b"icirc"), 238),
    (n(b"iexcl"), 161),
    (n(b"igrave"), 236),
    (n(b"image"), 8465),
    (n(b"infin"), 8734),
    (n(b"int"), 8747),
    (n(b"iota"), 953),
    (n(b"iquest"), 191),
    (n(b"isin"), 8712),
    (n(b"iuml"), 239),
    (n(b"kappa"), 954),
    (n(b"lArr"), 8656),
    (n(b"lambda"), 955),
    (n(b"lang"), 10216),
    (n(b"laquo"), 171),
    (n(b"larr"), 8592),
    (n(b"lbrace"), 123),
    (n(b"lbrack"), 91),
    (n(b"lceil"), 8968),
    (n(b"lcub"), 123),
    (n(b"ldquo"), 8220),
    (n(b"le"), 8804),
    (n(b"lfloor"), 8970),
    (n(b"lowast"), 8727),
    (n(b"lowbar"), 95),
    (n(b"loz"), 9674),
    (n(b"lpar"), 40),
    (n(b"lrm"), 8206),
    (n(b"lsaquo"), 8249),
    (n(b"lsqb"), 91),
    (n(b"lsquo"), 8216),
    (n(b"lt"), 60),
    (n(b"macr"), 175),
    (n(b"mdash"), 8212),
    (n(b"micro"), 181),
    (n(b"middot"), 183),
    (n(b"minus"), 8722),
    (n(b"mu"), 956),
    (n(b"nabla"), 8711),
    (n(b"nbsp"), 160),
    (n(b"ndash"), 8211),
    (n(b"ne"), 8800),
    (n(b"ni"), 8715),
    (n(b"not"), 172),
    (n(b"notin"), 8713),
    (n(b"nsub"), 8836),
    (n(b"ntilde"), 241),
    (n(b"nu"), 957),
    (n(b"num"), 35),
    (n(b"oacute"), 243),
    (n(b"ocirc"), 244),
    (n(b"oelig"), 339),
    (n(b"ograve"), 242),
    (n(b"oline"), 8254),
    (n(b"omega"), 969),
    (n(b"omicron"), 959),
    (n(b"oplus"), 8853),
    (n(b"or"), 8744),
    (n(b"ordf"), 170),
    (n(b"ordm"), 186),
    (n(b"oslash"), 248),
    (n(b"otilde"), 245),
    (n(b"otimes"), 8855),
    (n(b"ouml"), 246),
    (n(b"para"), 182),
    (n(b"part"), 8706),
    (n(b"percnt"), 37),
    (n(b"period"), 46),
    (n(b"permil"), 8240),
    (n(b"perp"), 8869),
    (n(b"phi"), 966),
    (n(b"pi"), 960),
    (n(b"piv"), 982),
    (n(b"plus"), 43),
    (n(b"plusmn"), 177),
    (n(b"pound"), 163),
    (n(b"prime"), 8242),
    (n(b"prod"), 8719),
    (n(b"prop"), 8733),
    (n(b"psi"), 968),
    (n(b"quest"), 63),
    (n(b"quot"), 34),
    (n(b"rArr"), 8658),
    (n(b"radic"), 8730),
    (n(b"rang"), 10217),
    (n(b"raquo"), 187),
    (n(b"rarr"), 8594),
    (n(b"rbrace"), 125),
    (n(b"rbrack"), 93),
    (n(b"rceil"), 8969),
    (n(b"rcub"), 125),
    (n(b"rdquo"), 8221),
    (n(b"real"), 8476),
    (n(b"reg"), 174),
    (n(b"rfloor"), 8971),
    (n(b"rho"), 961),
    (n(b"rlm"), 8207),
    (n(b"rpar"), 41),
    (n(b"rsaquo"), 8250),
    (n(b"rsqb"), 93),
    (n(b"rsquo"), 8217),
    (n(b"sbquo"), 8218),
    (n(b"scaron"), 353),
    (n(b"sdot"), 8901),
    (n(b"sect"), 167),
    (n(b"semi"), 59),
    (n(b"shy"), 173),
    (n(b"sigma"), 963),
    (n(b"sigmaf"), 962),
    (n(b"sim"), 8764),
    (n(b"sol"), 47),
    (n(b"spades"), 9824),
    (n(b"star"), 9734),
    (n(b"starf"), 9733),
    (n(b"sub"), 8834),
    (n(b"sube"), 8838),
    (n(b"sum"), 8721),
    (n(b"sup"), 8835),
    (n(b"sup1"), 185),
    (n(b"sup2"), 178),
    (n(b"sup3"), 179),
    (n(b"supe"), 8839),
    (n(b"szlig"), 223),
    (n(b"tau"), 964),
    (n(b"there4"), 8756),
    (n(b"theta"), 952),
    (n(b"thetasym"), 977),
    (n(b"thinsp"), 8201),
    (n(b"thorn"), 254),
    (n(b"tilde"), 732),
    (n(b"times"), 215),
    (n(b"trade"), 8482),
    (n(b"uArr"), 8657),
    (n(b"uacute"), 250),
    (n(b"uarr"), 8593),
    (n(b"ucirc"), 251),
    (n(b"ugrave"), 249),
    (n(b"uml"), 168),
    (n(b"upsih"), 978),
    (n(b"upsilon"), 965),
    (n(b"uuml"), 252),
    (n(b"verbar"), 124),
    (n(b"vert"), 124),
    (n(b"weierp"), 8472),
    (n(b"xi"), 958),
    (n(b"yacute"), 253),
    (n(b"yen"), 165),
    (n(b"yuml"), 255),
    (n(b"zeta"), 950),
    (n(b"zwj"), 8205),
    (n(b"zwnj"), 8204),
];

fn key(name: &str) -> Option<[u8; 8]> {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 8 {
        return None;
    }
    Some(n(b))
}

/// The code point of a named reference (without `&` and `;`).
pub fn lookup(name: &str) -> Option<char> {
    let k = key(name)?;
    let i = ENTITIES.binary_search_by(|(e, _)| e.cmp(&k)).ok()?;
    char::from_u32(ENTITIES[i].1 as u32)
}

/// Whether `name` is recognised without a terminating `;` (the WHATWG legacy set).
pub fn legacy(name: &str) -> bool {
    match lookup(name) {
        Some(c) => {
            (0xA0..=0xFF).contains(&(c as u32))
                || matches!(
                    name,
                    "amp" | "lt" | "gt" | "quot" | "AMP" | "LT" | "GT" | "QUOT"
                )
        }
        None => false,
    }
}

/// The longest prefix of `name` that is a legacy name: its length and character.
pub fn longest_legacy_prefix(name: &str) -> Option<(usize, char)> {
    // Legacy names are at most 6 bytes long (`frac12`, `brvbar`...).
    let max = name.len().min(8);
    (2..=max)
        .rev()
        .filter(|&l| name.is_char_boundary(l))
        .find_map(|l| {
            let p = &name[..l];
            legacy(p).then(|| (l, lookup(p).unwrap_or('\u{FFFD}')))
        })
}

/// windows-1252's characters for 0x80..=0x9F (the five unassigned bytes map to the C1
/// control of the same value, as in the WHATWG encoding standard).
pub const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

/// The character a numeric reference stands for (`value` saturates: anything above
/// U+10FFFF is out of range).
pub fn numeric(value: u32) -> char {
    match value {
        0 => '\u{FFFD}',
        0x80..=0x9F => {
            char::from_u32(CP1252_HIGH[(value - 0x80) as usize] as u32).unwrap_or('\u{FFFD}')
        }
        v => char::from_u32(v).unwrap_or('\u{FFFD}'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_sorted_and_counted() {
        assert!(ENTITIES.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(ENTITIES.len(), 298);
        assert_eq!(core::mem::size_of_val(&ENTITIES), 298 * 10);
    }

    #[test]
    fn lookups() {
        assert_eq!(lookup("amp"), Some('&'));
        assert_eq!(lookup("eacute"), Some('é'));
        assert_eq!(lookup("Eacute"), Some('É'));
        assert_eq!(lookup("euro"), Some('€'));
        assert_eq!(lookup("hellip"), Some('…'));
        assert_eq!(lookup("thetasym"), Some('ϑ'));
        assert_eq!(lookup("lang"), Some('\u{27E8}'));
        assert_eq!(lookup("colon"), Some(':'));
        assert_eq!(lookup("nosuch"), None);
        assert_eq!(lookup("toolongname"), None);
        assert!(legacy("copy") && legacy("AMP") && legacy("nbsp"));
        assert!(!legacy("hellip") && !legacy("apos"));
        assert_eq!(longest_legacy_prefix("notit"), Some((3, '¬')));
        assert_eq!(longest_legacy_prefix("copyx"), Some((4, '©')));
        assert_eq!(longest_legacy_prefix("xyz"), None);
    }

    #[test]
    fn numerics() {
        assert_eq!(numeric(0), '\u{FFFD}');
        assert_eq!(numeric(0x80), '€');
        assert_eq!(numeric(0x93), '\u{201C}');
        assert_eq!(numeric(0xD800), '\u{FFFD}');
        assert_eq!(numeric(0x110000), '\u{FFFD}');
        assert_eq!(numeric(0x1F600), '😀');
    }
}
