// What the native modules are built for, and what this machine is, as
// they are named: `hoie-database.<platform>.node` and the package
// `@hoie/database-<platform>`.

/** The platforms a module is built for. */
export const PLATFORMS = ["linux-x64-gnu", "linux-arm64-gnu", "darwin-x64", "darwin-arm64"] as const;

/** This machine's platform. */
export function platform(): string {
  if (process.platform !== "linux") return `${process.platform}-${process.arch}`;
  // The modules for Linux are built against the GNU C library, which a
  // system on musl (Alpine) does not have.
  const report = process.report.getReport() as { header?: { glibcVersionRuntime?: string } };
  return `linux-${process.arch}-${report.header?.glibcVersionRuntime ? "gnu" : "musl"}`;
}
