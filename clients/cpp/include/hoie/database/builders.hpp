// The vocabulary requests are written in: `Query::table("mails")`,
// `col("date").desc()`, `Insert::into("users").set("name", "ann")`.
//
// It follows the Rust client's, name for name where C++ allows it. Where a
// name is a keyword of the language, an underscore follows it: `and_`,
// `or_`, `not_`, `case_`, `delete_`, `KeyRange::new_`,
// `ColumnDef::default_`, `TableDef::volatile_`.
//
// Every builder is immutable: a method returns a new one, so a query kept
// in a variable can be narrowed twice without the two getting in each
// other's way. `.spec()` (`.node()` for an expression) is the plain data
// the wire carries.

#ifndef HOIE_DATABASE_BUILDERS_HPP
#define HOIE_DATABASE_BUILDERS_HPP

#include <cstdint>
#include <initializer_list>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>
#include <vector>

#include "ast.hpp"
#include "values.hpp"

namespace hoie::database {

/// The name of a table's primary key where an index name is asked for: as
/// an upsert's conflict target, or in a unique violation.
inline constexpr std::string_view PRIMARY = "primary";

/// In a `returning`: every column of the row, under its own name.
inline constexpr std::string_view ALL = "*";

class Order;
class Query;

/// An expression: what a filter tests, what an update assigns, what a
/// query returns. NULL behaves as in SQL. Any value converts to one, as a
/// constant: `col("age").ge(18)`.
class Expr {
public:
    /// NULL.
    Expr() : Expr(Value()) {}
    explicit Expr(ast::ExprPtr node) : node_(std::move(node)) {}
    explicit Expr(ast::Expr node);
    /// A constant.
    template <class T, std::enable_if_t<std::is_constructible_v<Value, T&&> && !std::is_same_v<std::decay_t<T>, Expr>, int> = 0>
    Expr(T&& value) : Expr(ast::Expr{ast::Lit{Value(std::forward<T>(value))}}) {}

    const ast::ExprPtr& node() const noexcept { return node_; }

    Expr eq(const Expr& other) const;
    Expr ne(const Expr& other) const;
    Expr lt(const Expr& other) const;
    Expr le(const Expr& other) const;
    Expr gt(const Expr& other) const;
    Expr ge(const Expr& other) const;
    /// Not equal, counting NULL as a value. Never NULL.
    Expr is_distinct_from(const Expr& other) const;
    /// Equal, counting NULL as a value. Never NULL.
    Expr is_not_distinct_from(const Expr& other) const;
    Expr is_null() const;
    Expr is_not_null() const;
    /// True unless the value is true: NULL counts as false.
    Expr is_not_true() const;
    Expr and_(const Expr& other) const;
    Expr or_(const Expr& other) const;
    Expr not_() const;
    /// `low <= self AND self <= high`.
    Expr between(const Expr& low, const Expr& high) const;
    /// Whether the value equals an item of the list: a list value
    /// (`Value::List{1, 2}`), a list column, or `list_of(query)`.
    Expr in_list(const Expr& items) const;
    Expr not_in_list(const Expr& items) const;
    /// SQL `LIKE`: `%` matches any run of characters, `_` any one, and a
    /// backslash makes the next character literal.
    Expr like(const Expr& pattern) const;
    Expr not_like(const Expr& pattern) const;
    /// `LIKE` without regard to case.
    Expr ilike(const Expr& pattern) const;

    Expr add(const Expr& other) const;
    Expr sub(const Expr& other) const;
    Expr mul(const Expr& other) const;
    Expr div(const Expr& other) const;
    Expr mod(const Expr& other) const;
    Expr neg() const;

    Expr cast(const Type& to) const;
    /// Converts, giving NULL where `cast` would fail.
    Expr try_cast(const Type& to) const;

    Expr lower() const;
    Expr upper() const;
    /// Length in characters.
    Expr length() const;
    /// Length in bytes. Does not load a large value.
    Expr octet_length() const;
    Expr trim() const;
    /// The first `chars` characters.
    Expr left(const Expr& chars) const;
    /// Counting characters from 1.
    Expr substr(const Expr& start, const Expr& length) const;
    /// Counting bytes from 1; gives bytes.
    Expr substr_bytes(const Expr& start, const Expr& length) const;
    Expr strpos(const Expr& needle) const;
    /// This value, or `fallback` where it is NULL.
    Expr or_else(const Expr& fallback) const;
    /// A member of a JSON value: `col("detail").json({"device", "name"})`.
    Expr json(std::vector<Expr> path) const;
    /// The same member as text.
    Expr json_text(std::vector<Expr> path) const;
    Expr json_contains(const Expr& other) const;
    Expr json_has_key(const Expr& key) const;
    Expr json_has_any(const Expr& keys) const;
    Expr json_has_all(const Expr& keys) const;
    Expr json_merge(const Expr& other) const;
    Expr json_len() const;
    Expr json_pluck(std::string_view key) const;
    /// A JSON array's items as a list of text.
    Expr json_texts() const;
    Expr list_overlaps(const Expr& other) const;
    Expr list_concat(const Expr& other) const;

    /// An aggregate over only the rows where the condition is true. On
    /// anything but an aggregate, the expression as it is.
    Expr filter(const Expr& condition) const;
    /// An aggregate over each distinct value once.
    Expr distinct() const;

    /// For `order_by`: this expression, descending.
    Order desc() const;
    Order asc() const;

private:
    ast::ExprPtr node_;
};

Expr operator+(const Expr& a, const Expr& b);
Expr operator-(const Expr& a, const Expr& b);
Expr operator*(const Expr& a, const Expr& b);
Expr operator/(const Expr& a, const Expr& b);
Expr operator%(const Expr& a, const Expr& b);
Expr operator-(const Expr& a);
/// `not_()`. `&&` and `||` are not given a meaning: they would not
/// evaluate both sides as the built-in ones do.
Expr operator!(const Expr& a);

/// One key of an `order_by`.
class Order {
public:
    explicit Order(ast::OrderSpec spec) : spec_(std::move(spec)) {}
    /// An expression, ascending.
    Order(const Expr& expr);

    Order nulls_last() const;
    Order nulls_first() const;
    const ast::OrderSpec& spec() const noexcept { return spec_; }

private:
    ast::OrderSpec spec_;
};

/// A column: `col("name")`, or `col("m.name")` for the table named `m`.
Expr col(std::string_view name);
/// A constant.
Expr val(Value value);
Expr null();
/// In a prepared statement: the `n`th value it is run with, counting from
/// 0, as SQL's `$1` is (see `Prepared`). `n` must be 0 to 4294967295:
/// another is refused here, with `std::out_of_range`.
Expr param(std::int64_t n);
/// The server's clock when the transaction began, or for a statement
/// outside one, when the statement began.
Expr now();
/// In an upsert's update: the value the insert proposed for a column.
Expr excluded(std::string_view column);
/// In an update's `returning`: a column as it was before the update.
Expr old(std::string_view column);
/// In a tree walk: how many steps from a start row.
Expr depth();
/// In a full-text search: how well the row matches.
Expr rank();
Expr call(Func func, std::vector<Expr> args = {});
/// True when every part is. An empty list is true.
Expr all(std::vector<Expr> parts);
/// True when any part is. An empty list is false.
Expr any(std::vector<Expr> parts);
Expr coalesce(std::vector<Expr> args);
Expr least(std::vector<Expr> args);
Expr greatest(std::vector<Expr> args);
Expr concat(std::vector<Expr> args);
/// A list of expressions' values: `list({col("date"), col("id")}).lt(list({d, id}))`
/// is SQL's `(date, id) < ($1, $2)`. A list that is a constant is a
/// value: `Value::List{1, 2}`.
Expr list(std::vector<Expr> items);
/// `CASE WHEN condition THEN value ... END`: NULL where no branch holds.
Expr case_(std::vector<std::pair<Expr, Expr>> branches);
/// `CASE WHEN condition THEN value ... ELSE otherwise END`.
Expr case_(std::vector<std::pair<Expr, Expr>> branches, const Expr& otherwise);
/// `then` if the condition is true, else `otherwise`.
Expr when(const Expr& condition, const Expr& then, const Expr& otherwise);
/// The count of rows.
Expr count();
Expr sum(const Expr& arg);
Expr min(const Expr& arg);
Expr max(const Expr& arg);
Expr avg(const Expr& arg);
/// The values as a list, in the order the rows were read.
Expr collect(const Expr& arg);
/// The first column of a query's first row, or NULL.
Expr scalar(const Query& query);
/// Whether a query has any row.
Expr exists(const Query& query);
/// The first column of each of a query's rows, as a list.
Expr list_of(const Query& query);
/// A span of time in microseconds, to add to a timestamp:
/// `now() + seconds(60)`. `std::out_of_range` past 64 bits.
Expr seconds(std::int64_t n);
/// The same for a fraction of seconds, rounded to the nearest
/// microsecond, halves away from zero.
Expr seconds(double n);
/// Any other integer type, so that `seconds(5)` is not ambiguous between
/// the two above.
template <class I, std::enable_if_t<std::is_integral_v<I> && !std::is_same_v<I, bool>, int> = 0>
Expr seconds(I n) {
    return seconds(Value(n).get<std::int64_t>());
}
Expr minutes(std::int64_t n);
Expr hours(std::int64_t n);
Expr days(std::int64_t n);
/// Escapes `%`, `_` and `\` so the text matches only itself in a `like`.
std::string like_escape(std::string_view text);

/// One end of a key range: a prefix of the key.
struct Bound {
    static ast::BoundSpec unbounded();
    static ast::BoundSpec included(std::vector<Expr> values);
    static ast::BoundSpec excluded(std::vector<Expr> values);
};

/// A span of keys. Each bound is a prefix of the key: with an index on
/// `(user_id, date)`, `KeyRange::eq({u})` is every entry of that user.
///
/// A bound that holds a NULL names no key, so the range is empty; to read
/// the rows whose key is NULL, say so with `KeyRange::is` or `.nulls()`.
class KeyRange {
public:
    explicit KeyRange(ast::KeyRangeSpec spec) : spec_(std::move(spec)) {}

    static KeyRange all();
    /// Every key that starts with these values.
    static KeyRange eq(std::vector<Expr> prefix);
    /// Like `eq`, but a NULL among the values finds the keys that are NULL
    /// there: SQL's `IS NOT DISTINCT FROM`.
    static KeyRange is(std::vector<Expr> prefix);
    /// From one bound to the other.
    static KeyRange new_(ast::BoundSpec lower, ast::BoundSpec upper);
    /// Keys starting with `prefix`, whose next part lies between the two
    /// bounds.
    static KeyRange within(std::vector<Expr> prefix, ast::BoundSpec lower, ast::BoundSpec upper);

    /// Makes a NULL in a bound stand for the keys that are NULL, instead
    /// of emptying the range.
    KeyRange nulls() const;
    const ast::KeyRangeSpec& spec() const noexcept { return spec_; }

private:
    ast::KeyRangeSpec spec_;
};

class Query;

/// A table named by `Query::table` before a way in is chosen.
///
/// Cannot be filtered or executed until an access method is selected
/// (`key`, `keys`, `range`, `index`, `index_ranges`, `ancestors`,
/// `descendants`, `search`, `whole`, or `planned`), preventing accidental
/// unindexed full-table scans at compile time.
class TableQuery {
public:
    explicit TableQuery(std::string table, std::optional<std::string> alias = std::nullopt)
        : table_(std::move(table)), alias_(std::move(alias)) {}

    TableQuery alias(std::string_view alias) const;
    /// The row with this primary key.
    Query key(std::vector<Expr> key) const;
    /// The rows with these primary keys, in the order given.
    Query keys(std::vector<std::vector<Expr>> keys) const;
    /// Rows whose primary key is in the range.
    Query range(const KeyRange& range) const;
    /// Rows through an index, in its order.
    Query index(std::string_view index, const KeyRange& range) const;
    /// Rows through an index, one range after another: `IN` over a key.
    Query index_ranges(std::string_view index, std::vector<KeyRange> ranges) const;
    /// The rows above the start rows: each one's parent, grandparent, and
    /// so on. `parent` is the column holding the parent's primary key.
    Query ancestors(std::vector<std::vector<Expr>> start, std::string_view parent) const;
    /// The rows below the start rows. `index` is an index whose first key
    /// is the `parent` column.
    Query descendants(std::vector<std::vector<Expr>> start, std::string_view parent, std::string_view index) const;
    /// Rows whose indexed text holds every word of `query`.
    Query search(std::string_view index, std::vector<Expr> prefix, const Expr& query) const;
    /// Every row, read from the table itself in primary key order,
    /// whatever the filter: the server chooses no other way in.
    Query whole() const;
    /// Leaves the way in to the server, which reads a range of the primary
    /// key or of an index where the filter proves the answer is the same,
    /// and otherwise scans the whole table.
    Query planned() const;

private:
    std::string table_;
    std::optional<std::string> alias_;
};

/// A read as the client states it. A query names its way in (the primary
/// key, one index, a tree walk or a full-text search) and the range of
/// keys to read; the server reads those rows in key order and applies the
/// rest in a fixed sequence: joins, `each`, filter, grouping, sort,
/// offset and limit, select. A query that says `planned` is given a range
/// by the server where its filter is one, and answers the same either way.
class Query {
public:
    explicit Query(ast::QuerySpec spec) : spec_(std::move(spec)) {}

    /// Starts a query against `name`. Choose a way in (`key`, `keys`,
    /// `range`, `index`, `index_ranges`, `ancestors`, `descendants`,
    /// `search`, `whole`, or `planned`) to obtain a `Query`.
    static TableQuery table(std::string_view name);
    /// One row of no table, to compute what needs none.
    static Query row();

    Query alias(std::string_view alias) const;
    /// The row with this primary key.
    Query key(std::vector<Expr> key) const;
    /// The rows with these primary keys, in the order given.
    Query keys(std::vector<std::vector<Expr>> keys) const;
    /// Rows whose primary key is in the range.
    Query range(const KeyRange& range) const;
    /// Rows through an index, in its order.
    Query index(std::string_view index, const KeyRange& range) const;
    /// Rows through an index, one range after another: `IN` over a key.
    Query index_ranges(std::string_view index, std::vector<KeyRange> ranges) const;
    /// Every row, read from the table itself in primary key order,
    /// whatever the filter: the server chooses no other way in. For a
    /// query meant to read the whole table, and for comparing a chosen
    /// way with it (see `Db::explain`).
    Query whole() const;
    /// Reads the chosen range from its far end.
    Query reverse() const;
    /// The rows above the start rows: each one's parent, grandparent, and
    /// so on. `parent` is the column holding the parent's primary key.
    Query ancestors(std::vector<std::vector<Expr>> start, std::string_view parent) const;
    /// The rows below the start rows. `index` is an index whose first key
    /// is the `parent` column.
    Query descendants(std::vector<std::vector<Expr>> start, std::string_view parent, std::string_view index) const;
    /// In a walk: do not reach rows for which this is false, nor anything
    /// beyond them.
    Query prune(const Expr& keep) const;
    /// In a walk: reach rows for which this is true, but go no further.
    Query stop_at(const Expr& condition) const;
    /// In a walk: how many steps at most, 0 to 2^32-1; a number outside
    /// that is refused when the query is written.
    Query max_depth(std::int64_t depth) const;
    /// Rows whose indexed text holds every word of `query`.
    Query search(std::string_view index, std::vector<Expr> prefix, const Expr& query) const;
    /// In a search: each word of the query also matches longer words that
    /// start with it.
    Query match_prefix() const;
    /// Another query, run once per row so far; rows without a match are
    /// dropped.
    Query join(const Query& query) const;
    /// The same, keeping rows without a match, with NULLs.
    Query left_join(const Query& query) const;
    /// Sees each row once per distinct item of a list computed from it,
    /// the item readable as the column `name`: SQL's `unnest`.
    Query each(std::string_view name, const Expr& items) const;
    /// Keeps rows for which the condition is true. Called again, both
    /// conditions must hold.
    Query filter(const Expr& condition) const;
    Query group_by(std::vector<Expr> keys) const;
    Query having(const Expr& condition) const;
    Query order_by(const Order& order) const;
    /// A negative number is refused when the query is written.
    Query offset(std::int64_t n) const;
    Query limit(std::int64_t n) const;
    /// Returns these columns of the table instead of all of them.
    Query columns(std::vector<std::string> names) const;
    /// Adds a named expression to what the query returns.
    Query select(std::string_view name, const Expr& expr) const;
    Query distinct() const;
    /// Also count the rows the query would give without offset and limit.
    Query with_total() const;

    const ast::QuerySpec& spec() const noexcept { return spec_; }

private:
    ast::QuerySpec spec_;
};

class Insert {
public:
    explicit Insert(ast::InsertSpec spec) : spec_(std::move(spec)) {}

    static Insert into(std::string_view table);
    /// The columns the rows give values for. The rest take their defaults.
    Insert columns(std::vector<std::string> names) const;
    /// Adds a row, its values in the order of `columns`.
    Insert values(std::vector<Expr> row) const;
    /// Sets one column of a single-row insert.
    Insert set(std::string_view column, const Expr& value) const;
    /// One row per row of the query, its columns in order.
    Insert from_query(const Query& query) const;
    /// Skips a row that breaks any unique index.
    Insert on_conflict_do_nothing() const;
    /// Skips a row that conflicts on the named unique index.
    Insert on_conflict_do_nothing_on(std::string_view index) const;
    /// On a conflict with the named unique index (`PRIMARY` for the
    /// primary key), update the existing row instead.
    Insert on_conflict_update(std::string_view index) const;
    /// In the conflict update: assign a column.
    Insert update(std::string_view column, const Expr& value) const;
    /// In the conflict update: take the proposed values for these columns.
    Insert update_excluded(std::vector<std::string> columns) const;
    /// In the conflict update: only update when this holds for the
    /// existing row.
    Insert update_where(const Expr& condition) const;
    Insert returning(std::vector<std::string> columns) const;
    Insert returning_expr(std::string_view name, const Expr& expr) const;
    /// Returns every column of each row, as SQL's `RETURNING *`.
    Insert returning_all() const;

    const ast::InsertSpec& spec() const noexcept { return spec_; }

private:
    ast::InsertSpec spec_;
};

class Update;

/// A table named by `Update::table` before a way in is chosen.
///
/// Cannot be assigned or executed until an access method is selected
/// (`key`, `keys`, `range`, `index`, `index_ranges`, `whole`, or
/// `planned`).
class TableUpdate {
public:
    explicit TableUpdate(std::string table, std::optional<std::string> alias = std::nullopt)
        : table_(std::move(table)), alias_(std::move(alias)) {}

    TableUpdate alias(std::string_view alias) const;
    Update key(std::vector<Expr> key) const;
    Update keys(std::vector<std::vector<Expr>> keys) const;
    Update range(const KeyRange& range) const;
    Update index(std::string_view index, const KeyRange& range) const;
    Update index_ranges(std::string_view index, std::vector<KeyRange> ranges) const;
    Update whole() const;
    Update planned() const;

private:
    std::string table_;
    std::optional<std::string> alias_;
};

/// Changes the rows a query finds. The query's table is the one updated;
/// its joins only help choose rows and supply values.
class Update {
public:
    explicit Update(ast::UpdateSpec spec) : spec_(std::move(spec)) {}

    static Update rows(const Query& rows);
    /// Starts an update against `name`. Choose a way in (`key`, `keys`,
    /// `range`, `index`, `index_ranges`, `whole`, or `planned`) to obtain
    /// an `Update`.
    static TableUpdate table(std::string_view name);
    Update key(std::vector<Expr> key) const;
    Update range(const KeyRange& range) const;
    Update index(std::string_view index, const KeyRange& range) const;
    Update filter(const Expr& condition) const;
    Update set(std::string_view column, const Expr& value) const;
    Update returning(std::vector<std::string> columns) const;
    Update returning_expr(std::string_view name, const Expr& expr) const;
    Update returning_all() const;

    const ast::UpdateSpec& spec() const noexcept { return spec_; }

private:
    ast::UpdateSpec spec_;
};

class Delete;

/// A table named by `Delete::from` before a way in is chosen.
///
/// Cannot be filtered or executed until an access method is selected
/// (`key`, `keys`, `range`, `index`, `index_ranges`, `whole`, or
/// `planned`).
class TableDelete {
public:
    explicit TableDelete(std::string table, std::optional<std::string> alias = std::nullopt)
        : table_(std::move(table)), alias_(std::move(alias)) {}

    TableDelete alias(std::string_view alias) const;
    Delete key(std::vector<Expr> key) const;
    Delete keys(std::vector<std::vector<Expr>> keys) const;
    Delete range(const KeyRange& range) const;
    Delete index(std::string_view index, const KeyRange& range) const;
    Delete index_ranges(std::string_view index, std::vector<KeyRange> ranges) const;
    Delete whole() const;
    Delete planned() const;

private:
    std::string table_;
    std::optional<std::string> alias_;
};

/// Removes the rows a query finds from the query's table.
class Delete {
public:
    explicit Delete(ast::DeleteSpec spec) : spec_(std::move(spec)) {}

    static Delete rows(const Query& rows);
    /// Starts a delete against `table`. Choose a way in (`key`, `keys`,
    /// `range`, `index`, `index_ranges`, `whole`, or `planned`) to obtain
    /// a `Delete`.
    static TableDelete from(std::string_view table);
    Delete key(std::vector<Expr> key) const;
    Delete range(const KeyRange& range) const;
    Delete index(std::string_view index, const KeyRange& range) const;
    Delete filter(const Expr& condition) const;
    Delete returning(std::vector<std::string> columns) const;
    Delete returning_expr(std::string_view name, const Expr& expr) const;
    Delete returning_all() const;

    const ast::DeleteSpec& spec() const noexcept { return spec_; }

private:
    ast::DeleteSpec spec_;
};

/// A column that cannot be NULL and has no default, until told otherwise.
class ColumnDef {
public:
    ColumnDef(std::string_view name, const Type& type);
    explicit ColumnDef(ast::ColumnSpec spec) : spec_(std::move(spec)) {}

    ColumnDef nullable() const;
    /// What an insert that leaves the column out stores: a constant, or an
    /// expression evaluated per row.
    ColumnDef default_(const Expr& value) const;
    ColumnDef default_now() const;
    ColumnDef default_random_uuid() const;
    /// An integer column that numbers rows.
    ColumnDef auto_increment() const;
    /// Keeps the first `bytes` bytes of a large value in its row, for a
    /// text or bytes column (at most 1,024): `left`, and `substr` or
    /// `substr_bytes` from the start, are then answered from the row when
    /// what they ask for lies within those bytes. Given when the column is
    /// created; the row grows by as much.
    ColumnDef keep_start(std::uint32_t bytes) const;

    const ast::ColumnSpec& spec() const noexcept { return spec_; }

private:
    ast::ColumnSpec spec_;
};

class IndexDef {
public:
    explicit IndexDef(std::string_view name);
    explicit IndexDef(ast::IndexSpec spec) : spec_(std::move(spec)) {}

    /// Adds plain columns as keys, ascending.
    IndexDef on(std::vector<std::string> columns) const;
    /// Adds an expression as a key.
    IndexDef on_expr(const Expr& expr) const;
    /// Adds a column as a key, descending.
    IndexDef on_desc(std::string_view column) const;
    /// Adds a list-valued expression as a key, indexing the row once
    /// under each distinct item.
    IndexDef on_each(const Expr& expr) const;
    IndexDef unique() const;
    /// Makes the index partial: only rows for which this is true.
    IndexDef filter(const Expr& condition) const;
    /// Makes this a full-text index over the given text expressions, each
    /// with the weight a match in it counts for.
    IndexDef full_text(TextConfig config, std::vector<std::pair<Expr, double>> fields) const;
    /// Makes this a summary index: one entry per distinct value of its
    /// keys (a group), holding `totals` of the rows under it that pass its
    /// filter, kept by every write. A query that names it reads one row
    /// per group, whose columns are the keys under `names`, then each
    /// total under its own name. A total is `count()`, `count(x)`,
    /// `sum(x)`, `min(x)` or `max(x)`, each with an optional `.filter(..)`:
    ///
    ///     IndexDef("orders_by_customer")
    ///         .on({"customer"})
    ///         .summary({"customer"}, {{"count", count()},
    ///                                 {"unpaid", count().filter(col("paid").eq(false))},
    ///                                 {"total", sum(col("amount"))}})
    IndexDef summary(std::vector<std::string> names, std::vector<std::pair<std::string, Expr>> totals) const;

    const ast::IndexSpec& spec() const noexcept { return spec_; }

private:
    ast::IndexSpec spec_;
};

class TableDef {
public:
    explicit TableDef(std::string_view name);
    explicit TableDef(ast::TableSpec spec) : spec_(std::move(spec)) {}

    TableDef column(const ColumnDef& column) const;
    TableDef primary_key(std::vector<std::string> columns) const;
    TableDef index(const IndexDef& index) const;
    /// A unique index over plain columns.
    TableDef unique(std::string_view name, std::vector<std::string> columns) const;
    /// A foreign key to the parent's primary key, named
    /// `<table>_<column>_fkey`.
    TableDef foreign_key(std::vector<std::string> columns, std::string_view ref_table, OnDelete on_delete) const;
    /// A foreign key to columns other than the primary key: they must be
    /// the columns of a unique index of `ref_table`.
    TableDef foreign_key_to(std::vector<std::string> columns, std::string_view ref_table, std::vector<std::string> ref_columns, OnDelete on_delete) const;
    /// A row is refused when this is false. NULL passes, as in SQL.
    TableDef check(std::string_view name, const Expr& expr) const;
    /// A table whose rows need not survive a crash or a restart.
    TableDef volatile_() const;

    const ast::TableSpec& spec() const noexcept { return spec_; }

private:
    ast::TableSpec spec_;
};

}  // namespace hoie::database

#endif
