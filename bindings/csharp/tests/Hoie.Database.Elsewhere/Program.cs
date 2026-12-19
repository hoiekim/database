// What the tests of Hoie.Database do in a process of their own, on the
// directory given first: `insert` writes a row and ends without closing
// the directory, as a process that is killed ends; `open` only opens it;
// `list` prints its databases, joined by commas, and closes it;
// `planned`, `unplanned` and `quiet` make ten rows and query one of them by
// its key, the first two with every statement logged as slow and the query
// planned or not, the third with nothing logged.

using System;
using System.Threading.Tasks;
using Hoie.Database;
using Hoie.Database.Client;

if (args.Length != 2)
{
    Console.Error.WriteLine("usage: Hoie.Database.Elsewhere <directory> insert|open|list|planned|unplanned|quiet");
    return 2;
}
try
{
    if (args[1] is "planned" or "unplanned" or "quiet")
    {
        var settings = new DirectorySettings
        {
            Plan = args[1] != "unplanned",
            SlowStatement = args[1] == "quiet" ? null : TimeSpan.Zero,
        };
        await using Embedded logged = await Embedded.OpenAsync(args[0], settings);
        Client db = await logged.DatabaseAsync("shop");
        await db.CreateTableAsync(new TableDef("items").Column(new ColumnDef("id", ColumnType.Int)).PrimaryKey(["id"]));
        for (int id = 1; id <= 10; id++)
        {
            await db.InsertAsync(Insert.Into("items").Set("id", id));
        }
        await db.QueryAsync(Query.Table("items").Planned().Filter(Expr.Col("id").Eq(3)));
        return 0;
    }
    Embedded here = await Embedded.OpenAsync(args[0]);
    switch (args[1])
    {
        case "insert":
            Client db = await here.DatabaseAsync("shop");
            await db.InsertAsync(Insert.Into("accounts").Set("id", 2).Set("balance", 20));
            return 0;
        case "open":
            return 0;
        case "list":
            Client admin = await here.AdminAsync();
            Console.WriteLine(string.Join(",", await admin.Admin.ListDatabasesAsync()));
            await here.CloseAsync();
            return 0;
        default:
            Console.Error.WriteLine($"no such command: {args[1]}");
            return 2;
    }
}
catch (Exception e) when (e is DbException or System.IO.IOException)
{
    Console.Error.WriteLine(e.Message);
    return 1;
}
