"""Writes the inputs of the golden file and JSONTestSuite to a corpus directory, one file per input.

Usage, from the partiql-json directory: python3 fuzz/seed_corpus.py fuzz/corpus/fuzz_json_text
"""

import hashlib
import json
import os
import sys

# The largest seed. Longer inputs are the limit tests, which the fuzzer only slows down on.
MAX_SEED = 65536

FILES = ["plk-golden/text-golden.jsonl", "JSONTestSuite/test_parsing.jsonl"]


def main(out):
    data = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "tests", "data")
    os.makedirs(out, exist_ok=True)
    n = 0
    for name in FILES:
        with open(os.path.join(data, name), encoding="utf-8") as f:
            next(f)  # The header line.
            for line in f:
                case = json.loads(line)
                b = b"".join(
                    (p["text"].encode() if "text" in p else bytes.fromhex(p["hex"])) * p.get("repeat", 1)
                    for p in case["input"]
                )
                if len(b) <= MAX_SEED:
                    with open(os.path.join(out, hashlib.sha1(b).hexdigest()), "wb") as w:
                        w.write(b)
                    n += 1
    print(f"{n} seeds in {out}")


if __name__ == "__main__":
    main(sys.argv[1])
