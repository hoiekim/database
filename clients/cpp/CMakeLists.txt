# The C++ client: the library `hoie_database_client` and its tests.
#
#   cmake -S clients/cpp -B clients/cpp/build
#   cmake --build clients/cpp/build
#   ctest --test-dir clients/cpp/build --output-on-failure
#
# An application takes it with add_subdirectory or FetchContent, or, once
# installed, with find_package(hoie_database_client); either way it links
# the target hoie::hoie_database_client.

cmake_minimum_required(VERSION 3.16)
project(hoie_database_client VERSION 0.2.0 LANGUAGES CXX)

set(HOIE_DATABASE_REPO "${CMAKE_CURRENT_SOURCE_DIR}/../.." CACHE INTERNAL "")
get_filename_component(HOIE_DATABASE_REPO "${HOIE_DATABASE_REPO}" ABSOLUTE)

set(top_level OFF)
if(CMAKE_SOURCE_DIR STREQUAL CMAKE_CURRENT_SOURCE_DIR)
    set(top_level ON)
endif()

# TLS is OpenSSL's, and on wherever OpenSSL is found. Built without it, a
# connection that asks for TLS is refused rather than made in the clear.
find_package(OpenSSL QUIET)
option(HOIE_DATABASE_TLS "Speak TLS, with OpenSSL" ${OPENSSL_FOUND})
if(HOIE_DATABASE_TLS AND NOT OPENSSL_FOUND)
    message(FATAL_ERROR "HOIE_DATABASE_TLS is on, but OpenSSL was not found (set OPENSSL_ROOT_DIR, or turn the option off)")
endif()

option(HOIE_DATABASE_WERROR "Treat compiler warnings as errors" OFF)
option(HOIE_DATABASE_SANITIZE "Build with AddressSanitizer and UndefinedBehaviorSanitizer" OFF)

find_package(Threads REQUIRED)
include(GNUInstallDirs)

add_library(hoie_database_client
    src/ast.cpp
    src/builders.cpp
    src/client.cpp
    src/codec.cpp
    src/config.cpp
    src/connection.cpp
    src/errors.cpp
    src/shards.cpp
    src/values.cpp
)
add_library(hoie::hoie_database_client ALIAS hoie_database_client)
target_compile_features(hoie_database_client PUBLIC cxx_std_17)
set_target_properties(hoie_database_client PROPERTIES CXX_EXTENSIONS OFF POSITION_INDEPENDENT_CODE ON)
target_include_directories(hoie_database_client PUBLIC
    $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>
    $<INSTALL_INTERFACE:${CMAKE_INSTALL_INCLUDEDIR}>
)
target_link_libraries(hoie_database_client PUBLIC Threads::Threads)
if(HOIE_DATABASE_TLS)
    target_compile_definitions(hoie_database_client PRIVATE HOIE_DATABASE_TLS=1)
    target_link_libraries(hoie_database_client PRIVATE OpenSSL::SSL OpenSSL::Crypto)
else()
    target_compile_definitions(hoie_database_client PRIVATE HOIE_DATABASE_TLS=0)
endif()

# Warnings and sanitizers for this project's own builds, not for an
# application that includes it.
function(hoie_database_strict target)
    if(CMAKE_CXX_COMPILER_ID MATCHES "GNU|Clang")
        target_compile_options(${target} PRIVATE -Wall -Wextra -Wpedantic)
        if(HOIE_DATABASE_WERROR)
            target_compile_options(${target} PRIVATE -Werror)
        endif()
    endif()
    if(HOIE_DATABASE_SANITIZE)
        target_compile_options(${target} PRIVATE -fsanitize=address,undefined -fno-sanitize-recover=all -fno-omit-frame-pointer)
        target_link_options(${target} PRIVATE -fsanitize=address,undefined)
    endif()
endfunction()
if(top_level)
    hoie_database_strict(hoie_database_client)
endif()

# ---------------------------------------------------------------- install

include(CMakePackageConfigHelpers)
install(TARGETS hoie_database_client EXPORT hoie_database_client_targets
    ARCHIVE DESTINATION ${CMAKE_INSTALL_LIBDIR}
    LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR}
    RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR}
)
install(DIRECTORY include/hoie DESTINATION ${CMAKE_INSTALL_INCLUDEDIR})
install(EXPORT hoie_database_client_targets
    NAMESPACE hoie::
    DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/hoie_database_client
)
configure_package_config_file(cmake/hoie_database_clientConfig.cmake.in
    "${CMAKE_CURRENT_BINARY_DIR}/hoie_database_clientConfig.cmake"
    INSTALL_DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/hoie_database_client
)
write_basic_package_version_file("${CMAKE_CURRENT_BINARY_DIR}/hoie_database_clientConfigVersion.cmake" COMPATIBILITY SameMinorVersion)
install(FILES
    "${CMAKE_CURRENT_BINARY_DIR}/hoie_database_clientConfig.cmake"
    "${CMAKE_CURRENT_BINARY_DIR}/hoie_database_clientConfigVersion.cmake"
    DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/hoie_database_client
)

# ------------------------------------------------------------------ tests

if(top_level)
    include(CTest)
endif()
if(top_level AND BUILD_TESTING)
    # The integration tests also run against the database held in the
    # process when the embedded library is there to link: built with
    # `cargo build --release -p hoie-database-c --manifest-path bindings/Cargo.toml`.
    set(embedded_default "${HOIE_DATABASE_REPO}/bindings/target/release/libhoie_database_embedded.a")
    if(DEFINED HOIE_DATABASE_EMBEDDED_LIBRARY OR EXISTS "${embedded_default}")
        set(with_embedded ON)
    else()
        set(with_embedded OFF)
    endif()
    option(HOIE_DATABASE_TEST_WITH_EMBEDDED "Build the integration tests with the embedded package as well" ${with_embedded})
    add_subdirectory(tests)
endif()
