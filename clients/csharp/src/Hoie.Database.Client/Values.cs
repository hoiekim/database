// How .NET values stand for the database's values.
//
// | Database  | Written as                                          | Read as        |
// |-----------|-----------------------------------------------------|----------------|
// | NULL      | null                                                | null           |
// | bool      | bool                                                | bool           |
// | int       | long, int, short, byte and the other integer types  | long           |
// | float     | double, float                                       | double         |
// | decimal   | DbDecimal, decimal                                  | DbDecimal      |
// | text      | string, char                                        | string         |
// | bytes     | byte[], Memory<byte>, ArraySegment<byte>            | byte[]         |
// | uuid      | Guid                                                | Guid           |
// | timestamp | Timestamp, DateTime, DateTimeOffset                 | Timestamp      |
// | date      | CalendarDate, DateOnly                              | CalendarDate   |
// | json      | Json, JsonElement, JsonNode, a dictionary           | Json           |
// | list      | any other sequence: an array, a List<T>             | object?[]      |
//
// What is read back is always one of the types in the last column, and
// those are also what a value is held as once written into a request.

using System;
using System.Buffers.Binary;
using System.Collections;
using System.Globalization;
using System.Linq;
using System.Numerics;
using System.Text;
using System.Text.Encodings.Web;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;

namespace Hoie.Database.Client;

/// <summary>
/// An exact decimal number: <c>Mantissa / 10^Scale</c>. Sums of money come
/// out to the cent, which a double does not promise, and digits a
/// <see cref="decimal"/> cannot hold are kept.
/// </summary>
public readonly struct DbDecimal : IEquatable<DbDecimal>
{
    /// <summary>The most digits a decimal keeps after the point.</summary>
    public const int MaxScale = 30;

    /// <summary>The most digits of a decimal read from text that are kept in all.</summary>
    private const int MaxDigits = 37;

    public DbDecimal(Int128 mantissa, int scale = 0)
    {
        if (scale < 0 || scale > MaxScale)
        {
            throw new ArgumentOutOfRangeException(nameof(scale), $"a decimal keeps 0 to {MaxScale} digits after the point");
        }
        if (mantissa == Int128.MinValue)
        {
            throw new ArgumentOutOfRangeException(nameof(mantissa), "a decimal's digits must fit 127 bits");
        }
        Mantissa = mantissa;
        Scale = (byte)scale;
    }

    public Int128 Mantissa { get; }

    /// <summary>How many of the mantissa's digits follow the point.</summary>
    public byte Scale { get; }

    /// <summary>
    /// Reads <c>-12.34</c>, <c>.5</c>, <c>1e3</c>, <c>2.5E-4</c> as the server
    /// does: digits after the point beyond what can be kept are rounded
    /// away, halves away from zero. Text that is not a number is a
    /// <see cref="FormatException"/>; a number beyond what a decimal holds is
    /// an <see cref="OverflowException"/>.
    /// </summary>
    public static DbDecimal Parse(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        string s = text.Trim();
        FormatException NotANumber() => new($"not a decimal number: \"{text}\"");
        OverflowException TooLarge() => new($"{s} is beyond what a decimal holds");

        string number = s;
        long exponent = 0;
        int e = s.IndexOfAny(['e', 'E']);
        if (e >= 0)
        {
            number = s[..e];
            string digits = s[(e + 1)..];
            string unsigned = digits.StartsWith('+') || digits.StartsWith('-') ? digits[1..] : digits;
            if (unsigned.Length == 0 || !IsDigits(unsigned))
            {
                throw NotANumber();
            }
            if (!int.TryParse(digits, NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture, out int parsed))
            {
                throw TooLarge();
            }
            exponent = parsed;
        }
        bool negative = false;
        if (number.StartsWith('-') || number.StartsWith('+'))
        {
            negative = number[0] == '-';
            number = number[1..];
        }
        int point = number.IndexOf('.');
        string whole = point < 0 ? number : number[..point];
        string fraction = point < 0 ? "" : number[(point + 1)..];
        if (whole.Length == 0 && fraction.Length == 0)
        {
            throw NotANumber();
        }
        if (!IsDigits(whole) || !IsDigits(fraction))
        {
            throw NotANumber();
        }

        // Room after the point: 37 digits in all, at most MaxScale of them there.
        int significant = whole.TrimStart('0').Length;
        int room = Math.Min(Math.Max(0, MaxDigits - significant), MaxScale);
        bool roundUp = false;
        if (fraction.Length > room)
        {
            roundUp = fraction[room] >= '5';
            fraction = fraction[..room];
        }
        Int128 mantissa = 0;
        try
        {
            foreach (char c in whole + fraction)
            {
                mantissa = checked(mantissa * 10 + (c - '0'));
            }
            if (roundUp)
            {
                mantissa = checked(mantissa + 1);
            }
        }
        catch (OverflowException)
        {
            throw TooLarge();
        }

        long scale = fraction.Length - exponent;
        if (scale < 0)
        {
            // 10^38 is the largest power of ten 127 bits hold.
            if (-scale > 38)
            {
                throw TooLarge();
            }
            try
            {
                mantissa = checked(mantissa * Pow10((int)-scale));
            }
            catch (OverflowException)
            {
                throw TooLarge();
            }
            scale = 0;
        }
        if (scale > byte.MaxValue)
        {
            throw TooLarge();
        }
        if (negative)
        {
            mantissa = -mantissa;
        }
        if (scale > MaxScale)
        {
            return new DbDecimal(RoundAway(mantissa, (int)scale - MaxScale), MaxScale);
        }
        return new DbDecimal(mantissa, (int)scale);
    }

    private static bool IsDigits(string text)
    {
        foreach (char c in text)
        {
            if (c is < '0' or > '9')
            {
                return false;
            }
        }
        return true;
    }

    /// <summary>10^n for n from 0 to 38.</summary>
    private static Int128 Pow10(int n)
    {
        Int128 p = 1;
        for (int i = 0; i < n; i++)
        {
            p *= 10;
        }
        return p;
    }

    /// <summary><paramref name="m"/> with <paramref name="drop"/> digits rounded off, halves away from zero.</summary>
    private static Int128 RoundAway(Int128 m, int drop)
    {
        if (drop > 38)
        {
            return 0;
        }
        Int128 d = Pow10(drop);
        Int128 q = m / d;
        Int128 r = Int128.Abs(m % d);
        // r * 2 >= d, written so that neither side can overflow.
        return r >= d - r ? q + Int128.Sign(m) : q;
    }

    /// <summary>The same number without zeros at the end of the fraction: 1.500 becomes 1.5.</summary>
    public DbDecimal Trimmed()
    {
        Int128 m = Mantissa;
        int scale = Scale;
        while (scale > 0 && m % 10 == 0)
        {
            m /= 10;
            scale--;
        }
        return new DbDecimal(m, scale);
    }

    /// <summary>Whether the two are the same number, whatever their scales: 1.50 equals 1.5.</summary>
    public bool Equals(DbDecimal other)
    {
        DbDecimal a = Trimmed();
        DbDecimal b = other.Trimmed();
        return a.Mantissa == b.Mantissa && a.Scale == b.Scale;
    }

    public override bool Equals(object? obj) => obj is DbDecimal other && Equals(other);

    public override int GetHashCode()
    {
        DbDecimal t = Trimmed();
        return HashCode.Combine(t.Mantissa, t.Scale);
    }

    public static bool operator ==(DbDecimal left, DbDecimal right) => left.Equals(right);

    public static bool operator !=(DbDecimal left, DbDecimal right) => !left.Equals(right);

    /// <summary>Every digit, with exactly <see cref="Scale"/> of them after the point.</summary>
    public override string ToString()
    {
        bool negative = Mantissa < 0;
        string digits = Int128.Abs(Mantissa).ToString(CultureInfo.InvariantCulture).PadLeft(Scale + 1, '0');
        string sign = negative ? "-" : "";
        if (Scale == 0)
        {
            return sign + digits;
        }
        return $"{sign}{digits[..^Scale]}.{digits[^Scale..]}";
    }

    /// <summary>The nearest double: for display and arithmetic that need not be exact.</summary>
    public double ToDouble() => double.Parse(ToString(), CultureInfo.InvariantCulture);

    /// <summary>A <see cref="decimal"/>, which every one of them is exactly.</summary>
    public static implicit operator DbDecimal(decimal value)
    {
        Span<int> bits = stackalloc int[4];
        decimal.GetBits(value, bits);
        Int128 mantissa = ((Int128)(uint)bits[2] << 64) | ((Int128)(uint)bits[1] << 32) | (uint)bits[0];
        int scale = (bits[3] >> 16) & 0xff;
        return new DbDecimal(bits[3] < 0 ? -mantissa : mantissa, scale);
    }

    /// <summary>
    /// The nearest <see cref="decimal"/>: digits after the point that a
    /// decimal cannot hold are rounded off, halves away from zero. It holds
    /// none past the 28th, and no more than fit in its 96 bits with the
    /// digits before the point: 10.0000000000000000000000000000 is 10. An
    /// <see cref="OverflowException"/> when the number is beyond what a
    /// decimal holds.
    /// </summary>
    public static explicit operator decimal(DbDecimal value)
    {
        // As many digits after the point as fit, rounded once from the
        // number itself, so that no digit is rounded twice.
        for (int keep = Math.Min((int)value.Scale, 28); keep >= 0; keep--)
        {
            Int128 m = keep == value.Scale ? value.Mantissa : RoundAway(value.Mantissa, value.Scale - keep);
            Int128 magnitude = Int128.Abs(m);
            if (magnitude >> 96 == 0)
            {
                return new decimal((int)(uint)(magnitude & uint.MaxValue), (int)(uint)((magnitude >> 32) & uint.MaxValue), (int)(uint)((magnitude >> 64) & uint.MaxValue), m < 0, (byte)keep);
            }
        }
        throw new OverflowException($"{value} is beyond what a decimal holds");
    }
}

/// <summary>
/// A point in time as the database holds it: microseconds since
/// 1970-01-01T00:00:00Z. A <see cref="DateTime"/> holds a narrower span of
/// years; this holds every timestamp the database can.
/// </summary>
public readonly struct Timestamp : IEquatable<Timestamp>, IComparable<Timestamp>
{
    internal const long DayMicros = 86_400_000_000;

    public Timestamp(long micros) => Micros = micros;

    public long Micros { get; }

    /// <summary>
    /// The microsecond a <see cref="DateTime"/> falls in. One of kind
    /// <see cref="DateTimeKind.Local"/> is converted to UTC; one of kind
    /// <see cref="DateTimeKind.Unspecified"/> is taken to be UTC already.
    /// </summary>
    public static Timestamp FromDateTime(DateTime time)
    {
        DateTime utc = time.Kind == DateTimeKind.Local ? time.ToUniversalTime() : time;
        return new Timestamp(FloorDiv(utc.Ticks - DateTime.UnixEpoch.Ticks, 10));
    }

    public static Timestamp FromDateTimeOffset(DateTimeOffset time) =>
        new(FloorDiv(time.UtcTicks - DateTime.UnixEpoch.Ticks, 10));

    public static Timestamp Now => FromDateTimeOffset(DateTimeOffset.UtcNow);

    /// <summary>The instant in UTC. An <see cref="ArgumentOutOfRangeException"/> beyond the years a DateTime holds.</summary>
    public DateTime ToDateTime()
    {
        Int128 ticks = (Int128)DateTime.UnixEpoch.Ticks + (Int128)Micros * 10;
        if (ticks < DateTime.MinValue.Ticks || ticks > DateTime.MaxValue.Ticks)
        {
            throw new ArgumentOutOfRangeException(nameof(Micros), $"{this} is beyond the years a DateTime holds");
        }
        return new DateTime((long)ticks, DateTimeKind.Utc);
    }

    public DateTimeOffset ToDateTimeOffset() => new(ToDateTime());

    private static long FloorDiv(long a, long b) => a / b - (a % b < 0 ? 1 : 0);

    /// <summary>
    /// RFC 3339 in UTC with six fraction digits, <c>2026-03-05T10:20:30.123456Z</c>,
    /// as the server prints it: also for years before 1 and after 9999.
    /// </summary>
    public override string ToString()
    {
        long days = FloorDiv(Micros, DayMicros);
        long rest = Micros - days * DayMicros;
        long secs = rest / 1_000_000;
        long fraction = rest % 1_000_000;
        return string.Create(CultureInfo.InvariantCulture, $"{CalendarDate.FormatDay(days)}T{secs / 3600:D2}:{secs / 60 % 60:D2}:{secs % 60:D2}.{fraction:D6}Z");
    }

    public bool Equals(Timestamp other) => Micros == other.Micros;

    public override bool Equals(object? obj) => obj is Timestamp other && Equals(other);

    public override int GetHashCode() => Micros.GetHashCode();

    public int CompareTo(Timestamp other) => Micros.CompareTo(other.Micros);

    public static bool operator ==(Timestamp left, Timestamp right) => left.Equals(right);

    public static bool operator !=(Timestamp left, Timestamp right) => !left.Equals(right);
}

/// <summary>A calendar day as the database holds it: days since 1970-01-01, proleptic Gregorian.</summary>
public readonly struct CalendarDate : IEquatable<CalendarDate>, IComparable<CalendarDate>
{
    public CalendarDate(int days) => Days = days;

    public int Days { get; }

    /// <summary>A day of the calendar. An <see cref="ArgumentOutOfRangeException"/> for one that does not exist, such as 30 February.</summary>
    public static CalendarDate FromYmd(int year, int month, int day)
    {
        if (month < 1 || month > 12 || day < 1 || day > DaysInMonth(year, month))
        {
            throw new ArgumentOutOfRangeException(nameof(day), $"there is no day {year}-{month}-{day}");
        }
        long days = DaysFromCivil(year, month, day);
        if (days < int.MinValue || days > int.MaxValue)
        {
            throw new ArgumentOutOfRangeException(nameof(year), "a date is a signed 32-bit count of days");
        }
        return new CalendarDate((int)days);
    }

    /// <summary>Reads <c>YYYY-MM-DD</c>.</summary>
    public static CalendarDate Parse(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        if (text.Length != 10 || text[4] != '-' || text[7] != '-' || !AllDigits(text, 0, 4) || !AllDigits(text, 5, 2) || !AllDigits(text, 8, 2))
        {
            throw new FormatException($"not a date: \"{text}\"");
        }
        return FromYmd(int.Parse(text.AsSpan(0, 4), CultureInfo.InvariantCulture), int.Parse(text.AsSpan(5, 2), CultureInfo.InvariantCulture), int.Parse(text.AsSpan(8, 2), CultureInfo.InvariantCulture));
    }

    private static bool AllDigits(string text, int start, int length)
    {
        for (int i = start; i < start + length; i++)
        {
            if (text[i] is < '0' or > '9')
            {
                return false;
            }
        }
        return true;
    }

    public static CalendarDate FromDateOnly(DateOnly date) => FromYmd(date.Year, date.Month, date.Day);

    /// <summary>An <see cref="ArgumentOutOfRangeException"/> outside the years 1 to 9999.</summary>
    public DateOnly ToDateOnly()
    {
        (int year, int month, int day) = Ymd();
        return new DateOnly(year, month, day);
    }

    public (int Year, int Month, int Day) Ymd()
    {
        (long year, int month, int day) = CivilFromDays(Days);
        return ((int)year, month, day);
    }

    /// <summary><c>YYYY-MM-DD</c>, as the server prints it.</summary>
    public override string ToString() => FormatDay(Days);

    public bool Equals(CalendarDate other) => Days == other.Days;

    public override bool Equals(object? obj) => obj is CalendarDate other && Equals(other);

    public override int GetHashCode() => Days;

    public int CompareTo(CalendarDate other) => Days.CompareTo(other.Days);

    public static bool operator ==(CalendarDate left, CalendarDate right) => left.Equals(right);

    public static bool operator !=(CalendarDate left, CalendarDate right) => !left.Equals(right);

    private static int DaysInMonth(int year, int month)
    {
        bool leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        return month == 2 ? (leap ? 29 : 28) : month is 4 or 6 or 9 or 11 ? 30 : 31;
    }

    private static long FloorDiv(long a, long b) => a / b - (a % b < 0 ? 1 : 0);

    /// <summary>Howard Hinnant's <c>days_from_civil</c>.</summary>
    private static long DaysFromCivil(long year, int month, int day)
    {
        long y = month <= 2 ? year - 1 : year;
        long era = FloorDiv(y, 400);
        long yoe = y - era * 400;
        long doy = (153 * (month > 2 ? month - 3 : month + 9) + 2) / 5 + day - 1;
        long doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        return era * 146_097 + doe - 719_468;
    }

    /// <summary>Howard Hinnant's <c>civil_from_days</c>, as <c>protocol/src/time.rs</c> has it.</summary>
    private static (long Year, int Month, int Day) CivilFromDays(long days)
    {
        long z = days + 719_468;
        long era = FloorDiv(z, 146_097);
        long doe = z - era * 146_097;
        long yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        long doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        long mp = (5 * doy + 2) / 153;
        int day = (int)(doy - (153 * mp + 2) / 5 + 1);
        int month = (int)(mp < 10 ? mp + 3 : mp - 9);
        return (yoe + era * 400 + (month <= 2 ? 1 : 0), month, day);
    }

    /// <summary><c>YYYY-MM-DD</c> as Rust's <c>{:04}</c> writes the year: <c>-007</c>, <c>10000</c>.</summary>
    internal static string FormatDay(long days)
    {
        (long y, int m, int d) = CivilFromDays(days);
        string year = y < 0 ? "-" + (-y).ToString("D3", CultureInfo.InvariantCulture) : y.ToString("D4", CultureInfo.InvariantCulture);
        return string.Create(CultureInfo.InvariantCulture, $"{year}-{m:D2}-{d:D2}");
    }
}

/// <summary>
/// A JSON value, held as its text. <see cref="Of"/> serializes any .NET
/// value; <see cref="Parse"/> takes text that is JSON already. A JSON value
/// read from the server is one of these: <see cref="Deserialize{T}"/> or
/// <see cref="Element"/> reads it.
/// </summary>
public sealed class Json : IEquatable<Json>
{
    /// <summary>
    /// How deep JSON is read and written here: further than the server's
    /// limit of 100 levels, so that the server's error, not one of this
    /// client's, says what is too deep.
    /// </summary>
    internal const int MaxNesting = 1000;

    private static readonly JsonDocumentOptions DocumentOptions = new() { MaxDepth = MaxNesting };

    /// <summary>
    /// Compact, escaping little beyond what JSON needs, and refusing half
    /// of a surrogate pair in a string or a name where the serializer alone
    /// would write U+FFFD in its place.
    /// </summary>
    public static readonly JsonSerializerOptions SerializerOptions = new()
    {
        MaxDepth = MaxNesting,
        Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
        Converters = { new WholeText() },
    };

    /// <summary>Writes a string or a name as it is, or refuses it if UTF-8 has no form for it.</summary>
    private sealed class WholeText : JsonConverter<string>
    {
        public override string? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => reader.GetString();

        public override void Write(Utf8JsonWriter writer, string value, JsonSerializerOptions options) =>
            writer.WriteStringValue(Values.CheckText(value));

        public override string ReadAsPropertyName(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => reader.GetString()!;

        public override void WriteAsPropertyName(Utf8JsonWriter writer, string value, JsonSerializerOptions options) =>
            writer.WritePropertyName(Values.CheckText(value));
    }

    private static JsonSerializerOptions WithWholeText(JsonSerializerOptions options)
    {
        if (options.Converters.OfType<WholeText>().Any())
        {
            return options;
        }
        var copy = new JsonSerializerOptions(options);
        copy.Converters.Insert(0, new WholeText());
        return copy;
    }

    private static void CheckNode(JsonNode? node)
    {
        switch (node)
        {
            case JsonObject obj:
                foreach (var (name, item) in obj)
                {
                    Values.CheckText(name);
                    CheckNode(item);
                }
                break;
            case JsonArray array:
                foreach (JsonNode? item in array)
                {
                    CheckNode(item);
                }
                break;
            case JsonValue value when value.TryGetValue(out string? text):
                Values.CheckText(text);
                break;
        }
    }

    private Json(string text) => Text = text;

    /// <summary>The JSON text, as written or as read.</summary>
    public string Text { get; }

    /// <summary>Takes text that is JSON. A <see cref="FormatException"/> for text that is not.</summary>
    public static Json Parse(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        if (!IsJson(text))
        {
            throw new FormatException("not JSON text");
        }
        return new Json(text);
    }

    /// <summary>A value serialized as JSON: <c>Json.Of(new[] { 1, 2 })</c>, <c>Json.Of("text")</c>, <c>Json.Of(record)</c>.</summary>
    public static Json Of<T>(T value, JsonSerializerOptions? options = null)
    {
        string text = value switch
        {
            Json json => json.Text,
            JsonElement element => element.GetRawText(),
            JsonDocument document => document.RootElement.GetRawText(),
            JsonNode node => NodeText(node, options ?? SerializerOptions),
            _ => JsonSerializer.Serialize(value, options is null ? SerializerOptions : WithWholeText(options)),
        };
        // A serializer writes half a surrogate pair in a name as an escape,
        // which is not text either: refused here, as in a string value.
        if (Values.HasLoneSurrogate(text) || HasLoneSurrogateEscape(text))
        {
            throw new ArgumentException("the value holds half of a surrogate pair, which is not text", nameof(value));
        }
        return Parse(text);
    }

    private static string NodeText(JsonNode node, JsonSerializerOptions options)
    {
        CheckNode(node);
        return node.ToJsonString(options);
    }

    /// <summary>Whether JSON text escapes half of a surrogate pair (<c>"\ud800"</c>), which the server refuses.</summary>
    private static bool HasLoneSurrogateEscape(string text)
    {
        bool pending = false;
        for (int i = 0; i < text.Length; i++)
        {
            if (text[i] != '\\' || i + 1 >= text.Length)
            {
                if (pending)
                {
                    return true;
                }
                continue;
            }
            if (text[i + 1] != 'u' || i + 5 >= text.Length || !ushort.TryParse(text.AsSpan(i + 2, 4), NumberStyles.AllowHexSpecifier, CultureInfo.InvariantCulture, out ushort unit))
            {
                if (pending)
                {
                    return true;
                }
                i++;
                continue;
            }
            char c = (char)unit;
            if (pending != char.IsLowSurrogate(c))
            {
                return true;
            }
            pending = char.IsHighSurrogate(c);
            i += 5;
        }
        return pending;
    }

    /// <summary>Text already known to be JSON.</summary>
    internal static Json Checked(string text) => new(text);

    internal static bool IsJson(string text)
    {
        if (Values.HasLoneSurrogate(text) || HasLoneSurrogateEscape(text))
        {
            return false;
        }
        try
        {
            using JsonDocument document = JsonDocument.Parse(text, DocumentOptions);
            return true;
        }
        catch (JsonException)
        {
            return false;
        }
    }

    /// <summary>The value, parsed.</summary>
    public JsonElement Element
    {
        get
        {
            using JsonDocument document = JsonDocument.Parse(Text, DocumentOptions);
            return document.RootElement.Clone();
        }
    }

    /// <summary>The value as a .NET type, read by <see cref="JsonSerializer"/>.</summary>
    public T? Deserialize<T>(JsonSerializerOptions? options = null) => JsonSerializer.Deserialize<T>(Text, options ?? SerializerOptions);

    /// <summary>The same text. Two texts of one value spelled differently are not equal.</summary>
    public bool Equals(Json? other) => other is not null && Text == other.Text;

    public override bool Equals(object? obj) => obj is Json other && Equals(other);

    public override int GetHashCode() => Text.GetHashCode(StringComparison.Ordinal);

    public override string ToString() => Text;
}

/// <summary>Going from .NET values to the ones a request holds.</summary>
public static class Values
{
    /// <summary>Text as the wire carries it; invalid UTF-16 is an error rather than a replacement character.</summary>
    internal static readonly UTF8Encoding Utf8 = new(encoderShouldEmitUTF8Identifier: false, throwOnInvalidBytes: true);

    /// <summary>Whether the text holds half of a surrogate pair, which UTF-8 has no form for.</summary>
    internal static bool HasLoneSurrogate(string text)
    {
        for (int i = 0; i < text.Length; i++)
        {
            char c = text[i];
            if (char.IsHighSurrogate(c) && i + 1 < text.Length && char.IsLowSurrogate(text[i + 1]))
            {
                i++;
            }
            else if (char.IsSurrogate(c))
            {
                return true;
            }
        }
        return false;
    }

    internal static string CheckText(string text) =>
        HasLoneSurrogate(text) ? throw new ArgumentException($"\"{text}\" holds half of a surrogate pair, which is not text") : text;

    private static ArgumentOutOfRangeException NotAnInt(object value) =>
        new(nameof(value), $"{value} does not fit the database's 64-bit integers");

    /// <summary>
    /// The form a value takes in a request: one of null, bool, long,
    /// double, <see cref="DbDecimal"/>, string, byte[], Guid,
    /// <see cref="Timestamp"/>, <see cref="CalendarDate"/>, <see cref="Json"/>,
    /// or an object?[] of these. An <see cref="ArgumentException"/> for a value
    /// the database has no kind for.
    /// </summary>
    public static object? ToWire(object? value)
    {
        switch (value)
        {
            case null:
                return null;
            case bool b:
                return b;
            case long l:
                return l;
            case int i:
                return (long)i;
            case short s:
                return (long)s;
            case sbyte sb:
                return (long)sb;
            case byte by:
                return (long)by;
            case ushort us:
                return (long)us;
            case uint ui:
                return (long)ui;
            case ulong ul:
                return ul <= long.MaxValue ? (long)ul : throw NotAnInt(ul);
            case Int128 i128:
                return i128 >= long.MinValue && i128 <= long.MaxValue ? (long)i128 : throw NotAnInt(i128);
            case UInt128 u128:
                return u128 <= long.MaxValue ? (long)u128 : throw NotAnInt(u128);
            case BigInteger big:
                return big >= long.MinValue && big <= long.MaxValue ? (long)big : throw NotAnInt(big);
            case double d:
                return d;
            case float f:
                return (double)f;
            case DbDecimal dd:
                return dd;
            case decimal m:
                return (DbDecimal)m;
            case string text:
                return CheckText(text);
            case char c:
                return CheckText(c.ToString());
            case byte[] bytes:
                return bytes.Clone();
            case ReadOnlyMemory<byte> memory:
                return memory.ToArray();
            case Memory<byte> memory:
                return memory.ToArray();
            case ArraySegment<byte> segment:
                return segment.ToArray();
            case Guid g:
                return g;
            case Timestamp t:
                return t;
            case DateTime dt:
                return Timestamp.FromDateTime(dt);
            case DateTimeOffset dto:
                return Timestamp.FromDateTimeOffset(dto);
            case CalendarDate date:
                return date;
            case DateOnly dateOnly:
                return CalendarDate.FromDateOnly(dateOnly);
            case Json json:
                return json;
            case JsonElement or JsonDocument or JsonNode or IDictionary:
                return Json.Of(value);
            case Query or Order or KeyRange or Expr:
                throw new ArgumentException($"a {value.GetType().Name} is not a value; wrap a query in Scalar(), Exists() or ListOf()", nameof(value));
            case IEnumerable items:
                {
                    var list = new System.Collections.Generic.List<object?>();
                    foreach (object? item in items)
                    {
                        list.Add(ToWire(item));
                    }
                    return list.ToArray();
                }
            default:
                throw new ArgumentException($"the database has no value for a {value.GetType().Name}; wrap it in Json.Of() to store it as JSON", nameof(value));
        }
    }

    /// <summary>The 16 bytes of a uuid in the order it is printed, as the wire carries them.</summary>
    internal static byte[] UuidBytes(Guid g)
    {
        byte[] bytes = new byte[16];
        g.TryWriteBytes(bytes, bigEndian: true, out _);
        return bytes;
    }

    internal static Guid UuidFrom(ReadOnlySpan<byte> bytes) => new(bytes, bigEndian: true);

    internal static ulong Zigzag(long v) => (ulong)((v << 1) ^ (v >> 63));

    internal static long Unzigzag(ulong v) => (long)(v >> 1) ^ -(long)(v & 1);

    internal static Int128 ReadI128(ReadOnlySpan<byte> bytes) => BinaryPrimitives.ReadInt128LittleEndian(bytes);
}
