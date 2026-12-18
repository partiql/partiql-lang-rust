"""Writes the reader's differential corpus: PLK's test paths, mutated by token and character edits.

Usage: python3 gen_paths.py <PLK checkout at v1.9.0> > paths.hex

Each line is the hex of one path's UTF-8 bytes. The seed is fixed, so the corpus is the same on every run. See
README.md for the rest of the pipeline.
"""
import random
import re
import sys

SEED = 20261217
COUNT = 50_000
TESTS = [
    "partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathReaderTest.kt",
    "partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathEvaluatorTest.kt",
    "partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathMethodsTest.kt",
    "partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathsTest.kt",
]


def kotlin_strings(src):
    """The values of the Kotlin string literals in src that have no template."""
    out = []
    i = 0
    while True:
        i = src.find('"', i)
        if i < 0:
            return out
        if src.startswith('"""', i):
            j = src.find('"""', i + 3)
            i = j + 3 if j >= 0 else len(src)
            continue
        units, j, ok = [], i + 1, True
        while j < len(src) and src[j] != '"':
            c = src[j]
            if c == "\n":
                ok = False
                break
            if c == "\\":
                e = src[j + 1]
                if e == "u":
                    units.append(int(src[j + 2:j + 6], 16))
                    j += 6
                    continue
                units.append({"n": 10, "r": 13, "t": 9, '"': 34, "\\": 92, "$": 36, "'": 39, "b": 8}.get(e, ord(e)))
                j += 2
                continue
            if c == "$" and j + 1 < len(src) and re.match(r"[A-Za-z_{]", src[j + 1]):
                ok = False
            b = c.encode("utf-16-le")
            units.extend(int.from_bytes(b[k:k + 2], "little") for k in range(0, len(b), 2))
            j += 1
        if ok and j < len(src):
            s = b"".join(u.to_bytes(2, "little") for u in units).decode("utf-16-le", errors="surrogatepass")
            try:
                s.encode("utf-8")
                out.append(s)
            except UnicodeEncodeError:
                pass
        i = j + 1

# Paths no PLK test has: the edges of Java's double format, and long or deep literals.
EXTRA = [
    "lax " + d for d in [
        "1e-3", "9.99e-4", "1.0e7", "9999999e0", "9999999.5e0", "1e21", "1e22", "1e23", "2e-3", "5e-324", "4.9e-324",
        "1.7976931348623157e308", "1.7976931348623158e308", "1.8e308", "1e-400", "0.1e0", "123456.789e3",
        "0.30000000000000004e0", "1e16", "12345678e-3", "1.5e300", "0e0", "0.0e5", "2.2250738585072014e-308",
    ]
] + [
    "lax 0.05", "lax 0.000", "lax 100.", "lax 0." + "0" * 40 + "1", "lax 1" + "0" * 37, "lax 1" + "0" * 38,
    "lax " + "9" * 39 + ".5", "lax 0x" + "f" * 16, "lax 0x" + "0" * 20 + "1", "lax 0x" + "f" * 32,
    "lax 4294967296", "lax 18446744073709551616", "lax $.a" + ".b" * 254, "lax $.a" + ".b" * 255,
    "lax $.\\u0024", "lax $.a\\u0024", "lax \\u0024\\u0024", "lax \\u00241", "lax $.\\u0000",
    "lax $.\\u0301a", "lax $.a\\u0301", "lax $\\u0301", "lax $.\\u200Ca", "lax $.a\\u200C",
    "lax '\\uD83D\\\n\\uDE00'", "lax '\\uD83Dx'", "lax '\\uD83D\\uD83D\\uDE00'", "lax '\\uD800\\1'",
    "lax $.decimal(294)", "lax $.decimal(256)", "lax $.decimal(38, 39)", "lax $.time(0009)", "lax $.decimal(01)",
]


TOKEN = re.compile(r"\s+|\"(?:[^\"\\\n]|\\.)*\"|'(?:[^'\\\n]|\\.)*'|[$\w\\]+|\.\d+|\d[\w.]*|[!=<>&|]+|.", re.S)
VOCAB = [
    "lax", "strict", "$", "@", "last", "$x", "$$", "\\u0024", "\\u0024a", "\\u0061", "\\u{41}", "\\", "(", ")", "[",
    "]", ".", ",", "*", "?", "+", "-", "/", "%", "!", "==", "!=", "<>", "<", "<=", ">", ">=", "&&", "||", "=", "===",
    "!==", "--", "++", "<<=", ">>>", "{", "}", ";", ":", "~", "^", "to", "exists", "like_regex", "flag", "starts",
    "with", "is", "unknown", "null", "true", "false", "type", "size", "double", "ceiling", "floor", "abs", "keyvalue",
    "bigint", "boolean", "date", "integer", "number", "string", "decimal", "datetime", "time", "time_tz", "timestamp",
    "timestamp_tz", "0", "1", "01", "1.", ".5", "1.5", "1e3", "1e", "1e+", "1e400", "0x1F", "0x", "0b1", "1_0", "10n",
    "1a", "99999999999", "2147483648", "9223372036854775808", '"a"', "'b'", '"\\u00e9"', '"\\uD800"', '"\\uD83D\\uDE00"',
    '"\\x41"', '"\\0"', '"\\1"', '"\\u{41}"', '"', "'", "a", "_a", "\u00e9", "a\u0301", " ", "\t", "\n",
]
CHARS = [chr(c) for c in range(0x20, 0x7F)] + [
    "\n", "\r", "\t", "\x0b", "\x0c", "\x00", "\x01", "\x7f", "\u0085", "\u00a0", "\u00e9", "\u0301", "\u1680",
    "\u2000", "\u200b", "\u200c", "\u200d", "\u2028", "\u2029", "\u202f", "\u3000", "\ufeff", "\uffff", "\u0660",
    "\u2118", "\U0001F600", "\U0001D400", "\U000E0001",
]


def mutate(rng, path):
    toks = TOKEN.findall(path)
    for _ in range(rng.randint(1, 3)):
        op = rng.randrange(7)
        i = rng.randrange(len(toks) + 1)
        if op == 0 and toks:
            del toks[min(i, len(toks) - 1)]
        elif op == 1 and toks:
            j = min(i, len(toks) - 1)
            toks.insert(j, toks[j])
        elif op == 2 and len(toks) > 1:
            j = min(i, len(toks) - 2)
            toks[j], toks[j + 1] = toks[j + 1], toks[j]
        elif op == 3:
            toks.insert(i, rng.choice(VOCAB))
        elif op == 4 and toks:
            toks[min(i, len(toks) - 1)] = rng.choice(VOCAB)
        else:
            s = "".join(toks)
            k = rng.randrange(len(s) + 1)
            if op == 5:
                s = s[:k] + rng.choice(CHARS) + s[k:]
            else:
                s = s[:k] + s[k + 1:]
            toks = TOKEN.findall(s)
    return "".join(toks)


def main():
    root = sys.argv[1]
    seeds = []
    for t in TESTS:
        for s in kotlin_strings(open(f"{root}/{t}", encoding="utf-8").read()):
            if re.match(r"\s*(lax|strict)\b", s) and len(s) < 200 and s not in seeds:
                seeds.append(s)
    seeds.extend(e for e in EXTRA if e not in seeds)
    rng = random.Random(SEED)
    seen = set()
    out = []
    for s in seeds:
        seen.add(s)
        out.append(s)
    while len(out) < COUNT:
        p = mutate(rng, rng.choice(seeds))
        if p not in seen:
            seen.add(p)
            out.append(p)
    for p in out:
        print(p.encode("utf-8").hex())


main()
