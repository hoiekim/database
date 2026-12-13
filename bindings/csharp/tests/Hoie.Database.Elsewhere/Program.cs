// What the tests of Hoie.Database do in a process of their own, on the
// directory given first: `insert` writes a row and ends without closing
// the directory, as a process that is killed ends; `open` only opens it;
// `list` prints its databases, joined by commas, and closes it.

using System;
using System.Threading.Tasks;
using Hoie.Database;
using Hoie.Database.Client;

if (args.Length != 2)
{
    Console.Error.WriteLine("usage: Hoie.Database.Elsewhere <directory> insert|open|list");
    return 2;
}
try
{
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
