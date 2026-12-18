// The golden vectors: this client writes the bytes the server's own code
// writes, and reads what it writes as the same messages.
//
// protocol/fixtures/vectors.json is kept by a test of the Rust crate
// (protocol/tests/vectors.rs). Every request in it is read back here from
// its bytes, must come out as described, and must encode to the same
// bytes again; every response is decoded here from its bytes and must
// come out as described.

using System;
using System.Collections.Generic;
using System.Linq;
using System.Text.Json.Nodes;
using Hoie.Database.Client.Ast;
using Xunit;

namespace Hoie.Database.Client.Tests;

public class VectorsTests
{
    private static Dictionary<string, int> Table(string name) =>
        Describe.Fixtures["tables"]![name]!.AsObject().ToDictionary(p => p.Key, p => (int)p.Value!);

    private static Dictionary<string, int> Named<TEnum>()
        where TEnum : struct, Enum =>
        Enum.GetValues<TEnum>().ToDictionary(v => Describe.Snake(v.ToString()), v => Convert.ToInt32(v, System.Globalization.CultureInfo.InvariantCulture));

    [Fact]
    public void EveryNameHasTheServersNumber()
    {
        Assert.Equal(Table("functions"), Named<Func>());
        Assert.Equal(Table("comparisons"), Named<CmpOp>());
        Assert.Equal(Table("arithmetic"), Named<ArithOp>());
        Assert.Equal(Table("aggregates"), Named<AggFunc>());
        Assert.Equal(Table("subqueries"), Named<SubqueryKind>());
        Assert.Equal(Table("error_codes"), Enum.GetValues<ErrorCode>().ToDictionary(v => v.ToString(), v => (int)v));
        Assert.Equal(Protocol.Version, (uint)Describe.Fixtures["protocol_version"]!);
        Assert.Equal(Protocol.MaxFrame, (int)Describe.Fixtures["max_frame"]!);
        Assert.Equal(Protocol.MaxDepth, (int)Describe.Fixtures["max_nesting"]!);
        Assert.Equal(DbDecimal.MaxScale, (int)Describe.Fixtures["max_decimal_scale"]!);
    }

    [Fact]
    public void EveryRequestIsReadAsDescribedAndEncodesToTheServersBytes()
    {
        int seen = 0;
        foreach (JsonNode vector in Describe.Vectors.Where(v => (string)v["kind"]! == "request"))
        {
            string name = (string)vector["name"]!;
            byte[] bytes = Describe.Unhex((string)vector["hex"]!);
            Request request = Describe.DecodeRequest(bytes, out ulong timeoutMs);
            Assert.Equal(ulong.Parse((string)vector["timeout_ms"]!, System.Globalization.CultureInfo.InvariantCulture), timeoutMs);
            Assert.True(Describe.Canonical(vector["message"]) == Describe.Canonical(Describe.Request(request)), name);
            Assert.True(Describe.Hex(Codec.EncodeRequest(request, timeoutMs)) == (string)vector["hex"]!, name);
            seen++;
        }
        Assert.True(seen > 50);
    }

    [Fact]
    public void TheStatementsInsideRequestsAreReadWithTheClientsOwnReaders()
    {
        // The readers a client needs for the server's answers to Describe
        // read a statement back, and the writers write it again.
        int seen = 0;
        foreach (JsonNode vector in Describe.Vectors.Where(v => (string)v["kind"]! == "request"))
        {
            string name = (string)vector["name"]!;
            byte[] frame = Describe.Unhex((string)vector["hex"]!);
            var r = new Reader(frame);
            r.Varint();
            byte tag = r.U8();
            int start = r.Pos;
            var w = new Writer();
            JsonNode described;
            string key;
            switch (tag)
            {
                case 9:
                    QuerySpec query = Codec.GetQuery(r);
                    Codec.PutQuery(w, query);
                    (described, key) = (Describe.Query(query), "query");
                    break;
                case 10:
                    InsertSpec insert = Codec.GetInsert(r);
                    Codec.PutInsert(w, insert);
                    (described, key) = (Describe.Insert(insert), "insert");
                    break;
                case 11:
                    UpdateSpec update = Codec.GetUpdate(r);
                    Codec.PutUpdate(w, update);
                    (described, key) = (Describe.Update(update), "update");
                    break;
                case 12:
                    DeleteSpec delete = Codec.GetDelete(r);
                    Codec.PutDelete(w, delete);
                    (described, key) = (Describe.Delete(delete), "delete");
                    break;
                default:
                    continue;
            }
            r.Finish();
            Assert.True(Describe.Hex(w.ToArray()) == Describe.Hex(frame.AsSpan(start)), name);
            Assert.True(Describe.Canonical(vector["message"]![key]) == Describe.Canonical(described), name);
            seen++;
        }
        Assert.True(seen > 20);
    }

    [Fact]
    public void EveryResponseDecodesToWhatItDescribes()
    {
        int seen = 0;
        foreach (JsonNode vector in Describe.Vectors.Where(v => (string)v["kind"]! == "response"))
        {
            Response response = Codec.DecodeResponse(Describe.Unhex((string)vector["hex"]!));
            Assert.Equal(Describe.Canonical(vector["message"]), Describe.Canonical(Describe.Response(response)));
            seen++;
        }
        Assert.True(seen > 30);
    }

    [Fact]
    public void TablesSurviveARoundTrip()
    {
        JsonNode vector = Describe.Vector("response.tables");
        var response = Assert.IsType<Response.Tables>(Codec.DecodeResponse(Describe.Unhex((string)vector["hex"]!)));
        var w = new Writer();
        w.U8(4);
        w.List(response.List, Codec.PutTable);
        Assert.Equal((string)vector["hex"]!, Describe.Hex(w.ToArray()));
    }

    [Fact]
    public void ADamagedFrameIsAnErrorNeverACrash()
    {
        byte[][] frames = Describe.Vectors.Where(v => (string)v["kind"]! == "response").Select(v => Describe.Unhex((string)v["hex"]!)).ToArray();
        foreach (byte[] frame in frames)
        {
            for (int cut = 0; cut < frame.Length; cut++)
            {
                Assert.Throws<ProtocolException>(() => Codec.DecodeResponse(frame[..cut]));
            }
            Assert.Throws<ProtocolException>(() => Codec.DecodeResponse([.. frame, 0]));
        }
        byte[][] large = frames.Where(f => f.Length > 20).ToArray();
        ulong state = 0x1234_5678_9abc_def0;
        int refused = 0;
        for (int i = 0; i < 5_000; i++)
        {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            byte[] bad = (byte[])large[i % large.Length].Clone();
            bad[(int)(state % (ulong)bad.Length)] ^= (byte)(((state >> 32) & 0xff) | 1);
            try
            {
                Codec.DecodeResponse(bad);
            }
            catch (ProtocolException)
            {
                refused++;
            }
        }
        // Some changes still make a message (a different letter of a text),
        // and some do not: what matters is that nothing else was thrown.
        Assert.True(refused > 0);
    }
}
