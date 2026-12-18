// Requests as plain data: what the builders make and the codec writes.
//
// Each struct here is one structure of docs/PROTOCOL.md, field for
// field. The builders (Query, Insert, col and the rest, in builders.hpp)
// produce these, and `describe()` returns them. They hold no behaviour.

#ifndef HOIE_DATABASE_AST_HPP
#define HOIE_DATABASE_AST_HPP

#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <utility>
#include <variant>
#include <vector>

#include "values.hpp"

namespace hoie::database {

enum class CmpOp : std::uint8_t {
    Eq = 0,
    Ne = 1,
    Lt = 2,
    Le = 3,
    Gt = 4,
    Ge = 5,
    /// Not equal, where NULL counts as a value: never NULL itself.
    IsDistinctFrom = 6,
    IsNotDistinctFrom = 7,
};

enum class ArithOp : std::uint8_t { Add = 0, Sub = 1, Mul = 2, Div = 3, Mod = 4 };

enum class AggFunc : std::uint8_t {
    /// Rows, or non-NULL values when given an argument.
    Count = 0,
    Sum = 1,
    Min = 2,
    Max = 3,
    Avg = 4,
    /// The values as a list, in the order the rows were read.
    Collect = 5,
    BoolOr = 6,
    BoolAnd = 7,
};

enum class SubqueryKind : std::uint8_t {
    /// The first column of the first row, or NULL if there is none.
    Scalar = 0,
    /// Whether there is any row.
    Exists = 1,
    /// The first column of every row, as a list.
    List = 2,
};

/// The functions an expression can call. docs/PROTOCOL.md says what each
/// takes and gives.
enum class Func : std::uint16_t {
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
};

enum class Direction : std::uint8_t {
    /// From a row to its parent, and on up.
    Up = 0,
    /// From a row to its children, and on down.
    Down = 1,
};

enum class JoinKind : std::uint8_t {
    /// Rows without a match are dropped.
    Inner = 0,
    /// Rows without a match are kept, with NULL for the joined columns.
    Left = 1,
};

enum class OnDelete : std::uint8_t {
    /// Refuse to delete a parent that still has children.
    Restrict = 0,
    /// Delete the children with it.
    Cascade = 1,
    /// Set the children's columns to NULL.
    SetNull = 2,
};

enum class TextConfig : std::uint8_t {
    /// Runs of letters and digits, lower-cased.
    Simple = 0,
    /// The same, without common English words and endings.
    English = 1,
};

enum class TxnKind : std::uint8_t {
    /// It only reads: one moment of the database, and it holds up nobody.
    Read = 0,
    /// It is the database's one writer from its beginning to its end.
    Exclusive = 1,
    /// It may write, and runs beside other writers on a copy of its own.
    Optimistic = 2,
};

/// What a role may do to a table: a set of five rights, each a bit.
/// `Rights::READ | Rights::INSERT`, or `Rights::parse("read, insert")`.
struct Rights {
    std::uint8_t bits = 0;

    static const Rights NONE;
    /// To be told what its rows hold, by any statement.
    static const Rights READ;
    /// To add rows.
    static const Rights INSERT;
    /// To change rows.
    static const Rights UPDATE;
    /// To remove rows.
    static const Rights DELETE;
    /// To add and drop its columns and indexes, and to drop it.
    static const Rights SCHEMA;
    /// Inserting, updating and deleting: every change to rows.
    static const Rights WRITE;
    static const Rights ALL;

    /// The set a byte stands for. A bit that is no right is refused with
    /// `InvalidRequest`: it may be one a later version gives a meaning to.
    static Rights from_bits(std::uint8_t bits);
    /// Reads names separated by commas: the five rights, `write` for the
    /// three that change rows, `all` for every one. Anything else is
    /// refused with `InvalidRequest`.
    static Rights parse(std::string_view text);

    bool empty() const noexcept { return bits == 0; }
    /// Whether every right of `other` is in this set.
    bool contains(Rights other) const noexcept { return (bits & other.bits) == other.bits; }
    /// The names of the rights in the set, in the order of their bits.
    std::vector<std::string> names() const;
    /// The names joined by ", ": `read, insert`.
    std::string to_string() const;

    friend Rights operator|(Rights a, Rights b) noexcept { return Rights{static_cast<std::uint8_t>(a.bits | b.bits)}; }
    friend bool operator==(Rights a, Rights b) noexcept { return a.bits == b.bits; }
    friend bool operator!=(Rights a, Rights b) noexcept { return a.bits != b.bits; }
};

/// A moment of a database's history: what `Admin::recover` restores.
struct Moment {
    enum class Kind : std::uint8_t {
        /// Every commit the archive holds.
        End = 0,
        /// Every commit made at or before `micros` since the epoch.
        Time = 1,
        /// Every commit up to the one whose record ends at byte `offset`
        /// of log file `generation`, as `Admin::archive` lists them.
        Position = 2,
    };
    Kind kind = Kind::End;
    std::int64_t micros = 0;
    std::uint64_t generation = 0;
    std::uint64_t offset = 0;

    static Moment end() { return Moment{}; }
    static Moment time(std::int64_t micros) { return Moment{Kind::Time, micros, 0, 0}; }
    static Moment time(Timestamp at) { return time(micros_of(at)); }
    static Moment position(std::uint64_t generation, std::uint64_t offset) { return Moment{Kind::Position, 0, generation, offset}; }
};

/// Each enumeration's members and their names as the protocol's tables
/// write them (`json_get`, `is_distinct_from`, `bool_and`).
extern const std::vector<std::pair<Func, std::string_view>> FUNCTIONS;
extern const std::vector<std::pair<CmpOp, std::string_view>> COMPARISONS;
extern const std::vector<std::pair<ArithOp, std::string_view>> ARITHMETIC;
extern const std::vector<std::pair<AggFunc, std::string_view>> AGGREGATES;
extern const std::vector<std::pair<SubqueryKind, std::string_view>> SUBQUERIES;

/// A column's type. Use the constants and helpers: `Type::Int`,
/// `Type::decimal(15, 2)`, `Type::list(Type::Text)`.
struct Type {
    /// The tag on the wire: 1 bool, 2 int, 3 float, 4 decimal, 5 text,
    /// 6 bytes, 7 uuid, 8 timestamp, 9 date, 10 json, 11 list, 12 decimal
    /// with precision and scale.
    std::uint8_t tag = 0;
    /// For a list: the type of its items.
    std::shared_ptr<const Type> of;
    /// For a decimal with precision and scale. Each must fit a byte,
    /// which is checked when the type is written.
    unsigned precision = 0;
    unsigned scale = 0;

    static const Type Bool;
    static const Type Int;
    static const Type Float;
    /// A decimal with no fixed precision or scale.
    static const Type Decimal;
    static const Type Text;
    static const Type Bytes;
    static const Type Uuid;
    static const Type Timestamp;
    static const Type Date;
    static const Type Json;

    static Type list(const Type& of);
    /// SQL's `NUMERIC(precision, scale)`.
    static Type decimal(unsigned precision, unsigned scale);

    /// `int`, `list of text`, `decimal(15, 2)`.
    std::string name() const;

    friend bool operator==(const Type& a, const Type& b) noexcept;
    friend bool operator!=(const Type& a, const Type& b) noexcept { return !(a == b); }
};

namespace ast {

struct Expr;
struct QuerySpec;
/// An expression, shared: the builders never change one once made.
using ExprPtr = std::shared_ptr<const Expr>;
using QueryPtr = std::shared_ptr<const QuerySpec>;

/// A constant.
struct Lit {
    Value value;
};
/// A column, optionally of one named table of the query.
struct Column {
    std::optional<std::string> table;
    std::string name;
};
/// In an upsert's update: the row that could not be inserted.
struct Excluded {
    std::string name;
};
/// In an update's `returning`: the row as it was before.
struct Old {
    std::string name;
};
/// In a tree walk: how many steps from a start row.
struct Depth {};
/// In a full-text search: how well the row matches.
struct Rank {};
struct Not {
    ExprPtr expr;
};
struct And {
    std::vector<ExprPtr> parts;
};
struct Or {
    std::vector<ExprPtr> parts;
};
struct Cmp {
    CmpOp op;
    ExprPtr left;
    ExprPtr right;
};
struct IsNull {
    ExprPtr expr;
    /// `IS NOT NULL`.
    bool negated = false;
};
struct In {
    ExprPtr expr;
    ExprPtr list;
    bool negated = false;
};
struct Like {
    ExprPtr expr;
    ExprPtr pattern;
    bool case_insensitive = false;
    bool negated = false;
};
struct Arith {
    ArithOp op;
    ExprPtr left;
    ExprPtr right;
};
struct Neg {
    ExprPtr expr;
};
struct Call {
    Func func;
    std::vector<ExprPtr> args;
};
/// The first branch whose condition is true, else `otherwise`, else NULL.
struct Case {
    std::vector<std::pair<ExprPtr, ExprPtr>> branches;
    /// Null for none.
    ExprPtr otherwise;
};
struct Cast {
    ExprPtr expr;
    Type to;
    /// A value that cannot be converted gives NULL instead of an error.
    bool lenient = false;
};
/// A list of the items' values.
struct ListOf {
    std::vector<ExprPtr> items;
};
struct Agg {
    AggFunc func;
    /// Null for none.
    ExprPtr arg;
    /// Null for none.
    ExprPtr filter;
    bool distinct = false;
};
struct Subquery {
    QueryPtr query;
    SubqueryKind kind;
};
/// In a prepared statement: the value given for it when it is run, by
/// its place among them, from 0. Written as 32 bits; checked when it is
/// made.
struct Param {
    std::uint32_t n = 0;
};

struct Expr {
    std::variant<Lit, Column, Excluded, Old, Depth, Rank, Not, And, Or, Cmp, IsNull, In, Like, Arith, Neg, Call, Case, Cast, ListOf, Agg, Subquery, Param> node;
};

struct Select {
    std::string name;
    ExprPtr expr;
};

struct OrderSpec {
    ExprPtr expr;
    bool desc = false;
    /// Where NULLs go. None puts them last ascending and first
    /// descending, as Postgres does.
    std::optional<bool> nulls_last;
};

/// One end of a key range.
struct BoundSpec {
    enum class Kind : std::uint8_t { Unbounded = 0, Included = 1, Excluded = 2 };
    Kind kind = Kind::Unbounded;
    std::vector<ExprPtr> values;
};

struct KeyRangeSpec {
    BoundSpec lower;
    BoundSpec upper;
    /// Whether a NULL in a bound stands for the keys that are NULL.
    bool nulls = false;
};

/// Rows by primary key, in key order.
struct Primary {
    std::vector<KeyRangeSpec> ranges;
    bool reverse = false;
};
/// Rows through an index, in the index's order.
struct Index {
    std::string index;
    std::vector<KeyRangeSpec> ranges;
    bool reverse = false;
};
/// Rows of a tree held in one table.
struct Walk {
    std::vector<std::vector<ExprPtr>> start;
    std::string parent;
    Direction direction = Direction::Up;
    std::optional<std::string> index;
    ExprPtr prune;
    ExprPtr stop;
    /// Written as 32 bits; checked when it is written.
    std::int64_t max_depth = 1000;
};
/// Rows matching a full-text search, through a full-text index.
struct Search {
    std::string index;
    std::vector<ExprPtr> prefix;
    ExprPtr query;
    bool match_prefix = false;
};
/// Every row, by primary key, and nothing else: a query that says so
/// is never read another way, whatever its filter.
struct Whole {};
using Access = std::variant<Primary, Index, Walk, Search, Whole>;

struct JoinSpec {
    JoinKind kind;
    QueryPtr query;
};

struct QuerySpec {
    std::string table;
    std::optional<std::string> alias;
    /// Every row, by primary key, until narrowed.
    Access access = Primary{{KeyRangeSpec{}}, false};
    std::vector<JoinSpec> joins;
    std::optional<Select> unnest;
    ExprPtr filter;
    std::vector<ExprPtr> group_by;
    ExprPtr having;
    std::vector<OrderSpec> order_by;
    /// Written as unsigned varints; a negative one is refused when written.
    std::int64_t offset = 0;
    std::optional<std::int64_t> limit;
    /// Empty for every column of `table`.
    std::vector<Select> select;
    bool distinct = false;
    bool with_total = false;
};

struct Assign {
    std::string column;
    ExprPtr value;
};

struct OnConflictSpec {
    enum class Kind : std::uint8_t { Fail = 0, DoNothing = 1, DoUpdate = 2 };
    Kind kind = Kind::Fail;
    std::optional<std::string> target;
    std::vector<Assign> set;
    ExprPtr filter;
};

struct InsertSpec {
    std::string table;
    std::vector<std::string> columns;
    /// The rows to insert, each a list of expressions; unused when
    /// `query` is given.
    std::vector<std::vector<ExprPtr>> rows;
    /// Insert this query's rows instead.
    QueryPtr query;
    OnConflictSpec on_conflict;
    std::vector<Select> returning;
};

struct UpdateSpec {
    QuerySpec rows;
    std::vector<Assign> set;
    std::vector<Select> returning;
};

struct DeleteSpec {
    QuerySpec rows;
    std::vector<Select> returning;
};

struct ColumnSpec {
    std::string name;
    Type type;
    bool nullable = false;
    ExprPtr default_value;
    bool auto_increment = false;
    /// How many bytes of the start of a large text or bytes value the row
    /// keeps, so that a read of its start needs no second lookup: 0 for
    /// none, at most 1,024.
    std::uint32_t keep_start = 0;
};

struct IndexKey {
    ExprPtr expr;
    bool desc = false;
    /// The expression gives a list, and the row is indexed once under
    /// each distinct item.
    bool each = false;
};

struct TextField {
    ExprPtr expr;
    /// How much a match in this field counts toward the rank.
    double weight = 1.0;
};

/// A total a summary index keeps for each group: an aggregate, `count()`,
/// `count(x)`, `sum(x)`, `min(x)` or `max(x)`, with or without a filter.
struct Total {
    std::string name;
    ExprPtr expr;
};

/// What makes an index a summary index: one entry per distinct value of
/// its keys (a group), holding totals of the rows under it.
struct Summary {
    /// The names of the keys, in the rows a query of the index reads.
    std::vector<std::string> names;
    std::vector<Total> totals;
};

struct IndexSpec {
    std::string name;
    std::vector<IndexKey> keys;
    bool unique = false;
    ExprPtr filter;
    /// For a full-text index: how its text is cut into words. None for an
    /// ordinary, ordered index.
    std::optional<TextConfig> text_config;
    std::vector<TextField> text_fields;
    /// For a summary index: the names its rows give its keys, and the
    /// totals it keeps for each group. None for an ordered or a full-text
    /// index.
    std::optional<Summary> summary;
};

struct ForeignKey {
    std::string name;
    std::vector<std::string> columns;
    std::string ref_table;
    /// Empty for the parent's primary key.
    std::vector<std::string> ref_columns;
    OnDelete on_delete = OnDelete::Restrict;
};

struct Check {
    std::string name;
    ExprPtr expr;
};

struct TableSpec {
    std::string name;
    std::vector<ColumnSpec> columns;
    std::vector<std::string> primary_key;
    std::vector<IndexSpec> indexes;
    std::vector<ForeignKey> foreign_keys;
    std::vector<Check> checks;
    bool is_volatile = false;

    const ColumnSpec* column(std::string_view name) const noexcept;
    const IndexSpec* index(std::string_view name) const noexcept;
};

}  // namespace ast
}  // namespace hoie::database

#endif
