// The C# client's side of bench/clients/across.py: built against the
// client project the .csproj beside this file is pointed at.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Threading.Tasks;
using Hoie.Database.Client;
using static Hoie.Database.Client.Expr;

string port = args[0];
int runs = int.Parse(args[1], CultureInfo.InvariantCulture);
int warm = int.Parse(args[2], CultureInfo.InvariantCulture);
long[] ids = args[3] == "two" ? [1, 2] : [1];
await using Client db = await Client.ConnectAsync($"database://bank:secret@127.0.0.1:{port}");
async Task<bool> Work(Transaction tx)
{
    foreach (long id in ids)
    {
        await tx.GetAsync("accounts", [id]);
    }
    foreach (long id in ids)
    {
        await tx.UpdateAsync(Update.Table("accounts").Key([id]).Set("balance", Col("balance").Add(1)));
    }
    return true;
}
for (int i = 0; i < warm; i++)
{
    await db.TransactionAsync(Work);
}
var times = new List<double>();
for (int i = 0; i < runs; i++)
{
    long start = Stopwatch.GetTimestamp();
    await db.TransactionAsync(Work);
    times.Add(Stopwatch.GetElapsedTime(start).TotalMicroseconds);
}
times.Sort();
Console.WriteLine(string.Format(CultureInfo.InvariantCulture, "{0:F1} {1:F1}", times[times.Count / 2], times[times.Count * 99 / 100]));
