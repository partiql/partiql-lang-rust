"""Writes paths over strings the path computes, for `../data/computed_golden.tsv` (see README.md).

A computed string is a `.keyvalue()` key, a `.type()` name or a `.string()` result. The predicates are mostly
`starts with` and comparisons, over documents small enough that both truth values come up.

Usage: python3 gen_computed.py > cases.hex
"""
import random

rng = random.Random(7)

DOCS = [
    '{"abc":1,"x":2,"ab":"abd"}',
    '[12,"12",true,null,"abc",1.5,2e0,[1],{"a":"b"}]',
    '"abc"',
    '{"a":{"abc":"abcd"},"b":["ab","a",7]}',
    '{"d":"2024-01-27","t":"12:30:45","n":"12"}',
    "[]",
]
SOURCES = """$ $[*] $.* $.keyvalue() $[*].keyvalue() $.*.keyvalue() $.keyvalue().key $.keyvalue().value
$.keyvalue().key.string() $.*.type() $[*].type() $[*].string() $.*.string() $.*[*].string() $.d.date().string()""".split()
OPERANDS = """@ @.* @[*] @.key @.value @.key.* @.key[0] @.key[*] @.key[last] @.type() @.type().type() @.string()
@.string().type() @.string().double() @.string().date() @.string().boolean() @.string().bigint()
@.string().decimal(4,1) @.string().time() @.string().timestamp() @.double() @.key.type() @.key.string() @.key.size()
@.key.double() @.key.number() @.key.boolean() @.key.date() @.key.ceiling() @.key.keyvalue() @.value.string()
@.id.string() -@.key""".split() + ["@.key + 1"]
TEXTS = ["", "a", "ab", "abc", "abcde", "s", "o", "n", "tr", "1", "2"]
COMPARISONS = ["==", "!=", "<", "<=", ">", ">="]


def predicate(x):
    text = '"%s"' % rng.choice(TEXTS)
    starts = "%s starts with %s" % (x, text)
    comparison = "%s %s " % (x, rng.choice(COMPARISONS))
    return rng.choices(
        [starts, comparison + text, "(%s) is unknown" % starts, "!(%s)" % starts,
         comparison + rng.choice(OPERANDS), "exists(%s)" % x],
        [40, 20, 10, 10, 10, 10],
    )[0]


def path():
    mode = rng.choice(["lax", "strict"])
    source, x = rng.choice(SOURCES), rng.choice(OPERANDS)
    if x[0] == "@" and rng.random() < 0.1:
        return "%s %s%s" % (mode, source, x[1:].split(" ")[0])
    tail = rng.choice([".key", ".value", ".type()", ".string()", ".size()"]) if rng.random() < 0.3 else ""
    return "%s %s ? (%s)%s" % (mode, source, predicate(x), tail)


cases = set()
while len(cases) < 3_000:
    cases.add((path(), rng.choice(DOCS)))
for p, d in sorted(cases):
    print("%s\t%s" % (p.encode().hex(), d.encode().hex()))
