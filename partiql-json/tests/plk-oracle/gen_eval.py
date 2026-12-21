"""Writes the evaluator's differential corpus: random paths over random documents.

Usage: python3 gen_eval.py > cases.hex

Each line is `hex(path) <tab> hex(document)`. The paths come from a small grammar of §9.46: both modes, every
accessor, `last`, filters with every predicate, and arithmetic at the boundaries of each numeric type. Item methods
are left out. The documents repeat keys and mix every scalar type. The seed is fixed, so the corpus is the same on
every run. See README.md for the rest of the pipeline.
"""
import random

SEED = 20261218
COUNT = 20_000

rng = random.Random(SEED)

KEYS = ["a", "b", "c", "a b", ""]
SCALARS = [
    "0", "1", "2", "-1", "7", "2147483647", "-2147483648", "2147483648", "9223372036854775807",
    "-9223372036854775808", "9223372036854775808", "1.5", "0.05", "10.50", "-2.5", "1e0", "0.1e0", "1.5e308",
    "-0e0", "1e-5", "123456789012345678901234567890.123456789", '"a"', '"ab"', '"b"', '""', '"A"', '"1"',
    "true", "false", "null",
]


def doc(depth=0):
    r = rng.random()
    if depth >= 3 or r < 0.4:
        return rng.choice(SCALARS)
    if r < 0.7:
        return "[" + ",".join(doc(depth + 1) for _ in range(rng.randint(0, 4))) + "]"
    members = []
    for _ in range(rng.randint(0, 4)):
        k = rng.choice(KEYS)
        members.append('"%s":%s' % (k, doc(depth + 1)))
    # A repeated key now and then.
    if members and rng.random() < 0.2:
        members.append(members[0].split(":", 1)[0] + ":" + doc(depth + 1))
    return "{" + ",".join(members) + "}"


LITERALS = ["0", "1", "2", "-1", "1.5", "0.05", "2147483647", "2147483648", "9223372036854775807", "1e0",
            "0.1", "0x10", '"a"', '""', "null", "true", "false"]


def key():
    k = rng.choice(KEYS)
    if k in ("a", "b", "c") and rng.random() < 0.7:
        return "." + k
    return '."%s"' % k


def subscript(depth):
    r = rng.random()
    if r < 0.3:
        return str(rng.randint(-1, 3))
    if r < 0.45:
        return "last"
    if r < 0.55:
        return "last - %d" % rng.randint(0, 2)
    if r < 0.7:
        return "%d to %s" % (rng.randint(-1, 2), rng.choice(["last", "1", "3", "0"]))
    if r < 0.8:
        return rng.choice(["1.7", "-0.5", "1e0", '"0"', "null"])
    return expr(depth + 1, in_filter=False, in_sub=True)


def accessor(depth, in_filter):
    r = rng.random()
    if r < 0.35:
        return key()
    if r < 0.45:
        return ".*"
    if r < 0.6:
        return "[*]"
    if r < 0.85:
        n = rng.randint(1, 3)
        return "[" + ", ".join(subscript(depth) for _ in range(n)) + "]"
    return " ? (" + pred(depth + 1) + ")"


def primary(depth, in_filter, in_sub):
    choices = ["$"] * 6 + ["lit"] * 2
    if in_filter:
        choices += ["@"] * 6
    if in_sub:
        choices += ["last"] * 2
    c = rng.choice(choices)
    if c == "lit":
        return rng.choice(LITERALS)
    return c


def chain(depth, in_filter, in_sub):
    s = primary(depth, in_filter, in_sub)
    if s in LITERALS and rng.random() < 0.5:
        return s
    for _ in range(rng.randint(0, 3 if depth < 2 else 1)):
        s += accessor(depth, in_filter)
    return s


def expr(depth=0, in_filter=False, in_sub=False):
    r = rng.random()
    if depth > 2 or r < 0.65:
        return chain(depth, in_filter, in_sub)
    if r < 0.75:
        return "-" + chain(depth, in_filter, in_sub)
    op = rng.choice(["+", "-", "*", "/", "%"])
    left = chain(depth, in_filter, in_sub)
    right = chain(depth, in_filter, in_sub)
    if rng.random() < 0.3:
        return "(%s %s %s)" % (left, op, right)
    return "%s %s %s" % (left, op, right)


def pred(depth):
    r = rng.random()
    if depth > 3 or r < 0.5:
        op = rng.choice(["==", "!=", "<>", "<", "<=", ">", ">="])
        return "%s %s %s" % (expr(depth, True), op, expr(depth, True))
    if r < 0.62:
        return "exists (%s)" % expr(depth, True)
    if r < 0.7:
        return '%s starts with "%s"' % (expr(depth, True), rng.choice(["a", "", "ab"]))
    if r < 0.78:
        return "(%s) is unknown" % pred(depth + 1)
    if r < 0.85:
        return "!(%s)" % pred(depth + 1)
    op = rng.choice(["&&", "||"])
    return "%s %s %s" % (pred(depth + 1), op, pred(depth + 1))


def main():
    out = []
    for _ in range(COUNT):
        mode = rng.choice(["lax", "strict"])
        p = "%s %s" % (mode, expr())
        d = doc()
        out.append(p.encode().hex() + "\t" + d.encode().hex())
    print("\n".join(out))


main()
