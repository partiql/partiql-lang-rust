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
