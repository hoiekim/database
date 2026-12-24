// The Java client's side of bench/clients/across.py: compiled and run
// against the client's classes.

import io.github.hoiekim.database.client.Client;
import io.github.hoiekim.database.client.Expr;
import io.github.hoiekim.database.client.Transaction;
import io.github.hoiekim.database.client.Update;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.function.Function;

public final class Across {
    public static void main(String[] args) {
        String port = args[0];
        int runs = Integer.parseInt(args[1]);
        int warm = Integer.parseInt(args[2]);
        List<Integer> ids = args[3].equals("two") ? List.of(1, 2) : List.of(1);
        try (Client db = Client.connect("database://bank:secret@127.0.0.1:" + port)) {
            Function<Transaction, Object> work = tx -> {
                for (int id : ids) {
                    tx.get("accounts", List.of(id));
                }
                for (int id : ids) {
                    tx.update(Update.table("accounts").key(List.of(id)).set("balance", Expr.col("balance").add(1)));
                }
                return null;
            };
            for (int i = 0; i < warm; i++) {
                db.transaction(work);
            }
            List<Double> times = new ArrayList<>();
            for (int i = 0; i < runs; i++) {
                long start = System.nanoTime();
                db.transaction(work);
                times.add((System.nanoTime() - start) / 1000.0);
            }
            Collections.sort(times);
            System.out.printf("%.1f %.1f%n", times.get(times.size() / 2), times.get(times.size() * 99 / 100));
        }
    }
}
