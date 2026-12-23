// The C++ client's side of bench/clients/across.py: built against the
// client's library.

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <vector>

#include "hoie/database/client.hpp"

using namespace hoie::database;

int main(int argc, char** argv) {
    if (argc != 5) return 2;
    const std::string port = argv[1];
    const int runs = std::atoi(argv[2]);
    const int warm = std::atoi(argv[3]);
    const std::vector<std::int64_t> ids = std::string(argv[4]) == "two" ? std::vector<std::int64_t>{1, 2} : std::vector<std::int64_t>{1};
    Client db = Client::connect("database://bank:secret@127.0.0.1:" + port);
    const auto work = [&](Transaction& tx) {
        for (const std::int64_t id : ids) tx.get("accounts", {id});
        for (const std::int64_t id : ids) tx.update(Update::table("accounts").key({id}).set("balance", col("balance") + 1));
    };
    for (int i = 0; i < warm; ++i) db.transaction(work);
    std::vector<double> times;
    for (int i = 0; i < runs; ++i) {
        const auto start = std::chrono::steady_clock::now();
        db.transaction(work);
        times.push_back(std::chrono::duration<double, std::micro>(std::chrono::steady_clock::now() - start).count());
    }
    std::sort(times.begin(), times.end());
    std::printf("%.1f %.1f\n", times[times.size() / 2], times[times.size() * 99 / 100]);
}
