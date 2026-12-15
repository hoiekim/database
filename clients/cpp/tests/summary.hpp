// The summary index of the golden vector `request.ddl.create_index.summary`,
// built with this client's builders as protocol/tests/vectors.rs builds it
// with the Rust ones (`orders_by_tag`). builders.cpp holds it to the
// vector's bytes, and integration.cpp makes it on a server and reads it
// back, so that what this client makes is what the Rust client makes.

#ifndef HOIE_DATABASE_TESTS_SUMMARY_HPP
#define HOIE_DATABASE_TESTS_SUMMARY_HPP

#include "hoie/database/builders.hpp"

namespace summary {

inline hoie::database::IndexDef orders_by_tag() {
    using namespace hoie::database;
    return IndexDef("orders_by_tag")
        .on({"customer"})
        .on_each(col("tags"))
        .filter(col("amount").ge(0))
        .summary({"customer", "tag"},
                 {{"count", count()},
                  {"unpaid", count().filter(col("paid").eq(false))},
                  {"total", sum(col("amount"))},
                  {"least", min(col("amount"))},
                  {"most", max(col("amount"))}});
}

}  // namespace summary

#endif
