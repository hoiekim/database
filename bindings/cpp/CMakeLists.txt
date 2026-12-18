# The database held in a C++ application's process: the C++ client of
# clients/cpp over the C library of bindings/c, with no server.
#
#   cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml
#   cmake -S bindings/cpp -B bindings/cpp/build
#   cmake --build bindings/cpp/build
#   ctest --test-dir bindings/cpp/build --output-on-failure
#
# An application takes it with add_subdirectory and links the target
# hoie::database_embedded. The C library is the one cargo builds, found
# at HOIE_DATABASE_EMBEDDED_LIBRARY: by default the static library under
# bindings/target/release, which the application then carries inside it.
# The shared library (libhoie_database_embedded.so, or .dylib on macOS)
# may be named instead, and must then be found when the application runs.

cmake_minimum_required(VERSION 3.16)
project(hoie_database_embedded VERSION 0.1.10 LANGUAGES C CXX)

set(top_level OFF)
if(CMAKE_SOURCE_DIR STREQUAL CMAKE_CURRENT_SOURCE_DIR)
    set(top_level ON)
endif()

set(repository "${CMAKE_CURRENT_SOURCE_DIR}/../..")
get_filename_component(repository "${repository}" ABSOLUTE)

if(NOT TARGET hoie_database_client)
    add_subdirectory("${repository}/clients/cpp" "${CMAKE_CURRENT_BINARY_DIR}/client")
endif()

set(HOIE_DATABASE_EMBEDDED_LIBRARY "${repository}/bindings/target/release/${CMAKE_STATIC_LIBRARY_PREFIX}hoie_database_embedded${CMAKE_STATIC_LIBRARY_SUFFIX}"
    CACHE FILEPATH "The C library of bindings/c that cargo built")
if(NOT EXISTS "${HOIE_DATABASE_EMBEDDED_LIBRARY}")
    message(FATAL_ERROR "There is no C library at ${HOIE_DATABASE_EMBEDDED_LIBRARY}. Build it with "
        "`cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml`, "
        "or name it with -DHOIE_DATABASE_EMBEDDED_LIBRARY=<path>.")
endif()

find_package(Threads REQUIRED)

# The C library as an imported target. Built static, it carries Rust's
# standard library, which needs these of the system's libraries (as
# `cargo rustc -- --print native-static-libs` lists them).
if(HOIE_DATABASE_EMBEDDED_LIBRARY MATCHES "\\${CMAKE_STATIC_LIBRARY_SUFFIX}$")
    add_library(hoie_database_embedded_c STATIC IMPORTED GLOBAL)
    set(system_libraries Threads::Threads ${CMAKE_DL_LIBS})
    if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
        list(APPEND system_libraries m rt util)
    elseif(APPLE)
        list(APPEND system_libraries iconv)
    endif()
    set_target_properties(hoie_database_embedded_c PROPERTIES INTERFACE_LINK_LIBRARIES "${system_libraries}")
else()
    add_library(hoie_database_embedded_c SHARED IMPORTED GLOBAL)
endif()
set_target_properties(hoie_database_embedded_c PROPERTIES
    IMPORTED_LOCATION "${HOIE_DATABASE_EMBEDDED_LIBRARY}"
    INTERFACE_INCLUDE_DIRECTORIES "${repository}/bindings/c/include"
)
add_library(hoie::database_embedded_c ALIAS hoie_database_embedded_c)

# The C++ package. Its name is not the C library's, whose file is
# libhoie_database_embedded too.
add_library(hoie_database_embedded_cpp STATIC src/embedded.cpp)
add_library(hoie::database_embedded ALIAS hoie_database_embedded_cpp)
target_compile_features(hoie_database_embedded_cpp PUBLIC cxx_std_17)
set_target_properties(hoie_database_embedded_cpp PROPERTIES CXX_EXTENSIONS OFF POSITION_INDEPENDENT_CODE ON)
target_include_directories(hoie_database_embedded_cpp PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}/include")
target_link_libraries(hoie_database_embedded_cpp PUBLIC hoie_database_client PRIVATE hoie_database_embedded_c)
if(COMMAND hoie_database_strict)
    hoie_database_strict(hoie_database_embedded_cpp)
endif()

if(top_level)
    include(CTest)
endif()
if(top_level AND BUILD_TESTING)
    add_executable(test_embedded tests/embedded.cpp)
    target_include_directories(test_embedded PRIVATE "${repository}/clients/cpp/tests")
    target_link_libraries(test_embedded PRIVATE hoie_database_embedded_cpp)
    hoie_database_strict(test_embedded)
    add_test(NAME embedded COMMAND test_embedded)
    set_tests_properties(embedded PROPERTIES SKIP_RETURN_CODE 77)
endif()
