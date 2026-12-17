// The library hoie_database_embedded (bindings/c), as C# calls it. Its
// header, bindings/c/include/hoie_database.h, says what each function
// does; every one blocks the thread that called it, so the callers here
// call it from the thread pool.

using System;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;

namespace Hoie.Database;

internal static partial class Native
{
    public const string Library = "hoie_database_embedded";

    /// <summary>The environment variable that names the library's file, where it is not found by itself.</summary>
    public const string LibraryVariable = "HOIE_DATABASE_LIBRARY";

    public const int Ok = 0;
    public const int Failed = 1;
    public const int TimedOut = 2;
    public const int Refused = 3;

    // Before the first call into the library.
    static Native() => NativeLibrary.SetDllImportResolver(typeof(Native).Assembly, Load);

    // With HOIE_DATABASE_LIBRARY set, that file and no other. Otherwise
    // where .NET looks for a native library of a package (runtimes/<rid>/native)
    // or of an application (beside it).
    private static IntPtr Load(string name, Assembly assembly, DllImportSearchPath? searchPath)
    {
        if (name != Library)
        {
            return IntPtr.Zero;
        }
        string? named = Environment.GetEnvironmentVariable(LibraryVariable);
        if (string.IsNullOrEmpty(named))
        {
            return IntPtr.Zero;
        }
        if (!File.Exists(named))
        {
            throw new DllNotFoundException($"{LibraryVariable} names {named}, which is not there");
        }
        return NativeLibrary.Load(named);
    }

    [LibraryImport(Library, EntryPoint = "hoie_db_open", StringMarshalling = StringMarshalling.Utf8)]
    public static partial DirectoryHandle Open(string path, out IntPtr error);

    [LibraryImport(Library, EntryPoint = "hoie_db_settings_default")]
    public static partial void SettingsDefault(out OpenSettings settings);

    [LibraryImport(Library, EntryPoint = "hoie_db_open_with", StringMarshalling = StringMarshalling.Utf8)]
    public static partial DirectoryHandle OpenWith(string path, in OpenSettings settings, out IntPtr error);

    [LibraryImport(Library, EntryPoint = "hoie_db_database", StringMarshalling = StringMarshalling.Utf8)]
    public static partial DatabaseHandle Database(DirectoryHandle directory, string name, out IntPtr error);

    [LibraryImport(Library, EntryPoint = "hoie_db_admin")]
    public static partial DatabaseHandle Admin(DirectoryHandle directory, out IntPtr error);

    [LibraryImport(Library, EntryPoint = "hoie_db_close")]
    public static partial int Close(DirectoryHandle directory, out byte code, out IntPtr error);

    [LibraryImport(Library, EntryPoint = "hoie_db_directory_free")]
    public static partial void DirectoryFree(IntPtr directory);

    [LibraryImport(Library, EntryPoint = "hoie_db_connect")]
    public static partial ConnectionHandle Connect(DatabaseHandle database);

    [LibraryImport(Library, EntryPoint = "hoie_db_database_release")]
    public static partial void DatabaseRelease(DatabaseHandle database);

    [LibraryImport(Library, EntryPoint = "hoie_db_database_free")]
    public static partial void DatabaseFree(IntPtr database);

    [LibraryImport(Library, EntryPoint = "hoie_db_call")]
    public static unsafe partial int Call(ConnectionHandle connection, byte* frame, nuint len, ulong timeoutMs, out IntPtr answer, out nuint answerLen, out IntPtr error);

    [LibraryImport(Library, EntryPoint = "hoie_db_begin_serial")]
    public static partial int BeginSerial(ConnectionHandle connection, ulong lockWaitMs, ulong timeoutMs, out IntPtr answer, out nuint answerLen, out IntPtr error);

    [LibraryImport(Library, EntryPoint = "hoie_db_connection_close")]
    public static partial void ConnectionClose(ConnectionHandle connection);

    [LibraryImport(Library, EntryPoint = "hoie_db_connection_free")]
    public static partial void ConnectionFree(IntPtr connection);

    [LibraryImport(Library, EntryPoint = "hoie_db_bytes_free")]
    public static partial void BytesFree(IntPtr bytes, nuint len);

    [LibraryImport(Library, EntryPoint = "hoie_db_string_free")]
    public static partial void StringFree(IntPtr text);

    /// <summary>The message the library wrote, freed; or what to say where it wrote none.</summary>
    public static string Message(IntPtr error, string otherwise)
    {
        if (error == IntPtr.Zero)
        {
            return otherwise;
        }
        try
        {
            return Marshal.PtrToStringUTF8(error) ?? otherwise;
        }
        finally
        {
            StringFree(error);
        }
    }
}

/// <summary>The library's <c>HoieDbSettings</c>, field for field.</summary>
[StructLayout(LayoutKind.Sequential)]
internal struct OpenSettings
{
    public nuint Size;
    public ulong CacheMb;
    public int Sync;
    public ulong LockWaitMs;
    public long SlowMs;
    public int Plan;
    public IntPtr Archive;
    public ulong ArchiveEveryMs;
    public ulong ArchiveKeepMs;
}

internal sealed class DirectoryHandle : SafeHandle
{
    public DirectoryHandle()
        : base(IntPtr.Zero, ownsHandle: true)
    {
    }

    public override bool IsInvalid => handle == IntPtr.Zero;

    protected override bool ReleaseHandle()
    {
        Native.DirectoryFree(handle);
        return true;
    }
}

internal sealed class DatabaseHandle : SafeHandle
{
    public DatabaseHandle()
        : base(IntPtr.Zero, ownsHandle: true)
    {
    }

    public override bool IsInvalid => handle == IntPtr.Zero;

    protected override bool ReleaseHandle()
    {
        Native.DatabaseFree(handle);
        return true;
    }
}

internal sealed class ConnectionHandle : SafeHandle
{
    public ConnectionHandle()
        : base(IntPtr.Zero, ownsHandle: true)
    {
    }

    public override bool IsInvalid => handle == IntPtr.Zero;

    protected override bool ReleaseHandle()
    {
        Native.ConnectionFree(handle);
        return true;
    }
}
