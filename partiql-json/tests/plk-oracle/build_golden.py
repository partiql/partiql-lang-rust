"""Joins the corpus and PLK's answers into reader_golden.tsv: one `path <tab> answer` line per path, escaped.

Usage: python3 build_golden.py paths.hex answers.hex > ../data/reader_golden.tsv
"""
import sys


def escape(s):
    out = []
    for c in s:
        o = ord(c)
        if c == "\\":
            out.append("\\\\")
        elif c == "\t":
            out.append("\\t")
        elif c == "\n":
            out.append("\\n")
        elif c == "\r":
            out.append("\\r")
        elif 0x20 <= o < 0x7F:
            out.append(c)
        else:
            out.append("\\u{%X}" % o)
    return "".join(out)


paths = [bytes.fromhex(l.strip()).decode("utf-8") for l in open(sys.argv[1])]
answers = [bytes.fromhex(l.strip()).decode("utf-8") for l in open(sys.argv[2])]
assert len(paths) == len(answers)
for p, a in zip(paths, answers):
    print(escape(p) + "\t" + escape(a))
