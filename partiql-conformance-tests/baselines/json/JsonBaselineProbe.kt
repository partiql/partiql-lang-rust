// Not built here. Copy into a partiql-lang-kotlin checkout at
// test/partiql-tests-runner/src/test/kotlin/org/partiql/runner/probe/ to regenerate the PLK columns
// of cases.tsv (see README.md).
package org.partiql.runner.probe

import org.junit.jupiter.api.Test
import org.partiql.runner.executor.VMEvalExecutor
import org.partiql.runner.schema.Assertion
import org.partiql.runner.schema.TestCase
import org.partiql.runner.test.TestLoader
import org.partiql.spi.errors.PRuntimeException
import java.io.File

/**
 * Runs each JSON eval case as the runner's TestRunner does, and writes one TSV line per case and
 * mode with the result and, for an error, its PError code and whether it came at compile time or
 * at runtime.
 */
class JsonBaselineProbe {

    private fun describe(t: Throwable): Pair<String, String> {
        var c: Throwable? = t
        while (c != null) {
            if (c is PRuntimeException) {
                val e = c.error
                return runCatching { e.name() }.getOrElse { e.code().toString() } to
                    runCatching { e.kind.name() }.getOrElse { "?" }
            }
            c = c.cause
        }
        return t.javaClass.simpleName to "-"
    }

    private fun clean(s: String?): String = (s ?: "").replace('\t', ' ').replace('\n', ' ').take(200)

    @Test
    fun probe() {
        val dir = File(System.getenv("JSON_PROBE_DIR") ?: error("set JSON_PROBE_DIR"))
        val out = File(System.getenv("JSON_PROBE_OUT") ?: error("set JSON_PROBE_OUT"))
        val lines = mutableListOf("file\tname\tmode\tassert\tplk\tphase\tcode\tkind\tdetail")
        dir.listFiles()!!.filter { it.name.endsWith(".ion") }.sortedBy { it.name }.forEach { file ->
            TestLoader.load(file.path).forEach { tc ->
                tc as TestCase.Eval
                val exec = VMEvalExecutor.Factory.create(tc.env, tc.compileOptions)
                var phase = "-"
                var err: Throwable? = null
                var matched = false
                try {
                    phase = "compile"
                    val stmt = exec.prepare(tc.statement)
                    phase = "runtime"
                    val actual = exec.execute(stmt)
                    val a = tc.assertion
                    if (a is Assertion.EvaluationSuccess) {
                        matched = exec.compare(actual, exec.fromIon(a.expectedResult))
                    }
                } catch (t: Throwable) {
                    err = t
                }
                val pass = when (tc.assertion) {
                    is Assertion.EvaluationSuccess -> err == null && matched
                    is Assertion.EvaluationFailure -> err != null
                }
                val (code, kind) = if (err != null) describe(err) else "-" to "-"
                lines += listOf(
                    file.name, tc.name, tc.compileOptions.toString(),
                    if (tc.assertion is Assertion.EvaluationSuccess) "success" else "fail",
                    if (pass) "pass" else "fail", if (err != null) phase else "-", code, kind,
                    clean(err?.message),
                ).joinToString("\t")
            }
        }
        out.writeText(lines.joinToString("\n") + "\n")
    }
}
