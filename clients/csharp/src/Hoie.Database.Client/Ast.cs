// Requests as plain data: what the builders make and the codec writes.
//
// Each type here is one structure of docs/PROTOCOL.md, field for field.
// The fluent builders (Query, Insert, Expr and the rest) produce these;
// DescribeAsync returns them. They hold no behaviour. The numbers of the
// enums are the wire's; protocol/fixtures/vectors.json holds the same
// tables, and the tests compare them.

using System;
using System.Collections.Generic;

namespace Hoie.Database.Client
{
    public enum CmpOp : byte
    {
        Eq = 0,
        Ne = 1,
        Lt = 2,
        Le = 3,
        Gt = 4,
        Ge = 5,
        IsDistinctFrom = 6,
        IsNotDistinctFrom = 7,
    }

    public enum ArithOp : byte
    {
        Add = 0,
        Sub = 1,
        Mul = 2,
        Div = 3,
        Mod = 4,
    }

    public enum AggFunc : byte
    {
        Count = 0,
        Sum = 1,
        Min = 2,
        Max = 3,
        Avg = 4,
        Collect = 5,
        BoolOr = 6,
        BoolAnd = 7,
    }

    public enum SubqueryKind : byte
    {
        Scalar = 0,
        Exists = 1,
        List = 2,
    }

    /// <summary>The functions an expression can call. docs/PROTOCOL.md says what each takes and gives.</summary>
    public enum Func : ushort
    {
        Lower = 1,
        Upper = 2,
        Length = 3,
        OctetLength = 4,
        Trim = 5,
        Left = 6,
        Substr = 7,
        SubstrBytes = 8,
        Strpos = 9,
        Concat = 10,
        Replace = 11,
        Hex = 12,
        Similarity = 13,
        Abs = 20,
        Ceil = 21,
        Floor = 22,
        Round = 23,
        Power = 24,
        Least = 25,
        Greatest = 26,
        Sign = 27,
        Coalesce = 30,
        Nullif = 31,
        Now = 40,
        ParseTimestamp = 41,
        RandomUuid = 42,
        DatePart = 43,
        JsonGet = 50,
        JsonGetText = 51,
        JsonTypeof = 52,
        JsonLen = 53,
        JsonContains = 54,
        JsonHasKey = 55,
        JsonHasAny = 56,
        JsonHasAll = 57,
        JsonMerge = 58,
        JsonStripNulls = 59,
        JsonRemove = 60,
        JsonElems = 61,
        JsonPluck = 62,
        JsonArray = 63,
        JsonObject = 64,
        ToJson = 65,
        JsonTexts = 66,
        ListLen = 80,
        ListOverlaps = 81,
        ListConcat = 82,
        ListDistinct = 83,
        ListPosition = 84,
        Matches = 90,
        MatchRank = 91,
        Headline = 92,
    }

    /// <summary><c>Up</c>: from a row to its parent, and on up. <c>Down</c>: to its children, and on down.</summary>
    public enum Direction : byte
    {
        Up = 0,
        Down = 1,
    }

    /// <summary><c>Inner</c> drops rows without a match; <c>Left</c> keeps them, with NULL for the joined columns.</summary>
    public enum JoinKind : byte
    {
        Inner = 0,
        Left = 1,
    }

    /// <summary>What happens to a child row when its parent is deleted.</summary>
    public enum OnDelete : byte
    {
        Restrict = 0,
        Cascade = 1,
        SetNull = 2,
    }

    /// <summary>How text is cut into words: <c>Simple</c>, or <c>English</c> without common words and endings.</summary>
    public enum TextConfig : byte
    {
        Simple = 0,
        English = 1,
    }

    /// <summary>How a transaction stands to the database's writers.</summary>
    public enum TxnKind : byte
    {
        Read = 0,
        Exclusive = 1,
        Optimistic = 2,
    }

    /// <summary>
    /// What a role may do on a table: <c>Rights.Read | Rights.Insert</c>.
    /// Each right is one bit of the byte the wire carries; a value with a
    /// bit that names no right cannot be made.
    /// </summary>
    public readonly record struct Rights
    {
        private Rights(byte bits) => Bits = bits;

        /// <summary>The rights as the wire carries them.</summary>
        public byte Bits { get; }

        public static Rights None { get; } = new(0);

        public static Rights Read { get; } = new(1);

        public static Rights Insert { get; } = new(2);

        public static Rights Update { get; } = new(4);

        public static Rights Delete { get; } = new(8);

        /// <summary>To change the table's definition; on every table, also to create tables.</summary>
        public static Rights Schema { get; } = new(16);

        /// <summary>Insert, update and delete.</summary>
        public static Rights Write { get; } = new(2 | 4 | 8);

        /// <summary>Every right.</summary>
        public static Rights All { get; } = new(31);

        private static readonly (Rights Right, string Name)[] Named =
        [
            (Read, "read"),
            (Insert, "insert"),
            (Update, "update"),
            (Delete, "delete"),
            (Schema, "schema"),
        ];

        /// <summary>The rights whose bits these are. A bit that names no right is refused.</summary>
        public static Rights FromBits(int bits) =>
            bits is >= 0 and <= 31
                ? new Rights((byte)bits)
                : throw new DbException(ErrorCode.InvalidRequest, $"{bits} names a right that does not exist");

        public bool IsEmpty => Bits == 0;

        public bool Contains(Rights other) => (Bits & other.Bits) == other.Bits;

        public bool Intersects(Rights other) => (Bits & other.Bits) != 0;

        public Rights Without(Rights other) => new((byte)(Bits & ~other.Bits));

        public static Rights operator |(Rights a, Rights b) => new((byte)(a.Bits | b.Bits));

        /// <summary>The names of the rights held: <c>read</c>, <c>insert</c>, <c>update</c>, <c>delete</c>, <c>schema</c>.</summary>
        public IReadOnlyList<string> Names()
        {
            var names = new List<string>();
            foreach ((Rights right, string name) in Named)
            {
                if (Contains(right))
                {
                    names.Add(name);
                }
            }
            return names;
        }

        /// <summary>
        /// Rights from their names, separated by commas: <c>"read, insert"</c>.
        /// <c>write</c> stands for the middle three and <c>all</c> for every
        /// one. Anything else is refused.
        /// </summary>
        public static Rights Parse(string text)
        {
            ArgumentNullException.ThrowIfNull(text);
            Rights rights = None;
            foreach (string part in text.Split(','))
            {
                string word = part.Trim();
                Rights? found = word switch
                {
                    "write" => Write,
                    "all" => All,
                    _ => null,
                };
                foreach ((Rights right, string name) in Named)
                {
                    if (name == word)
                    {
                        found = right;
                    }
                }
                rights |= found ?? throw new DbException(
                    ErrorCode.InvalidRequest,
                    $"\"{word}\" is not a right: the rights are read, insert, update, delete and schema, with write for the middle three and all for every one");
            }
            return rights;
        }

        public override string ToString() => string.Join(", ", Names());
    }

    /// <summary>A moment of a database's history, as a recovery from the server's archive takes it.</summary>
    public abstract record Moment
    {
        private Moment()
        {
        }

        /// <summary>Every commit the archive holds.</summary>
        public sealed record End : Moment;

        /// <summary>Every commit made at or before this time, in microseconds since the epoch.</summary>
        public sealed record Time(long Micros) : Moment;

        /// <summary>Every commit up to the one whose record ends at byte <c>Offset</c> of log file <c>Generation</c>, as the archive's report lists them.</summary>
        public sealed record Position(ulong Generation, ulong Offset) : Moment;

        /// <summary>Every commit the archive holds.</summary>
        public static Moment Latest { get; } = new End();

        /// <summary>Every commit made at or before <paramref name="at"/>.</summary>
        public static Moment At(Timestamp at) => new Time(at.Micros);
    }

    /// <summary>The types that take no parameters, by their numbers on the wire.</summary>
    public enum PrimitiveType : byte
    {
        Bool = 1,
        Int = 2,
        Float = 3,
        Text = 5,
        Bytes = 6,
        Uuid = 7,
        Timestamp = 8,
        Date = 9,
        Json = 10,
    }

    /// <summary>A column's type: <c>ColumnType.Int</c>, <c>ColumnType.DecimalOf(15, 2)</c>, <c>ColumnType.List(ColumnType.Text)</c>.</summary>
    public abstract record ColumnType
    {
        private ColumnType()
        {
        }

        public sealed record Primitive(PrimitiveType Kind) : ColumnType;

        /// <summary>With precision and scale, SQL's <c>NUMERIC(precision, scale)</c>; with both null, unlimited.</summary>
        public sealed record DecimalType(byte? Precision, byte? Scale) : ColumnType;

        public sealed record ListType(ColumnType Of) : ColumnType;

        public static ColumnType Bool { get; } = new Primitive(PrimitiveType.Bool);
        public static ColumnType Int { get; } = new Primitive(PrimitiveType.Int);
        public static ColumnType Float { get; } = new Primitive(PrimitiveType.Float);
        /// <summary>A decimal with no fixed precision or scale.</summary>
        public static ColumnType Decimal { get; } = new DecimalType(null, null);
        public static ColumnType Text { get; } = new Primitive(PrimitiveType.Text);
        public static ColumnType Bytes { get; } = new Primitive(PrimitiveType.Bytes);
        public static ColumnType Uuid { get; } = new Primitive(PrimitiveType.Uuid);
        public static ColumnType Timestamp { get; } = new Primitive(PrimitiveType.Timestamp);
        public static ColumnType Date { get; } = new Primitive(PrimitiveType.Date);
        public static ColumnType Json { get; } = new Primitive(PrimitiveType.Json);

        /// <summary>SQL's <c>NUMERIC(precision, scale)</c>. Each must fit a byte.</summary>
        public static ColumnType DecimalOf(int precision, int scale)
        {
            if (precision is < 0 or > byte.MaxValue)
            {
                throw new ArgumentOutOfRangeException(nameof(precision), $"{precision} is not a whole number from 0 to 255");
            }
            if (scale is < 0 or > byte.MaxValue)
            {
                throw new ArgumentOutOfRangeException(nameof(scale), $"{scale} is not a whole number from 0 to 255");
            }
            return new DecimalType((byte)precision, (byte)scale);
        }

        public static ColumnType List(ColumnType of) => new ListType(of ?? throw new ArgumentNullException(nameof(of)));
    }
}

namespace Hoie.Database.Client.Ast
{
    // -------------------------------------------------------- expressions

    public abstract record ExprNode
    {
        private ExprNode()
        {
        }

        /// <summary>A constant, held in the form <see cref="Hoie.Database.Client.Values.ToWire"/> gives.</summary>
        public sealed record Constant(object? Value) : ExprNode;

        /// <summary>A column, optionally of one named table of the query.</summary>
        public sealed record Column(string? Table, string Name) : ExprNode;

        /// <summary>In an upsert's update: the row that could not be inserted.</summary>
        public sealed record Excluded(string Name) : ExprNode;

        /// <summary>In an update's returning: the row as it was before.</summary>
        public sealed record Old(string Name) : ExprNode;

        /// <summary>In a tree walk: how many steps from a start row.</summary>
        public sealed record Depth : ExprNode;

        /// <summary>In a full-text search: how well the row matches.</summary>
        public sealed record Rank : ExprNode;

        public sealed record Not(ExprNode Expr) : ExprNode;

        public sealed record And(IReadOnlyList<ExprNode> Parts) : ExprNode;

        public sealed record Or(IReadOnlyList<ExprNode> Parts) : ExprNode;

        public sealed record Cmp(CmpOp Op, ExprNode Left, ExprNode Right) : ExprNode;

        /// <summary><c>IS NULL</c>, or <c>IS NOT NULL</c> when negated.</summary>
        public sealed record IsNull(ExprNode Expr, bool Negated) : ExprNode;

        public sealed record In(ExprNode Expr, ExprNode Items, bool Negated) : ExprNode;

        public sealed record Like(ExprNode Expr, ExprNode Pattern, bool CaseInsensitive, bool Negated) : ExprNode;

        public sealed record Arith(ArithOp Op, ExprNode Left, ExprNode Right) : ExprNode;

        public sealed record Neg(ExprNode Expr) : ExprNode;

        public sealed record Call(Func Func, IReadOnlyList<ExprNode> Args) : ExprNode;

        /// <summary>The first branch whose condition is true, else <c>Otherwise</c>, else NULL.</summary>
        public sealed record Case(IReadOnlyList<CaseBranch> Branches, ExprNode? Otherwise) : ExprNode;

        /// <summary>Converts to a type; when lenient, a value that cannot be converted gives NULL.</summary>
        public sealed record Cast(ExprNode Expr, ColumnType To, bool Lenient) : ExprNode;

        /// <summary>A list of the items' values.</summary>
        public sealed record List(IReadOnlyList<ExprNode> Items) : ExprNode;

        public sealed record Agg(AggFunc Func, ExprNode? Arg, ExprNode? Filter, bool Distinct) : ExprNode;

        public sealed record Subquery(SubqueryKind Kind, QuerySpec Query) : ExprNode;

        /// <summary>In a prepared statement: the <c>N</c>th value it is run with, counting from 0.</summary>
        public sealed record Param(uint N) : ExprNode;
    }

    public sealed record CaseBranch(ExprNode When, ExprNode Then);

    // ------------------------------------------------------------ queries

    public sealed record SelectSpec(string Name, ExprNode Expr);

    /// <summary>One key of an order. A null <c>NullsLast</c> puts NULLs last ascending and first descending, as Postgres does.</summary>
    public sealed record OrderSpec(ExprNode Expr, bool Desc, bool? NullsLast);

    /// <summary>One end of a key range: a prefix of the key.</summary>
    public abstract record BoundSpec
    {
        private BoundSpec()
        {
        }

        public sealed record Unbounded : BoundSpec;

        public sealed record Included(IReadOnlyList<ExprNode> Values) : BoundSpec;

        public sealed record Excluded(IReadOnlyList<ExprNode> Values) : BoundSpec;
    }

    /// <summary>A span of keys. <c>Nulls</c>: whether a NULL in a bound stands for the keys that are NULL.</summary>
    public sealed record KeyRangeSpec(BoundSpec Lower, BoundSpec Upper, bool Nulls);

    public abstract record AccessSpec
    {
        private AccessSpec()
        {
        }

        /// <summary>Rows by primary key, in key order.</summary>
        public sealed record Primary(IReadOnlyList<KeyRangeSpec> Ranges, bool Reverse) : AccessSpec;

        /// <summary>Rows through an index, in the index's order.</summary>
        public sealed record Index(string Name, IReadOnlyList<KeyRangeSpec> Ranges, bool Reverse) : AccessSpec;

        /// <summary>Rows of a tree held in one table.</summary>
        public sealed record Walk(
            IReadOnlyList<IReadOnlyList<ExprNode>> Start,
            string Parent,
            Direction Direction,
            string? IndexName,
            ExprNode? Prune,
            ExprNode? Stop,
            uint MaxDepth) : AccessSpec;

        /// <summary>Rows matching a full-text search, through a full-text index.</summary>
        public sealed record Search(string IndexName, IReadOnlyList<ExprNode> Prefix, ExprNode Query, bool MatchPrefix) : AccessSpec;

        /// <summary>Every row, read from the table itself in primary key order: the server chooses no other way in.</summary>
        public sealed record Whole : AccessSpec;
    }

    public sealed record JoinSpec(JoinKind Kind, QuerySpec Query);

    /// <summary>A query. An empty <c>Select</c> is every column of <c>Table</c>.</summary>
    public sealed record QuerySpec(
        string Table,
        string? Alias,
        AccessSpec Access,
        IReadOnlyList<JoinSpec> Joins,
        SelectSpec? Unnest,
        ExprNode? Filter,
        IReadOnlyList<ExprNode> GroupBy,
        ExprNode? Having,
        IReadOnlyList<OrderSpec> OrderBy,
        ulong Offset,
        ulong? Limit,
        IReadOnlyList<SelectSpec> Select,
        bool Distinct,
        bool WithTotal);

    public sealed record AssignSpec(string Column, ExprNode Value);

    public abstract record OnConflictSpec
    {
        private OnConflictSpec()
        {
        }

        /// <summary>A row that breaks a unique index fails the statement.</summary>
        public sealed record Error : OnConflictSpec;

        /// <summary>Such a row is skipped: on the named index, or on any unique index when none is named.</summary>
        public sealed record DoNothing(string? Target) : OnConflictSpec;

        /// <summary>The existing row is updated instead, if <c>Filter</c> holds for it.</summary>
        public sealed record DoUpdate(string Target, IReadOnlyList<AssignSpec> Set, ExprNode? Filter) : OnConflictSpec;
    }

    public abstract record InsertSource
    {
        private InsertSource()
        {
        }

        public sealed record Rows(IReadOnlyList<IReadOnlyList<ExprNode>> Values) : InsertSource;

        public sealed record FromQuery(QuerySpec Query) : InsertSource;
    }

    /// <summary>An insert. <c>Columns</c>: the columns the rows give values for; the rest take their defaults.</summary>
    public sealed record InsertSpec(string Table, IReadOnlyList<string> Columns, InsertSource Source, OnConflictSpec OnConflict, IReadOnlyList<SelectSpec> Returning);

    public sealed record UpdateSpec(QuerySpec Rows, IReadOnlyList<AssignSpec> Set, IReadOnlyList<SelectSpec> Returning);

    public sealed record DeleteSpec(QuerySpec Rows, IReadOnlyList<SelectSpec> Returning);

    // ------------------------------------------------------------- schema

    /// <summary>
    /// A column. <c>KeepStart</c>: how many bytes of the start of a large
    /// text or bytes value the row keeps, so that a read of its start needs
    /// no second lookup; 0 for none, at most 1,024.
    /// </summary>
    public sealed record ColumnSpec(string Name, ColumnType Type, bool Nullable, ExprNode? Default, bool AutoIncrement, uint KeepStart = 0);

    /// <summary>One key of an index. <c>Each</c>: the expression gives a list, and the row is indexed once under each distinct item.</summary>
    public sealed record IndexKeySpec(ExprNode Expr, bool Desc, bool Each);

    public sealed record FullTextField(ExprNode Expr, double Weight);

    public abstract record IndexKind
    {
        private IndexKind()
        {
        }

        public sealed record Ordered : IndexKind;

        public sealed record FullText(TextConfig Config, IReadOnlyList<FullTextField> Fields) : IndexKind;

        /// <summary>
        /// One entry per group of the index's keys, holding totals of the
        /// rows under it. A query that names the index reads one row per
        /// group: the keys under <c>Names</c>, then each total under its own name.
        /// </summary>
        public sealed record Summary(IReadOnlyList<string> Names, IReadOnlyList<TotalSpec> Totals) : IndexKind;
    }

    /// <summary>
    /// A total a summary index keeps for each group: an aggregate,
    /// <c>count()</c>, <c>count(x)</c>, <c>sum(x)</c>, <c>min(x)</c> or
    /// <c>max(x)</c>, with or without a filter, as an <c>ExprNode.Agg</c>.
    /// </summary>
    public sealed record TotalSpec(string Name, ExprNode Expr);

    public sealed record IndexSpec(string Name, IReadOnlyList<IndexKeySpec> Keys, bool Unique, ExprNode? Filter, IndexKind Kind);

    /// <summary>A foreign key. <c>RefColumns</c> is empty, when sent, for the parent's primary key; the server fills it in.</summary>
    public sealed record ForeignKeySpec(string Name, IReadOnlyList<string> Columns, string RefTable, IReadOnlyList<string> RefColumns, OnDelete OnDelete);

    public sealed record CheckSpec(string Name, ExprNode Expr);

    public sealed record TableSpec(
        string Name,
        IReadOnlyList<ColumnSpec> Columns,
        IReadOnlyList<string> PrimaryKey,
        IReadOnlyList<IndexSpec> Indexes,
        IReadOnlyList<ForeignKeySpec> ForeignKeys,
        IReadOnlyList<CheckSpec> Checks,
        bool Volatile);

    // ----------------------------------------------------------- messages

    public abstract record Ddl
    {
        private Ddl()
        {
        }

        public sealed record CreateTable(TableSpec Def, bool IfNotExists) : Ddl;

        public sealed record DropTable(string Name, bool IfExists) : Ddl;

        public sealed record AddColumn(string Table, ColumnSpec Column, bool IfNotExists) : Ddl;

        public sealed record DropColumn(string Table, string Column, bool IfExists) : Ddl;

        public sealed record CreateIndex(string Table, IndexSpec Index, bool IfNotExists) : Ddl;

        public sealed record DropIndex(string Table, string Index, bool IfExists) : Ddl;
    }

    public abstract record AdminRequest
    {
        private AdminRequest()
        {
        }

        public sealed record CreateDatabase(string Name, string Password, bool IfNotExists) : AdminRequest;

        public sealed record DropDatabase(string Name, bool IfExists) : AdminRequest;

        public sealed record SetPassword(string Name, string Password) : AdminRequest;

        public sealed record ListDatabases : AdminRequest;

        public sealed record Checkpoint : AdminRequest;

        public sealed record Check : AdminRequest;

        public sealed record Stats : AdminRequest;

        public sealed record Dump(IReadOnlyList<string> Databases) : AdminRequest;

        public sealed record RestoreBegin(bool Replace) : AdminRequest;

        public sealed record RestoreChunk(ReadOnlyMemory<byte> Bytes) : AdminRequest;

        public sealed record RestoreEnd : AdminRequest;

        public sealed record CreateRole(string Name, string Password, bool IfNotExists) : AdminRequest;

        public sealed record DropRole(string Name, bool IfExists) : AdminRequest;

        public sealed record SetRolePassword(string Name, string Password) : AdminRequest;

        /// <summary>Gives a role rights on a table, or on every table when <c>Table</c> is null.</summary>
        public sealed record Grant(string Role, string? Table, Rights Rights) : AdminRequest;

        /// <summary>Takes rights from a role on a table, or on every table when <c>Table</c> is null.</summary>
        public sealed record Revoke(string Role, string? Table, Rights Rights) : AdminRequest;

        public sealed record ListRoles : AdminRequest;

        public sealed record Base(IReadOnlyList<string> Databases) : AdminRequest;

        public sealed record Archive(string History, bool Commits) : AdminRequest;

        public sealed record Recover(string From, Moment To, string Target, bool Replace, string Password) : AdminRequest;

        public sealed record Hold(string Name) : AdminRequest;

        public sealed record Attach(string Name, bool Force) : AdminRequest;

        public sealed record Detach(string Name) : AdminRequest;

        /// <summary>Makes a sharded database of <c>Shards</c> shards, a power of two from 1 to 1024.</summary>
        public sealed record CreateSharded(string Name, string Password, uint Shards, bool IfNotExists) : AdminRequest;

        /// <summary>
        /// Makes a database sharded where it is, of at least <c>Shards</c>
        /// shards. <c>Tables</c> names each table of a database that is not
        /// sharded with the columns it is split by, none for a reference
        /// table; of a sharded database it is empty.
        /// </summary>
        public sealed record Shard(string Name, uint Shards, IReadOnlyList<(string Table, IReadOnlyList<string> Columns)> Tables) : AdminRequest;
    }

    /// <summary>What a sharded database, or one of its shards, is asked.</summary>
    public abstract record ShardRequest
    {
        private ShardRequest()
        {
        }

        /// <summary>The shard map, as text: see <c>docs/PROTOCOL.md</c>, "The shard map".</summary>
        public sealed record Map : ShardRequest;

        /// <summary>
        /// Makes a table. <c>Key</c>: how many of the first columns of its
        /// primary key are its shard key, by which its rows are split between
        /// the shards; 0 for a reference table, copied whole into every shard.
        /// </summary>
        public sealed record CreateTable(TableSpec Def, uint Key, bool IfNotExists) : ShardRequest;

        /// <summary>
        /// Begins an optimistic transaction on a shard, its clock at
        /// <c>At</c> (microseconds since the epoch, the time it began at on
        /// the first shard it came to) or, null, at the shard's own: answered
        /// with that time.
        /// </summary>
        public sealed record Begin(long? At) : ShardRequest;

        /// <summary>
        /// <see cref="Begin"/>, which also gives the transaction the ticket
        /// its part will be sealed under, and the transaction's first
        /// statement on the shard if there is one, in one round trip:
        /// answered with the time, the ticket, then the statement's answer.
        /// From protocol version 12.
        /// </summary>
        public sealed record BeginWith(long? At, Request? Statement) : ShardRequest;

        /// <summary>Ends a shard's part of a transaction across shards without committing it: answered with a ticket of 16 bytes.</summary>
        public sealed record Seal : ShardRequest;

        /// <summary>
        /// Asked of the database itself: commits a transaction across shards
        /// from each shard's number and the ticket it sealed its part with,
        /// on every shard or on none.
        /// </summary>
        public sealed record Commit(IReadOnlyList<(uint Shard, byte[] Ticket)> Parts) : ShardRequest;
    }

    public abstract record Request
    {
        private Request()
        {
        }

        public sealed record Hello(uint Version, string Database, string Password, string Client) : Request;

        public sealed record Ping : Request;

        public sealed record Begin(TxnKind Txn, ulong LockWaitMs) : Request;

        public sealed record Commit : Request;

        public sealed record Rollback : Request;

        public sealed record Savepoint(string Name) : Request;

        public sealed record RollbackTo(string Name) : Request;

        public sealed record Release(string Name) : Request;

        public sealed record Query(QuerySpec Spec) : Request;

        public sealed record Insert(InsertSpec Spec) : Request;

        public sealed record Update(UpdateSpec Spec) : Request;

        public sealed record Delete(DeleteSpec Spec) : Request;

        public sealed record Schema(Ddl Change) : Request;

        public sealed record Describe : Request;

        public sealed record Lock(string Name, ulong WaitMs) : Request;

        public sealed record Unlock(string Name) : Request;

        public sealed record Now : Request;

        public sealed record Admin(AdminRequest Command) : Request;

        /// <summary>
        /// A prepared statement run with these values, each in the form
        /// <see cref="Hoie.Database.Client.Values.ToWire"/> gives. <c>Statement</c>
        /// is sent the first time a connection runs it, and left out after.
        /// </summary>
        public sealed record Prepared(ulong Id, Request? Statement, IReadOnlyList<object?> Params) : Request;

        /// <summary>Begins a transaction and runs its first statement in it, as one request.</summary>
        public sealed record BeginWith(TxnKind Txn, ulong LockWaitMs, Request Statement) : Request;

        /// <summary>Statements run as one transaction, in one request.</summary>
        public sealed record Batch(IReadOnlyList<BatchItem> Items) : Request;

        /// <summary>Runs a query and answers what it made the server read, in place of its rows.</summary>
        public sealed record Explain(Request Statement) : Request;

        /// <summary>Asks something of a sharded database that no other database is asked.</summary>
        public sealed record Shard(ShardRequest Asked) : Request;
    }

    /// <summary>A statement of a batch, and how many rows it must affect, if that is a condition of the rest.</summary>
    public sealed record BatchItem(Request Statement, ulong? Expect);

    /// <summary>
    /// Rows of a result, each value in the form <see cref="Hoie.Database.Client.Values.ToWire"/>
    /// gives. <c>Affected</c>: rows inserted, updated or deleted by a
    /// write; rows returned by a read. <c>Total</c>: for a query with
    /// total, rows before offset and limit.
    /// </summary>
    public sealed record RowSet(IReadOnlyList<string> Columns, IReadOnlyList<object?[]> Values, ulong Affected, ulong? Total);

    public abstract record Response
    {
        private Response()
        {
        }

        public sealed record Ok : Response;

        public sealed record Hello(uint Version, string Server) : Response;

        /// <summary>One frame of a result; <c>More</c> says whether another frame of the same result follows.</summary>
        public sealed record Rows(bool More, RowSet Set) : Response;

        public sealed record Tables(IReadOnlyList<TableSpec> List) : Response;

        public sealed record Flag(bool Value) : Response;

        public sealed record Time(long Micros) : Response;

        public sealed record Names(IReadOnlyList<string> List) : Response;

        public sealed record Text(string Value) : Response;

        public sealed record Chunk(byte[] Bytes) : Response;

        public sealed record Error(DbException Exception) : Response;
    }
}
