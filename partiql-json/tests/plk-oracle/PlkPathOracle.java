// Runs PLK 1.9.0's SQL/JSON path reader on each path of a file and writes its answer, for the reader's golden
// file (see README.md). Not part of the build.
//
// Input: one path per line, as hex of its UTF-8 bytes. Output: one answer per line, as hex of UTF-8:
//   OK <tab> printed path | SYNTAX <tab> offset <tab> reason | ERROR <tab> code <tab> LIMIT or -
package org.partiql.spi.internal.value.json.path;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.nio.charset.StandardCharsets;
import java.util.HexFormat;
import org.partiql.spi.errors.PError;
import org.partiql.spi.errors.PRuntimeException;

public final class PlkPathOracle {
    public static void main(String[] args) throws Exception {
        HexFormat hex = HexFormat.of();
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(System.out, StandardCharsets.UTF_8));
        String line;
        while ((line = in.readLine()) != null) {
            String path = new String(hex.parseHex(line), StandardCharsets.UTF_8);
            String answer;
            try {
                answer = "OK\t" + JsonPathReader.INSTANCE.read(path).toString();
            } catch (JsonPathSyntaxException e) {
                answer = "SYNTAX\t" + e.getPosition() + "\t" + e.getReason();
            } catch (PRuntimeException e) {
                PError err = e.getError();
                String limit = err.getOrNull("LIMIT", String.class);
                answer = "ERROR\t" + name(err.code()) + "\t" + (limit == null ? "-" : limit);
            } catch (Throwable t) {
                answer = "CRASH\t" + t.getClass().getName();
            }
            out.write(hex.formatHex(answer.getBytes(StandardCharsets.UTF_8)));
            out.newLine();
        }
        out.flush();
    }

    private static String name(int code) {
        if (code == PError.JSON_LIMIT_EXCEEDED) return "JSON_LIMIT_EXCEEDED";
        if (code == PError.FEATURE_NOT_SUPPORTED) return "FEATURE_NOT_SUPPORTED";
        if (code == PError.INVALID_JSON_PATH) return "INVALID_JSON_PATH";
        return "CODE_" + code;
    }
}
