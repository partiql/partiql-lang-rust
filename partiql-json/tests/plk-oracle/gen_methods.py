"""Writes the item methods' differential corpus: random method paths over random documents.

Usage: python3 gen_methods.py > cases.hex

Each line is `hex(path) <tab> hex(document)`, as for gen_eval.py. The paths call every item method of §9.46
GR 11g.ii.6 in both modes, alone, chained, in filters and in arithmetic. The documents hold numbers at type
boundaries, numeric strings, datetime strings, boolean strings, repeated keys and nested containers. The seed is
fixed, so the corpus is the same on every run. See README.md for the rest of the pipeline.
"""
import random

SEED = 20261219
COUNT = 20_000

rng = random.Random(SEED)

NUMBERS = [
    "0", "1", "-1", "7", "2.5", "3.5", "-2.5", "1.2", "-1.2", "1.8", "0.05", "1.50", "-1.50", "0.995", "1.0449",
    "123.456", "2147483647", "-2147483648", "2147483648", "-2147483649", "2147483647.5", "9223372036854775807",
    "-9223372036854775808", "9223372036854775808", "123456789012345678901234567890.5", "1e0", "1.5e0", "-2e0",
    "2.9e0", "-0e0", "0.1e0", "1e20", "1e23", "2e23", "1e300", "-1e300", "4.9e-324", "2.675e0", "1e19",
    "5.6843418860808015e-14", "123.456e10", "-1e-7",
]
STRINGS = [
    '"1"', '"7"', '" +7 "', '"2.5"', '"-1.5"', '" -2.5e1 "', '"1e2"', '"1e400"', '".5"', '"5."', '"-.5"',
    '"0x10"', '"1_000"', '"0b101"', '"NaN"', '"Infinity"', '"abc"', '""', '" "', '"1 2"', '"007.50"',
    '"123456789012345678901234567890.5"', '"9223372036854775807"', '"-0.05"', '"1.00000000000000000001e0"',
    '"true"', '"TRUE"', '" false "', '"yes"', '"t"', '"2024-01-31"', '" 2024-1-5 "', '"DATE \'2024-01-31\'"',
    '"date\'2024-02-29\'"', '"2023-02-29"', '"2024-13-01"', '"0000-01-01"', '"9999-12-31"', '"2024/01/31"',
    '"10:20:30"', '"10:20:30.123456"', '"1:2:3.5"', '"10:20:30+02:00"', '"10:20:30.999-05:30"',
    '"23:59:59.999999999+18:00"', '"10:20:30+18:01"', '"10:20:30+19:00"', '"24:00:00"', '"10:20"',
    '"10:20:30Z"', '"10:20:30."', '"TIME \'10:20:30\'"', '"2024-01-31 10:20:30.5"', '"2024-01-31 10:20:30+01:00"',
    '"2024-01-31T10:20:30"', '"2024-01-31  10:20:30"', '"TIMESTAMP \'2024-01-31 10:20:30\'"',
    '"2024-02-29 00:00:00-00:00"', '"a"', '"b"',
]
OTHERS = ["true", "false", "null"]
KEYS = ["a", "b", "c"]


def scalar():
    r = rng.random()
    if r < 0.45:
        return rng.choice(NUMBERS)
    if r < 0.9:
        return rng.choice(STRINGS)
    return rng.choice(OTHERS)


def doc(depth=0):
    r = rng.random()
    if depth >= 3 or r < 0.4:
        return scalar()
    if r < 0.7:
        return "[" + ",".join(doc(depth + 1) for _ in range(rng.randint(0, 4))) + "]"
    members = ['"%s":%s' % (rng.choice(KEYS), doc(depth + 1)) for _ in range(rng.randint(0, 4))]
    if members and rng.random() < 0.2:
        members.append(members[0].split(":", 1)[0] + ":" + doc(depth + 1))
    return "{" + ",".join(members) + "}"


METHODS = [
    "type()", "size()", "double()", "ceiling()", "floor()", "abs()", "keyvalue()", "bigint()", "integer()",
    "boolean()", "date()", "number()", "string()", "decimal()", "decimal(5)", "decimal(5, 2)", "decimal(3, 1)",
    "decimal(2, 2)", "decimal(38, 0)", "decimal(38, 38)", "time()", "time(3)", "time(9)", "time_tz()",
    "time_tz(2)", "timestamp()", "timestamp(0)", "timestamp_tz()", "timestamp_tz(9)",
]
# After `.keyvalue()`, the members a path reads.
KEYVALUE_STEPS = [".key", ".value", ".id", ".*", "[0]", "[*]"]


def accessor():
    return rng.choice([".a", ".b", ".*", "[*]", "[0]", "[last]", "[0, 0]"])


def methods(n):
    s = ""
    for _ in range(n):
        m = rng.choice(METHODS)
        s += "." + m
        if m == "keyvalue()" and rng.random() < 0.6:
            s += rng.choice(KEYVALUE_STEPS)
    return s


def chain(base):
    s = base
    for _ in range(rng.randint(0, 2)):
        s += accessor()
    return s + methods(rng.randint(1, 3))


def operand(base):
    r = rng.random()
    if r < 0.6:
        return chain(base)
    if r < 0.8:
        return rng.choice(['"2024-01-01"', '"10:00:00"', '"1"', '"a"']) + "." + rng.choice(METHODS)
    return rng.choice(["0", "1", "2.5", '"number"', '"string"', '"object"', "null", "true"])


def path():
    mode = rng.choice(["lax", "strict"])
    r = rng.random()
    if r < 0.55:
        return "%s %s" % (mode, chain("$"))
    if r < 0.8:
        op = rng.choice(["==", "!=", "<", "<=", ">", ">="])
        pred = "%s %s %s" % (operand("@"), op, operand("@"))
        if rng.random() < 0.2:
            pred = "(%s) is unknown" % pred
        elif rng.random() < 0.15:
            pred = "exists (%s)" % chain("@")
        elif rng.random() < 0.1:
            pred = "%s starts with \"%s\"" % (chain("@"), rng.choice(["a", "1", "2024"]))
        base = "$" + rng.choice(["", "[*]", ".*", ".a"])
        return "%s %s ? (%s)%s" % (mode, base, pred, methods(rng.randint(0, 1)))
    op = rng.choice(["+", "-", "*", "/", "%"])
    return "%s %s %s %s" % (mode, chain("$"), op, rng.choice(["1", "2", "0.5", chain("$")]))


def scalar_case():
    """One scalar and one or two methods: the conversions themselves."""
    mode = rng.choice(["lax", "lax", "strict"])
    return "%s $%s" % (mode, methods(rng.randint(1, 2))), scalar()


def filter_case():
    """An array of scalars filtered on a method, so a failed conversion is Unknown and the rest still answer."""
    items = ",".join(scalar() for _ in range(rng.randint(1, 5)))
    op = rng.choice(["==", "!=", "<", "<=", ">", ">="])
    m = rng.choice(METHODS)
    right = rng.choice(["0", "1", "2.5", '"number"', '"string"', '"TRUE"', "true", '"2024-01-01".date()',
                        '"10:00:00".time()', '"10:00:00+00:00".time_tz()', '"2024-01-01 00:00:00".timestamp()'])
    return "lax $[*] ? (@.%s %s %s)%s" % (m, op, right, methods(rng.randint(0, 1))), "[" + items + "]"


def keyvalue_case():
    """`.keyvalue()` over objects, with ids, member steps and chains."""
    d = doc(1) if rng.random() < 0.3 else "{" + ",".join(
        '"%s":%s' % (rng.choice(KEYS), scalar()) for _ in range(rng.randint(0, 4))) + "}"
    if rng.random() < 0.4:
        d = "[" + ",".join([d] + [doc(1) for _ in range(rng.randint(0, 2))]) + "]"
    base = rng.choice(["$", "$[*]", "$[0, 0]", "$.*", "$[*].*"])
    tail = rng.choice(KEYVALUE_STEPS + ["", ".keyvalue()", ".keyvalue().id", " ? (@.value > 1)",
                                        " ? (@.key == \"a\").value"])
    mode = rng.choice(["lax", "lax", "strict"])
    return "%s %s.keyvalue()%s" % (mode, base, tail), d


def main():
    out = []
    for _ in range(COUNT):
        r = rng.random()
        if r < 0.45:
            p, d = scalar_case()
        elif r < 0.6:
            p, d = filter_case()
        elif r < 0.75:
            p, d = keyvalue_case()
        else:
            p, d = path(), doc()
        out.append(p.encode().hex() + "\t" + d.encode().hex())
    print("\n".join(out))


main()
