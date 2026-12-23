# The path reader's oracle

PLK is PartiQL Kotlin (partiql-lang-kotlin), and PLR is PartiQL Rust (this repository).

`../data/reader_golden.tsv` holds 50,000 paths and PLK 1.9.0's answer for each. `../path_reader_golden.rs` checks
that PLR gives the same answer. Each line is `path <tab> answer`, with `\\`, `\t`, `\n`, `\r` and every character
outside printable ASCII escaped (`\u{2028}`). An answer is one of:

- `OK <tab> printed path`, PLK's `JsonPathPrinter` form;
- `SYNTAX <tab> offset <tab> reason`, a syntax error with its code point offset;
- `ERROR <tab> code <tab> LIMIT`, any other error, with `-` for no LIMIT.

The paths are the path strings of PLK's four path test files, some edge cases in `gen_paths.py`, and mutations of
them by token and character edits, with a fixed seed.

To make the file again, which is needed only when the PLK version changes:

1. Check out partiql-lang-kotlin at the tag, and run `./gradlew :partiql-spi:testClasses`.
2. Put the test runtime classpath of `partiql-spi` in `$CP`.
3. Run, with JDK 19 or later, whose `Double.toString` prints the shortest digits:

```sh
python3 gen_paths.py <partiql-lang-kotlin> > /tmp/paths.hex
javac -d /tmp/oracle -cp "$CP" PlkPathOracle.java
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.path.PlkPathOracle < /tmp/paths.hex > /tmp/answers.hex
python3 build_golden.py /tmp/paths.hex /tmp/answers.hex > ../data/reader_golden.tsv
```

# The numeric oracle

`../data/num_golden.tsv` holds 26,961 numeric operations and PLK 1.9.0's answer for each. `../num_golden.rs`
checks that PLR gives the same answer. Each line is `op <tab> a <tab> b <tab> answer`, with `-` for no `b`. A number
is `i:<int>` (INTEGER), `l:<long>` (BIGINT), `d:<unscaled>:<scale>:<precision>` (DECIMAL) or `f:<hex of the bits>`
(DOUBLE PRECISION). The ops are:

- `add`, `sub`, `mul`, `div` and `mod`, run by the path evaluator's own `arithmetic`, which widens the operands and
  calls PartiQL's operator;
- `neg`, the evaluator's `negate`;
- `cmp`, the sign of the exact comparison of `JsonPathItems.exact` values;
- `dbl`, the double a DECIMAL widens to, and `dec`, `NumberUtils.decimalOf` of a double;
- `idx`, a subscript's index.

An answer is a number, `E:<SQLSTATE>`, or -1, 0 or 1 for `cmp`. The cases are type boundaries, decimals of 1 to 100
digits with scales above and below their precision, and random numbers, with a fixed seed in `gen_numbers.py`.

To make the file again, with the classpath of step 2 above (JDK 17 is enough, because doubles are written as bits):

```sh
python3 gen_numbers.py > /tmp/numbers.txt
javac -d /tmp/oracle -cp "$CP" PlkNumberOracle.java
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.path.PlkNumberOracle < /tmp/numbers.txt > /tmp/answers.txt
paste /tmp/numbers.txt /tmp/answers.txt | awk -F'\t' 'BEGIN{OFS="\t"} NF==3{print $1,$2,"-",$3} NF==4{print}' > ../data/num_golden.tsv
```

# The writer's double oracle

`../data/double_cases.tsv` and `../data/double_random.txt` hold PLK 1.9.0's JSON text for doubles, from its own
`JsonTextWriter`. `../writer_golden.rs` checks that PLR writes the same text. `double_cases.tsv` has one
`bits <tab> text` line per chosen double: zeros, the extremes, every power of two, the double nearest each power of
ten and its neighbors, and doubles whose two nearest 17-digit decimals tie. `double_random.txt` has one text per line
for 100,000 doubles from random bits, then 10,000 from [2^50, 2^51). Its bits come from SplitMix64 with seed 6, and
the test makes them again.

To make the files again, with `$CP` as above:

```sh
javac -d /tmp/oracle -cp "$CP" PlkDoubleOracle.java
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.PlkDoubleOracle cases > ../data/double_cases.tsv
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.PlkDoubleOracle random > ../data/double_random.txt
```

PLK's digits don't depend on the JDK version: `NumberUtils.decimalOf` finds them with `BigDecimal`, not
`Double.toString`.

# The evaluator's oracle

`../data/eval_golden.tsv` holds 20,000 path and document pairs and PLK 1.9.0's answer for each. `../eval_golden.rs`
checks that PLR gives the same answer. Each line is `path <tab> document <tab> answer`, with `\\`, `\t`, `\n` and
`\r` escaped. An answer is one of:

- `OK <tab> sequence`, rendered as `JsonPathEvaluatorTest.render` does, except that a DOUBLE shows its bits;
- `STATUS <tab> SQLSTATE`, an exception condition;
- `FATAL <tab> code <tab> LIMIT`, a fatal error, with `-` for no LIMIT;
- `COMPILE`, a path PLK's reader refuses.

`gen_eval.py` makes the pairs from a small grammar of §9.46 with a fixed seed: both modes, every accessor, `last`,
filters with every predicate, and arithmetic at each numeric type's boundaries. Item methods are left out, for
`methods_golden.tsv` below. A DATE renders as `DATE(2024-01-31)`, and the other datetimes as their type and Java's
`toString` of their value, such as `TIMEZ(2)(10:20:30.990-05:30)`, as `JsonPathMethodsTest.renderItem` writes
them. To make the file again, with the classpath of step 2 above (JDK 17 is enough, because doubles are written as bits):

```sh
python3 gen_eval.py > /tmp/cases.hex
javac -d /tmp/oracle -cp "$CP" PlkEvalOracle.java
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.path.PlkEvalOracle < /tmp/cases.hex > /tmp/answers.hex
python3 build_eval_golden.py /tmp/cases.hex /tmp/answers.hex > ../data/eval_golden.tsv
```

`../data/methods_golden.tsv` is the same for the item methods: 20,000 pairs from `gen_methods.py`, run by the same
oracle. They are single scalars converted by one or two methods, filters over arrays of scalars on a method,
`.keyvalue()` with its ids and member steps, and paths that mix methods with accessors, filters and arithmetic. The
scalars include numbers at type boundaries, numeric, boolean and datetime strings, and strings that are close to
one of these but not one:

```sh
python3 gen_methods.py > /tmp/cases.hex
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.path.PlkEvalOracle < /tmp/cases.hex > /tmp/answers.hex
python3 build_eval_golden.py /tmp/cases.hex /tmp/answers.hex > ../data/methods_golden.tsv
```

`../data/computed_golden.tsv` is the same for strings the path computes: 3,000 pairs from `gen_computed.py`. A
`.keyvalue()` key, a `.type()` name or a `.string()` result goes to `starts with`, a comparison or another item
method. The other two files have such paths too, but `starts with` was never true there on a computed string:

```sh
python3 gen_computed.py > /tmp/cases.hex
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.path.PlkEvalOracle < /tmp/cases.hex > /tmp/answers.hex
python3 build_eval_golden.py /tmp/cases.hex /tmp/answers.hex > ../data/computed_golden.tsv
```

# The cast oracle

`../data/cast_golden.tsv` holds 13,442 casts and the answer of PLK 1.9.0's `JsonValueCast.cast`, the cast of
`JSON_VALUE ... RETURNING`. `../cast_golden.rs` checks that PLR gives the same answer. Each line is
`scalar <tab> type <tab> answer`. `PlkCastOracle.java` documents the forms. The scalars are PLK's 29
`JsonQueryOperatorsTest` literals, type boundaries, datetimes, and strings that probe PLK's `normalize` and Ion's
number syntax. Every scalar is cast to all 26 types in `gen_casts.py`.

PLK throws for 254 of the casts, with `IllegalArgumentException` or `ArithmeticException`, and 30 give a DECIMAL
whose unscaled value needs more than 96 bits. `../data/cast_differences.tsv` gives PLR's answer for each, with the
reason. The test fails if a PLK exception has no line there.

To make the file again, with the classpath of step 2 above:

```sh
python3 gen_casts.py > /tmp/casts.txt
javac -d /tmp/oracle -cp "$CP" PlkCastOracle.java
java -cp "/tmp/oracle:$CP" org.partiql.spi.internal.value.json.PlkCastOracle < /tmp/casts.txt > /tmp/answers.txt
paste /tmp/casts.txt /tmp/answers.txt > ../data/cast_golden.tsv
```

A TIMESTAMP cast from a TIME takes today's date, which the oracle writes as `today`.
