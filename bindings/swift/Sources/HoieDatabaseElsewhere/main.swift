// A process of its own for the embedded package's tests, which need a
// directory held, or asked for, by another process than theirs.
//
//     HoieDatabaseElsewhere <path> insert   writes a row, then ends without closing
//     HoieDatabaseElsewhere <path> open     opens the directory and closes it
//     HoieDatabaseElsewhere <path> list     prints the databases, joined by commas
//     HoieDatabaseElsewhere <path> planned|unplanned|quiet
//                                           makes ten rows and queries one of them by its key,
//                                           the first two with every statement logged as slow
//                                           and the query planned or not, the third with
//                                           nothing logged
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
    fail("usage: HoieDatabaseElsewhere <path> insert|open|list|planned|unplanned|quiet")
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
    case "planned", "unplanned", "quiet":
        let command = arguments[2]
        let here = try Embedded.open(path, slowStatement: command == "quiet" ? nil : 0, plan: command != "unplanned")
        let db = try here.database("shop")
        try db.createTable(TableDef("items").column(ColumnDef("id", .int)).primaryKey(["id"]))
        for id in 1...10 {
            _ = try db.insert(Insert.into("items").set("id", id))
        }
        _ = try db.query(Query.table("items").planned().filter(col("id").eq(3)))
        try here.close()
    default:
        fail("unknown command \(arguments[2])")
    }
} catch {
    fail("\(error)")
}
