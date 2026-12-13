// A small JSON reader and writer for the tests, which read the golden
// vectors from protocol/fixtures/vectors.json and describe messages in
// the same form to compare with them.
//
// Numbers are kept as their text: the vectors write every number that
// must be exact (a 64-bit integer, a float's bits) as a string, and the
// small ones they write as numbers compare as written.

#ifndef HOIE_DATABASE_TESTS_JSON_HPP
#define HOIE_DATABASE_TESTS_JSON_HPP

#include <cctype>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <fstream>
#include <map>
#include <memory>
#include <sstream>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

namespace tjson {

/// One JSON value.
class Node {
public:
    enum class Kind { Null, Bool, Number, String, Array, Object };

    Node() = default;
    Node(std::nullptr_t) {}
    Node(bool b) : kind_(Kind::Bool), flag_(b) {}
    Node(int n) : kind_(Kind::Number), text_(std::to_string(n)) {}
    Node(const char* s) : kind_(Kind::String), text_(s) {}
    Node(std::string s) : kind_(Kind::String), text_(std::move(s)) {}

    static Node number(std::string text) {
        Node n;
        n.kind_ = Kind::Number;
        n.text_ = std::move(text);
        return n;
    }
    static Node array(std::vector<Node> items = {}) {
        Node n;
        n.kind_ = Kind::Array;
        n.items_ = std::move(items);
        return n;
    }
    static Node object(std::map<std::string, Node> members = {}) {
        Node n;
        n.kind_ = Kind::Object;
        n.members_ = std::move(members);
        return n;
    }

    Kind kind() const { return kind_; }
    bool is_null() const { return kind_ == Kind::Null; }
    bool boolean() const {
        expect(Kind::Bool);
        return flag_;
    }
    /// A string's text, or a number's digits.
    const std::string& text() const {
        if (kind_ != Kind::String && kind_ != Kind::Number) throw std::logic_error("not a string or a number: " + dump());
        return text_;
    }
    long long integer() const { return std::stoll(text()); }
    unsigned long long unsigned_integer() const { return std::stoull(text()); }
    const std::vector<Node>& items() const {
        expect(Kind::Array);
        return items_;
    }
    const std::map<std::string, Node>& members() const {
        expect(Kind::Object);
        return members_;
    }
    bool has(const std::string& key) const { return members().count(key) != 0; }
    const Node& operator[](const std::string& key) const {
        auto at = members().find(key);
        if (at == members_.end()) throw std::logic_error("no member \"" + key + "\" in " + dump());
        return at->second;
    }
    void set(const std::string& key, Node value) {
        expect(Kind::Object);
        members_[key] = std::move(value);
    }
    void push(Node value) {
        expect(Kind::Array);
        items_.push_back(std::move(value));
    }

    friend bool operator==(const Node& a, const Node& b) {
        if (a.kind_ != b.kind_) return false;
        switch (a.kind_) {
            case Kind::Null: return true;
            case Kind::Bool: return a.flag_ == b.flag_;
            case Kind::Number:
            case Kind::String: return a.text_ == b.text_;
            case Kind::Array: return a.items_ == b.items_;
            case Kind::Object: return a.members_ == b.members_;
        }
        return false;
    }
    friend bool operator!=(const Node& a, const Node& b) { return !(a == b); }

    /// The value as compact JSON text, members in key order.
    std::string dump() const {
        std::string out;
        write(out);
        return out;
    }

    friend std::ostream& operator<<(std::ostream& out, const Node& n) { return out << n.dump(); }

private:
    void expect(Kind kind) const {
        if (kind_ != kind) throw std::logic_error("unexpected JSON: " + dump());
    }

    static void quote(std::string& out, const std::string& s) {
        out += '"';
        for (unsigned char c : s) {
            if (c == '"' || c == '\\') {
                out += '\\';
                out += static_cast<char>(c);
            } else if (c < 0x20) {
                char escape[8];
                std::snprintf(escape, sizeof escape, "\\u%04x", c);
                out += escape;
            } else {
                out += static_cast<char>(c);
            }
        }
        out += '"';
    }

    void write(std::string& out) const {
        switch (kind_) {
            case Kind::Null: out += "null"; break;
            case Kind::Bool: out += flag_ ? "true" : "false"; break;
            case Kind::Number: out += text_; break;
            case Kind::String: quote(out, text_); break;
            case Kind::Array:
                out += '[';
                for (std::size_t i = 0; i < items_.size(); ++i) {
                    if (i) out += ',';
                    items_[i].write(out);
                }
                out += ']';
                break;
            case Kind::Object: {
                out += '{';
                bool first = true;
                for (const auto& [key, value] : members_) {
                    if (!first) out += ',';
                    first = false;
                    quote(out, key);
                    out += ':';
                    value.write(out);
                }
                out += '}';
                break;
            }
        }
    }

    Kind kind_ = Kind::Null;
    bool flag_ = false;
    std::string text_;
    std::vector<Node> items_;
    std::map<std::string, Node> members_;
};

/// Reads JSON text; `std::runtime_error` for what is not JSON.
class Parser {
public:
    explicit Parser(const std::string& text) : s_(text) {}

    Node document() {
        Node n = value();
        space();
        if (pos_ != s_.size()) error("text after the value");
        return n;
    }

private:
    [[noreturn]] void error(const std::string& why) const { throw std::runtime_error("bad JSON at byte " + std::to_string(pos_) + ": " + why); }

    void space() {
        while (pos_ < s_.size() && (s_[pos_] == ' ' || s_[pos_] == '\n' || s_[pos_] == '\r' || s_[pos_] == '\t')) ++pos_;
    }

    bool literal(const char* word) {
        std::string w(word);
        if (s_.compare(pos_, w.size(), w) == 0) {
            pos_ += w.size();
            return true;
        }
        return false;
    }

    Node value() {
        space();
        if (pos_ >= s_.size()) error("the text ends early");
        char c = s_[pos_];
        if (c == '{') {
            ++pos_;
            Node n = Node::object();
            space();
            if (pos_ < s_.size() && s_[pos_] == '}') {
                ++pos_;
                return n;
            }
            for (;;) {
                space();
                if (pos_ >= s_.size() || s_[pos_] != '"') error("expected a key");
                std::string key = string();
                space();
                if (pos_ >= s_.size() || s_[pos_] != ':') error("expected ':'");
                ++pos_;
                n.set(key, value());
                space();
                if (pos_ < s_.size() && s_[pos_] == ',') {
                    ++pos_;
                    continue;
                }
                if (pos_ < s_.size() && s_[pos_] == '}') {
                    ++pos_;
                    return n;
                }
                error("expected ',' or '}'");
            }
        }
        if (c == '[') {
            ++pos_;
            Node n = Node::array();
            space();
            if (pos_ < s_.size() && s_[pos_] == ']') {
                ++pos_;
                return n;
            }
            for (;;) {
                n.push(value());
                space();
                if (pos_ < s_.size() && s_[pos_] == ',') {
                    ++pos_;
                    continue;
                }
                if (pos_ < s_.size() && s_[pos_] == ']') {
                    ++pos_;
                    return n;
                }
                error("expected ',' or ']'");
            }
        }
        if (c == '"') return Node(string());
        if (literal("null")) return Node();
        if (literal("true")) return Node(true);
        if (literal("false")) return Node(false);
        std::size_t start = pos_;
        while (pos_ < s_.size() && (std::isdigit(static_cast<unsigned char>(s_[pos_])) || std::string("+-.eE").find(s_[pos_]) != std::string::npos)) ++pos_;
        if (start == pos_) error("unexpected character");
        return Node::number(s_.substr(start, pos_ - start));
    }

    unsigned hex4() {
        if (pos_ + 4 > s_.size()) error("short \\u escape");
        unsigned v = static_cast<unsigned>(std::stoul(s_.substr(pos_, 4), nullptr, 16));
        pos_ += 4;
        return v;
    }

    static void utf8(std::string& out, unsigned long cp) {
        if (cp < 0x80) {
            out += static_cast<char>(cp);
        } else if (cp < 0x800) {
            out += static_cast<char>(0xC0 | (cp >> 6));
            out += static_cast<char>(0x80 | (cp & 0x3F));
        } else if (cp < 0x10000) {
            out += static_cast<char>(0xE0 | (cp >> 12));
            out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
            out += static_cast<char>(0x80 | (cp & 0x3F));
        } else {
            out += static_cast<char>(0xF0 | (cp >> 18));
            out += static_cast<char>(0x80 | ((cp >> 12) & 0x3F));
            out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
            out += static_cast<char>(0x80 | (cp & 0x3F));
        }
    }

    std::string string() {
        ++pos_;
        std::string out;
        for (;;) {
            if (pos_ >= s_.size()) error("the string does not end");
            char c = s_[pos_++];
            if (c == '"') return out;
            if (c != '\\') {
                out += c;
                continue;
            }
            if (pos_ >= s_.size()) error("the escape does not end");
            char e = s_[pos_++];
            switch (e) {
                case '"': out += '"'; break;
                case '\\': out += '\\'; break;
                case '/': out += '/'; break;
                case 'b': out += '\b'; break;
                case 'f': out += '\f'; break;
                case 'n': out += '\n'; break;
                case 'r': out += '\r'; break;
                case 't': out += '\t'; break;
                case 'u': {
                    unsigned long cp = hex4();
                    if (cp >= 0xD800 && cp < 0xDC00 && s_.compare(pos_, 2, "\\u") == 0) {
                        pos_ += 2;
                        unsigned long low = hex4();
                        cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                    }
                    utf8(out, cp);
                    break;
                }
                default: error("unknown escape");
            }
        }
    }

    const std::string& s_;
    std::size_t pos_ = 0;
};

inline Node parse(const std::string& text) {
    return Parser(text).document();
}

inline Node load(const std::string& path) {
    std::ifstream in(path, std::ios::binary);
    if (!in) throw std::runtime_error("cannot read " + path);
    std::ostringstream text;
    text << in.rdbuf();
    return parse(text.str());
}

/// Bytes from hex digits, and back.
inline std::vector<std::uint8_t> unhex(const std::string& hex) {
    if (hex.size() % 2 != 0) throw std::runtime_error("odd hex: " + hex);
    std::vector<std::uint8_t> out;
    out.reserve(hex.size() / 2);
    for (std::size_t i = 0; i < hex.size(); i += 2) out.push_back(static_cast<std::uint8_t>(std::stoul(hex.substr(i, 2), nullptr, 16)));
    return out;
}

inline std::string hex(const std::uint8_t* data, std::size_t len) {
    static const char digits[] = "0123456789abcdef";
    std::string out;
    out.reserve(len * 2);
    for (std::size_t i = 0; i < len; ++i) {
        out += digits[data[i] >> 4];
        out += digits[data[i] & 15];
    }
    return out;
}

inline std::string hex(const std::vector<std::uint8_t>& bytes) {
    return hex(bytes.data(), bytes.size());
}

}  // namespace tjson

#endif
