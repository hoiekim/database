# The client's tests, run with CTest. Each program is one suite; a suite
# that needs a server and finds none exits 77, which CTest reports as
# skipped.

set(fixtures "${HOIE_DATABASE_REPO}/protocol/fixtures")

add_library(hoie_database_test_support STATIC describe.cpp)
target_link_libraries(hoie_database_test_support PUBLIC hoie_database_client)
target_compile_definitions(hoie_database_test_support PUBLIC HOIE_DATABASE_FIXTURES="${fixtures}")
hoie_database_strict(hoie_database_test_support)

function(hoie_database_test name)
    add_executable(test_${name} ${name}.cpp ${ARGN})
    target_link_libraries(test_${name} PRIVATE hoie_database_test_support)
    hoie_database_strict(test_${name})
    add_test(NAME ${name} COMMAND test_${name})
    set_tests_properties(${name} PROPERTIES SKIP_RETURN_CODE 77)
endfunction()

hoie_database_test(vectors)
hoie_database_test(builders)
hoie_database_test(values)
hoie_database_test(transport)
hoie_database_test(shards)
hoie_database_test(across)

# The integration suite, against a server; and, built with the embedded
# package, against a directory held in the process when
# DATABASE_TEST_EMBEDDED is set.
find_package(Threads REQUIRED)
hoie_database_test(integration harness.cpp)
target_compile_definitions(test_integration PRIVATE HOIE_DATABASE_REPO="${HOIE_DATABASE_REPO}")
target_link_libraries(test_integration PRIVATE Threads::Threads)
if(HOIE_DATABASE_TLS)
    # A peer limited to TLS 1.2 is made with OpenSSL itself.
    target_compile_definitions(test_integration PRIVATE HOIE_DATABASE_TEST_TLS=1)
    target_link_libraries(test_integration PRIVATE OpenSSL::SSL OpenSSL::Crypto)
endif()
if(HOIE_DATABASE_TEST_WITH_EMBEDDED)
    add_subdirectory("${HOIE_DATABASE_REPO}/bindings/cpp" "${CMAKE_CURRENT_BINARY_DIR}/embedded")
    target_compile_definitions(test_integration PRIVATE HOIE_DATABASE_TEST_WITH_EMBEDDED=1)
    target_link_libraries(test_integration PRIVATE hoie::database_embedded)
endif()
set_tests_properties(integration PROPERTIES TIMEOUT 1800)
if(HOIE_DATABASE_TEST_WITH_EMBEDDED)
    add_test(NAME integration_embedded COMMAND test_integration)
    set_tests_properties(integration_embedded PROPERTIES ENVIRONMENT DATABASE_TEST_EMBEDDED=1 SKIP_RETURN_CODE 77 TIMEOUT 1800)
endif()
