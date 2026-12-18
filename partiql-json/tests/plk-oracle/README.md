# The reader's PLK oracle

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
