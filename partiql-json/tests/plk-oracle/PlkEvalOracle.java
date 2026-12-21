// Runs PLK 1.9.0's SQL/JSON path evaluator on each path and document of a file and writes its answer, for the
// evaluator's golden file (see README.md). Not part of the build.
//
// Input: one case per line, `hex(path) <tab> hex(document)`, both UTF-8. Output: one answer per line, as hex of UTF-8:
//   OK <tab> rendered sequence | STATUS <tab> SQLSTATE | FATAL <tab> code <tab> LIMIT or - | COMPILE
// A sequence renders as `JsonPathEvaluatorTest.render` does, except that a DOUBLE shows its bits, so the answer
// doesn't depend on the JDK's `Double.toString`.
package org.partiql.spi.internal.value.json.path;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.HexFormat;
import java.util.Iterator;
import org.partiql.spi.errors.PError;
import org.partiql.spi.errors.PRuntimeException;
import org.partiql.spi.internal.value.json.JsonTextParser;
import org.partiql.spi.types.PType;
import org.partiql.spi.value.Datum;
import org.partiql.spi.value.Field;
import org.partiql.spi.value.JsonKind;

public final class PlkEvalOracle {
    public static void main(String[] args) throws Exception {
        HexFormat hex = HexFormat.of();
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(System.out, StandardCharsets.UTF_8));
        String line;
        while ((line = in.readLine()) != null) {
            String[] parts = line.split("\t", -1);
            String path = new String(hex.parseHex(parts[0]), StandardCharsets.UTF_8);
            String doc = new String(hex.parseHex(parts[1]), StandardCharsets.UTF_8);
            String answer;
            JsonPath compiled = null;
            try {
                compiled = JsonPathReader.INSTANCE.read(path);
            } catch (Throwable t) {
                compiled = null;
            }
            if (compiled == null) {
                answer = "COMPILE";
            } else {
                try {
                    Datum input = JsonTextParser.parse(doc, false);
                    JsonPathResult r = new JsonPathEvaluator(compiled, JsonPathEvaluator.MAX_ITEMS)
                        .evaluate(input, Collections.emptyMap());
                    if (r instanceof JsonPathResult.Sequence) {
                        StringBuilder b = new StringBuilder("OK\t(");
                        boolean first = true;
                        for (Datum d : ((JsonPathResult.Sequence) r).getItems()) {
                            if (!first) b.append(' ');
                            first = false;
                            render(d, b);
                        }
                        answer = b.append(')').toString();
                    } else {
                        answer = "STATUS\t" + ((JsonPathResult.Failure) r).getSqlState();
                    }
                } catch (PRuntimeException e) {
                    PError err = e.getError();
                    String limit = err.getOrNull("LIMIT", String.class);
                    answer = "FATAL\t" + name(err.code()) + "\t" + (limit == null ? "-" : limit);
                } catch (Throwable t) {
                    answer = "CRASH\t" + t.getClass().getName();
                }
            }
            out.write(hex.formatHex(answer.getBytes(StandardCharsets.UTF_8)));
            out.newLine();
        }
        out.flush();
    }

    private static void render(Datum d, StringBuilder b) {
        int k = d.getJsonKind();
        if (k == JsonKind.NULL) {
            b.append("null");
        } else if (k == JsonKind.ARRAY) {
            b.append('[');
            boolean first = true;
            for (Iterator<Datum> it = d.iterator(); it.hasNext(); ) {
                if (!first) b.append(',');
                first = false;
                render(it.next(), b);
            }
            b.append(']');
        } else if (k == JsonKind.OBJECT) {
            b.append('{');
            boolean first = true;
            for (Iterator<Field> it = d.getFields(); it.hasNext(); ) {
                Field f = it.next();
                if (!first) b.append(',');
                first = false;
                b.append('"').append(f.getName()).append("\":");
                render(f.getValue(), b);
            }
            b.append('}');
        } else {
            Datum s = d.getJsonScalar();
            switch (s.getType().code()) {
                case PType.STRING: b.append('"').append(s.getString()).append('"'); break;
                case PType.BOOL: b.append(s.getBoolean()); break;
                case PType.INTEGER: b.append(s.getInt()); break;
                case PType.BIGINT: b.append(s.getLong()).append('L'); break;
                case PType.DECIMAL:
                    b.append(s.getBigDecimal().toPlainString()).append('d')
                        .append(s.getType().getPrecision()).append(',').append(s.getType().getScale());
                    break;
                case PType.DOUBLE:
                    b.append(String.format("0x%016x", Double.doubleToRawLongBits(s.getDouble()))).append('e');
                    break;
                // Datetimes, which only item methods make, as `JsonPathMethodsTest.renderItem` writes them.
                case PType.DATE: b.append("DATE(").append(s.getLocalDate()).append(')'); break;
                case PType.TIME: b.append(s.getType()).append('(').append(s.getLocalTime()).append(')'); break;
                case PType.TIMEZ: b.append(s.getType()).append('(').append(s.getOffsetTime()).append(')'); break;
                case PType.TIMESTAMP:
                    b.append(s.getType()).append('(').append(s.getLocalDateTime()).append(')');
                    break;
                case PType.TIMESTAMPZ:
                    b.append(s.getType()).append('(').append(s.getOffsetDateTime()).append(')');
                    break;
                default: b.append("OTHER");
            }
        }
    }

    private static String name(int code) {
        if (code == PError.JSON_LIMIT_EXCEEDED) return "JSON_LIMIT_EXCEEDED";
        if (code == PError.FEATURE_NOT_SUPPORTED) return "FEATURE_NOT_SUPPORTED";
        return "CODE_" + code;
    }
}
