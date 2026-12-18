// Generates partiql-json's golden file from PLK's own JSON text parser and writer.
//
// This file is not built in partiql-lang-rust. To rerun it, see README.md in this directory: copy it into a
// partiql-lang-kotlin checkout at tag v1.9.0, under
// partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/, and run it as a JUnit test.
//
// It writes two files into the directory named by the GOLDEN_OUT environment variable:
// - text-golden.jsonl: one JSON object per line, an input and PLK's result for it.
// - java_ident.rs: the BMP ranges of Character.isJavaIdentifierStart and isJavaIdentifierPart, which Jackson
//   uses to find the end of a bad word.
//
// Two other modes replace the corpus in text-golden.jsonl:
// - JSON_TEST_SUITE=<dir>: one case per JSONTestSuite file in <dir>, read through parseUtf8. Its output, without
//   the `written` fields, is ../JSONTestSuite/test_parsing.jsonl, which holds the files themselves as well.
// - RANDOM_CASES=<n> and RANDOM_SEED=<seed>: n random texts, built from JSON values with up to two edits.

package org.partiql.spi.internal.value.json

import org.junit.jupiter.api.Test
import org.partiql.spi.errors.PRuntimeException
import org.partiql.spi.types.PType
import org.partiql.spi.value.Datum
import org.partiql.spi.value.JsonKind
import java.io.File

@Suppress("DEPRECATION")
class JsonTextGolden {

    /** A piece of an input: text, repeated text, or raw bytes for the UTF-8 entry. */
    sealed class Part {
        data class Text(val s: String, val repeat: Int = 1) : Part()
        data class Bytes(val hex: String, val repeat: Int = 1) : Part()
    }

    class Case(val name: String, val parts: List<Part>, val unique: Boolean, val utf8: Boolean)

    private val cases = mutableListOf<Case>()

    /** Whether a result records the writer's text. The JSONTestSuite mode leaves it out. */
    private var withWritten = true
    private val names = mutableSetOf<String>()

    private fun add(name: String, vararg parts: Part, unique: Boolean = false, utf8: Boolean = false) {
        require(names.add(name)) { "duplicate case name $name" }
        cases.add(Case(name, parts.toList(), unique, utf8))
    }

    private fun t(s: String) = Part.Text(s)
    private fun r(s: String, n: Int) = Part.Text(s, n)
    private fun b(hex: String, n: Int = 1) = Part.Bytes(hex, n)

    /** One text case. */
    private fun c(name: String, text: String, unique: Boolean = false) = add(name, t(text), unique = unique)

    private fun corpus() {
        // ---------------------------------------------------------------- PLK's JsonTextParserTest inputs
        c("plk: repeated members keep their order", "{\"b\": 1, \"a\": 2, \"b\": 3}")
        c("plk: nested values", "{\"a\": [true, false, null, \"x\"], \"o\": {}}")
        c("plk: root string", "\"abc\"")
        c("plk: root null with spaces", " null ")
        c("plk: empty array", "[]")
        c("plk: empty object", "{}")
        for (n in listOf(
            "7", "2147483647", "2147483648", "-9223372036854775808", "9223372036854775808", "10.5",
            "1234567890123456789012345678901234567890.5", "1000000000000000000000000000000000000000000", "1e3",
            "1.5E+2", "1e308", "-0", "1e-400", "1e309", "1e400", "-1e400",
        )) c("plk: number $n", n)
        c("plk: out of range in an array", "[1, 1e400]")
        c("plk: escapes", "\"a\\\"\\\\\\/\\b\\f\\n\\r\\tz\"")
        c("plk: escaped surrogate pair", "\"\\uD83D\\uDE00\"")
        c("plk: raw surrogate pair", "\"\uD83D\uDE00\"")
        c("plk: lone high", "\"\\uD800\"")
        c("plk: lone low", "\"\\uDC00\"")
        c("plk: lone high inside", "\"a\\uD800b\"")
        c("plk: lone high key", "{\"\\uD800\": 1}")
        for ((i, s) in listOf(
            "", " ", "abc", "1 2", "[1] [2]", "[1,]", "{\"a\": 1,}", "01", "\uFEFF[1]", "NaN", "Infinity", "[1] // c",
            "/* c */ 1", "{'a': 1}", "{a: 1}", "[\"a\u0001b\"]", "{\"a\": 1", "[1", "\"abc", "tru", "[1 2]",
            "{\"a\" 1}", "\"\\x\"", "-", "1.", ".5", "1e", "+1", "[Infinity]", "[1] x", "[}", "[1, 2,]",
        ).withIndex()) c("plk: invalid $i", s)
        c("plk: repeated key", "{\"a\": 1, \"a\": 2}", unique = true)
        c("plk: repeated nested key", "[{\"x\": {\"a\": 1, \"a\": 2}}]", unique = true)
        c("plk: same key in other objects", "{\"a\": {\"a\": 1}, \"b\": [{\"a\": 2}, {\"a\": 3}]}", unique = true)
        c("plk: keys by code point", "{\"a\": 1, \"A\": 2}", unique = true)
        add("plk: depth 255", r("[", 255), r("]", 255))
        add("plk: depth 256", r("[", 256), r("]", 256))
        add("plk: depth 200000", r("[", 200_000), r("]", 200_000))
        add("plk: number length 1000", r("1", 1000))
        add("plk: number length 1001", r("1", 1001))
        add("plk: minus and 1000 digits", t("-"), r("1", 1000))
        add("plk: 1000 digits and a fraction", r("1", 1000), t(".5"))
        add("plk: exponent of 1000 digits", t("1e"), r("9", 1000))
        add("plk: key length 50000", t("{\""), r("k", 50_000), t("\": 1}"))
        add("plk: key length 50001", t("{\""), r("k", 50_001), t("\": 1}"))
        add("plk: string length 5000000", t("\""), r("a", 5_000_000), t("\""))
        add("plk: string length 5000001", t("\""), r("a", 5_000_001), t("\""))
        add("plk: text length 20000001", r("x", 20_000_001))
        add("plk: preview of an out-of-range number", t("1"), r("0", 500), t("e400"))
        add("plk utf8: e acute", t("\"\u00e9\""), utf8 = true)
        add("plk utf8: invalid bytes", b("22ffc022"), utf8 = true)
        add("plk utf8: over 3 times the text limit", b("00", 60_000_001), utf8 = true)
        add("plk utf8: ascii one over the text limit", b("78", 20_000_001), utf8 = true)
        add("plk utf8: a string at the text limit", t("\""), r("x", 19_999_998), t("\""), utf8 = true)

        // ---------------------------------------------------------------- empty and ends early
        c("empty", "")
        c("one space", " ")
        c("all whitespace", "\t\r\n ")
        for (s in listOf(
            "{\"a\": 1", "\"abc", "-", "1e", "1e+", "[1", "{\"a\":", "{\"a\"", "{", "[", "{\"a", "\"\\", "\"\\u12",
            "[1,", "{\"a\":1,", "[1.5e", "{\"a\":1 ", "[\"a\"", "[[[", "{\"a\":[", "+", "-I", "tr", "[t", "\"a\\u",
            "{\"\\u", "-0.", "1.5E-",
        )) c("ends early: $s", s)

        // ---------------------------------------------------------------- more text after the value
        for (s in listOf(
            "1 2", "[1] [2]", "1 \"a", "\"a\" \"b\"", "{} {}", "[]1", "1 [", "true false", "null null", "\"a\"1",
            "1 {", "[] \"unterminated", "1\n2", "1\t2", "1\r2", "1 \"\\x",
        )) c("more text: $s", s)

        // ---------------------------------------------------------------- a bad token after the root value
        for (s in listOf(
            "[1] x", "1 /", "1 01", "1 -x", "1 NaN", "1 -", "1 2x", "[1] ]", "1 ]", "1 }", "1 ,", "[1],2",
            "1 tru", "1 +1", "1 .5", "1 \u000b", "1 Infinity", "[] -Infinity", "1 1.e5", "1 #",
        )) c("after root: $s", s)
        add("after root: 1001 digits", t("1 "), r("2", 1001))
        add("after root: minus and 1000 digits", t("1 -"), r("2", 1000))

        // ---------------------------------------------------------------- a character that can't come here
        for (s in listOf(
            "[1,]", "[}", "[1 2]", "{\"a\" 1}", "{\"a\"}", "1 ]", "{\"a\": 1}}", "{\"a\":}", "[,1]", "{]", "[1:2]",
            "{\"a\"::1}", "{\"a\":1 \"b\":2}", "]", "}", ",", ":", "[\"a\":1]", "{\"a\":1]", "[1}", "{\"a\":,}",
            "{\"a\":]", "[[1]2]", "{\"a\":1,,}", "[1,,2]",
        )) c("unexpected: $s", s)

        // ---------------------------------------------------------------- words
        for (s in listOf(
            "abc", "tru", "truex", "nul", "nulx", "fals", "falsey", "true1", "[true$]", "\$x", "_abc", "a\u0301",
            "\u0660", "\uD835\uDC00", "tru\u0001", "[tr]", "{\"a\":tru}", "\u00fc", "true\u200D", "null\uFEFF",
            "\u00e9", "[\u00e9]", "trUe", "true_", "nULL", "[falsex]", "{\"a\":nul}", "true\u00e9", "true\uD835\uDC00",
            "tru\uD835\uDC00", "\u20ac", "\u203f", "\u2160", "\u0300", "a\u0000b", "Nx", "Ix", "Nab", "Inf",
            "NaNx", "Infinityx", "INF",
        )) c("word: $s", s)
        add("word: 300 letters", r("a", 300))
        add("word: true then 300 letters", t("true"), r("a", 300))
        add("word: 255 letters", r("b", 255))
        add("word: 256 letters", r("b", 256))
        add("word: 257 letters", r("b", 257))
        add("word: 300 letters in an array", t("[1,"), r("a", 300), t("]"))

        // ---------------------------------------------------------------- another character that starts no token
        for (s in listOf(
            "#", ".5", "\uFEFF", "\u00a0", "@", "'a'", "*", ")", "\u007f", "[#]", "{\"a\":#}", "[.5]", "\uD83D\uDE00",
            "[\uD83D\uDE00]", "\u2028", "\u3000", "=", "\\", "[1,'a']", "<",
        )) c("no token: $s", s)

        // ---------------------------------------------------------------- control characters outside a string
        for ((n, s) in listOf(
            "vt" to "\u000b", "ff" to "\u000c", "nul" to "\u0000", "vt after array" to "[1]\u000b",
            "soh in array" to "[1,\u00012]", "bel before colon" to "{\"a\"\u0007:1}", "nul after colon" to "{\"a\":\u00001}",
            "soh after comma" to "{\"a\":1,\u0001\"b\":2}", "soh at start of array" to "[\u0001]",
            "us after root" to "1 \u001f", "vt after root number" to "1\u000b", "esc" to "\u001b",
        )) c("control: $n", s)

        // ---------------------------------------------------------------- comments
        for (s in listOf(
            "/* c */ 1", "[1] // c", "[1,/*x*/2]", "{\"a\"/**/:1}", "{\"a\":/**/1}", "[/]", "1/", "[1/]", "//",
            "{/**/\"a\":1}", "[1/**/]", "{\"a\":1/**/}", "{\"a\":1,/**/\"b\":2}", "/",
        )) c("comment: $s", s)

        // ---------------------------------------------------------------- keys that aren't strings
        for (s in listOf(
            "{'a': 1}", "{a: 1}", "{,}", "{\"a\": 1,}", "{1:2}", "{null:1}", "{[]:1}", "{\u00e9:1}", "{\"a\":1,b:2}",
            "{\"a\":1, }", "{\uD83D\uDE00:1}",
        )) c("key not a string: $s", s)

        // ---------------------------------------------------------------- strings
        for ((n, s) in listOf(
            "soh" to "[\"a\u0001b\"]", "us" to "\"\u001f\"", "soh in key" to "{\"a\u0001\":1}", "raw tab" to "\"\t\"",
            "raw del" to "\"\u007f\"", "raw lf" to "\"a\nb\"", "nul" to "\"\u0000\"",
        )) c("control in string: $n", s)
        for (s in listOf(
            "\"\\x\"", "\"\u00e9\\x\"", "\"\\'\"", "\"\\U0041\"", "{\"\\x\":1}", "\"\\\uD83D\uDE00\"", "\"\\0\"",
            "\"\\a\"", "\"\\\u00e9\"", "[\"\\v\"]",
        )) c("invalid escape: $s", s)
        for (s in listOf(
            "\"\\u12G4\"", "\"\\u12\"", "\"\\u\"", "\"\\uZZZZ\"", "{\"\\u00G0\":1}", "\"\\u00\u00e9\"", "\"\\u-123\"",
            "\"\\u\uD83D\uDE00\"",
        )) c("bad hex: $s", s)
        for (s in listOf(
            "\"\\u0041\\u00e9\\u20AC\"", "\"\\u0000\"", "\"\\u001f\"", "\"\u00e9\u20ac\uD83D\uDE00\"", "\"\\ud83d\\ude00\"",
            "\"\\u007F\\u2028\"", "\"\u2028\u2029\"", "\"\"", "\"\\/\"",
        )) c("string: $s", s)

        // ---------------------------------------------------------------- surrogates
        for ((n, s) in listOf(
            "lone high" to "\"\\uD800\"", "lone low" to "\"\\uDC00\"", "reversed" to "\"\\uDC00\\uD800\"",
            "high then A" to "\"\\uD800A\"", "high then raw astral" to "\"\\uD800\uD83D\uDE00\"",
            "high high low" to "\"\\uD800\\uD800\\uDC00\"", "raw astral then low" to "\"\uD83D\uDE00\\uDC00\"",
            "high at end of array" to "[\"\\uDBFF\"]", "high then escape" to "\"\\uD800\\n\"",
            "high then bad escape" to "\"\\uD800\\x\"", "lone then control" to "\"\\uD800\u0001\"",
            "lone in nested" to "[[{\"a\":[\"\\uDFFF\"]}]]", "lone then syntax error" to "[\"\\uD800\", ]",
            "lone key then value" to "{\"\\uDC00\":\"x\"}",
        )) c("surrogate: $n", s)
        c("surrogate: lone key, unique keys", "{\"\\uD800\":1}", unique = true)

        // ---------------------------------------------------------------- numbers
        for (s in listOf(
            "01", "-01", "[01]", "00", "-00", "0.", "[-0x]", "0x", "-x", "--1", "-.5", "[-]", "-Inf", "-Ix", "-INF",
            "-Infinity", "[-Infinity]", "-NaN", "-INFx", "-Infinityx", "1.", "1.e5", "1ex", "1.5ex", "[1.]", "[1.e5]",
            "[1ex]", "1e+x", "[1.5e+]", "0.e5", "[0ex]", "1E", "-1.", "+1", "+", "[+1]", "+Infinity", "+INF", "+Ix",
            "+-1", "+I", "NaN", "Infinity", "{\"a\":NaN}", "1x", "1]", "1.5x", "1e5x", "-1x", "0]", "1,", "1\"a\"",
            "1#", "[1x]", "1.5.2", "1e5.5", "[1.5.2]", "{\"a\":1x}", "[1e5x]", "[0.e5]", "[-0.e5]", "[1.5ex]",
            "{\"a\":0.e1}", "1.5e", "0.5.", "-0.5e+", "[1.5e+x]", "1e5e5", "[1e5e5]", "0e", "[0.]", "0-1", "[0-1]",
            "1-", "[1-]", "1+", "[1+]", "1e--5", "1.-5",
        )) c("number syntax: $s", s)
        add("number: 1001 ones then x", r("1", 1001), t("x"))
        add("number: 1001 ones then x in an array", t("["), r("1", 1001), t("x]"))
        for (s in listOf(
            "0", "-0", "0.0", "-0.0", "0.001", "10.50", "-0e0", "0e0", "0E+00", "-0.0e-0", "1E-7", "1.0", "-1.5e-7",
            "2147483648", "-2147483648", "-2147483649", "9223372036854775807", "-9223372036854775809",
            "1.7976931348623157e308", "1.7976931348623159e308", "4.9e-324", "2.4e-324", "2.5e-324", "1e-325",
            "123456789012345678901234567890123456789", "12345678901234567890123456789012345678",
            "1234567890123456789012345678901234567890", "-123456789012345678901234567890123456789",
            "0.12345678901234567890123456789012345678", "0.123456789012345678901234567890123456789",
            "0.1234567890123456789012345678901234567890", "1.2345678901234567890123456789012345678",
            "1.23456789012345678901234567890123456789", "100000000000000000000000000000000000000",
            "-100000000000000000000000000000000000000", "99999999999999999999999999999999999999",
            "170141183460469231731687303715884105727", "170141183460469231731687303715884105728",
            "0.000000000000000000000000000000000000000001", "1125899906842624.25", "5e-324", "1e23",
            "0.30000000000000004", "123.456e-2", "[1, -1, 1.0, -1.0, 1e0, -1e-0]", "{\"a\":-0.0,\"b\":0.00}",
        )) c("number value: $s", s)
        add("number: scale 998", t("0."), r("0", 997), t("1"))
        add("number: 1000 characters with a minus and a point", t("-0."), r("1", 997))
        add("number: 1001 characters with a minus and a point", t("-0."), r("1", 998))
        add("number: 1000 digit fraction", t("0."), r("5", 998))
        add("number: 999 nines", r("9", 999))
        add("number: 1000 nines", r("9", 1000))
        add("number: 500 digits and e400", t("5"), r("0", 499), t("e-400"))
        add("number: 40 digits out of range", r("9", 40), t("e400"))

        // ---------------------------------------------------------------- repeated keys
        c("unique: repeated key", "{\"a\": 1, \"a\": 2}", unique = true)
        c("unique: repeated key off", "{\"a\": 1, \"a\": 2}")
        c("unique: nested repeat", "[{\"x\": {\"a\": 1, \"a\": 2}}]", unique = true)
        c("unique: escaped repeat", "{\"a\":1,\"\\u0061\":2}", unique = true)
        c("unique: outer repeat after inner", "{\"a\":1,\"b\":{\"a\":2},\"a\":3}", unique = true)
        c("unique: empty key repeat", "{\"\":1,\"\":2}", unique = true)
        c("unique: e acute escaped repeat", "{\"\u00e9\":1,\"\\u00e9\":2}", unique = true)
        c("unique: astral escaped repeat", "{\"\uD83D\uDE00\":1,\"\\uD83D\\uDE00\":2}", unique = true)
        c("unique: no repeat", "{\"a\":1,\"b\":2,\"c\":{\"a\":1,\"b\":[{\"a\":1}]}}", unique = true)
        c("unique: case differs", "{\"a\":1,\"A\":2}", unique = true)
        c("unique: combining mark not normalized", "{\"\u00e9\":1,\"e\u0301\":2}", unique = true)
        c("unique: repeat before syntax error", "{\"a\": 1, \"a\": 2, \"b\": [1,]}", unique = true)
        c("unique: third member repeats first", "{\"a\":1,\"b\":2,\"a\":3}", unique = true)
        c("unique: repeat in second object", "[{\"a\":1},{\"b\":1,\"b\":2}]", unique = true)
        c("unique: repeat with string value", "{\"a\":1,\"a\":\"x\"}", unique = true)
        c("unique: repeat with bad string value", "{\"a\":1,\"a\":\"\\x\"}", unique = true)
        c("unique: repeat with open array", "{\"a\":1,\"a\":[}", unique = true)
        add("unique: long key repeated", t("{\""), r("k", 50_000), t("\":1,\""), r("k", 50_000), t("\":2}"), unique = true)

        // ---------------------------------------------------------------- Jackson's lookahead
        for ((n, s, u) in listOf(
            Triple("lone key, value with leading zero", "{\"\\uD800\":01}", false),
            Triple("lone key, no colon", "{\"\\uD800\" 1}", false),
            Triple("lone key, ends after colon", "{\"\\uD800\":", false),
            Triple("lone key, bad word value", "{\"\\uD800\":tru}", false),
            Triple("lone key, bad string value", "{\"\\uD800\":\"\\x\"}", false),
            Triple("lone key, open array value", "{\"\\uD800\":[}", false),
            Triple("lone key, odd value", "{\"\\uD800\":#}", false),
            Triple("lone key, NaN value", "{\"\\uD800\":NaN}", false),
            Triple("lone key, number then x", "{\"\\uD800\":1x}", false),
            Triple("lone key, bad fraction", "{\"\\uD800\":1.x}", false),
            Triple("lone key, out of range", "{\"\\uD800\":1e400}", false),
            Triple("repeat, bad word value", "{\"a\":1,\"a\":tru}", true),
            Triple("repeat, odd value", "{\"a\":1,\"a\":#}", true),
            Triple("repeat, out of range value", "{\"a\":1,\"a\":1e400}", true),
            Triple("lone key in an array", "[{\"\\uD800\":01}]", false),
            Triple("lone key in an array, no colon", "[{\"\\uD800\" 1}]", false),
            Triple("lone second key", "{\"a\":1,\"\\uD800\":01}", false),
        )) c("lookahead: $n", s, u)
        add("lookahead: repeat, 1001 digit value", t("{\"a\":1,\"a\":"), r("1", 1001), t("}"), unique = true)
        add("lookahead: repeat, minus and 1000 digit value", t("{\"a\":1,\"a\":-"), r("1", 1000), t("}"), unique = true)
        add("lookahead: repeat, 1000 digits and a fraction", t("{\"a\":1,\"a\":"), r("1", 1000), t(".5}"), unique = true)
        add("lookahead: lone key, 1001 digit value", t("{\"\\uD800\":"), r("1", 1001), t("}"))
        add("lookahead: long key, no colon", t("{\""), r("k", 50_001), t("\" 1}"))
        add("lookahead: long key with lone surrogate", t("{\"\\uD800"), r("k", 50_001), t("\":1}"))
        add("lookahead: long key, bad value", t("{\""), r("k", 50_001), t("\":tru}"))
        add("lookahead: long string with bad escape", t("\""), r("a", 5_000_001), t("\\x\""))
        add("lookahead: long string with lone surrogate", t("\""), r("a", 5_000_001), t("\\uD800\""))
        add("lookahead: lone key, long string value", t("{\"\\uD800\":\""), r("a", 5_000_001), t("\"}"))
        add("lookahead: zero then 1000 digit exponent in a key value", t("{\"\\uD800\":0e"), r("1", 1000), t("}"))
        add("lookahead: 999 digits, point, exponent in a key value", t("{\"\\uD800\":"), r("1", 999), t(".5e1}"))

        // ---------------------------------------------------------------- limits at the bound and one past
        add("limit: depth 255 objects", r("{\"a\":", 254), t("{}"), r("}", 254))
        add("limit: depth 256 objects", r("{\"a\":", 255), t("{}"), r("}", 255))
        add("limit: depth 256 then a syntax error", r("[", 256), t("x"))
        add("limit: depth 255 then a syntax error", r("[", 255), t("x"))
        add("limit: depth 256 mixed", r("[{\"a\":", 128), r("}]", 128))
        add("limit: string of 2-byte chars at the bound", t("\""), r("\u00e9", 5_000_000), t("\""))
        add("limit: string of 2-byte chars past the bound", t("\""), r("\u00e9", 5_000_001), t("\""))
        add("limit: string of astral chars at the bound", t("\""), r("\uD83D\uDE00", 2_500_000), t("\""))
        add("limit: string of astral chars past the bound", t("\""), r("\uD83D\uDE00", 2_500_000), t("a\""))
        add("limit: string of escapes past the bound", t("\""), r("\\n", 5_000_001), t("\""))
        add("limit: string of 3-byte chars at the bound", t("\""), r("\u20ac", 5_000_000), t("\""))
        add("limit: key of astral chars at the bound", t("{\""), r("\uD83D\uDE00", 25_000), t("\":1}"))
        add("limit: key of astral chars past the bound", t("{\""), r("\uD83D\uDE00", 25_000), t("a\":1}"))
        add("limit: key of escapes past the bound", t("{\""), r("\\u0041", 50_001), t("\":1}"))
        add("limit: text at the bound", t("1"), r(" ", 19_999_999))
        add("limit: text past the bound", t("1"), r(" ", 20_000_000))
        add("limit: text of 3-byte chars past the bound", r("\u20ac", 20_000_001))
        add("limit: text of astral chars past the bound", r("\uD83D\uDE00", 10_000_000), t("1"))
        add("limit: text of astral chars at the bound", t("\""), r("\uD83D\uDE00", 2_500_000), t("\""), r(" ", 14_999_998))

        // ---------------------------------------------------------------- whitespace
        c("whitespace: all four", "\t[\n1\r\n,\r2 ]\r")
        c("whitespace: cr before close", "[1\r]")
        c("whitespace: before colon", "{\"a\" \t\r\n: 1}")

        // ---------------------------------------------------------------- the UTF-8 entry
        add("utf8: surrogate bytes", b("22eda08022"), utf8 = true)
        add("utf8: overlong", b("22c0af22"), utf8 = true)
        add("utf8: truncated", b("22e282"), utf8 = true)
        add("utf8: syntax error then bad bytes", t("[1,]"), b("ff"), utf8 = true)
        add("utf8: valid astral", t("[\"\uD83D\uDE00\"]"), utf8 = true)
        add("utf8: 20000000 units then a bad byte", r("x", 20_000_000), b("ff"), utf8 = true)
        add("utf8: 20000001 units then a bad byte", r("x", 20_000_001), b("ff"), utf8 = true)
        add("utf8: 60000000 bytes of 3-byte chars", b("e282ac", 20_000_000), utf8 = true)
        add("utf8: above U+10FFFF", b("22f490808022"), utf8 = true)
        add("utf8: BOM bytes", b("efbbbf"), t("[1]"), utf8 = true)

        // ---------------------------------------------------------------- long inputs, read by Jackson in chunks
        // Each case pads past 32,768 characters, so Jackson reads the text from a Reader, 4,000 characters at a time.
        // The bad token starts 2 characters before the boundary at 36,000.
        for ((n, bad) in listOf(
            "word" to "tru]", "string escape" to "\"ab\\x\"]", "control" to "\"a\u0001b\"]", "comment" to "/x]",
            "key not a string" to "{'a':1}]", "fraction" to "1.e5]", "exponent" to "1.5ex]", "leading zero" to "01]",
            "minus point" to "-.5]", "hex" to "\"\\u12G4\"]", "number" to "12345]", "astral" to "\"\uD83D\uDE00\"]",
            "true" to "true]", "long word" to "abcdefgh]", "ends early" to "\"abc",
        )) {
            // "[" then "0," repeated: 1 + 2 * 17999 = 35,999 characters, so the bad token starts at offset 35,999.
            add("chunked: $n", t("["), r("0,", 17_999), t(bad))
        }
        add("chunked: number across the boundary at the root", r(" ", 35_998), t("123x"))
        add("chunked: minus at the boundary", t("["), r("0,", 17_999), t("-"), t(".5]"))
    }

    /**
     * The bytes as hex parts, with a run of at least 32 bytes that repeats a unit of 1 to 8 bytes as one part with a
     * count, so the two JSONTestSuite files of 100,000 and 250,000 bytes stay small.
     */
    private fun packed(bytes: ByteArray): Array<Part> {
        fun hex(from: Int, to: Int) = (from until to).joinToString("") { String.format("%02x", bytes[it]) }
        val parts = mutableListOf<Part>()
        var lit = 0
        var i = 0
        while (i < bytes.size) {
            var bestUnit = 0
            var bestCount = 0
            for (unit in 1..8) {
                if (i + unit > bytes.size) break
                var n = 1
                while (i + (n + 1) * unit <= bytes.size &&
                    (0 until unit).all { bytes[i + n * unit + it] == bytes[i + it] }
                ) n++
                if (n * unit >= 32 && n * unit > bestCount * bestUnit) {
                    bestUnit = unit
                    bestCount = n
                }
            }
            if (bestUnit == 0) {
                i++
                continue
            }
            if (lit < i) parts.add(Part.Bytes(hex(lit, i)))
            parts.add(Part.Bytes(hex(i, i + bestUnit), bestCount))
            i += bestUnit * bestCount
            lit = i
        }
        if (lit < bytes.size || parts.isEmpty()) parts.add(Part.Bytes(hex(lit, bytes.size)))
        return parts.toTypedArray()
    }

    private fun build(c: Case): String {
        val sb = StringBuilder()
        for (p in c.parts) {
            when (p) {
                is Part.Text -> repeat(p.repeat) { sb.append(p.s) }
                is Part.Bytes -> error("bytes in a text case ${c.name}")
            }
        }
        return sb.toString()
    }

    private fun buildBytes(c: Case): ByteArray {
        val out = java.io.ByteArrayOutputStream()
        for (p in c.parts) {
            val chunk = when (p) {
                is Part.Text -> p.s.toByteArray(Charsets.UTF_8)
                is Part.Bytes -> p.hex.chunked(2).map { it.toInt(16).toByte() }.toByteArray()
            }
            val n = when (p) {
                is Part.Text -> p.repeat
                is Part.Bytes -> p.repeat
            }
            repeat(n) { out.write(chunk) }
        }
        return out.toByteArray()
    }

    /** PLK's test rendering (JsonTextParserTest.render), except that a DOUBLE shows its bits, so it is exact. */
    private fun render(d: Datum, out: StringBuilder) {
        when (d.jsonKind) {
            JsonKind.NULL -> out.append("null")
            JsonKind.ARRAY -> {
                out.append('[')
                var first = true
                for (e in d) {
                    if (!first) out.append(',')
                    first = false
                    render(e, out)
                }
                out.append(']')
            }
            JsonKind.OBJECT -> {
                out.append('{')
                var first = true
                for (f in d.fields.asSequence()) {
                    if (!first) out.append(',')
                    first = false
                    out.append(f.name).append(':')
                    render(f.value, out)
                }
                out.append('}')
            }
            else -> {
                val s = d.jsonScalar
                when (s.type.code()) {
                    PType.STRING -> out.append("STRING(").append(s.string).append(')')
                    PType.BOOL -> out.append("BOOL(").append(s.boolean).append(')')
                    PType.INTEGER -> out.append("INTEGER(").append(s.int).append(')')
                    PType.BIGINT -> out.append("BIGINT(").append(s.long).append(')')
                    PType.DECIMAL -> out.append("DECIMAL(").append(s.type.precision).append(',')
                        .append(s.type.scale).append(")(").append(s.bigDecimal.toPlainString()).append(')')
                    PType.DOUBLE -> out.append("DOUBLE(0x")
                        .append(String.format("%016x", java.lang.Double.doubleToRawLongBits(s.double))).append(')')
                    else -> out.append("OTHER(").append(s.type).append(')')
                }
            }
        }
    }

    /** FNV-1a, 64 bits, over UTF-8, for results too long to store. */
    private fun fnv(s: String): String {
        var h = -0x340d631b7bdddcdbL // 0xcbf29ce484222325
        for (byte in s.toByteArray(Charsets.UTF_8)) {
            h = h xor (byte.toLong() and 0xff)
            h *= 0x100000001b3L
        }
        return String.format("%016x", h)
    }

    private fun json(s: String): String {
        val sb = StringBuilder("\"")
        for (ch in s) {
            when {
                ch == '"' -> sb.append("\\\"")
                ch == '\\' -> sb.append("\\\\")
                ch.code < 0x20 || ch.code > 0x7e -> sb.append(String.format("\\u%04x", ch.code))
                else -> sb.append(ch)
            }
        }
        return sb.append('"').toString()
    }

    private fun checkNoLoneSurrogate(s: String, where: String) {
        var i = 0
        while (i < s.length) {
            if (Character.isHighSurrogate(s[i]) && i + 1 < s.length && Character.isLowSurrogate(s[i + 1])) {
                i += 2
                continue
            }
            require(!Character.isSurrogate(s[i])) { "a raw lone surrogate in $where" }
            i++
        }
    }

    /** Stored text of a result: the text itself when short, else its length and hash. */
    private fun stored(field: String, s: String): String =
        if (s.length <= 2_000) "${json(field)}:${json(s)}"
        else "${json(field + "_len")}:${s.length},${json(field + "_fnv")}:${json(fnv(s))}"

    private fun run(c: Case): String {
        val parts = c.parts.joinToString(",", "[", "]") { p ->
            when (p) {
                is Part.Text -> {
                    checkNoLoneSurrogate(p.s, c.name)
                    "{\"text\":${json(p.s)}" + (if (p.repeat != 1) ",\"repeat\":${p.repeat}" else "") + "}"
                }
                is Part.Bytes -> "{\"hex\":${json(p.hex)}" + (if (p.repeat != 1) ",\"repeat\":${p.repeat}" else "") + "}"
            }
        }
        // Each case runs on a new thread, so Jackson's thread-local buffer pool starts empty and a long text is read
        // in chunks of 4,000 characters, whatever ran before it.
        var result = ""
        val thread = Thread {
            result = try {
                val d = if (c.utf8) JsonTextParser.parseUtf8(buildBytes(c), c.unique) else JsonTextParser.parse(build(c), c.unique)
                val r = StringBuilder()
                render(d, r)
                val written = JsonTextWriter.write(d, Int.MAX_VALUE)!!
                if (withWritten) "{\"ok\":true,${stored("item", r.toString())},${stored("written", written)}}"
                else "{\"ok\":true,${stored("item", r.toString())}}"
            } catch (e: PRuntimeException) {
                val err = e.error
                val props = StringBuilder()
                for (key in listOf("REASON", "OFFSET", "LIMIT", "MAX", "VALUE", "TYPE", "FEATURE_NAME")) {
                    val v = err.getOrNull(key, Any::class.java) ?: continue
                    props.append(',').append(json(key.lowercase())).append(':')
                    when (v) {
                        is Number -> props.append(v.toLong())
                        else -> props.append(json(v.toString()))
                    }
                }
                "{\"ok\":false,\"code\":${json(err.name())}$props}"
            } catch (e: Throwable) {
                "{\"ok\":false,\"code\":\"UNCAUGHT\",\"class\":${json(e.javaClass.name)}}"
            }
        }
        thread.start()
        thread.join()
        return "{\"name\":${json(c.name)},\"entry\":${json(if (c.utf8) "utf8" else "text")},\"unique\":${c.unique}," +
            "\"input\":$parts,\"result\":$result}"
    }

    private fun ranges(p: (Char) -> Boolean): String {
        val sb = StringBuilder()
        var lo = -1
        for (cp in 0..0x10000) {
            val inSet = cp <= 0xFFFF && p(cp.toChar())
            if (inSet && lo < 0) lo = cp
            if (!inSet && lo >= 0) {
                sb.append(String.format("    (0x%04X, 0x%04X),\n", lo, cp - 1))
                lo = -1
            }
        }
        return sb.toString()
    }

    @Test
    fun generate() {
        val out = File(System.getenv("GOLDEN_OUT") ?: error("set GOLDEN_OUT to the output directory"))
        out.mkdirs()
        val randomN = System.getenv("RANDOM_CASES")?.toInt()
        val suite = System.getenv("JSON_TEST_SUITE")
        if (suite != null) {
            withWritten = false
            // Each file of JSONTestSuite's test_parsing, read as bytes through parseUtf8, with unique keys off.
            for (f in File(suite).listFiles()!!.filter { it.name.endsWith(".json") }.sortedBy { it.name }) {
                add(f.name, *packed(f.readBytes()), utf8 = true)
            }
        } else if (randomN != null) {
            val rnd = java.util.Random(System.getenv("RANDOM_SEED")?.toLong() ?: 1L)
            val toks = listOf("{", "}", "[", "]", ",", ":", "\"", "\\", "u", "D800", "DC00", "0", "1", "9", "-", "+",
                ".", "e", "E", "t", "r", "u", "e", "f", "a", "l", "s", "n", "x", " ", "\n", "\u0001", "\u000b", "\u00e9",
                "\uD83D\uDE00", "NaN", "Infinity", "true", "false", "null", "\"a\"", "\"\\uD800\"", "/", "*", "#", "\$",
                "\u0660", "\u200D", "I", "N", "\"k\":", "00", "1.5", "1e5", "{\"a\":1,\"a\":", "\\u")
            val scalars = listOf("0", "-0", "1", "-1", "10.5", "-0.0", "1e5", "1E-7", "0.001", "2147483648",
                "9223372036854775808", "123456789012345678901234567890123456789", "1e400", "true", "false", "null",
                "\"\"", "\"a\"", "\"\\n\"", "\"\\uD800\"", "\"\\uD83D\\uDE00\"", "\"\u00e9\"", "\"\uD83D\uDE00\"",
                "\"\\u0041\"", "0.5e+3", "1.25", "77")
            val keys = listOf("a", "b", "a", "\\u0061", "", "\u00e9", "\\uD800", "k")
            val junk = listOf("x", ",", ":", "]", "}", "[", "{", "\"", "\\", "/", "#", " ", "\n", "\u0001", "\u000b",
                "\u0000", "0", "-", ".", "e", "+", "\u00e9", "\uD83D\uDE00", "\u200D", "\u0660", "t", "N", "I")
            fun gen(depth: Int, sb: StringBuilder) {
                when (if (depth > 4) 0 else rnd.nextInt(4)) {
                    0, 1 -> sb.append(scalars[rnd.nextInt(scalars.size)])
                    2 -> {
                        sb.append('[')
                        val n = rnd.nextInt(4)
                        for (j in 0 until n) { if (j > 0) sb.append(if (rnd.nextInt(8) == 0) ", " else ","); gen(depth + 1, sb) }
                        sb.append(']')
                    }
                    else -> {
                        sb.append('{')
                        val n = rnd.nextInt(4)
                        for (j in 0 until n) {
                            if (j > 0) sb.append(',')
                            sb.append('"').append(keys[rnd.nextInt(keys.size)]).append('"').append(if (rnd.nextBoolean()) ":" else " : ")
                            gen(depth + 1, sb)
                        }
                        sb.append('}')
                    }
                }
            }
            for (i in 0 until randomN) {
                val sb = StringBuilder()
                if (rnd.nextInt(5) == 0) sb.append(' ')
                gen(0, sb)
                repeat(rnd.nextInt(3)) {
                    val at = rnd.nextInt(sb.length + 1)
                    when (rnd.nextInt(3)) {
                        0 -> sb.insert(at, junk[rnd.nextInt(junk.size)])
                        1 -> if (at < sb.length && !Character.isSurrogate(sb[at])) sb.deleteCharAt(at)
                        else -> if (at < sb.length && !Character.isSurrogate(sb[at])) sb.setCharAt(at, junk[rnd.nextInt(junk.size)][0].let { if (Character.isSurrogate(it)) 'x' else it })
                    }
                }
                if (rnd.nextInt(20) == 0) sb.append(" 1".repeat(1 + rnd.nextInt(2)))
                if (rnd.nextInt(30) == 0) sb.insert(rnd.nextInt(sb.length + 1), "9".repeat(995 + rnd.nextInt(10)))
                val str = sb.toString()
                if (runCatching { checkNoLoneSurrogate(str, "") }.isFailure) continue
                add("random $i", t(str), unique = rnd.nextBoolean())
            }
        } else {
            corpus()
        }
        val jdk = "${System.getProperty("java.vendor")} ${System.getProperty("java.version")}"
        File(out, "text-golden.jsonl").printWriter().use { w ->
            w.println(
                "{\"generator\":\"JsonTextGolden.kt\",\"plk\":\"v1.9.0 4b392736\",\"jackson\":" +
                    json(com.fasterxml.jackson.core.json.PackageVersion.VERSION.toString()) + ",\"jdk\":${json(jdk)}," +
                    "\"cases\":${cases.size}}"
            )
            for (c in cases) w.println(run(c))
        }
        File(out, "java_ident.rs").printWriter().use { w ->
            w.println("// @generated by partiql-json/tests/data/plk-golden/JsonTextGolden.kt on $jdk. Do not edit.")
            w.println("//")
            w.println("// The BMP ranges, inclusive, where Java's Character.isJavaIdentifierStart and isJavaIdentifierPart")
            w.println("// are true. Jackson tests one UTF-16 unit at a time, so a surrogate is in neither set.")
            w.println()
            w.println("pub(crate) const JAVA_IDENT_START: &[(u16, u16)] = &[")
            w.print(ranges { Character.isJavaIdentifierStart(it) })
            w.println("];")
            w.println()
            w.println("pub(crate) const JAVA_IDENT_PART: &[(u16, u16)] = &[")
            w.print(ranges { Character.isJavaIdentifierPart(it) })
            w.println("];")
        }
    }
}
