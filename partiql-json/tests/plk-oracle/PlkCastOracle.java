// Runs PLK 1.9.0's `JsonValueCast.cast`, the `JSON_VALUE ... RETURNING` cast, on each line of a file and writes its
// answer, for the cast golden file (see README.md). Not part of the build.
//
// Input: `scalar <tab> type`. A scalar is `s:<hex of UTF-8>`, `b:<true|false>`, `i:<int>`, `l:<long>`,
// `d:<unscaled>:<scale>`, `f:<hex of the double's bits>`, `date:<y>:<m>:<d>`, `time:<h>:<m>:<s>:<nanos>`,
// `timez:<h>:<m>:<s>:<nanos>:<offset minutes>`, `ts:<y>:<m>:<d>:<h>:<m>:<s>:<nanos>` or
// `tsz:<y>:<m>:<d>:<h>:<m>:<s>:<nanos>:<offset minutes>`. A type is `STRING`, `VARCHAR(n)`, `CHAR(n)`, `TINYINT`,
// `SMALLINT`, `INT`, `BIGINT`, `DECIMAL(p,s)`, `REAL`, `DOUBLE`, `BOOL`, `DATE`, `TIME`, `TIMEZ`, `TIMESTAMP` or
// `TIMESTAMPZ`.
// Output: one answer per line: `NULL`, `E:<error code name>`, `HANG` when the cast takes more than 5 seconds, or a
// value: `s:<hex of UTF-8>`, `b:<bool>`, `n:<integer>`, `d:<unscaled>:<scale>`, `r:<hex of the float's bits>`,
// `f:<hex of the double's bits>` (`nan` for a NaN), or a datetime written as its input is, where a TIMESTAMP made
// from a time on today's date has the date `today`.
package org.partiql.spi.internal.value.json;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.nio.charset.StandardCharsets;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.time.OffsetTime;
import java.time.ZoneOffset;
import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import org.partiql.spi.errors.PError;
import org.partiql.spi.errors.PRuntimeException;
import org.partiql.spi.types.PType;
import org.partiql.spi.value.Datum;

public final class PlkCastOracle {
    private static final Map<Integer, String> CODES = new HashMap<>();

    public static void main(String[] args) throws Exception {
        for (Field f : PError.class.getFields()) {
            if (Modifier.isStatic(f.getModifiers()) && f.getType() == int.class) CODES.put(f.getInt(null), f.getName());
        }
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(System.out, StandardCharsets.UTF_8));
        ExecutorService pool = Executors.newCachedThreadPool(r -> {
            Thread t = new Thread(r);
            t.setDaemon(true);
            return t;
        });
        String line;
        while ((line = in.readLine()) != null) {
            String[] f = line.split("\t");
            Datum v = scalar(f[0]);
            PType type = type(f[1]);
            boolean fromTime = f[0].startsWith("time");
            Future<String> answer = pool.submit(() -> {
                try {
                    return render(JsonValueCast.INSTANCE.cast(v, type), fromTime);
                } catch (PRuntimeException e) {
                    String name = CODES.get(e.getError().code());
                    return "E:" + (name == null ? Integer.toString(e.getError().code()) : name);
                } catch (Throwable t) {
                    return "CRASH:" + t.getClass().getName();
                }
            });
            String a;
            try {
                a = answer.get(5, TimeUnit.SECONDS);
            } catch (TimeoutException e) {
                answer.cancel(true);
                a = "HANG";
            }
            out.write(a);
            out.newLine();
            out.flush();
        }
    }

    private static Datum scalar(String s) {
        String[] p = s.split(":", -1);
        switch (p[0]) {
            case "s": return Datum.string(new String(hex(p[1]), StandardCharsets.UTF_8));
            case "b": return Datum.bool(Boolean.parseBoolean(p[1]));
            case "i": return Datum.integer(Integer.parseInt(p[1]));
            case "l": return Datum.bigint(Long.parseLong(p[1]));
            case "d": {
                BigDecimal d = new BigDecimal(new BigInteger(p[1]), Integer.parseInt(p[2]));
                return Datum.decimal(d, Math.max(d.precision(), 1), d.scale());
            }
            case "f": return Datum.doublePrecision(Double.longBitsToDouble(Long.parseUnsignedLong(p[1], 16)));
            case "date": return Datum.date(date(p, 1));
            case "time": return Datum.time(time(p, 1), 9);
            case "timez": return Datum.timez(time(p, 1).atOffset(offset(p[5])), 9);
            case "ts": return Datum.timestamp(LocalDateTime.of(date(p, 1), time(p, 4)), 9);
            case "tsz": return Datum.timestampz(OffsetDateTime.of(date(p, 1), time(p, 4), offset(p[8])), 9);
            default: throw new IllegalArgumentException(s);
        }
    }

    private static LocalDate date(String[] p, int i) {
        return LocalDate.of(Integer.parseInt(p[i]), Integer.parseInt(p[i + 1]), Integer.parseInt(p[i + 2]));
    }

    private static LocalTime time(String[] p, int i) {
        return LocalTime.of(Integer.parseInt(p[i]), Integer.parseInt(p[i + 1]), Integer.parseInt(p[i + 2]), Integer.parseInt(p[i + 3]));
    }

    private static ZoneOffset offset(String minutes) {
        return ZoneOffset.ofTotalSeconds(Integer.parseInt(minutes) * 60);
    }

    private static PType type(String t) {
        if (t.startsWith("VARCHAR(")) return PType.varchar(arg(t, 0));
        if (t.startsWith("CHAR(")) return PType.character(arg(t, 0));
        if (t.startsWith("DECIMAL(")) return PType.decimal(arg(t, 0), arg(t, 1));
        switch (t) {
            case "STRING": return PType.string();
            case "TINYINT": return PType.tinyint();
            case "SMALLINT": return PType.smallint();
            case "INT": return PType.integer();
            case "BIGINT": return PType.bigint();
            case "REAL": return PType.real();
            case "DOUBLE": return PType.doublePrecision();
            case "BOOL": return PType.bool();
            case "DATE": return PType.date();
            case "TIME": return PType.time(6);
            case "TIMEZ": return PType.timez(6);
            case "TIMESTAMP": return PType.timestamp(6);
            case "TIMESTAMPZ": return PType.timestampz(6);
            default: throw new IllegalArgumentException(t);
        }
    }

    private static int arg(String t, int i) {
        String inner = t.substring(t.indexOf('(') + 1, t.indexOf(')'));
        return Integer.parseInt(inner.split(",")[i].trim());
    }

    private static String render(Datum d, boolean fromTime) {
        if (d.isNull()) return "NULL";
        switch (d.getType().code()) {
            case PType.STRING:
            case PType.VARCHAR:
            case PType.CHAR: return "s:" + toHex(d.getString().getBytes(StandardCharsets.UTF_8));
            case PType.BOOL: return "b:" + d.getBoolean();
            case PType.TINYINT: return "n:" + d.getByte();
            case PType.SMALLINT: return "n:" + d.getShort();
            case PType.INTEGER: return "n:" + d.getInt();
            case PType.BIGINT: return "n:" + d.getLong();
            case PType.DECIMAL:
            case PType.NUMERIC: return "d:" + d.getBigDecimal().unscaledValue() + ":" + d.getBigDecimal().scale();
            case PType.REAL: return Float.isNaN(d.getFloat()) ? "r:nan" : "r:" + Integer.toHexString(Float.floatToRawIntBits(d.getFloat()));
            case PType.DOUBLE: return Double.isNaN(d.getDouble()) ? "f:nan" : "f:" + Long.toHexString(Double.doubleToRawLongBits(d.getDouble()));
            case PType.DATE: return "date:" + date(d.getLocalDate(), false);
            case PType.TIME: return "time:" + time(d.getLocalTime());
            case PType.TIMEZ: return "timez:" + time(d.getOffsetTime().toLocalTime()) + ":" + d.getOffsetTime().getOffset().getTotalSeconds() / 60;
            case PType.TIMESTAMP: return "ts:" + date(d.getLocalDateTime().toLocalDate(), fromTime) + ":" + time(d.getLocalDateTime().toLocalTime());
            case PType.TIMESTAMPZ: {
                OffsetDateTime t = d.getOffsetDateTime();
                return "tsz:" + date(t.toLocalDate(), fromTime) + ":" + time(t.toLocalTime()) + ":" + t.getOffset().getTotalSeconds() / 60;
            }
            default: return "TYPE:" + d.getType();
        }
    }

    private static String date(LocalDate d, boolean fromTime) {
        if (fromTime && d.equals(LocalDate.now())) return "today";
        return d.getYear() + ":" + d.getMonthValue() + ":" + d.getDayOfMonth();
    }

    private static String time(LocalTime t) {
        return t.getHour() + ":" + t.getMinute() + ":" + t.getSecond() + ":" + t.getNano();
    }

    private static byte[] hex(String s) {
        byte[] b = new byte[s.length() / 2];
        for (int i = 0; i < b.length; i++) b[i] = (byte) Integer.parseInt(s.substring(2 * i, 2 * i + 2), 16);
        return b;
    }

    private static String toHex(byte[] b) {
        StringBuilder sb = new StringBuilder();
        for (byte x : b) sb.append(String.format("%02x", x));
        return sb.toString();
    }
}
