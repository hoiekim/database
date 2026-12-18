package io.github.hoiekim.database.client;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Reads the golden vectors' JSON. Kept apart from the client's own
 * {@link Json}, so a fault there cannot hide behind the fixtures it is
 * checked against. Objects are maps, arrays lists, whole numbers
 * {@code Long} and other numbers {@code Double}.
 */
final class TestJson {
    private final String s;
    private int pos;

    private TestJson(String s) {
        this.s = s;
    }

    static Object parse(String text) {
        TestJson p = new TestJson(text);
        Object v = p.value();
        p.space();
        if (p.pos != text.length()) {
            throw new IllegalArgumentException("text after the JSON value at " + p.pos);
        }
        return v;
    }

    private void space() {
        while (pos < s.length() && " \t\r\n".indexOf(s.charAt(pos)) >= 0) {
            pos++;
        }
    }

    private void expect(char c) {
        space();
        if (s.charAt(pos) != c) {
            throw new IllegalArgumentException("expected '" + c + "' at " + pos);
        }
        pos++;
    }

    private Object value() {
        space();
        char c = s.charAt(pos);
        if (c == '{') {
            pos++;
            Map<String, Object> out = new LinkedHashMap<>();
            space();
            if (s.charAt(pos) == '}') {
                pos++;
                return out;
            }
            while (true) {
                space();
                String key = string();
                expect(':');
                out.put(key, value());
                space();
                if (s.charAt(pos++) == '}') {
                    return out;
                }
            }
        }
        if (c == '[') {
            pos++;
            List<Object> out = new ArrayList<>();
            space();
            if (s.charAt(pos) == ']') {
                pos++;
                return out;
            }
            while (true) {
                out.add(value());
                space();
                if (s.charAt(pos++) == ']') {
                    return out;
                }
            }
        }
        if (c == '"') {
            return string();
        }
        for (String word : new String[] {"true", "false", "null"}) {
            if (s.startsWith(word, pos)) {
                pos += word.length();
                return word.equals("null") ? null : Boolean.valueOf(word);
            }
        }
        int start = pos;
        while (pos < s.length() && "+-0123456789.eE".indexOf(s.charAt(pos)) >= 0) {
            pos++;
        }
        String number = s.substring(start, pos);
        if (number.matches("-?\\d+")) {
            return Long.parseLong(number);
        }
        return Double.parseDouble(number);
    }

    private String string() {
        if (s.charAt(pos) != '"') {
            throw new IllegalArgumentException("expected a string at " + pos);
        }
        pos++;
        StringBuilder out = new StringBuilder();
        while (true) {
            char c = s.charAt(pos++);
            if (c == '"') {
                return out.toString();
            }
            if (c != '\\') {
                out.append(c);
                continue;
            }
            char e = s.charAt(pos++);
            switch (e) {
                case 'b' -> out.append('\b');
                case 'f' -> out.append('\f');
                case 'n' -> out.append('\n');
                case 'r' -> out.append('\r');
                case 't' -> out.append('\t');
                case 'u' -> {
                    out.append((char) Integer.parseInt(s.substring(pos, pos + 4), 16));
                    pos += 4;
                }
                default -> out.append(e);
            }
        }
    }
}
