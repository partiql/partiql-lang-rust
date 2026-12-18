"""Writes the numeric oracle's input: one `op <tab> a [<tab> b]` line per case, with a fixed seed (see README.md).

Usage: python3 gen_numbers.py > /tmp/numbers.txt
"""
import random
import struct
from decimal import Decimal, getcontext

getcontext().prec = 2000
rng = random.Random(20261217)
I32 = [0, 1, -1, 2, -2, 3, -3, 7, -7, 10, 2**31 - 1, -2**31, 2**31 - 2, -2**31 + 1, 46341, -46341, 65536]
I64 = [0, 1, -1, 2, -2, 2**63 - 1, -2**63, 2**63 - 2, -2**63 + 1, 2**31, -2**31 - 1, 3037000500, 2**53, 2**53 + 1]


def bits(x):
    return struct.unpack("<Q", struct.pack("<d", x))[0]


def f(x):
    return "f:%x" % bits(x)


def rand_int():
    return "i:%d" % (rng.choice(I32) if rng.random() < 0.5 else rng.randint(-2**31, 2**31 - 1) >> rng.randint(0, 31))


def rand_long():
    return "l:%d" % (rng.choice(I64) if rng.random() < 0.5 else rng.randint(-2**63, 2**63 - 1) >> rng.randint(0, 63))


def rand_digits():
    n = rng.choice([1, 1, 2, 3, 4, 5, 9, 10, 11, 12, 17, 18, 19, 20, 30, 36, 37, 38, 39, 40, 45, 60, 100])
    kind = rng.random()
    if kind < 0.1:
        return 0, 1
    if kind < 0.25:
        return 10**n - 1, n
    if kind < 0.35:
        return 10**(n - 1), n
    if kind < 0.45:
        return 5 * 10**(n - 1) if n > 0 else 5, n
    return rng.randint(10**(n - 1), 10**n - 1), n


def rand_dec():
    u, n = rand_digits()
    if rng.random() < 0.5:
        u = -u
    scale = rng.choice([0, 0, 1, 2, 3, n, n + 1, n + 3, rng.randint(0, 45), 38, 40])
    p = n + rng.choice([0, 0, 0, 1, 2, 5, max(0, 38 - n), rng.randint(0, 20)])
    return "d:%d:%d:%d" % (u, scale, max(p, 1))


SPECIAL_DECS = ["d:5:2:1", "d:0:40:1", "d:1:40:1", "d:15:1:2", "d:70:1:2", "d:25:1:12", "d:1:0:1",
                "d:10000000:2:10", "d:3100000000000000000000000:19:38", "d:999999999999999999999999999999999:0:38",
                "d:100:2:10", "d:5:1:38", "d:0:2:1", "d:99999999999999999999999999999:0:29"]
SPECIAL_DOUBLES = [0.0, 1.0, -1.0, 0.5, 2.5, 0.1, 9.99, 1e308, -1e308, 5e-324, 2.0**53, 2.0**53 + 2, 1e23, 1e22,
                   2.0**63, -2.0**63, 1.5e300, 1e-300, 7.0, 3.0]


def rand_double():
    r = rng.random()
    if r < 0.2:
        return f(rng.choice(SPECIAL_DOUBLES))
    if r < 0.6:
        return f(rng.uniform(-1e6, 1e6) * 10.0 ** rng.randint(-10, 10))
    while True:
        x = struct.unpack("<d", struct.pack("<Q", rng.getrandbits(64)))[0]
        if x == x and abs(x) != float("inf"):
            return f(x)


def near_double(dec):
    """The double nearest a decimal, so a comparison reaches the exact path."""
    _, u, s, _ = dec.split(":")
    return f(float(Decimal(int(u)).scaleb(-int(s))))


def rand_num():
    r = rng.random()
    if r < 0.2:
        return rand_int()
    if r < 0.35:
        return rand_long()
    if r < 0.85:
        return rng.choice(SPECIAL_DECS) if rng.random() < 0.15 else rand_dec()
    return rand_double()


lines = []
for op in ["add", "sub", "mul", "div", "mod"]:
    for _ in range(3500):
        a, b = rand_num(), rand_num()
        if op in ("div", "mod") and rng.random() < 0.03:
            b = rng.choice(["i:0", "l:0", "d:0:3:1", "f:0"])
        lines.append("%s\t%s\t%s" % (op, a, b))
    for x in I32:
        for y in [1, -1, 0, 2, 2**31 - 1, -2**31]:
            lines.append("%s\ti:%d\ti:%d" % (op, x, y))
    for x in I64:
        for y in [1, -1, 0, 2, 2**63 - 1, -2**63]:
            lines.append("%s\tl:%d\tl:%d" % (op, x, y))
for _ in range(500):
    lines.append("neg\t%s" % rand_num())
for x in I32 + I64:
    lines.append("neg\tl:%d" % x if not -2**31 <= x < 2**31 else "neg\ti:%d" % x)
for _ in range(4000):
    a = rand_num()
    b = near_double(a) if a.startswith("d:") and rng.random() < 0.5 else rand_num()
    lines.append("cmp\t%s\t%s" % ((a, b) if rng.random() < 0.5 else (b, a)))
for _ in range(1500):
    lines.append("dbl\t%s" % rand_dec())
for _ in range(1500):
    lines.append("dec\t%s" % rand_double())
for _ in range(1000):
    lines.append("idx\t%s" % rand_num())
for line in lines:
    print(line)
