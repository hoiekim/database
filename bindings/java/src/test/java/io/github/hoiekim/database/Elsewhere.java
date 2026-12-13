package io.github.hoiekim.database;

import io.github.hoiekim.database.client.Insert;
import java.nio.file.Path;

/**
 * What {@link EmbeddedTest} does with the directory in a JVM of its own:
 * {@code insert} writes a row and ends without closing anything, as a
 * process that is killed ends; {@code open} only opens the directory; and
 * {@code list} prints the names of its databases, with commas between them.
 */
final class Elsewhere {
    private Elsewhere() {}

    public static void main(String[] args) throws Exception {
        Path path = Path.of(args[1]);
        switch (args[0]) {
            case "insert" -> Embedded.open(path).database("shop")
                    .insert(Insert.into("accounts").set("id", 2).set("balance", 20));
            case "open" -> Embedded.open(path);
            case "list" -> {
                try (Embedded here = Embedded.open(path)) {
                    System.out.println(String.join(",", here.admin().admin().listDatabases()));
                }
            }
            default -> throw new IllegalArgumentException(args[0]);
        }
    }
}
