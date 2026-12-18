// Runs PLK 1.9.0's SQL/JSON path arithmetic, negation and number comparison on each line of a file and writes its
// answer, for the numeric golden file (see README.md). Not part of the build.
//
// Input: `op <tab> a [<tab> b]`. A number is `i:<int>`, `l:<long>`, `d:<unscaled>:<scale>:<precision>` or
// `f:<hex of the double's bits>`. The ops are add, sub, mul, div, mod, neg, cmp (by exact value), dbl (the double a
// number widens to), dec (NumberUtils.decimalOf of a double) and idx (a subscript's index).
// Output: one answer per line: a number, `E:<SQLSTATE>`, or -1, 0 or 1 for cmp.
package org.partiql.spi.internal.value.json.path;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.math.RoundingMode;
import java.nio.charset.StandardCharsets;
import org.partiql.spi.types.PType;
import org.partiql.spi.utils.NumberUtils;
import org.partiql.spi.value.Datum;

public final class PlkNumberOracle {
    public static void main(String[] args) throws Exception {
        Method decimalOf = null;
        for (Method m : NumberUtils.class.getDeclaredMethods()) {
            if (m.getName().startsWith("decimalOf")) decimalOf = m;
        }
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(System.out, StandardCharsets.UTF_8));
        String line;
        while ((line = in.readLine()) != null) {
            String[] f = line.split("\t");
            String answer;
            try {
                Datum a = parse(f[1]);
                switch (f[0]) {
                    case "add": answer = render(arithmetic(BinaryOp.ADD, a, parse(f[2]))); break;
                    case "sub": answer = render(arithmetic(BinaryOp.SUBTRACT, a, parse(f[2]))); break;
                    case "mul": answer = render(arithmetic(BinaryOp.MULTIPLY, a, parse(f[2]))); break;
                    case "div": answer = render(arithmetic(BinaryOp.DIVIDE, a, parse(f[2]))); break;
                    case "mod": answer = render(arithmetic(BinaryOp.MODULO, a, parse(f[2]))); break;
                    case "neg": answer = render((Datum) call("negate", a)); break;
                    case "cmp":
                        answer = Integer.toString(Integer.signum(
                            JsonPathItems.INSTANCE.exact(a).compareTo(JsonPathItems.INSTANCE.exact(parse(f[2])))));
                        break;
                    case "dbl": answer = render(Datum.doublePrecision(JsonPathItems.INSTANCE.exact(a).doubleValue())); break;
                    case "dec": {
                        BigDecimal d = (BigDecimal) decimalOf.invoke(NumberUtils.INSTANCE, a.getDouble());
                        answer = "d:" + d.unscaledValue() + ":" + d.scale() + ":" + d.precision();
                        break;
                    }
                    case "idx": {
                        // JsonPathEvaluator.kt:304-313
                        BigDecimal t = JsonPathItems.INSTANCE.exact(a).setScale(0, RoundingMode.DOWN);
                        long v;
                        if (t.compareTo(BigDecimal.valueOf(Long.MAX_VALUE)) > 0) v = Long.MAX_VALUE;
                        else if (t.compareTo(BigDecimal.valueOf(Long.MIN_VALUE)) < 0) v = Long.MIN_VALUE;
                        else v = t.longValue();
                        answer = "l:" + v;
                        break;
                    }
                    default: answer = "BAD-OP";
                }
            } catch (InvocationTargetException e) {
                Throwable c = e.getCause();
                answer = c instanceof PathFailure ? "E:" + ((PathFailure) c).getSqlState() : "CRASH:" + c.getClass().getName();
            } catch (Throwable t) {
                answer = "CRASH:" + t.getClass().getName();
            }
            out.write(answer);
            out.newLine();
        }
        out.flush();
    }

    /** The evaluator's private `arithmetic` and `negate` (`JsonPathEvaluator.kt:463-500`), called by reflection. */
    private static Object call(String name, Object... args) throws Exception {
        for (Method m : JsonPathEvaluatorKt.class.getDeclaredMethods()) {
            if (m.getName().equals(name)) {
                m.setAccessible(true);
                return m.invoke(null, args);
            }
        }
        throw new IllegalStateException(name);
    }

    private static Datum arithmetic(BinaryOp op, Datum a, Datum b) throws Exception {
        return (Datum) call("arithmetic", op, a, b);
    }

    private static Datum parse(String s) {
        String[] p = s.split(":");
        switch (p[0]) {
            case "i": return Datum.integer(Integer.parseInt(p[1]));
            case "l": return Datum.bigint(Long.parseLong(p[1]));
            case "d": {
                BigDecimal v = new BigDecimal(new BigInteger(p[1]), Integer.parseInt(p[2]));
                return Datum.decimal(v, Integer.parseInt(p[3]), Integer.parseInt(p[2]));
            }
            case "f": return Datum.doublePrecision(Double.longBitsToDouble(Long.parseUnsignedLong(p[1], 16)));
            default: throw new IllegalArgumentException(s);
        }
    }

    private static String render(Datum d) {
        switch (d.getType().code()) {
            case PType.INTEGER: return "i:" + d.getInt();
            case PType.BIGINT: return "l:" + d.getLong();
            case PType.DECIMAL: {
                BigDecimal v = d.getBigDecimal();
                return "d:" + v.unscaledValue() + ":" + v.scale() + ":" + d.getType().getPrecision();
            }
            case PType.DOUBLE: return "f:" + Long.toHexString(Double.doubleToRawLongBits(d.getDouble()));
            default: return "TYPE:" + d.getType();
        }
    }
}
