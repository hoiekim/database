// How .NET values stand for the database's, and the client's own parts
// that need no server: URLs and rows.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using System.Numerics;
using System.Text.Json.Nodes;
using Hoie.Database.Client.Ast;
using Xunit;

namespace Hoie.Database.Client.Tests;

public class ValuesTests
{
    private static object? Back(object? value)
    {
        var w = new Writer();
        Codec.PutValue(w, Values.ToWire(value));
        var r = new Reader(w.ToArray());
        object? read = Codec.GetValue(r);
        r.Finish();
        return read;
    }

    private static Type? Kind(object? value) => Values.ToWire(value)?.GetType();

    private sealed class Thing
    {
    }

    [Fact]
    public void EachDotNetTypeHasOneKind()
    {
        Assert.Null(Kind(null));
        Assert.Equal(typeof(bool), Kind(true));
        foreach (object n in new object[] { 7, 7L, (short)7, (byte)7, (sbyte)7, (ushort)7, 7u, 7ul, (Int128)7, (UInt128)7, new BigInteger(7) })
        {
            Assert.Equal(typeof(long), Kind(n));
            Assert.Equal(7L, Values.ToWire(n));
        }
        Assert.Equal(typeof(double), Kind(7.5));
        Assert.Equal(typeof(double), Kind(7.5f));
        Assert.Equal(typeof(DbDecimal), Kind(DbDecimal.Parse("7")));
        Assert.Equal(typeof(DbDecimal), Kind(7.25m));
        Assert.Equal(typeof(string), Kind("7"));
        Assert.Equal(typeof(string), Kind('7'));
        Assert.Equal(typeof(byte[]), Kind(new byte[] { 7 }));
        Assert.Equal(typeof(byte[]), Kind(new ReadOnlyMemory<byte>([7])));
        Assert.Equal(typeof(byte[]), Kind(new ArraySegment<byte>([6, 7], 1, 1)));
        Assert.Equal(typeof(Guid), Kind(Guid.Parse("6f9619ff-8b86-d011-b42d-00c04fc964ff")));
        Assert.Equal(typeof(Timestamp), Kind(new Timestamp(7)));
        Assert.Equal(typeof(Timestamp), Kind(DateTime.UnixEpoch));
        Assert.Equal(typeof(Timestamp), Kind(DateTimeOffset.UnixEpoch));
        Assert.Equal(typeof(CalendarDate), Kind(new CalendarDate(7)));
        Assert.Equal(typeof(CalendarDate), Kind(new DateOnly(2026, 3, 5)));
        Assert.Equal(typeof(Json), Kind(new Dictionary<string, object?> { ["seven"] = 7 }));
        Assert.Equal(typeof(Json), Kind(JsonNode.Parse("[7]")));
        Assert.Equal(typeof(Json), Kind(Json.Of("7")));
        Assert.Equal(typeof(object[]), Kind(new[] { 7 }));
        Assert.Equal(typeof(object[]), Kind(new List<string> { "7" }));
        foreach (object bad in new object[] { new Thing(), new Func<int>(() => 1), TimeSpan.Zero, Query.Table("t").Planned(), Expr.Col("a") })
        {
            Assert.Throws<ArgumentException>(() => Values.ToWire(bad));
        }
    }

    [Fact]
    public void AnIntegerIsAnIntExactlyWhenALongHoldsIt()
    {
        Assert.Equal(long.MaxValue, Back(long.MaxValue));
        Assert.Equal(long.MinValue, Back(long.MinValue));
        Assert.Equal(long.MaxValue, Back((ulong)long.MaxValue));
        Assert.Equal(5L, Back(5));
        foreach (object n in new object[] { (ulong)long.MaxValue + 1, (Int128)long.MaxValue + 1, (Int128)long.MinValue - 1, UInt128.MaxValue, BigInteger.Pow(2, 63) })
        {
            Assert.Throws<ArgumentOutOfRangeException>(() => Values.ToWire(n));
        }
        Assert.Equal(2.0, Back(2.0));
        Assert.True(double.IsNaN((double)Back(double.NaN)!));
        Assert.True(double.IsNegative((double)Back(-0.0)!));
    }

    [Fact]
    public void DecimalsAreExact()
    {
        foreach (string text in new[] { "0", "-12345.67", "0.000001", "5.00", "123456789012345678.90", "170141183460469231731687303715884105727", "-0.000000000000000000000000000001" })
        {
            var read = Assert.IsType<DbDecimal>(Back(DbDecimal.Parse(text)));
            Assert.Equal(text, read.ToString());
        }
        Assert.Equal("0.5", DbDecimal.Parse(".5").ToString());
        Assert.Equal("1000", DbDecimal.Parse("1e3").ToString());
        Assert.Equal("0.00025", DbDecimal.Parse("2.5E-4").ToString());
        Assert.Equal("7", DbDecimal.Parse("+7").ToString());
        Assert.Equal(12.5, DbDecimal.Parse("12.50").ToDouble());
        Assert.Equal(DbDecimal.Parse("1.5"), DbDecimal.Parse("1.50"));
        Assert.Equal(DbDecimal.Parse("1.5").GetHashCode(), DbDecimal.Parse("1.50").GetHashCode());
        Assert.Equal("1.50", ((DbDecimal)1.50m).ToString());
        Assert.Equal(-12345.67m, (decimal)DbDecimal.Parse("-12345.67"));
        Assert.Throws<OverflowException>(() => (decimal)DbDecimal.Parse("170141183460469231731687303715884105727"));
        // Digits after the point that a decimal cannot hold are let go of
        // before it is found too small: zeros exactly, others rounded once.
        Assert.Equal(10m, (decimal)DbDecimal.Parse("10.0000000000000000000000000000"));
        Assert.Equal("1.50", ((decimal)DbDecimal.Parse("1.50")).ToString(System.Globalization.CultureInfo.InvariantCulture));
        Assert.Equal(7.922816251426433759354395034m, (decimal)DbDecimal.Parse("7.9228162514264337593543950336"));
        Assert.Equal(-7.922816251426433759354395034m, (decimal)DbDecimal.Parse("-7.92281625142643375935439503365"));
        Assert.Equal(decimal.MaxValue, (decimal)DbDecimal.Parse("79228162514264337593543950335.4"));
        Assert.Throws<OverflowException>(() => (decimal)DbDecimal.Parse("79228162514264337593543950335.5"));
        foreach (string bad in new[] { "", ".", "-", "1.2.3", "abc", "1e", "0x10" })
        {
            Assert.Throws<FormatException>(() => DbDecimal.Parse(bad));
        }
        foreach (string bad in new[] { "170141183460469231731687303715884105728", "1234567890123456789012345678901234567890", "1e39", "1e2147483648" })
        {
            Assert.Throws<OverflowException>(() => DbDecimal.Parse(bad));
        }
    }

    [Fact]
    public void DecimalsAreReadFromTextAsTheServerReadsThem()
    {
        // protocol/src/decimal.rs: digits after the point beyond what can be
        // kept are rounded away, halves away from zero.
        Assert.Equal(DbDecimal.Parse("-2"), DbDecimal.Parse("-2.00000000000000000000000000000049"));
        Assert.Equal("12345678901234567890123456789012345.12", DbDecimal.Parse("12345678901234567890123456789012345.123456").ToString());
        Assert.Equal("0.123456789012345678901234567891", DbDecimal.Parse("0.1234567890123456789012345678905555555555").ToString());
        Assert.Equal("-0.000000000000000000000000000001", DbDecimal.Parse("-0.0000000000000000000000000000005").ToString());
        Assert.Equal(DbDecimal.Parse("0"), DbDecimal.Parse("1e-31"));
        Assert.Equal("0.000000000000000000000000000002", DbDecimal.Parse("1.5e-30").ToString());
        Assert.Equal("1" + new string('0', 38), DbDecimal.Parse("1e38").ToString());
        // A large exponent is refused before its power of ten is worked out.
        var started = Stopwatch.StartNew();
        Assert.Throws<OverflowException>(() => DbDecimal.Parse("1e100000000"));
        Assert.Throws<OverflowException>(() => DbDecimal.Parse("0e100000000"));
        Assert.True(started.ElapsedMilliseconds < 1000);
    }

    [Fact]
    public void TimestampsAreMicrosecondsInUtc()
    {
        var t = new Timestamp(1_772_706_030_123_456);
        Assert.Equal("2026-03-05T10:20:30.123456Z", t.ToString());
        Assert.Equal(new DateTime(2026, 3, 5, 10, 20, 30, 123, 456, DateTimeKind.Utc), t.ToDateTime());
        Assert.Equal(DateTimeKind.Utc, t.ToDateTime().Kind);
        Assert.Equal("1969-12-31T23:59:59.999999Z", new Timestamp(-1).ToString());
        Assert.Equal("1970-01-01T00:00:00.000000Z", new Timestamp(0).ToString());
        Assert.Equal(1_772_706_030_123_000, Timestamp.FromDateTimeOffset(DateTimeOffset.Parse("2026-03-05T12:20:30.123+02:00", System.Globalization.CultureInfo.InvariantCulture)).Micros);
        // A tick is a tenth of a microsecond: what is finer is dropped, toward the past.
        Assert.Equal(-1, Timestamp.FromDateTime(DateTime.UnixEpoch.AddTicks(-1)).Micros);
        Assert.Equal(t.Micros, Timestamp.FromDateTime(new DateTime(t.ToDateTime().Ticks, DateTimeKind.Unspecified)).Micros);
        Assert.Equal(t, Back(t));
        Assert.Equal(new Timestamp(1_500_000), Back(DateTime.UnixEpoch.AddMilliseconds(1500)));
        // Held exactly even where a DateTime cannot follow.
        var far = Assert.IsType<Timestamp>(Back(new Timestamp(long.MaxValue)));
        Assert.Equal(long.MaxValue, far.Micros);
        Assert.Throws<ArgumentOutOfRangeException>(() => far.ToDateTime());
        Assert.Throws<ArgumentOutOfRangeException>(() => new Timestamp(253_402_300_800_000_000).ToDateTime());
        // Printed as protocol/src/time.rs prints it, wherever a DateTime cannot follow.
        Assert.Equal("294247-01-10T04:00:54.775807Z", far.ToString());
        Assert.Equal("-290308-12-21T19:59:05.224192Z", new Timestamp(long.MinValue).ToString());
        Assert.Equal("10000-01-01T00:00:00.000000Z", new Timestamp(253_402_300_800_000_000).ToString());
        Assert.Equal("0000-12-31T23:59:59.999999Z", new Timestamp(-62_135_596_800_000_001).ToString());
    }

    [Fact]
    public void DatesAreDays()
    {
        Assert.Equal(20_517, CalendarDate.FromYmd(2026, 3, 5).Days);
        Assert.Equal(19_782, CalendarDate.Parse("2024-02-29").Days);
        Assert.Equal("1969-12-31", new CalendarDate(-1).ToString());
        Assert.Equal("0001-01-01", CalendarDate.Parse("0001-01-01").ToString());
        Assert.Equal((2026, 3, 5), new CalendarDate(20_517).Ymd());
        Assert.Equal(20_517, CalendarDate.FromDateOnly(new DateOnly(2026, 3, 5)).Days);
        Assert.Equal(new DateOnly(2026, 3, 5), new CalendarDate(20_517).ToDateOnly());
        foreach (string bad in new[] { "2026-02-30", "2026-13-01" })
        {
            Assert.Throws<ArgumentOutOfRangeException>(() => CalendarDate.Parse(bad));
        }
        Assert.Throws<FormatException>(() => CalendarDate.Parse("2026-3-5"));
        Assert.Equal(new CalendarDate(int.MaxValue), Back(new CalendarDate(int.MaxValue)));
        // Printed as protocol/src/time.rs prints it, beyond the years a DateOnly holds too.
        Assert.Equal(-721_730, CalendarDate.FromYmd(-7, 12, 21).Days);
        Assert.Equal("-007-12-21", CalendarDate.FromYmd(-7, 12, 21).ToString());
        Assert.Equal((-7, 12, 21), CalendarDate.FromYmd(-7, 12, 21).Ymd());
        Assert.Throws<ArgumentOutOfRangeException>(() => CalendarDate.FromYmd(-7, 12, 21).ToDateOnly());
        Assert.Equal("10000-01-01", CalendarDate.FromYmd(10000, 1, 1).ToString());
        Assert.Equal("549551-05-28", new CalendarDate(200_000_000).ToString());
        Assert.Equal("5881580-07-11", new CalendarDate(int.MaxValue).ToString());
        Assert.Equal("-5877641-06-23", new CalendarDate(int.MinValue).ToString());
        // A date the wire carries in more than 32 bits is not a date.
        var w = new Writer();
        w.U8(10);
        w.Zigzag((long)int.MaxValue + 1);
        Assert.Throws<ProtocolException>(() => Codec.GetValue(new Reader(w.ToArray())));
    }

    [Fact]
    public void UuidsKeepTheOrderTheyArePrintedIn()
    {
        var u = Guid.Parse("6F9619FF-8B86-D011-B42D-00C04FC964FF");
        Assert.Equal(u, Back(u));
        // On the wire the bytes come in the order they are printed, not in
        // the order a Guid keeps them.
        var w = new Writer();
        Codec.PutValue(w, u);
        Assert.Equal("086f9619ff8b86d011b42d00c04fc964ff", Describe.Hex(w.ToArray()));
    }

    [Fact]
    public void JsonIsWrittenCompactlyAndReadAsText()
    {
        var doc = new Dictionary<string, object?>
        {
            ["a"] = new object?[] { 1, 2.5, null, new Dictionary<string, object?> { ["b"] = "c" } },
            ["é"] = "ü\n\"\\",
        };
        Assert.Equal("{\"a\":[1,2.5,null,{\"b\":\"c\"}],\"é\":\"ü\\n\\\"\\\\\"}", Assert.IsType<Json>(Values.ToWire(doc)).Text);
        var back = Assert.IsType<Json>(Back(Json.Of(new object[] { 1, "two" })));
        Assert.Equal("[1,\"two\"]", back.Text);
        Assert.Equal(new object?[] { 1, "two" }.Select(x => x?.ToString()), back.Deserialize<JsonNode[]>()!.Select(n => n.ToString()));
        Assert.Equal("null", Assert.IsType<Json>(Back(Json.Of<object?>(null))).Text);
        Assert.Equal("\"text\"", Assert.IsType<Json>(Back(Json.Of("text"))).Text);
        Assert.Equal(Json.Parse(" [1] "), Back(Json.Parse(" [1] ")));
        Assert.Throws<FormatException>(() => Json.Parse("{"));
        Assert.Throws<FormatException>(() => Json.Parse("[1] [2]"));
        // Half a surrogate pair is not text: UTF-8 has no form for it.
        Assert.Equal("a😀b", Back("a😀b"));
        Assert.Throws<ArgumentException>(() => Values.ToWire("a\ud800b"));
        Assert.Throws<ArgumentException>(() => Values.ToWire("\udc00"));
        Assert.Throws<ArgumentException>(() => Values.ToWire(new object[] { "\ud800" }));
        Assert.ThrowsAny<ArgumentException>(() => Values.ToWire(new Dictionary<string, object?> { ["\udc00"] = 1 }));
        Assert.ThrowsAny<ArgumentException>(() => Json.Of("a\ud800b"));
        Assert.ThrowsAny<ArgumentException>(() => Json.Of(new { Name = "\ud800" }));
        Assert.ThrowsAny<ArgumentException>(() => Json.Of(new { Name = "\ud800" }, new System.Text.Json.JsonSerializerOptions()));
        Assert.ThrowsAny<ArgumentException>(() => Json.Of(new JsonObject { ["\ud800"] = 1 }));
        Assert.ThrowsAny<ArgumentException>(() => Json.Of(new JsonArray("x", "\udc00")));
        Assert.ThrowsAny<ArgumentException>(() => Json.Of(System.Text.Json.JsonDocument.Parse(@"[""\ud800""]")));
        Assert.Throws<FormatException>(() => Json.Parse("\"\ud800\""));
        // Nor is it when JSON escapes it, as the server reads JSON.
        foreach (string escaped in new[] { @"""\ud800""", @"""\udc00""", @"""\ud800x""", @"""\ud800\n""", @"""\ud800\ud800""", @"{""\udfff"":1}" })
        {
            Assert.Throws<FormatException>(() => Json.Parse(escaped));
        }
        Assert.Equal("😀", Json.Parse(@"""😀""").Deserialize<string>());
        Assert.Equal(@"\ud800", Json.Parse(@"""\\ud800""").Deserialize<string>());
        Assert.Equal(new object?[] { 1L, "a", null, new object?[] { true } }, Back(new object?[] { 1, "a", null, new[] { true } }));
        var bytes = Assert.IsType<byte[]>(Back(new byte[] { 0, 255, 7 }));
        Assert.Equal(new byte[] { 0, 255, 7 }, bytes);
        // What is handed over is copied: changing it later changes nothing sent.
        byte[] mine = [1, 2];
        var wire = (byte[])Values.ToWire(mine)!;
        mine[0] = 9;
        Assert.Equal(1, wire[0]);
    }

    [Fact]
    public void ALeadingByteOrderMarkIsPartOfTheText()
    {
        // A decoder can drop a leading U+FEFF, and a mail body can begin with one.
        foreach (string text in new[] { "﻿", "﻿hello", "﻿﻿two", "a﻿" })
        {
            Assert.Equal(text, Back(text));
            Assert.Equal(Json.Of(text), Back(Json.Of(text)));
        }
        Assert.Equal(new object?[] { "﻿", "﻿a" }, Back(new[] { "﻿", "﻿a" }));
        var marked = Assert.IsType<Json>(Back(new Dictionary<string, string> { ["﻿key"] = "﻿value" }));
        Assert.Equal(new Dictionary<string, string> { ["﻿key"] = "﻿value" }, marked.Deserialize<Dictionary<string, string>>());
        // On the wire: the tag, the length, and the mark's three bytes.
        var w = new Writer();
        Codec.PutValue(w, Values.ToWire("﻿"));
        Assert.Equal(new byte[] { 6, 3, 0xef, 0xbb, 0xbf }, w.ToArray());
        // A JSON text that begins with one is not JSON, here as in the
        // server's codec: it is read as it came, not with the mark dropped.
        Assert.Throws<FormatException>(() => Json.Parse("﻿\"x\""));
        var bad = new Writer();
        bad.U8(11);
        bad.Text("﻿\"x\"");
        Assert.Throws<ProtocolException>(() => Codec.GetValue(new Reader(bad.ToArray())));
    }

    [Fact]
    public void ReadsAUrl()
    {
        var c = Config.FromUrl("database://shop:s3cr%40t@db:6000?pool=3&statement_timeout=1.5&name=shop-1");
        Assert.Equal(("db", 6000, "shop", "s3cr@t"), (c.Host, c.Port, c.Database, c.Password));
        Assert.Equal((3, TimeSpan.FromSeconds(1.5), "shop-1"), (c.PoolSize, c.StatementTimeout, c.Name));
        c = Config.FromUrl("database://anything:pw@localhost/blog");
        Assert.Equal((5454, "blog"), (c.Port, c.Database));
        var admin = Config.FromUrl("database://adminpw@localhost");
        Assert.Equal(("", "adminpw"), (admin.Database, admin.Password));
        c = Config.FromUrl("database://d:a%3Ab%40c@h?connect_timeout=2&lock_wait=0.25");
        Assert.Equal(("a:b@c", TimeSpan.FromSeconds(2), TimeSpan.FromSeconds(0.25)), (c.Password, c.ConnectTimeout, c.LockWait));
        Assert.Null(c.Tls);
        Assert.Null(Config.FromUrl("database://shop:pw@db?tls=off").Tls);
        Assert.Equal(new Tls(), Config.FromUrl("database://shop:pw@db?tls=on").Tls);
        Assert.Equal(
            new Tls("/etc/database/ca.pem", "db.example.com"),
            Config.FromUrl("database://shop:pw@10.0.0.5?tls_ca=%2Fetc%2Fdatabase%2Fca.pem&tls_name=db.example.com").Tls);
        Assert.Equal(new Tls(Name: "db.example.com"), Config.FromUrl("database://shop:pw@db?tls_name=db.example.com&tls=on").Tls);
        Assert.Null(c.Role);
        // A role is a setting, and the password before the host is then the role's.
        var role = Config.FromUrl("database://shop:rolepw@db?role=reader");
        Assert.Equal(("shop", "reader", "rolepw"), (role.Database, role.Role, role.Password));
        Assert.Equal("night reader", Config.FromUrl("database://rolepw@db/shop?role=night%20reader").Role);
        // A time beyond what a TimeSpan holds is held as the longest one.
        Assert.Equal(TimeSpan.MaxValue, Config.FromUrl("database://a:b@h/d?statement_timeout=1e18").StatementTimeout);
        // A socket in place of the host and port, and the runs a transaction
        // gets beside other writers: absent, none and 2.
        Assert.Equal((null, 2, "db:6000"), (c.Socket, c.OptimisticRuns, Config.FromUrl("database://shop:s3cr%40t@db:6000").Address));
        var local = Config.FromUrl("database://shop:pw@localhost?socket=%2Frun%2Fdatabase%2Fdatabase.sock&optimistic_runs=1");
        Assert.Equal(("/run/database/database.sock", 1, "/run/database/database.sock"), (local.Socket, local.OptimisticRuns, local.Address));
        // Read as Rust reads a count: a + before the digits, and none at all.
        Assert.Equal(0, Config.FromUrl("database://a:b@h/d?optimistic_runs=0").OptimisticRuns);
        Assert.Equal(3, Config.FromUrl("database://a:b@h/d?optimistic_runs=%2B3").OptimisticRuns);
        Assert.Equal(int.MaxValue, Config.FromUrl("database://a:b@h/d?optimistic_runs=18446744073709551615").OptimisticRuns);
        Assert.Throws<ArgumentOutOfRangeException>(() => new Config("h") { OptimisticRuns = -1 });
        // The server known by its certificate alone, which turns TLS on.
        Assert.Equal(new Tls(Cert: "server.pem"), Config.FromUrl("database://shop:pw@db?tls_cert=server.pem").Tls);
        Assert.Equal(new Tls(Name: "db", Cert: "server.pem"), Config.FromUrl("database://shop:pw@db?tls=on&tls_cert=server.pem&tls_name=db").Tls);
        foreach (string bad in new[]
        {
            "database://a:b@h/d?statement_timeout=-1",
            "database://a:b@h/d?lock_wait=NaN",
            "database://a:b@h/d?connect_timeout=1e400",
            "database://a:b@h/d?connect_timeout=1e20",
            "postgres://a:b@h/d",
            "database://nohost",
            "database://a:b@:1/d",
            "database://a:b@h:x/d",
            "database://a:b@h:65536/d",
            "database://a:b@h/d?pool=0",
            "database://a:b@h/d?pool=-1",
            "database://a:b@h/d?pool=99999999999",
            "database://a:b@h/d?what=1",
            "database://a:%zz@h/d",
            "database://a:%ff@h/d",
            "database://a:b@h/d?name",
            "database://a:b@h/d?tls=yes",
            "database://a:b@h/d?tls=",
            "database://a:b@h/d?tls=off&tls_ca=ca.pem",
            "database://a:b@h/d?tls_name=db&tls=off",
            "database://a:b@h/d?tls_ca=",
            "database://a:b@h/d?tls_name=",
            "database://a:b@h/d?tls_cert=",
            "database://a:b@h/d?tls_ca=a&tls_cert=b",
            "database://a:b@h/d?tls_cert=b&tls_ca=a",
            "database://a:b@h/d?tls_cert=a&tls_cert=b",
            "database://a:b@h/d?tls=off&tls_cert=b",
            "database://a:b@h/d?tls=on&socket=%2Frun%2Fdb.sock",
            "database://a:b@h/d?socket=%2Frun%2Fdb.sock&tls_cert=b",
            "database://a:b@h/d?socket=",
            "database://a:b@h/d?optimistic_runs=two",
            "database://a:b@h/d?optimistic_runs=",
            "database://a:b@h/d?optimistic_runs=-1",
            "database://a:b@h/d?optimistic_runs=%201",
            "database://a:b@h/d?optimistic_runs=1.0",
            "database://a:b@h/d?optimistic_runs=18446744073709551616",
            "database://a:b@h/d?role=",
            "database://a:b@h/d?role",
            // A role is a role of a database, and this URL names none.
            "database://adminpw@h?role=reader",
        })
        {
            var e = Assert.Throws<DbException>(() => Config.FromUrl(bad));
            Assert.True(e.Code == ErrorCode.InvalidRequest, bad);
        }
    }

    [Fact]
    public void RowsAndTheirColumns()
    {
        var rows = new Rows(new RowSet(["id", "name"], [[1L, "ann"], [1L << 60, "bob"]], 2, 10));
        Assert.Equal((2, 2L, (long?)10L), (rows.Count, rows.Affected, rows.Total));
        Assert.Equal(["id", "name"], rows.Columns);
        var first = rows[0];
        Assert.Equal(1L, first["id"]);
        Assert.Equal("ann", first[1]);
        Assert.Equal(1L, first.Get<long>("id"));
        Assert.Equal(1L, first.Get<long?>(0));
        Assert.Equal("ann", first.Get<string>("name"));
        Assert.Equal(new Dictionary<string, object?> { ["id"] = 1L, ["name"] = "ann" }, first.ToDictionary());
        Assert.Equal(ErrorCode.NotFound, Assert.Throws<DbException>(() => first["nothing"]).Code);
        Assert.Equal(ErrorCode.NotFound, Assert.Throws<DbException>(() => first[2]).Code);
        var mismatch = Assert.Throws<DbException>(() => first.Get<long>("name"));
        Assert.Equal(ErrorCode.TypeMismatch, mismatch.Code);
        Assert.Equal("column \"name\" is a String, not a Int64", mismatch.Message);
        Assert.Equal(new object?[] { 1L, 1L << 60 }, rows.Column());
        Assert.Equal(new object?[] { "ann", "bob" }, rows.Column("name"));
        Assert.Equal(["ann", "bob"], rows.Select(row => row.Get<string>("name")));
        Assert.Same(first, rows.Opt());
        Assert.Equal(ErrorCode.InvalidRequest, Assert.Throws<DbException>(() => rows.One()).Code);
        var empty = new Rows(new RowSet([], [], 0, null));
        Assert.Null(empty.Opt());
        Assert.Null(empty.Total);
        Assert.Equal(ErrorCode.NotFound, Assert.Throws<DbException>(() => empty.One()).Code);
        // NULL reads as null where the type can be null, and as an error where it cannot.
        var nulls = new Rows(new RowSet(["n"], [[null]], 1, null))[0];
        Assert.Null(nulls.Get<long?>("n"));
        Assert.Null(nulls.Get<string?>("n"));
        Assert.Equal(ErrorCode.TypeMismatch, Assert.Throws<DbException>(() => nulls.Get<long>("n")).Code);
        // A count the server sends beyond what a long holds is refused, not wrapped.
        Assert.Equal(ErrorCode.Connection, Assert.Throws<DbException>(() => new Rows(new RowSet([], [], ulong.MaxValue, null))).Code);
    }
}
