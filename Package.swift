// swift-tools-version:5.9

// The Swift client (`clients/swift`) and the database held in the
// application's process (`bindings/swift`). The manifest sits at the root
// of the repository because Swift packages are fetched by their
// repository's URL.
//
// `HoieDatabaseClient` connects to a server and needs nothing but
// Foundation, and for TLS the system's own: Apple's Network framework on
// macOS, OpenSSL on Linux (`CHoieOpenSSL`, whose headers the package
// `libssl-dev` or `openssl-devel` installs). `HoieDatabase` links the
// library of `bindings/c` (`libhoie_database_embedded`), which is built
// with Cargo and found by the linker: `swift build -Xlinker -L<directory
// of the library>`, or the directory in `LIBRARY_PATH`.
// `bindings/swift/README.md` has the steps.
//
// The client's tests run against a server. With `DATABASE_TEST_EMBEDDED`
// set when the package is built, they also depend on `HoieDatabase` and
// run against a directory held in the test process instead; the
// embedded package's own tests, and the program they start to hold a
// directory from another process, are part of the package only then, so
// that a build without the native library never links it.

import Foundation
import PackageDescription

let embedded = !(ProcessInfo.processInfo.environment["DATABASE_TEST_EMBEDDED"] ?? "").isEmpty

var clientTestDependencies: [Target.Dependency] = ["HoieDatabaseClient"]
var clientTestSettings: [SwiftSetting] = []
if embedded {
    clientTestDependencies.append("HoieDatabase")
    clientTestSettings.append(.define("HOIE_DATABASE_EMBEDDED"))
}

var targets: [Target] = [
    .systemLibrary(
        name: "CHoieOpenSSL",
        path: "clients/swift/Sources/CHoieOpenSSL",
        pkgConfig: "openssl",
        providers: [.apt(["libssl-dev"]), .yum(["openssl-devel"])]
    ),
    .target(
        name: "HoieDatabaseClient",
        dependencies: [.target(name: "CHoieOpenSSL", condition: .when(platforms: [.linux]))],
        path: "clients/swift/Sources/HoieDatabaseClient"
    ),
    .testTarget(
        name: "HoieDatabaseClientTests",
        dependencies: clientTestDependencies,
        path: "clients/swift/Tests/HoieDatabaseClientTests",
        swiftSettings: clientTestSettings
    ),
    .systemLibrary(
        name: "CHoieDatabase",
        path: "bindings/swift/Sources/CHoieDatabase"
    ),
    .target(
        name: "HoieDatabase",
        dependencies: ["HoieDatabaseClient", "CHoieDatabase"],
        path: "bindings/swift/Sources/HoieDatabase"
    ),
]

if embedded {
    targets.append(
        .executableTarget(
            name: "HoieDatabaseElsewhere",
            dependencies: ["HoieDatabase"],
            path: "bindings/swift/Sources/HoieDatabaseElsewhere"
        )
    )
    targets.append(
        .testTarget(
            name: "HoieDatabaseTests",
            dependencies: ["HoieDatabase", "HoieDatabaseElsewhere"],
            path: "bindings/swift/Tests/HoieDatabaseTests"
        )
    )
}

let package = Package(
    name: "HoieDatabase",
    platforms: [.macOS(.v10_15)],
    products: [
        .library(name: "HoieDatabaseClient", targets: ["HoieDatabaseClient"]),
        .library(name: "HoieDatabase", targets: ["HoieDatabase"]),
    ],
    targets: targets
)
