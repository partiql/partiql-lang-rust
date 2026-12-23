//! The parser's fast path against its exact path. `parse` takes the fast path when it can, and the exact path
//! otherwise. The two must give the same item, or the same error, for every text. The texts here are small
//! texts, most of them valid, that reach each case of the fast path, and many mutations of them, most of which are
//! invalid.

use partiql_json::{
    JsonError, JsonLimit, JsonTextParser, MAX_DEPTH, MAX_KEY_LENGTH, MAX_NUMBER_LENGTH,
    MAX_STRING_LENGTH,
};
use partiql_json_item::JsonItem;

/// SplitMix64, so the mutations need no third-party generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const BASES: &[&str] = &[
    r#"{"id":1234567,"name":"ab cd","active":true,"score":12.34,"tags":["a","bc",""],"geo":{"lat":1.5,"lon":-0.25}}"#,
    r#"[0,-0,1,-1,12,2147483647,2147483648,-2147483648,-2147483649,9223372036854775807,9223372036854775808]"#,
    r#"[0.0,-0.0,0.001,1.50,123456789012345678.9,12345678901234567890123456789012345678]"#,
    r#"[123456789012345678901234567890123456789,1e5,1E+5,-2.5e-3,0e0,1e400,1e-400,12345678901234567890e2]"#,
    r#"["\"\\\/\b\f\n\r\t","é€","😀","\uD800","\uDC00","\uD800A","a\u0000b"]"#,
    "[\"caf\u{e9}\",\"\u{20ac}\u{1F600}\",\"0123456789abcdef0123\",\"short\"]",
    "  {\n\t\"a\" : [ 1 , 2 ] ,\r\n \"b\" : { } , \"c\" : [ ] }  ",
    r#"{"a":{"a":{"a":[[[{"":null}]]]}},"a":false,"b\n":"x","b\n":"y"}"#,
    r#"[true,false,null,"true",{"t":true,"f":false,"n":null}]"#,
    r#"[12345678901234567890.5,-1234567890123456789012345678901234567.8,0.12345678901234567890123456789012345678]"#,
    r#"{"0123456789abcdef0123456789abcdef\u0041":1,"0123456789abcdef0123456789abcdef0123456789\n":"0123456789abcdef0123456789\t"}"#,
    r#""a string at the root""#,
    "12",
    "-3.5e2",
    "null",
    "[]",
];

/// Bytes that a mutation inserts: JSON's structure, and the starts of its tokens and errors.
const INSERTS: &[&str] = &[
    "\"",
    "\\",
    ",",
    ":",
    "[",
    "]",
    "{",
    "}",
    " ",
    "\n",
    "0",
    "1",
    "-",
    "+",
    ".",
    "e",
    "E",
    "t",
    "n",
    "u",
    "\u{1}",
    "\u{7f}",
    "/",
    "\u{e9}",
    "\u{1F600}",
    "\\u",
    "\\uD800",
    "x",
    "NaN",
    "Infinity",
];

fn same(a: &Result<JsonItem, JsonError>, b: &Result<JsonItem, JsonError>) -> bool {
    match (a, b) {
        (Ok(x), Ok(y)) => x.to_stored() == y.to_stored(),
        (Err(x), Err(y)) => x == y,
        _ => false,
    }
}

fn check(reused: &mut JsonTextParser, text: &str) {
    for unique_keys in [false, true] {
        let fast = reused.parse(text, unique_keys);
        let exact = JsonTextParser::new().parse_without_fast_path(text, unique_keys);
        assert!(
            same(&fast, &exact),
            "{text:?}, unique keys {unique_keys}: parse {fast:?}, exact path {exact:?}"
        );
    }
}

/// A random change to `text`, at character boundaries, so the result is still a `str`.
fn mutate(rng: &mut Rng, text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let at = rng.below(chars.len() + 1);
    let (head, tail) = chars.split_at(at);
    let head: String = head.iter().collect();
    let tail: String = tail.iter().collect();
    match rng.below(4) {
        0 => format!("{head}{}{tail}", INSERTS[rng.below(INSERTS.len())]),
        1 => format!("{head}{}", tail.chars().skip(1).collect::<String>()),
        2 => head,
        _ => {
            let n = rng.below(tail.chars().count() + 1);
            let piece: String = tail.chars().take(n).collect();
            format!("{head}{piece}{tail}")
        }
    }
}

#[test]
fn the_fast_path_agrees_with_the_exact_path() {
    let mut rng = Rng(0x5eed_f457);
    let mut reused = JsonTextParser::new();
    for base in BASES {
        check(&mut reused, base);
        for _ in 0..2_000 {
            let mut text = base.to_string();
            for _ in 0..=rng.below(3) {
                text = mutate(&mut rng, &text);
            }
            check(&mut reused, &text);
        }
    }
}

#[test]
fn numbers_across_jacksons_chunk_boundaries_agree() {
    // Over 32,768 characters, so Jackson reads the text in chunks of 4,000. Each number sits at a different offset
    // from a boundary, and one variant of each text ends it badly near one.
    let mut reused = JsonTextParser::new();
    for width in [1usize, 2, 3, 7] {
        let mut text = String::from("[");
        let mut i = 0usize;
        while text.len() < 40_000 {
            let digits = format!("{:0width$}", i % 10usize.pow(width as u32), width = width);
            let digits = digits.trim_start_matches('0');
            text.push_str(if digits.is_empty() { "0" } else { digits });
            text.push_str(if i % 3 == 0 { ".5," } else { "," });
            i += 1;
        }
        text.push_str("1]");
        check(&mut reused, &text);
        for bad in ["1.]", "1e]", "-]", "01]", "1 2]"] {
            check(&mut reused, &format!("{}{bad}", &text[..text.len() - 2]));
        }
    }
}

#[test]
fn a_parser_is_clean_after_the_fast_path_gives_up() {
    // A text that the fast path gives up on partway, deep inside, then one it accepts.
    let mut p = JsonTextParser::new();
    let bad = r#"{"a":[{"b":[1,2,{"c":"\uD800"}]}]}"#;
    assert!(p.parse(bad, true).is_err());
    let good = r#"{"a":[{"b":[1,2,{"c":"x"}]}]}"#;
    let item = p.parse(good, true).unwrap();
    assert_eq!(
        item.to_stored(),
        JsonTextParser::new()
            .parse_without_fast_path(good, true)
            .unwrap()
            .to_stored()
    );
}

/// A text at each of the parser's limits, and one past it, gives the same answer on both paths.
#[test]
fn the_limits_agree() {
    let mut reused = JsonTextParser::new();
    let mut at = |text: &dyn Fn(usize) -> String, limit: usize, past: JsonLimit| {
        for (n, over) in [(limit - 1, false), (limit, false), (limit + 1, true)] {
            let text = text(n);
            check(&mut reused, &text);
            let answer = reused.parse(&text, false);
            let over_limit = matches!(&answer, Err(JsonError::JsonLimitExceeded { limit, .. }) if *limit == past);
            assert_eq!(over_limit, over, "{past:?}, {n}: {:?}", answer.err());
        }
    };
    at(
        &|n| format!("[\"{}\"]", "a".repeat(n)),
        MAX_STRING_LENGTH,
        JsonLimit::StringLength,
    );
    at(
        &|n| format!("{{\"{}\":1}}", "a".repeat(n)),
        MAX_KEY_LENGTH,
        JsonLimit::KeyLength,
    );
    at(
        &|n| format!("{}{}", "[".repeat(n), "]".repeat(n)),
        MAX_DEPTH,
        JsonLimit::NestingDepth,
    );
    at(
        &|n| format!("[{}]", "7".repeat(n)),
        MAX_NUMBER_LENGTH,
        JsonLimit::NumberLength,
    );
    // An exponent of 32 characters and more
    for n in 30..36 {
        for sign in ["", "-"] {
            check(&mut reused, &format!("[1e{sign}{}5]", "0".repeat(n)));
        }
    }
}
