// Writes PLK 1.9.0's JSON text for doubles, for the writer's golden files (see README.md). Not part of the build.
//
// Usage: java PlkDoubleOracle cases > double_cases.tsv
//        java PlkDoubleOracle random > double_random.txt
//
// `cases` writes one `bits <tab> text` line for each chosen double: zeros, the extremes, every power of two, the
// double nearest each power of ten and its two neighbors, and the ties of the double format. `random` writes one
// text per line for 100,000 doubles from random bits, then 10,000 from [2^50, 2^51), where ties occur. The bits
// come from SplitMix64 with seed 6, so the Rust test makes the same doubles without storing them.
package org.partiql.spi.internal.value.json;

import java.io.BufferedWriter;
import java.io.OutputStreamWriter;
import java.nio.charset.StandardCharsets;
import java.util.LinkedHashSet;
import java.util.Set;
import org.partiql.spi.value.Datum;

public final class PlkDoubleOracle {
    static final long SEED = 6L;
    static final int RANDOM = 100_000;
    static final int TIES = 10_000;

    private static long state = SEED;

    /** SplitMix64. */
    static long next() {
        long z = (state += 0x9E3779B97F4A7C15L);
        z = (z ^ (z >>> 30)) * 0xBF58476D1CE4E5B9L;
        z = (z ^ (z >>> 27)) * 0x94D049BB133111EBL;
        return z ^ (z >>> 31);
    }

    static String write(double d) {
        return JsonTextWriter.INSTANCE.write(Datum.jsonScalar(Datum.doublePrecision(d)), Integer.MAX_VALUE);
    }

    public static void main(String[] args) throws Exception {
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(System.out, StandardCharsets.UTF_8));
        if (args[0].equals("random")) {
            out.write("# PlkDoubleOracle random: SplitMix64 seed " + SEED + ", " + RANDOM + " finite doubles from random bits, then "
                + TIES + " from [2^50, 2^51). PLK v1.9.0 4b392736, JDK " + System.getProperty("java.version"));
            out.newLine();
            int n = 0;
            while (n < RANDOM) {
                double d = Double.longBitsToDouble(next());
                if (!Double.isFinite(d)) continue;
                out.write(write(d));
                out.newLine();
                n++;
            }
            for (int i = 0; i < TIES; i++) {
                long bits = (0x431L << 52) | (next() & ((1L << 52) - 1));
                out.write(write(Double.longBitsToDouble(bits)));
                out.newLine();
            }
        } else {
            Set<Double> ds = new LinkedHashSet<>();
            for (double d : new double[] {
                0.0, -0.0, Double.MIN_VALUE, -Double.MIN_VALUE, Double.MIN_NORMAL, Double.MAX_VALUE, -Double.MAX_VALUE,
                1.0, -1.0, 0.1, 0.2, 0.3, 1e3, 1.5e-7, -1.5e-7, 1e-7, 1e23, 9.999999999999999e22, 5.684341886080802E-14,
                5.6843418860808015E-14, 1125899906842624.25, 1125899906842624.75, 4.35, 2.5, 1e21, 1e22, 123456789.0,
                9007199254740991.0, 9007199254740992.0, 4503599627370496.5, 2.2250738585072009E-308,
                2.2250738585072014E-308, 4.9e-324, 1.7976931348623157e308,
            }) ds.add(d);
            for (int e = -1074; e <= 1023; e++) ds.add(Math.scalb(1.0, e));
            for (int e = -323; e <= 308; e++) {
                double d = Double.parseDouble("1e" + e);
                ds.add(d);
                ds.add(Math.nextUp(d));
                ds.add(Math.nextDown(d));
            }
            // Doubles in [2^50, 2^53) whose fraction is a quarter or three quarters: their exact values have 17
            // digits that end in 5, so the two 17-digit decimals around them can tie.
            for (long k = 0; k < 64; k++) {
                ds.add(1125899906842624.0 + k + 0.25);
                ds.add(1125899906842624.0 + k + 0.75);
                ds.add(-(2251799813685248.0 + k + 0.5));
            }
            for (double d : ds) {
                out.write(String.format("%016x", Double.doubleToRawLongBits(d)) + "\t" + write(d));
                out.newLine();
            }
        }
        out.flush();
    }
}
