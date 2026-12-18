# The C library's test as a C program: it links the library cargo built
# and nothing else.
#
#   cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml
#   cmake -S bindings/c/tests -B bindings/c/tests/build
#   cmake --build bindings/c/tests/build
#   ctest --test-dir bindings/c/tests/build --output-on-failure
#
# -DHOIE_DATABASE_SANITIZE=ON builds the test with AddressSanitizer and
# UndefinedBehaviorSanitizer; -DHOIE_DATABASE_EMBEDDED_LIBRARY=<path>
# names another build of the library, static or shared.

cmake_minimum_required(VERSION 3.16)
project(hoie_database_c_test LANGUAGES C)

enable_testing()

get_filename_component(bindings "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
set(HOIE_DATABASE_EMBEDDED_LIBRARY "${bindings}/target/release/${CMAKE_STATIC_LIBRARY_PREFIX}hoie_database_embedded${CMAKE_STATIC_LIBRARY_SUFFIX}"
    CACHE FILEPATH "The C library that cargo built")
if(NOT EXISTS "${HOIE_DATABASE_EMBEDDED_LIBRARY}")
    message(FATAL_ERROR "There is no C library at ${HOIE_DATABASE_EMBEDDED_LIBRARY}. Build it with "
        "`cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml`, "
        "or name it with -DHOIE_DATABASE_EMBEDDED_LIBRARY=<path>.")
endif()
option(HOIE_DATABASE_SANITIZE "Build with AddressSanitizer and UndefinedBehaviorSanitizer" OFF)

find_package(Threads REQUIRED)

add_executable(test_embedded_c embedded.c)
set_target_properties(test_embedded_c PROPERTIES C_STANDARD 11 C_STANDARD_REQUIRED ON C_EXTENSIONS OFF)
target_include_directories(test_embedded_c PRIVATE "${bindings}/c/include")
target_link_libraries(test_embedded_c PRIVATE "${HOIE_DATABASE_EMBEDDED_LIBRARY}")
if(HOIE_DATABASE_EMBEDDED_LIBRARY MATCHES "\\${CMAKE_STATIC_LIBRARY_SUFFIX}$")
    # What Rust's standard library, inside the static library, needs of
    # the system (as `cargo rustc -- --print native-static-libs` lists it).
    target_link_libraries(test_embedded_c PRIVATE Threads::Threads ${CMAKE_DL_LIBS})
    if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
        target_link_libraries(test_embedded_c PRIVATE m rt util)
    elseif(APPLE)
        target_link_libraries(test_embedded_c PRIVATE iconv)
    endif()
endif()
if(CMAKE_C_COMPILER_ID MATCHES "GNU|Clang")
    target_compile_options(test_embedded_c PRIVATE -Wall -Wextra -Wpedantic -Werror)
endif()
if(HOIE_DATABASE_SANITIZE)
    target_compile_options(test_embedded_c PRIVATE -fsanitize=address,undefined -fno-sanitize-recover=all -fno-omit-frame-pointer)
    target_link_options(test_embedded_c PRIVATE -fsanitize=address,undefined)
endif()

add_test(NAME embedded_c COMMAND test_embedded_c)
