// A browser project's use of the package, type-checked as such a project
// would be: no Node types, its libraries checked too, and no `browser`
// condition (test/types.test.ts). Nothing here runs.

import { ColumnDef, type Embedded, TableDef, Type, open } from "@hoie/database-wasm/browser";

export async function use(): Promise<Embedded> {
  const here = await open("shop-data");
  const db = await here.database("shop");
  await db.createTableIfNotExists(new TableDef("items").column(new ColumnDef("id", Type.Int)).primaryKey(["id"]));
  return here;
}
