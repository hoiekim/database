// Between the golden vectors' JSON descriptions and this client's types.
//
// protocol/fixtures/vectors.json describes each message in JSON (the form
// protocol/tests/vectors.rs writes). The `*_from` functions build this
// client's value from a description, to be encoded and compared with the
// vector's bytes; the `*_to` functions describe what this client decoded,
// to be compared with the vector's description.

#ifndef HOIE_DATABASE_TESTS_DESCRIBE_HPP
#define HOIE_DATABASE_TESTS_DESCRIBE_HPP

#include <cstdint>
#include <map>
#include <string>

#include "hoie/database/codec.hpp"
#include "json.hpp"

namespace describe {

namespace db = hoie::database;

/// The golden vectors, read from the repository's fixtures.
const tjson::Node& fixtures();

db::Value value_from(const tjson::Node& d);
tjson::Node value_to(const db::Value& v);
db::Type type_from(const tjson::Node& d);
tjson::Node type_to(const db::Type& t);
db::ast::ExprPtr expr_from(const tjson::Node& d);
tjson::Node expr_to(const db::ast::Expr& e);
db::ast::QuerySpec query_from(const tjson::Node& d);
tjson::Node query_to(const db::ast::QuerySpec& q);
db::ast::InsertSpec insert_from(const tjson::Node& d);
db::ast::UpdateSpec update_from(const tjson::Node& d);
db::ast::DeleteSpec delete_from(const tjson::Node& d);
db::ast::ColumnSpec column_from(const tjson::Node& d);
db::ast::IndexSpec index_from(const tjson::Node& d);
db::ast::TableSpec table_from(const tjson::Node& d);
tjson::Node table_to(const db::ast::TableSpec& t);

db::codec::Request request_from(const tjson::Node& d);
/// Describes a response; `error_names` gives each error code's name as
/// the fixtures write it.
tjson::Node response_to(const db::codec::Response& r, const std::map<long long, std::string>& error_names);

}  // namespace describe

#endif
