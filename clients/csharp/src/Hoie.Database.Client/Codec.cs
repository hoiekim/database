// How values, expressions, queries and definitions are written as bytes.
//
// This is docs/PROTOCOL.md in code, and the counterpart of the server's
// protocol/src/codec.rs: integers are little-endian or varints, strings
// and lists carry their length first, and every choice between kinds is
// one tag byte. protocol/fixtures/vectors.json holds messages and the
// bytes they must come out as; the vector tests check this file against it.

using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Text;
using Hoie.Database.Client.Ast;

namespace Hoie.Database.Client;

/// <summary>The constants of the protocol this client speaks.</summary>
public static class Protocol
{
    /// <summary>The version of the protocol this client speaks.</summary>
    public const uint Version = 12;

    /// <summary>The largest frame either side accepts.</summary>
    public const int MaxFrame = 256 * 1024 * 1024;

    /// <summary>How deep expressions, queries, lists and list types may nest.</summary>
    public const int MaxDepth = 100;

    /// <summary>What the server's name in its answer to the greeting ends in on a connection to a sharded database.</summary>
    internal const string Sharded = " (sharded)";
}

internal sealed class Writer
{
    private byte[] _buf = new byte[256];
    private int _len;
    private int _depth;

    private Span<byte> Room(int n)
    {
        if (_len + n > _buf.Length)
        {
            Array.Resize(ref _buf, Math.Max(_buf.Length * 2, _len + n));
        }
        Span<byte> span = _buf.AsSpan(_len, n);
        _len += n;
        return span;
    }

    /// <summary>What has been written.</summary>
    public byte[] ToArray() => _buf.AsSpan(0, _len).ToArray();

    public int Length => _len;

    public void U8(byte v) => Room(1)[0] = v;

    public void Flag(bool v) => U8(v ? (byte)1 : (byte)0);

    public void U16(ushort v) => BinaryPrimitives.WriteUInt16LittleEndian(Room(2), v);

    public void U32(uint v) => BinaryPrimitives.WriteUInt32LittleEndian(Room(4), v);

    public void F64(double v) => BinaryPrimitives.WriteDoubleLittleEndian(Room(8), v);

    public void I128(Int128 v)
    {
        if (v == Int128.MinValue)
        {
            throw new ArgumentOutOfRangeException(nameof(v), "a decimal's digits must fit 127 bits");
        }
        BinaryPrimitives.WriteInt128LittleEndian(Room(16), v);
    }

    public void Raw(ReadOnlySpan<byte> v) => v.CopyTo(Room(v.Length));

    public void Varint(ulong v)
    {
        while (v >= 0x80)
        {
            U8((byte)(v | 0x80));
            v >>= 7;
        }
        U8((byte)v);
    }

    /// <summary>A signed integer, small in either direction staying short.</summary>
    public void Zigzag(long v) => Varint(Values.Zigzag(v));

    public void Blob(ReadOnlySpan<byte> v)
    {
        Varint((ulong)v.Length);
        Raw(v);
    }

    public void Text(string v)
    {
        ArgumentNullException.ThrowIfNull(v);
        Blob(Values.Utf8.GetBytes(Values.CheckText(v)));
    }

    public void OptText(string? v)
    {
        if (v is null)
        {
            U8(0);
        }
        else
        {
            U8(1);
            Text(v);
        }
    }

    public void Texts(IReadOnlyList<string> v) => List(v, static (w, s) => w.Text(s));

    public void List<T>(IReadOnlyList<T> items, Action<Writer, T> put)
    {
        Varint((ulong)items.Count);
        foreach (T item in items)
        {
            put(this, item);
        }
    }

    /// <summary>A choice the wire makes with a number: refused if the number names nothing, rather than sent for the server to refuse.</summary>
    public void Choice<TEnum>(TEnum v)
        where TEnum : struct, Enum
    {
        if (!Enum.IsDefined(v))
        {
            throw new ArgumentOutOfRangeException(nameof(v), $"{v} is not a {typeof(TEnum).Name}");
        }
        if (typeof(TEnum).GetEnumUnderlyingType() == typeof(ushort))
        {
            U16(Convert.ToUInt16(v, System.Globalization.CultureInfo.InvariantCulture));
        }
        else
        {
            U8(Convert.ToByte(v, System.Globalization.CultureInfo.InvariantCulture));
        }
    }

    /// <summary>
    /// Counts a level of nesting as the server counts it. Deeper than the
    /// server reads is refused here, before the recursion that writes it
    /// can run this process out of stack.
    /// </summary>
    public void Enter()
    {
        if (++_depth > Protocol.MaxDepth)
        {
            throw new DbException(ErrorCode.InvalidRequest, $"the request nests deeper than the {Protocol.MaxDepth} levels the server reads");
        }
    }

    public void Leave() => _depth--;
}

internal sealed class Reader
{
    private readonly byte[] _buf;
    private readonly int _end;
    private int _depth;

    public Reader(byte[] buf, int start = 0, int length = -1)
    {
        _buf = buf;
        Pos = start;
        _end = length < 0 ? buf.Length : start + length;
    }

    public int Pos { get; private set; }

    public int Remaining => _end - Pos;

    private int Skip(int n)
    {
        if (Remaining < n)
        {
            throw new ProtocolException("ends early");
        }
        int at = Pos;
        Pos += n;
        return at;
    }

    private ReadOnlySpan<byte> Span(int n) => _buf.AsSpan(Skip(n), n);

    public byte[] Take(int n) => Span(n).ToArray();

    public byte U8() => _buf[Skip(1)];

    public bool Flag()
    {
        byte v = U8();
        if (v > 1)
        {
            throw new ProtocolException("flag is neither 0 nor 1");
        }
        return v == 1;
    }

    public ushort U16() => BinaryPrimitives.ReadUInt16LittleEndian(Span(2));

    public uint U32() => BinaryPrimitives.ReadUInt32LittleEndian(Span(4));

    public double F64() => BinaryPrimitives.ReadDoubleLittleEndian(Span(8));

    public Int128 I128() => BinaryPrimitives.ReadInt128LittleEndian(Span(16));

    public ulong Varint()
    {
        ulong v = 0;
        int shift = 0;
        while (true)
        {
            byte b = U8();
            if (shift == 63 && b > 1)
            {
                throw new ProtocolException("number too large");
            }
            v |= (ulong)(b & 0x7f) << shift;
            if ((b & 0x80) == 0)
            {
                return v;
            }
            shift += 7;
            if (shift > 63)
            {
                throw new ProtocolException("number too long");
            }
        }
    }

    public long Zigzag() => Values.Unzigzag(Varint());

    /// <summary>A count of items that each take at least one byte, so a count larger than what is left is a lie.</summary>
    public int Count()
    {
        ulong n = Varint();
        if (n > (ulong)Remaining)
        {
            throw new ProtocolException("count exceeds the message");
        }
        return (int)n;
    }

    public byte[] Blob() => Take(Count());

    public string Text()
    {
        int n = Count();
        int at = Skip(n);
        try
        {
            return Values.Utf8.GetString(_buf, at, n);
        }
        catch (DecoderFallbackException)
        {
            throw new ProtocolException("text is not UTF-8");
        }
    }

    public string? OptText() => Flag() ? Text() : null;

    public List<string> Texts() => List(static r => r.Text());

    public List<T> List<T>(Func<Reader, T> get)
    {
        int n = Count();
        var items = new List<T>(n);
        for (int i = 0; i < n; i++)
        {
            items.Add(get(this));
        }
        return items;
    }

    public TEnum Choice<TEnum>(string what)
        where TEnum : struct, Enum
    {
        object n = typeof(TEnum).GetEnumUnderlyingType() == typeof(ushort) ? U16() : U8();
        var v = (TEnum)Enum.ToObject(typeof(TEnum), n);
        if (!Enum.IsDefined(v))
        {
            throw new ProtocolException($"unknown {what}");
        }
        return v;
    }

    public void Enter()
    {
        if (++_depth > Protocol.MaxDepth)
        {
            throw new ProtocolException("nested too deeply");
        }
    }

    public void Leave() => _depth--;

    public void Finish()
    {
        if (Remaining != 0)
        {
            throw new ProtocolException("bytes left over");
        }
    }
}

internal static class Codec
{
    // ------------------------------------------------------------- values

    public static void PutValue(Writer w, object? v)
    {
        switch (v)
        {
            case null:
                w.U8(0);
                break;
            case bool b:
                w.U8(b ? (byte)2 : (byte)1);
                break;
            case long l:
                w.U8(3);
                w.Zigzag(l);
                break;
            case double d:
                w.U8(4);
                w.F64(d);
                break;
            case DbDecimal m:
                w.U8(5);
                w.U8(m.Scale);
                w.I128(m.Mantissa);
                break;
            case string s:
                w.U8(6);
                w.Text(s);
                break;
            case byte[] bytes:
                w.U8(7);
                w.Blob(bytes);
                break;
            case Guid g:
                w.U8(8);
                w.Raw(Values.UuidBytes(g));
                break;
            case Timestamp t:
                w.U8(9);
                w.Zigzag(t.Micros);
                break;
            case CalendarDate date:
                w.U8(10);
                w.Zigzag(date.Days);
                break;
            case Json json:
                w.U8(11);
                w.Text(json.Text);
                break;
            case object?[] items:
                w.U8(12);
                w.Enter();
                w.List(items, PutValue);
                w.Leave();
                break;
            default:
                // Not yet in the wire's form: a constant made by hand rather than by the builders.
                PutValue(w, Values.ToWire(v));
                break;
        }
    }

    public static object? GetValue(Reader r)
    {
        byte tag = r.U8();
        switch (tag)
        {
            case 0:
                return null;
            case 1:
                return false;
            case 2:
                return true;
            case 3:
                return r.Zigzag();
            case 4:
                return r.F64();
            case 5:
                {
                    byte scale = r.U8();
                    Int128 mantissa = r.I128();
                    if (scale > DbDecimal.MaxScale || mantissa == Int128.MinValue)
                    {
                        throw new ProtocolException("decimal out of range");
                    }
                    return new DbDecimal(mantissa, scale);
                }
            case 6:
                return r.Text();
            case 7:
                return r.Blob();
            case 8:
                return Values.UuidFrom(r.Take(16));
            case 9:
                return new Timestamp(r.Zigzag());
            case 10:
                {
                    long days = r.Zigzag();
                    if (days < int.MinValue || days > int.MaxValue)
                    {
                        throw new ProtocolException("date out of range");
                    }
                    return new CalendarDate((int)days);
                }
            case 11:
                {
                    string text = r.Text();
                    if (!Json.IsJson(text))
                    {
                        throw new ProtocolException("invalid JSON");
                    }
                    return Json.Checked(text);
                }
            case 12:
                {
                    r.Enter();
                    object?[] items = r.List(GetValue).ToArray();
                    r.Leave();
                    return items;
                }
            default:
                throw new ProtocolException("unknown value tag");
        }
    }

    public static void PutType(Writer w, ColumnType t)
    {
        switch (t)
        {
            case ColumnType.ListType list:
                w.U8(11);
                w.Enter();
                PutType(w, list.Of);
                w.Leave();
                break;
            case ColumnType.DecimalType { Precision: null } or ColumnType.DecimalType { Scale: null }:
                w.U8(4);
                break;
            case ColumnType.DecimalType d:
                w.U8(12);
                w.U8(d.Precision!.Value);
                w.U8(d.Scale!.Value);
                break;
            case ColumnType.Primitive p:
                w.Choice(p.Kind);
                break;
            default:
                throw new ArgumentException($"{t} is not a type the wire carries");
        }
    }

    public static ColumnType GetType(Reader r)
    {
        byte tag = r.U8();
        switch (tag)
        {
            case 4:
                return ColumnType.Decimal;
            case 11:
                {
                    r.Enter();
                    ColumnType of = GetType(r);
                    r.Leave();
                    return new ColumnType.ListType(of);
                }
            case 12:
                {
                    byte precision = r.U8();
                    byte scale = r.U8();
                    if (scale > precision || scale > DbDecimal.MaxScale)
                    {
                        throw new ProtocolException("decimal precision and scale do not fit");
                    }
                    return new ColumnType.DecimalType(precision, scale);
                }
            default:
                if (!Enum.IsDefined((PrimitiveType)tag))
                {
                    throw new ProtocolException("unknown type tag");
                }
                return new ColumnType.Primitive((PrimitiveType)tag);
        }
    }

    // -------------------------------------------------------- expressions

    private static void PutOptExpr(Writer w, ExprNode? e)
    {
        if (e is null)
        {
            w.U8(0);
        }
        else
        {
            w.U8(1);
            PutExpr(w, e);
        }
    }

    private static ExprNode? GetOptExpr(Reader r) => r.Flag() ? GetExpr(r) : null;

    private static void PutExprs(Writer w, IReadOnlyList<ExprNode> exprs) => w.List(exprs, PutExpr);

    private static List<ExprNode> GetExprs(Reader r) => r.List(GetExpr);

    public static void PutExpr(Writer w, ExprNode e)
    {
        w.Enter();
        PutExprInner(w, e);
        w.Leave();
    }

    private static void PutExprInner(Writer w, ExprNode e)
    {
        switch (e)
        {
            case ExprNode.Constant c:
                w.U8(1);
                PutValue(w, c.Value);
                break;
            case ExprNode.Column c:
                w.U8(2);
                w.OptText(c.Table);
                w.Text(c.Name);
                break;
            case ExprNode.Excluded x:
                w.U8(3);
                w.Text(x.Name);
                break;
            case ExprNode.Old o:
                w.U8(4);
                w.Text(o.Name);
                break;
            case ExprNode.Depth:
                w.U8(5);
                break;
            case ExprNode.Rank:
                w.U8(6);
                break;
            case ExprNode.Not n:
                w.U8(7);
                PutExpr(w, n.Expr);
                break;
            case ExprNode.And a:
                w.U8(8);
                PutExprs(w, a.Parts);
                break;
            case ExprNode.Or o:
                w.U8(9);
                PutExprs(w, o.Parts);
                break;
            case ExprNode.Cmp c:
                w.U8(10);
                w.Choice(c.Op);
                PutExpr(w, c.Left);
                PutExpr(w, c.Right);
                break;
            case ExprNode.IsNull n:
                w.U8(11);
                w.Flag(n.Negated);
                PutExpr(w, n.Expr);
                break;
            case ExprNode.In i:
                w.U8(12);
                w.Flag(i.Negated);
                PutExpr(w, i.Expr);
                PutExpr(w, i.Items);
                break;
            case ExprNode.Like l:
                w.U8(13);
                w.Flag(l.CaseInsensitive);
                w.Flag(l.Negated);
                PutExpr(w, l.Expr);
                PutExpr(w, l.Pattern);
                break;
            case ExprNode.Arith a:
                w.U8(14);
                w.Choice(a.Op);
                PutExpr(w, a.Left);
                PutExpr(w, a.Right);
                break;
            case ExprNode.Neg n:
                w.U8(15);
                PutExpr(w, n.Expr);
                break;
            case ExprNode.Call c:
                w.U8(16);
                w.Choice(c.Func);
                PutExprs(w, c.Args);
                break;
            case ExprNode.Case c:
                w.U8(17);
                w.Varint((ulong)c.Branches.Count);
                foreach (CaseBranch branch in c.Branches)
                {
                    PutExpr(w, branch.When);
                    PutExpr(w, branch.Then);
                }
                PutOptExpr(w, c.Otherwise);
                break;
            case ExprNode.Cast c:
                w.U8(18);
                w.Flag(c.Lenient);
                PutType(w, c.To);
                PutExpr(w, c.Expr);
                break;
            case ExprNode.List l:
                w.U8(19);
                PutExprs(w, l.Items);
                break;
            case ExprNode.Agg a:
                w.U8(20);
                w.Choice(a.Func);
                w.Flag(a.Distinct);
                PutOptExpr(w, a.Arg);
                PutOptExpr(w, a.Filter);
                break;
            case ExprNode.Subquery s:
                w.U8(21);
                w.Choice(s.Kind);
                PutQuery(w, s.Query);
                break;
            case ExprNode.Param p:
                w.U8(22);
                w.Varint(p.N);
                break;
            default:
                throw new ArgumentException($"{e} is not an expression the wire carries");
        }
    }

    public static ExprNode GetExpr(Reader r)
    {
        r.Enter();
        ExprNode e = GetExprInner(r);
        r.Leave();
        return e;
    }

    private static ExprNode GetExprInner(Reader r)
    {
        byte tag = r.U8();
        switch (tag)
        {
            case 1:
                return new ExprNode.Constant(GetValue(r));
            case 2:
                {
                    string? table = r.OptText();
                    return new ExprNode.Column(table, r.Text());
                }
            case 3:
                return new ExprNode.Excluded(r.Text());
            case 4:
                return new ExprNode.Old(r.Text());
            case 5:
                return new ExprNode.Depth();
            case 6:
                return new ExprNode.Rank();
            case 7:
                return new ExprNode.Not(GetExpr(r));
            case 8:
                return new ExprNode.And(GetExprs(r));
            case 9:
                return new ExprNode.Or(GetExprs(r));
            case 10:
                {
                    CmpOp op = r.Choice<CmpOp>("comparison");
                    ExprNode left = GetExpr(r);
                    return new ExprNode.Cmp(op, left, GetExpr(r));
                }
            case 11:
                {
                    bool negated = r.Flag();
                    return new ExprNode.IsNull(GetExpr(r), negated);
                }
            case 12:
                {
                    bool negated = r.Flag();
                    ExprNode expr = GetExpr(r);
                    return new ExprNode.In(expr, GetExpr(r), negated);
                }
            case 13:
                {
                    bool caseInsensitive = r.Flag();
                    bool negated = r.Flag();
                    ExprNode expr = GetExpr(r);
                    return new ExprNode.Like(expr, GetExpr(r), caseInsensitive, negated);
                }
            case 14:
                {
                    ArithOp op = r.Choice<ArithOp>("operator");
                    ExprNode left = GetExpr(r);
                    return new ExprNode.Arith(op, left, GetExpr(r));
                }
            case 15:
                return new ExprNode.Neg(GetExpr(r));
            case 16:
                {
                    Func func = r.Choice<Func>("function");
                    return new ExprNode.Call(func, GetExprs(r));
                }
            case 17:
                {
                    List<CaseBranch> branches = r.List(static r =>
                    {
                        ExprNode when = GetExpr(r);
                        return new CaseBranch(when, GetExpr(r));
                    });
                    return new ExprNode.Case(branches, GetOptExpr(r));
                }
            case 18:
                {
                    bool lenient = r.Flag();
                    ColumnType to = GetType(r);
                    return new ExprNode.Cast(GetExpr(r), to, lenient);
                }
            case 19:
                return new ExprNode.List(GetExprs(r));
            case 20:
                {
                    AggFunc func = r.Choice<AggFunc>("aggregate");
                    bool distinct = r.Flag();
                    ExprNode? arg = GetOptExpr(r);
                    return new ExprNode.Agg(func, arg, GetOptExpr(r), distinct);
                }
            case 21:
                {
                    SubqueryKind kind = r.Choice<SubqueryKind>("subquery kind");
                    return new ExprNode.Subquery(kind, GetQuery(r));
                }
            case 22:
                {
                    ulong n = r.Varint();
                    return n <= uint.MaxValue ? new ExprNode.Param((uint)n) : throw new ProtocolException("parameter number too large");
                }
            default:
                throw new ProtocolException("unknown expression tag");
        }
    }

    // ------------------------------------------------------------ queries

    private static void PutSelect(Writer w, SelectSpec s)
    {
        w.Text(s.Name);
        PutExpr(w, s.Expr);
    }

    private static SelectSpec GetSelect(Reader r)
    {
        string name = r.Text();
        return new SelectSpec(name, GetExpr(r));
    }

    private static void PutBound(Writer w, BoundSpec b)
    {
        switch (b)
        {
            case BoundSpec.Unbounded:
                w.U8(0);
                break;
            case BoundSpec.Included i:
                w.U8(1);
                PutExprs(w, i.Values);
                break;
            case BoundSpec.Excluded x:
                w.U8(2);
                PutExprs(w, x.Values);
                break;
            default:
                throw new ArgumentException($"{b} is not a bound the wire carries");
        }
    }

    private static BoundSpec GetBound(Reader r) => r.U8() switch
    {
        0 => new BoundSpec.Unbounded(),
        1 => new BoundSpec.Included(GetExprs(r)),
        2 => new BoundSpec.Excluded(GetExprs(r)),
        _ => throw new ProtocolException("unknown bound"),
    };

    private static void PutRange(Writer w, KeyRangeSpec k)
    {
        PutBound(w, k.Lower);
        PutBound(w, k.Upper);
        w.Flag(k.Nulls);
    }

    private static KeyRangeSpec GetRange(Reader r)
    {
        BoundSpec lower = GetBound(r);
        BoundSpec upper = GetBound(r);
        return new KeyRangeSpec(lower, upper, r.Flag());
    }

    private static void PutAccess(Writer w, AccessSpec a)
    {
        switch (a)
        {
            case AccessSpec.Primary p:
                w.U8(1);
                w.Flag(p.Reverse);
                w.List(p.Ranges, PutRange);
                break;
            case AccessSpec.Index i:
                w.U8(2);
                w.Text(i.Name);
                w.Flag(i.Reverse);
                w.List(i.Ranges, PutRange);
                break;
            case AccessSpec.Walk walk:
                w.U8(3);
                w.List(walk.Start, PutExprs);
                w.Text(walk.Parent);
                w.Choice(walk.Direction);
                w.OptText(walk.IndexName);
                PutOptExpr(w, walk.Prune);
                PutOptExpr(w, walk.Stop);
                w.U32(walk.MaxDepth);
                break;
            case AccessSpec.Search s:
                w.U8(4);
                w.Text(s.IndexName);
                PutExprs(w, s.Prefix);
                PutExpr(w, s.Query);
                w.Flag(s.MatchPrefix);
                break;
            case AccessSpec.Whole:
                w.U8(5);
                break;
            default:
                throw new ArgumentException($"{a} is not an access the wire carries");
        }
    }

    private static AccessSpec GetAccess(Reader r)
    {
        byte tag = r.U8();
        switch (tag)
        {
            case 1:
                {
                    bool reverse = r.Flag();
                    return new AccessSpec.Primary(r.List(GetRange), reverse);
                }
            case 2:
                {
                    string index = r.Text();
                    bool reverse = r.Flag();
                    return new AccessSpec.Index(index, r.List(GetRange), reverse);
                }
            case 3:
                {
                    List<IReadOnlyList<ExprNode>> start = r.List<IReadOnlyList<ExprNode>>(GetExprs);
                    string parent = r.Text();
                    Direction direction = r.Choice<Direction>("direction");
                    string? index = r.OptText();
                    ExprNode? prune = GetOptExpr(r);
                    ExprNode? stop = GetOptExpr(r);
                    return new AccessSpec.Walk(start, parent, direction, index, prune, stop, r.U32());
                }
            case 4:
                {
                    string index = r.Text();
                    List<ExprNode> prefix = GetExprs(r);
                    ExprNode query = GetExpr(r);
                    return new AccessSpec.Search(index, prefix, query, r.Flag());
                }
            case 5:
                return new AccessSpec.Whole();
            default:
                throw new ProtocolException("unknown access");
        }
    }

    public static void PutQuery(Writer w, QuerySpec q)
    {
        w.Enter();
        w.Text(q.Table);
        w.OptText(q.Alias);
        PutAccess(w, q.Access);
        w.List(q.Joins, static (w, join) =>
        {
            w.Choice(join.Kind);
            PutQuery(w, join.Query);
        });
        if (q.Unnest is null)
        {
            w.U8(0);
        }
        else
        {
            w.U8(1);
            PutSelect(w, q.Unnest);
        }
        PutOptExpr(w, q.Filter);
        PutExprs(w, q.GroupBy);
        PutOptExpr(w, q.Having);
        w.List(q.OrderBy, static (w, order) =>
        {
            PutExpr(w, order.Expr);
            w.Flag(order.Desc);
            w.U8(order.NullsLast switch
            {
                null => 0,
                false => 1,
                true => 2,
            });
        });
        w.Varint(q.Offset);
        if (q.Limit is ulong limit)
        {
            w.U8(1);
            w.Varint(limit);
        }
        else
        {
            w.U8(0);
        }
        w.List(q.Select, PutSelect);
        w.Flag(q.Distinct);
        w.Flag(q.WithTotal);
        w.Leave();
    }

    public static QuerySpec GetQuery(Reader r)
    {
        r.Enter();
        string table = r.Text();
        string? alias = r.OptText();
        AccessSpec access = GetAccess(r);
        List<JoinSpec> joins = r.List(static r =>
        {
            JoinKind kind = r.Choice<JoinKind>("join kind");
            return new JoinSpec(kind, GetQuery(r));
        });
        SelectSpec? unnest = r.Flag() ? GetSelect(r) : null;
        ExprNode? filter = GetOptExpr(r);
        List<ExprNode> groupBy = GetExprs(r);
        ExprNode? having = GetOptExpr(r);
        List<OrderSpec> orderBy = r.List(static r =>
        {
            ExprNode expr = GetExpr(r);
            bool desc = r.Flag();
            byte nulls = r.U8();
            if (nulls > 2)
            {
                throw new ProtocolException("unknown null order");
            }
            return new OrderSpec(expr, desc, nulls == 0 ? null : nulls == 2);
        });
        ulong offset = r.Varint();
        ulong? limit = r.Flag() ? r.Varint() : null;
        List<SelectSpec> select = r.List(GetSelect);
        bool distinct = r.Flag();
        bool withTotal = r.Flag();
        r.Leave();
        return new QuerySpec(table, alias, access, joins, unnest, filter, groupBy, having, orderBy, offset, limit, select, distinct, withTotal);
    }

    private static void PutAssign(Writer w, AssignSpec a)
    {
        w.Text(a.Column);
        PutExpr(w, a.Value);
    }

    private static AssignSpec GetAssign(Reader r)
    {
        string column = r.Text();
        return new AssignSpec(column, GetExpr(r));
    }

    public static void PutInsert(Writer w, InsertSpec i)
    {
        w.Text(i.Table);
        w.Texts(i.Columns);
        switch (i.Source)
        {
            case InsertSource.Rows rows:
                w.U8(0);
                w.List(rows.Values, PutExprs);
                break;
            case InsertSource.FromQuery q:
                w.U8(1);
                PutQuery(w, q.Query);
                break;
            default:
                throw new ArgumentException($"{i.Source} is not an insert source the wire carries");
        }
        switch (i.OnConflict)
        {
            case OnConflictSpec.Error:
                w.U8(0);
                break;
            case OnConflictSpec.DoNothing n:
                w.U8(1);
                w.OptText(n.Target);
                break;
            case OnConflictSpec.DoUpdate u:
                w.U8(2);
                w.Text(u.Target);
                w.List(u.Set, PutAssign);
                PutOptExpr(w, u.Filter);
                break;
            default:
                throw new ArgumentException($"{i.OnConflict} is not a conflict action the wire carries");
        }
        w.List(i.Returning, PutSelect);
    }

    public static InsertSpec GetInsert(Reader r)
    {
        string table = r.Text();
        List<string> columns = r.Texts();
        InsertSource source = r.U8() switch
        {
            0 => new InsertSource.Rows(r.List<IReadOnlyList<ExprNode>>(GetExprs)),
            1 => new InsertSource.FromQuery(GetQuery(r)),
            _ => throw new ProtocolException("unknown insert source"),
        };
        OnConflictSpec onConflict;
        switch (r.U8())
        {
            case 0:
                onConflict = new OnConflictSpec.Error();
                break;
            case 1:
                onConflict = new OnConflictSpec.DoNothing(r.OptText());
                break;
            case 2:
                {
                    string target = r.Text();
                    List<AssignSpec> set = r.List(GetAssign);
                    onConflict = new OnConflictSpec.DoUpdate(target, set, GetOptExpr(r));
                    break;
                }
            default:
                throw new ProtocolException("unknown conflict action");
        }
        return new InsertSpec(table, columns, source, onConflict, r.List(GetSelect));
    }

    public static void PutUpdate(Writer w, UpdateSpec u)
    {
        PutQuery(w, u.Rows);
        w.List(u.Set, PutAssign);
        w.List(u.Returning, PutSelect);
    }

    public static UpdateSpec GetUpdate(Reader r)
    {
        QuerySpec rows = GetQuery(r);
        List<AssignSpec> set = r.List(GetAssign);
        return new UpdateSpec(rows, set, r.List(GetSelect));
    }

    public static void PutDelete(Writer w, DeleteSpec d)
    {
        PutQuery(w, d.Rows);
        w.List(d.Returning, PutSelect);
    }

    public static DeleteSpec GetDelete(Reader r)
    {
        QuerySpec rows = GetQuery(r);
        return new DeleteSpec(rows, r.List(GetSelect));
    }

    // ------------------------------------------------------------- schema

    /// <summary>In a column's last byte: it numbers rows.</summary>
    private const byte ColumnAutoIncrement = 1;

    /// <summary>In a column's last byte: a <c>KeepStart</c> follows.</summary>
    private const byte ColumnKeepStart = 2;

    /// <summary>
    /// A column ends in a byte of flags (from version 5): bit 0 is
    /// <c>AutoIncrement</c>, bit 1 a <c>KeepStart</c> that follows as a
    /// varint. A column without <c>KeepStart</c> is the byte it was in
    /// version 2, 0 or 1.
    /// </summary>
    public static void PutColumn(Writer w, ColumnSpec c)
    {
        w.Text(c.Name);
        PutType(w, c.Type);
        w.Flag(c.Nullable);
        PutOptExpr(w, c.Default);
        w.U8((byte)((c.AutoIncrement ? ColumnAutoIncrement : 0) | (c.KeepStart > 0 ? ColumnKeepStart : 0)));
        if (c.KeepStart > 0)
        {
            w.Varint(c.KeepStart);
        }
    }

    public static ColumnSpec GetColumn(Reader r)
    {
        string name = r.Text();
        ColumnType type = GetType(r);
        bool nullable = r.Flag();
        ExprNode? @default = GetOptExpr(r);
        byte flags = r.U8();
        if ((flags & ~(ColumnAutoIncrement | ColumnKeepStart)) != 0)
        {
            throw new ProtocolException("a column has a setting this version does not know");
        }
        uint keepStart = 0;
        if ((flags & ColumnKeepStart) != 0)
        {
            ulong bytes = r.Varint();
            if (bytes == 0 || bytes > uint.MaxValue)
            {
                throw new ProtocolException("a column keeps a start of no length, or of too great a one");
            }
            keepStart = (uint)bytes;
        }
        return new ColumnSpec(name, type, nullable, @default, (flags & ColumnAutoIncrement) != 0, keepStart);
    }

    public static void PutIndex(Writer w, IndexSpec i)
    {
        w.Text(i.Name);
        w.List(i.Keys, static (w, key) =>
        {
            PutExpr(w, key.Expr);
            w.Flag(key.Desc);
            w.Flag(key.Each);
        });
        w.Flag(i.Unique);
        PutOptExpr(w, i.Filter);
        switch (i.Kind)
        {
            case IndexKind.Ordered:
                w.U8(0);
                break;
            case IndexKind.FullText f:
                w.U8(1);
                w.Choice(f.Config);
                w.List(f.Fields, static (w, field) =>
                {
                    PutExpr(w, field.Expr);
                    w.F64(field.Weight);
                });
                break;
            case IndexKind.Summary s:
                w.U8(2);
                w.Texts(s.Names);
                w.List(s.Totals, static (w, total) =>
                {
                    w.Text(total.Name);
                    PutExpr(w, total.Expr);
                });
                break;
            default:
                throw new ArgumentException($"{i.Kind} is not an index kind the wire carries");
        }
    }

    public static IndexSpec GetIndex(Reader r)
    {
        string name = r.Text();
        List<IndexKeySpec> keys = r.List(static r =>
        {
            ExprNode expr = GetExpr(r);
            bool desc = r.Flag();
            return new IndexKeySpec(expr, desc, r.Flag());
        });
        bool unique = r.Flag();
        ExprNode? filter = GetOptExpr(r);
        byte kind = r.U8();
        if (kind == 0)
        {
            return new IndexSpec(name, keys, unique, filter, new IndexKind.Ordered());
        }
        if (kind == 2)
        {
            List<string> names = r.Texts();
            List<TotalSpec> totals = r.List(static r =>
            {
                string name = r.Text();
                return new TotalSpec(name, GetExpr(r));
            });
            return new IndexSpec(name, keys, unique, filter, new IndexKind.Summary(names, totals));
        }
        if (kind != 1)
        {
            throw new ProtocolException("unknown index kind");
        }
        TextConfig config = r.Choice<TextConfig>("text config");
        List<FullTextField> fields = r.List(static r =>
        {
            ExprNode expr = GetExpr(r);
            return new FullTextField(expr, r.F64());
        });
        return new IndexSpec(name, keys, unique, filter, new IndexKind.FullText(config, fields));
    }

    public static void PutTable(Writer w, TableSpec t)
    {
        w.Text(t.Name);
        w.List(t.Columns, PutColumn);
        w.Texts(t.PrimaryKey);
        w.List(t.Indexes, PutIndex);
        w.List(t.ForeignKeys, static (w, fk) =>
        {
            w.Text(fk.Name);
            w.Texts(fk.Columns);
            w.Text(fk.RefTable);
            w.Texts(fk.RefColumns);
            w.Choice(fk.OnDelete);
        });
        w.List(t.Checks, static (w, check) =>
        {
            w.Text(check.Name);
            PutExpr(w, check.Expr);
        });
        w.Flag(t.Volatile);
    }

    public static TableSpec GetTable(Reader r)
    {
        string name = r.Text();
        List<ColumnSpec> columns = r.List(GetColumn);
        List<string> primaryKey = r.Texts();
        List<IndexSpec> indexes = r.List(GetIndex);
        List<ForeignKeySpec> foreignKeys = r.List(static r =>
        {
            string fkName = r.Text();
            List<string> fkColumns = r.Texts();
            string refTable = r.Text();
            List<string> refColumns = r.Texts();
            return new ForeignKeySpec(fkName, fkColumns, refTable, refColumns, r.Choice<OnDelete>("delete action"));
        });
        List<CheckSpec> checks = r.List(static r =>
        {
            string checkName = r.Text();
            return new CheckSpec(checkName, GetExpr(r));
        });
        return new TableSpec(name, columns, primaryKey, indexes, foreignKeys, checks, r.Flag());
    }

    // ----------------------------------------------------------- messages

    private static void PutDdl(Writer w, Ddl d)
    {
        switch (d)
        {
            case Ddl.CreateTable c:
                w.U8(1);
                PutTable(w, c.Def);
                w.Flag(c.IfNotExists);
                break;
            case Ddl.DropTable c:
                w.U8(2);
                w.Text(c.Name);
                w.Flag(c.IfExists);
                break;
            case Ddl.AddColumn c:
                w.U8(3);
                w.Text(c.Table);
                PutColumn(w, c.Column);
                w.Flag(c.IfNotExists);
                break;
            case Ddl.DropColumn c:
                w.U8(4);
                w.Text(c.Table);
                w.Text(c.Column);
                w.Flag(c.IfExists);
                break;
            case Ddl.CreateIndex c:
                w.U8(5);
                w.Text(c.Table);
                PutIndex(w, c.Index);
                w.Flag(c.IfNotExists);
                break;
            case Ddl.DropIndex c:
                w.U8(6);
                w.Text(c.Table);
                w.Text(c.Index);
                w.Flag(c.IfExists);
                break;
            default:
                throw new ArgumentException($"{d} is not a schema change the wire carries");
        }
    }

    private static void PutAdmin(Writer w, AdminRequest a)
    {
        switch (a)
        {
            case AdminRequest.CreateDatabase c:
                w.U8(1);
                w.Text(c.Name);
                w.Text(c.Password);
                w.Flag(c.IfNotExists);
                break;
            case AdminRequest.DropDatabase c:
                w.U8(2);
                w.Text(c.Name);
                w.Flag(c.IfExists);
                break;
            case AdminRequest.SetPassword c:
                w.U8(3);
                w.Text(c.Name);
                w.Text(c.Password);
                break;
            case AdminRequest.ListDatabases:
                w.U8(4);
                break;
            case AdminRequest.Checkpoint:
                w.U8(5);
                break;
            case AdminRequest.Check:
                w.U8(6);
                break;
            case AdminRequest.Stats:
                w.U8(7);
                break;
            case AdminRequest.Dump c:
                w.U8(8);
                w.Texts(c.Databases);
                break;
            case AdminRequest.RestoreBegin c:
                w.U8(9);
                w.Flag(c.Replace);
                break;
            case AdminRequest.RestoreChunk c:
                w.U8(10);
                w.Blob(c.Bytes.Span);
                break;
            case AdminRequest.RestoreEnd:
                w.U8(11);
                break;
            case AdminRequest.CreateRole c:
                w.U8(12);
                w.Text(c.Name);
                w.Text(c.Password);
                w.Flag(c.IfNotExists);
                break;
            case AdminRequest.DropRole c:
                w.U8(13);
                w.Text(c.Name);
                w.Flag(c.IfExists);
                break;
            case AdminRequest.SetRolePassword c:
                w.U8(14);
                w.Text(c.Name);
                w.Text(c.Password);
                break;
            case AdminRequest.Grant c:
                w.U8(15);
                w.Text(c.Role);
                w.OptText(c.Table);
                w.U8(c.Rights.Bits);
                break;
            case AdminRequest.Revoke c:
                w.U8(16);
                w.Text(c.Role);
                w.OptText(c.Table);
                w.U8(c.Rights.Bits);
                break;
            case AdminRequest.ListRoles:
                w.U8(17);
                break;
            case AdminRequest.Base c:
                w.U8(18);
                w.Texts(c.Databases);
                break;
            case AdminRequest.Archive c:
                w.U8(19);
                w.Text(c.History);
                w.Flag(c.Commits);
                break;
            case AdminRequest.Recover c:
                w.U8(20);
                w.Text(c.From);
                PutMoment(w, c.To);
                w.Text(c.Target);
                w.Flag(c.Replace);
                w.Text(c.Password);
                break;
            case AdminRequest.Hold c:
                w.U8(21);
                w.Text(c.Name);
                break;
            case AdminRequest.Attach c:
                w.U8(22);
                w.Text(c.Name);
                w.Flag(c.Force);
                break;
            case AdminRequest.Detach c:
                w.U8(23);
                w.Text(c.Name);
                break;
            case AdminRequest.CreateSharded c:
                w.U8(24);
                w.Text(c.Name);
                w.Text(c.Password);
                w.Varint(c.Shards);
                w.Flag(c.IfNotExists);
                break;
            case AdminRequest.Shard c:
                w.U8(25);
                w.Text(c.Name);
                w.Varint(c.Shards);
                w.List(c.Tables, static (w, keys) =>
                {
                    w.Text(keys.Table);
                    w.Texts(keys.Columns);
                });
                break;
            default:
                throw new ArgumentException($"{a} is not an administrative request the wire carries");
        }
    }

    private static void PutShard(Writer w, ShardRequest s)
    {
        switch (s)
        {
            case ShardRequest.Map:
                w.U8(1);
                break;
            case ShardRequest.CreateTable c:
                w.U8(2);
                PutTable(w, c.Def);
                w.Varint(c.Key);
                w.Flag(c.IfNotExists);
                break;
            case ShardRequest.Begin b:
                w.U8(6);
                w.Flag(b.At is not null);
                if (b.At is long at)
                {
                    w.Zigzag(at);
                }
                break;
            case ShardRequest.BeginWith b:
                w.U8(13);
                w.Flag(b.At is not null);
                if (b.At is long from)
                {
                    w.Zigzag(from);
                }
                w.Flag(b.Statement is not null);
                if (b.Statement is not null)
                {
                    PutRequest(w, b.Statement);
                }
                break;
            case ShardRequest.Seal:
                w.U8(7);
                break;
            case ShardRequest.Commit c:
                w.U8(8);
                w.Varint((ulong)c.Parts.Count);
                foreach ((uint shard, byte[] ticket) in c.Parts)
                {
                    w.Varint(shard);
                    w.Blob(ticket);
                }
                break;
            default:
                throw new ArgumentException($"{s} is not a request of a sharded database the wire carries");
        }
    }

    private static void PutMoment(Writer w, Moment m)
    {
        switch (m)
        {
            case Moment.End:
                w.U8(0);
                break;
            case Moment.Time t:
                w.U8(1);
                w.Zigzag(t.Micros);
                break;
            case Moment.Position p:
                w.U8(2);
                w.Varint(p.Generation);
                w.Varint(p.Offset);
                break;
            default:
                throw new ArgumentException($"{m} is not a moment the wire carries");
        }
    }

    /// <summary>
    /// A request as the payload of one frame: how long the server may spend
    /// on it, in milliseconds (0 for no limit beyond the server's own), then
    /// the request.
    /// </summary>
    public static byte[] EncodeRequest(Request request, ulong timeoutMs = 0)
    {
        var w = new Writer();
        w.Varint(timeoutMs);
        PutRequest(w, request);
        return w.ToArray();
    }

    /// <summary>A request without a timeout of its own: the whole of one, or one inside another (a batch's statements, a prepared statement's).</summary>
    public static void PutRequest(Writer w, Request request)
    {
        switch (request)
        {
            case Request.Hello h:
                w.U8(1);
                w.U32(h.Version);
                w.Text(h.Database);
                w.Text(h.Password);
                w.Text(h.Client);
                break;
            case Request.Ping:
                w.U8(2);
                break;
            case Request.Begin b:
                w.U8(3);
                w.Choice(b.Txn);
                w.Varint(b.LockWaitMs);
                break;
            case Request.Commit:
                w.U8(4);
                break;
            case Request.Rollback:
                w.U8(5);
                break;
            case Request.Savepoint s:
                w.U8(6);
                w.Text(s.Name);
                break;
            case Request.RollbackTo s:
                w.U8(7);
                w.Text(s.Name);
                break;
            case Request.Release s:
                w.U8(8);
                w.Text(s.Name);
                break;
            case Request.Query q:
                w.U8(9);
                PutQuery(w, q.Spec);
                break;
            case Request.Insert i:
                w.U8(10);
                PutInsert(w, i.Spec);
                break;
            case Request.Update u:
                w.U8(11);
                PutUpdate(w, u.Spec);
                break;
            case Request.Delete d:
                w.U8(12);
                PutDelete(w, d.Spec);
                break;
            case Request.Schema s:
                w.U8(13);
                PutDdl(w, s.Change);
                break;
            case Request.Describe:
                w.U8(14);
                break;
            case Request.Lock l:
                w.U8(15);
                w.Text(l.Name);
                w.Varint(l.WaitMs);
                break;
            case Request.Unlock u:
                w.U8(16);
                w.Text(u.Name);
                break;
            case Request.Now:
                w.U8(17);
                break;
            case Request.Admin a:
                w.U8(18);
                PutAdmin(w, a.Command);
                break;
            case Request.Prepared p:
                w.U8(19);
                w.Varint(p.Id);
                if (p.Statement is null)
                {
                    w.U8(0);
                }
                else
                {
                    w.U8(1);
                    PutRequest(w, p.Statement);
                }
                w.List(p.Params, PutValue);
                break;
            case Request.BeginWith b:
                w.U8(20);
                w.Choice(b.Txn);
                w.Varint(b.LockWaitMs);
                PutRequest(w, b.Statement);
                break;
            case Request.Batch b:
                w.U8(21);
                w.List(b.Items, static (w, item) =>
                {
                    PutRequest(w, item.Statement);
                    if (item.Expect is ulong rows)
                    {
                        w.U8(1);
                        w.Varint(rows);
                    }
                    else
                    {
                        w.U8(0);
                    }
                });
                break;
            case Request.Explain e:
                w.U8(22);
                PutRequest(w, e.Statement);
                break;
            case Request.Shard s:
                w.U8(23);
                PutShard(w, s.Asked);
                break;
            default:
                throw new ArgumentException($"{request} is not a request the wire carries");
        }
    }

    /// <summary>Reads the payload of one frame from the server.</summary>
    public static Response DecodeResponse(byte[] frame, int start = 0, int length = -1)
    {
        var r = new Reader(frame, start, length);
        Response response = GetResponse(r);
        r.Finish();
        return response;
    }

    private static Response GetResponse(Reader r)
    {
        byte tag = r.U8();
        switch (tag)
        {
            case 1:
                return new Response.Ok();
            case 2:
                {
                    uint version = r.U32();
                    return new Response.Hello(version, r.Text());
                }
            case 3:
                {
                    bool more = r.Flag();
                    List<string> columns = r.Texts();
                    ulong affected = r.Varint();
                    ulong? total = r.Flag() ? r.Varint() : null;
                    ulong n = r.Varint();
                    var rows = new List<object?[]>();
                    for (ulong i = 0; i < n; i++)
                    {
                        var row = new object?[columns.Count];
                        for (int c = 0; c < row.Length; c++)
                        {
                            row[c] = GetValue(r);
                        }
                        rows.Add(row);
                        // A row of no columns takes no bytes, so its count cannot be
                        // checked against the frame.
                        if (columns.Count == 0 && rows.Count > 1_000_000)
                        {
                            throw new ProtocolException("too many empty rows");
                        }
                    }
                    return new Response.Rows(more, new RowSet(columns, rows, affected, total));
                }
            case 4:
                return new Response.Tables(r.List(GetTable));
            case 5:
                return new Response.Flag(r.Flag());
            case 6:
                return new Response.Time(r.Zigzag());
            case 7:
                return new Response.Names(r.Texts());
            case 8:
                return new Response.Text(r.Text());
            case 9:
                return new Response.Chunk(r.Blob());
            case 10:
                {
                    ErrorCode code = DbException.CodeFromWire(r.U8());
                    string message = r.Text();
                    string? constraint = r.OptText();
                    string? table = r.OptText();
                    return new Response.Error(new DbException(code, message, constraint, table));
                }
            default:
                throw new ProtocolException("unknown response");
        }
    }
}
