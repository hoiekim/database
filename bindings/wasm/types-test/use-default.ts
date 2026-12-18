// The same, imported by the package's own name in a project that sets the
// `browser` condition, as a bundler does (test/types.test.ts).

import { ColumnDef, type Embedded, TableDef, Type, open } from "@hoie/database-wasm";

export async function use(): Promise<Embedded> {
  const here = await open("shop-data");
  const db = await here.database("shop");
  await db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
  return here;
}
