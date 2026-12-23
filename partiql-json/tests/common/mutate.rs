//! Random changes to JSON texts, for the tests that compare two ways to read a text.

/// SplitMix64, so the mutations need no third-party generator.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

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

/// A random change to `text`, at character boundaries, so the result is still a `str`.
pub fn mutate(rng: &mut Rng, text: &str) -> String {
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
