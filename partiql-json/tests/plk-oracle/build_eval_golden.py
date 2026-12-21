"""Joins the evaluator corpus and PLK's answers into `../data/eval_golden.tsv`.

Usage: python3 build_eval_golden.py cases.hex answers.hex > ../data/eval_golden.tsv

Each line is `path <tab> document <tab> answer`, with `\\`, `\t`, `\n` and `\r` escaped.
"""
import sys


def esc(s):
    return s.replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n").replace("\r", "\\r")


with open(sys.argv[1]) as cases, open(sys.argv[2]) as answers:
    for c, a in zip(cases, answers):
        p, d = c.strip().split("\t")
        path = bytes.fromhex(p).decode()
        doc = bytes.fromhex(d).decode()
        ans = bytes.fromhex(a.strip()).decode()
        print("\t".join([esc(path), esc(doc), esc(ans)]))
