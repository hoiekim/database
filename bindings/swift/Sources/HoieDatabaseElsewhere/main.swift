// A process of its own for the embedded package's tests, which need a
// directory held, or asked for, by another process than theirs.
//
//     HoieDatabaseElsewhere <path> insert   writes a row, then ends without closing
//     HoieDatabaseElsewhere <path> open     opens the directory and closes it
//     HoieDatabaseElsewhere <path> list     prints the databases, joined by commas
//
// A failure is written to standard error, and the process ends with 1.

import Foundation
import HoieDatabase

func fail(_ message: String) -> Never {
    FileHandle.standardError.write((message + "\n").data(using: .utf8) ?? Data())
    exit(1)
}

let arguments = CommandLine.arguments
if arguments.count != 3 {
    fail("usage: HoieDatabaseElsewhere <path> insert|open|list")
}
let path = arguments[1]

do {
    switch arguments[2] {
    case "insert":
        let here = try Embedded.open(path)
        let db = try here.database("shop")
        _ = try db.insert(Insert.into("accounts").set("id", 2).set("balance", 20))
        // Ends as a process that is killed ends: the directory is not
        // closed, and the next opening replays the log.
        exit(0)
    case "open":
        let here = try Embedded.open(path)
        try here.close()
    case "list":
        let here = try Embedded.open(path)
        print(try here.admin().admin.listDatabases().joined(separator: ","))
        try here.close()
    default:
        fail("unknown command \(arguments[2])")
    }
} catch {
    fail("\(error)")
}
