// A small test runner, so that the tests need nothing but the compiler.
//
// `TEST(name) { ... }` defines a test. `CHECK(condition)` and
// `CHECK_EQ(a, b)` end the test as failed when they do not hold;
// `CHECK_THROWS(Type, expression)` ends it as failed unless the
// expression throws a `Type`, and gives back what was thrown so that its
// code or message can be checked too. `check::part(name, body)` runs one
// part of a test that goes through many cases (every golden vector, say):
// a failed part is reported under its name and the test goes on with the
// next. `check::skip(why)` ends a test as skipped.
//
// The program runs every test, or those named on its command line, and
// exits 0 when none failed, 1 when one did, and 77 when every test it
// ran was skipped, which CTest is told to report as a skip.

#ifndef HOIE_DATABASE_TESTS_CHECK_HPP
#define HOIE_DATABASE_TESTS_CHECK_HPP

#include <chrono>
#include <cstdio>
#include <exception>
#include <functional>
#include <iostream>
#include <sstream>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

namespace check {

/// How a failed check ends its test.
struct Failure {
    std::string what;
};

/// How a skipped test ends.
struct Skipped {
    std::string why;
};

struct Test {
    const char* name;
    void (*body)();
};

inline std::vector<Test>& registry() {
    static std::vector<Test> tests;
    return tests;
}

struct Register {
    Register(const char* name, void (*body)()) { registry().push_back({name, body}); }
};

/// The failures of the parts of the test that is running.
inline std::vector<std::string>& failed_parts() {
    static std::vector<std::string> parts;
    return parts;
}

[[noreturn]] inline void fail(const std::string& what) {
    throw Failure{what};
}

[[noreturn]] inline void skip(const std::string& why) {
    throw Skipped{why};
}

inline std::string where(const char* file, int line) {
    return std::string(file) + ":" + std::to_string(line) + ": ";
}

template <class T, class = void>
struct Printable : std::false_type {};
template <class T>
struct Printable<T, std::void_t<decltype(std::declval<std::ostream&>() << std::declval<const T&>())>> : std::true_type {};

/// A value as the failure message shows it.
template <class T>
std::string show(const T& value) {
    if constexpr (std::is_same_v<T, std::string>) {
        return "\"" + value + "\"";
    } else if constexpr (std::is_same_v<T, bool>) {
        return value ? "true" : "false";
    } else if constexpr (std::is_enum_v<T>) {
        return std::to_string(static_cast<long long>(value));
    } else if constexpr (Printable<T>::value) {
        std::ostringstream out;
        out << value;
        return out.str();
    } else {
        return "(a value that cannot be printed)";
    }
}

template <class A, class B>
void equal(const A& a, const B& b, const char* a_text, const char* b_text, const char* file, int line) {
    if (!(a == b)) {
        fail(where(file, line) + a_text + " == " + b_text + "\n    left:  " + show(a) + "\n    right: " + show(b));
    }
}

template <class E, class F>
E throws(F&& body, const char* text, const char* file, int line) {
    try {
        body();
    } catch (const E& e) {
        return e;
    } catch (const std::exception& e) {
        fail(where(file, line) + text + " threw something else: " + e.what());
    } catch (const Failure&) {
        throw;
    }
    fail(where(file, line) + text + " did not throw");
}

/// Runs one case of a test; a failure is noted under `name`, and the test
/// goes on.
template <class F>
void part(const std::string& name, F&& body) {
    try {
        body();
    } catch (const Failure& f) {
        failed_parts().push_back(name + ": " + f.what);
    } catch (const std::exception& e) {
        failed_parts().push_back(name + ": threw " + e.what());
    }
}

inline int run(int argc, char** argv) {
    int passed = 0, failed = 0, skipped = 0;
    for (const Test& test : registry()) {
        if (argc > 1) {
            bool named = false;
            for (int i = 1; i < argc; ++i) named = named || std::string(argv[i]) == test.name;
            if (!named) continue;
        }
        failed_parts().clear();
        auto started = std::chrono::steady_clock::now();
        std::string outcome;
        bool ok = true, skip = false;
        try {
            test.body();
        } catch (const Failure& f) {
            ok = false;
            outcome = f.what;
        } catch (const Skipped& s) {
            skip = true;
            outcome = s.why;
        } catch (const std::exception& e) {
            ok = false;
            outcome = std::string("threw ") + e.what();
        }
        for (const std::string& f : failed_parts()) {
            ok = false;
            outcome += (outcome.empty() ? "" : "\n  ") + f;
        }
        auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - started).count();
        if (!ok) {
            ++failed;
            std::cout << "FAIL " << test.name << " (" << ms << " ms)\n  " << outcome << std::endl;
        } else if (skip) {
            ++skipped;
            std::cout << "SKIP " << test.name << ": " << outcome << std::endl;
        } else {
            ++passed;
            std::cout << "ok   " << test.name << " (" << ms << " ms)" << std::endl;
        }
    }
    std::cout << passed << " passed, " << failed << " failed, " << skipped << " skipped" << std::endl;
    if (failed > 0) return 1;
    if (passed == 0 && skipped > 0) return 77;
    return 0;
}

}  // namespace check

#define CHECK_JOIN2(a, b) a##b
#define CHECK_JOIN(a, b) CHECK_JOIN2(a, b)

#define TEST(name)                                                                  \
    static void name();                                                             \
    static const ::check::Register CHECK_JOIN(name, _registered)(#name, &name);     \
    static void name()

#define CHECK(condition)                                                                       \
    do {                                                                                       \
        if (!(condition)) ::check::fail(::check::where(__FILE__, __LINE__) + "CHECK(" #condition ")"); \
    } while (false)

#define CHECK_EQ(a, b) ::check::equal((a), (b), #a, #b, __FILE__, __LINE__)

#define CHECK_THROWS(Type, expression) ::check::throws<Type>([&] { (void)(expression); }, #expression, __FILE__, __LINE__)

#define CHECK_MAIN \
    int main(int argc, char** argv) { return ::check::run(argc, argv); }

#endif
