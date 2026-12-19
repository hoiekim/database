package io.github.hoiekim.database;

import io.github.hoiekim.database.client.Client;
import io.github.hoiekim.database.client.ColumnDef;
import io.github.hoiekim.database.client.Expr;
import io.github.hoiekim.database.client.Insert;
import io.github.hoiekim.database.client.Query;
import io.github.hoiekim.database.client.TableDef;
import io.github.hoiekim.database.client.Type;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;

/**
 * What {@link EmbeddedTest} does with the directory in a JVM of its own:
 * {@code insert} writes a row and ends without closing anything, as a
 * process that is killed ends; {@code open} only opens the directory; and
 * {@code list} prints the names of its databases, with commas between them;
 * {@code planned}, {@code unplanned} and {@code quiet} make ten rows and
 * query one of them by its key, the first two with every statement logged
 * as slow and the query planned or not, the third with nothing logged.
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
            case "planned", "unplanned", "quiet" -> {
                Settings settings = new Settings().withPlan(!args[0].equals("unplanned"))
                        .withSlowStatement(args[0].equals("quiet") ? null : Duration.ZERO);
                try (Embedded here = Embedded.open(path, settings)) {
                    Client db = here.database("shop");
                    db.createTable(new TableDef("items").column(new ColumnDef("id", Type.INT)).primaryKey(List.of("id")));
                    for (int id = 1; id <= 10; id++) {
                        db.insert(Insert.into("items").set("id", id));
                    }
                    db.query(Query.table("items").planned().filter(Expr.col("id").eq(3)));
                }
            }
            default -> throw new IllegalArgumentException(args[0]);
        }
    }
}
