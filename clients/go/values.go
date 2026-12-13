package database

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"reflect"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

// How Go values stand for the database's values:
//
//	Database    Written from                                  Read as
//	NULL        nil, or a nil pointer                         nil
//	bool        bool                                          bool
//	int         int, int8..int64, uint..uint64, *big.Int      int64
//	float       float64, float32                              float64
//	decimal     Decimal                                       Decimal
//	text        string                                        string
//	bytes       []byte                                        []byte
//	uuid        UUID                                          UUID
//	timestamp   time.Time, Timestamp                          time.Time, in UTC
//	date        Date                                          Date
//	json        JSON, or a map with string keys               JSON
//	list        a slice or an array of any of these           []any
//
// A pointer to any of these is written as what it points to. An integer
// that does not fit 64 signed bits is refused, as is text that is not
// UTF-8: before anything is sent, with an error that is not a *DbError.

// MaxScale is the most digits a decimal keeps after the point.
const MaxScale = 30

// ------------------------------------------------------------------ UUID

// UUID is a uuid, its 16 bytes in the order they are printed.
type UUID [16]byte

// ParseUUID reads a uuid written as 32 hexadecimal digits, with or
// without the four hyphens of the usual form.
func ParseUUID(text string) (UUID, error) {
	var u UUID
	plain := text
	if len(text) == 36 {
		if text[8] != '-' || text[13] != '-' || text[18] != '-' || text[23] != '-' {
			return u, fmt.Errorf("%q is not a uuid", text)
		}
		plain = text[0:8] + text[9:13] + text[14:18] + text[19:23] + text[24:]
	}
	if len(plain) != 32 {
		return u, fmt.Errorf("%q is not a uuid", text)
	}
	if _, err := hex.Decode(u[:], []byte(plain)); err != nil {
		return u, fmt.Errorf("%q is not a uuid", text)
	}
	return u, nil
}

// MustUUID is ParseUUID for a uuid written in the program: it panics if
// the text is not one.
func MustUUID(text string) UUID {
	u, err := ParseUUID(text)
	if err != nil {
		panic(err)
	}
	return u
}

// String is the usual form: 8-4-4-4-12 lower-case hexadecimal digits.
func (u UUID) String() string {
	h := hex.EncodeToString(u[:])
	return h[0:8] + "-" + h[8:12] + "-" + h[12:16] + "-" + h[16:20] + "-" + h[20:]
}

// --------------------------------------------------------------- Decimal

// Decimal is an exact decimal number as the database holds it: the
// mantissa, a signed 128-bit integer, divided by ten to the power of the
// scale. It keeps its scale: 5.00 is mantissa 500 and scale 2, which is
// not the same Decimal as 5, though the two compare equal (Cmp) in the
// database and here. The zero Decimal is 0.
type Decimal struct {
	hi    int64
	lo    uint64
	scale uint8
}

var (
	i128Max = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 127), big.NewInt(1))
	i128Min = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127))
	two64   = new(big.Int).Lsh(big.NewInt(1), 64)
)

// NewDecimal is mantissa / 10^scale. A scale over MaxScale is refused
// when the decimal is written.
func NewDecimal(mantissa int64, scale uint8) Decimal {
	hi := int64(0)
	if mantissa < 0 {
		hi = -1
	}
	return Decimal{hi: hi, lo: uint64(mantissa), scale: scale}
}

// DecimalFromBig is mantissa / 10^scale, for a mantissa of up to 127 bits
// and its sign, and a scale of at most MaxScale.
func DecimalFromBig(mantissa *big.Int, scale uint8) (Decimal, error) {
	if scale > MaxScale {
		return Decimal{}, fmt.Errorf("a decimal keeps at most %d digits after the point; this one has %d", MaxScale, scale)
	}
	if mantissa.Cmp(i128Max) > 0 || mantissa.Cmp(i128Min) <= 0 {
		return Decimal{}, fmt.Errorf("%s has more digits than a decimal can hold", mantissa)
	}
	return decimalOf(mantissa, scale), nil
}

// decimalOf splits a mantissa known to fit 128 bits.
func decimalOf(mantissa *big.Int, scale uint8) Decimal {
	m := new(big.Int).Set(mantissa)
	if m.Sign() < 0 {
		m.Add(m, new(big.Int).Lsh(two64, 64))
	}
	lo := new(big.Int).And(m, new(big.Int).Sub(two64, big.NewInt(1))).Uint64()
	hi := new(big.Int).Rsh(m, 64).Uint64()
	return Decimal{hi: int64(hi), lo: lo, scale: scale}
}

// ParseDecimal reads a decimal written as digits with an optional sign,
// point and exponent: "-12345.67", "0.000001", "1E+3". It is refused if
// it has more than MaxScale digits after the point, or more digits than
// 127 bits hold.
func ParseDecimal(text string) (Decimal, error) {
	bad := func(why string) (Decimal, error) {
		return Decimal{}, fmt.Errorf("%q %s", text, why)
	}
	s := text
	negative := false
	if s != "" && (s[0] == '-' || s[0] == '+') {
		negative = s[0] == '-'
		s = s[1:]
	}
	exponent := int64(0)
	if e := strings.IndexAny(s, "eE"); e >= 0 {
		power := s[e+1:]
		s = s[:e]
		digits := strings.TrimLeft(power, "+-")
		if digits == "" || strings.Trim(digits, "0123456789") != "" || len(power)-len(digits) > 1 {
			return bad("is not a decimal")
		}
		parsed, err := strconv.ParseInt(power, 10, 64)
		if err != nil {
			// Beyond what an int64 counts: far more digits than a
			// decimal holds, or than its scale allows.
			parsed = math.MaxInt64
			if power[0] == '-' {
				parsed = math.MinInt64
			}
		}
		exponent = parsed
	}
	whole, fraction, _ := strings.Cut(s, ".")
	digits := whole + fraction
	if digits == "" || strings.Trim(digits, "0123456789") != "" {
		return bad("is not a decimal")
	}
	// The scale is the digits after the point less the exponent. An
	// exponent past these bounds gives a scale over MaxScale, or for a
	// mantissa other than zero more digits than a decimal holds, as the
	// bound itself does: held to them, the subtraction cannot overflow.
	exponent = min(max(exponent, -100), int64(len(fraction))+100)
	scale := int64(len(fraction)) - exponent
	if scale > MaxScale {
		return bad(fmt.Sprintf("has more than %d digits after the point", MaxScale))
	}
	significant := strings.TrimLeft(digits, "0")
	if significant == "" {
		return Decimal{scale: uint8(max(scale, 0))}, nil
	}
	// 2^127 has 39 digits. Counted before the power of ten is made,
	// which for a large exponent takes long.
	if scale < 0 && int64(len(significant)) > 39+scale {
		return bad("has more digits than a decimal can hold")
	}
	if len(significant) > 39 {
		return bad("has more digits than a decimal can hold")
	}
	mantissa, _ := new(big.Int).SetString(significant, 10)
	if scale < 0 {
		mantissa.Mul(mantissa, new(big.Int).Exp(big.NewInt(10), big.NewInt(-scale), nil))
		scale = 0
	}
	if negative {
		mantissa.Neg(mantissa)
	}
	if mantissa.Cmp(i128Max) > 0 || mantissa.Cmp(i128Min) <= 0 {
		return bad("has more digits than a decimal can hold")
	}
	return decimalOf(mantissa, uint8(scale)), nil
}

// MustDecimal is ParseDecimal for a decimal written in the program: it
// panics if the text is not one.
func MustDecimal(text string) Decimal {
	d, err := ParseDecimal(text)
	if err != nil {
		panic(err)
	}
	return d
}

// Mantissa is the decimal's integer: the decimal is Mantissa / 10^Scale.
func (d Decimal) Mantissa() *big.Int {
	m := new(big.Int).Lsh(big.NewInt(d.hi), 64)
	return m.Add(m, new(big.Int).SetUint64(d.lo))
}

// Scale is the number of digits after the point.
func (d Decimal) Scale() uint8 { return d.scale }

// Rat is the decimal's exact value.
func (d Decimal) Rat() *big.Rat {
	return new(big.Rat).SetFrac(d.Mantissa(), new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(d.scale)), nil))
}

// Cmp compares two decimals by value: -1, 0 or +1. 5.00 and 5 are equal.
func (d Decimal) Cmp(other Decimal) int { return d.Rat().Cmp(other.Rat()) }

// String writes the decimal with all the digits of its scale: "5.00".
func (d Decimal) String() string {
	m := d.Mantissa()
	digits := new(big.Int).Abs(m).String()
	sign := ""
	if m.Sign() < 0 {
		sign = "-"
	}
	if d.scale == 0 {
		return sign + digits
	}
	scale := int(d.scale)
	if len(digits) <= scale {
		digits = strings.Repeat("0", scale-len(digits)+1) + digits
	}
	return sign + digits[:len(digits)-scale] + "." + digits[len(digits)-scale:]
}

// ------------------------------------------------------- times and dates

// Timestamp is a point in time as the database holds it: microseconds
// since 1970-01-01T00:00:00Z. A time.Time may be written in its place;
// this is for the raw number.
type Timestamp int64

// Time is the timestamp as a time.Time, in UTC. Every timestamp has one.
func (t Timestamp) Time() time.Time { return time.UnixMicro(int64(t)).UTC() }

// TimestampOf is the microsecond a time.Time falls in: a time between two
// microseconds is taken to the earlier. It is an error for a time more
// than about 292,000 years from 1970, which 64 bits of microseconds do
// not reach.
func TimestampOf(t time.Time) (Timestamp, error) {
	seconds, micros := t.Unix(), int64(t.Nanosecond()/1000)
	const most = math.MaxInt64 / 1_000_000
	if seconds >= 0 {
		if seconds > most || seconds*1_000_000 > math.MaxInt64-micros {
			return 0, fmt.Errorf("%v is beyond the microseconds a timestamp counts", t)
		}
		return Timestamp(seconds*1_000_000 + micros), nil
	}
	// Counted from the second after, so the product does not overflow
	// before the check.
	if seconds+1 < -most {
		return 0, fmt.Errorf("%v is beyond the microseconds a timestamp counts", t)
	}
	base, rest := (seconds+1)*1_000_000, micros-1_000_000
	if base < math.MinInt64-rest {
		return 0, fmt.Errorf("%v is beyond the microseconds a timestamp counts", t)
	}
	return Timestamp(base + rest), nil
}

// Date is a calendar day as the database holds it: days since
// 1970-01-01. The database holds days that fit 32 signed bits; a Date
// beyond them is refused when written.
type Date int64

// NewDate is the day of that year, month and day.
func NewDate(year int, month time.Month, day int) Date {
	return DateOf(time.Date(year, month, day, 0, 0, 0, 0, time.UTC))
}

// DateOf is the calendar day a time.Time falls on, where it is: its own
// location's day, not UTC's.
func DateOf(t time.Time) Date {
	y, m, d := t.Date()
	seconds := time.Date(y, m, d, 0, 0, 0, 0, time.UTC).Unix()
	days := seconds / 86_400
	if seconds%86_400 < 0 {
		days--
	}
	return Date(days)
}

// Time is midnight UTC at the start of the day.
func (d Date) Time() time.Time { return time.Unix(int64(d)*86_400, 0).UTC() }

// String is the day as YYYY-MM-DD.
func (d Date) String() string { return d.Time().Format("2006-01-02") }

// ------------------------------------------------------------------ JSON

// JSON is a JSON text, stored as JSON. Read back, it is the text the
// database stores: compact, and with object keys ordered by length, then
// by bytes, as Postgres' jsonb orders them. Decode parses it.
type JSON string

// JSONOf is the JSON text of a Go value, as encoding/json writes it but
// compact and without escaping <, > and &. Text in the value that is not
// UTF-8 is refused, where encoding/json would replace it.
func JSONOf(value any) (JSON, error) {
	text, err := compactJSON(value)
	return JSON(text), err
}

// Decode parses the text into a Go value, as json.Unmarshal does.
func (j JSON) Decode(into any) error { return json.Unmarshal([]byte(j), into) }

// checkJSON refuses what the server would not keep as it was given: text
// that is not JSON or not UTF-8, and an integer beyond the 64-bit ones
// the server keeps exactly (-2^63 to 2^64-1), which it would read as a
// float.
func checkJSON(text string) error {
	if !utf8.ValidString(text) {
		return errors.New("JSON that is not UTF-8")
	}
	if !json.Valid([]byte(text)) {
		return fmt.Errorf("%.40q is not JSON", text)
	}
	decoder := json.NewDecoder(strings.NewReader(text))
	decoder.UseNumber()
	for {
		token, err := decoder.Token()
		if err == io.EOF {
			return nil
		}
		if err != nil {
			return err
		}
		number, ok := token.(json.Number)
		if !ok || strings.ContainsAny(string(number), ".eE") {
			continue
		}
		if _, err := strconv.ParseInt(string(number), 10, 64); err == nil {
			continue
		}
		if _, err := strconv.ParseUint(string(number), 10, 64); err == nil {
			continue
		}
		return fmt.Errorf("%s in JSON is beyond the 64-bit integers the database keeps exactly; write it as a float for the nearest float", number)
	}
}

// compactJSON is the JSON text of a Go value, as this client writes one.
func compactJSON(value any) (string, error) {
	var out bytes.Buffer
	encoder := json.NewEncoder(&out)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return "", err
	}
	// Encode has refused a value that holds itself, so the walk ends.
	if err := utf8Strings(reflect.ValueOf(value)); err != nil {
		return "", err
	}
	return strings.TrimSuffix(out.String(), "\n"), nil
}

// utf8Strings refuses a string, among what encoding/json writes of a
// value, that is not UTF-8.
func utf8Strings(v reflect.Value) error {
	switch v.Kind() {
	case reflect.String:
		if !utf8.ValidString(v.String()) {
			return fmt.Errorf("%q in JSON is not UTF-8", v.String())
		}
	case reflect.Pointer, reflect.Interface:
		if !v.IsNil() {
			return utf8Strings(v.Elem())
		}
	case reflect.Slice, reflect.Array:
		if v.Type().Elem().Kind() == reflect.Uint8 {
			return nil // written as base64
		}
		for i := range v.Len() {
			if err := utf8Strings(v.Index(i)); err != nil {
				return err
			}
		}
	case reflect.Map:
		for iter := v.MapRange(); iter.Next(); {
			if err := utf8Strings(iter.Key()); err != nil {
				return err
			}
			if err := utf8Strings(iter.Value()); err != nil {
				return err
			}
		}
	case reflect.Struct:
		for i := range v.NumField() {
			if v.Type().Field(i).IsExported() {
				if err := utf8Strings(v.Field(i)); err != nil {
					return err
				}
			}
		}
	}
	return nil
}
