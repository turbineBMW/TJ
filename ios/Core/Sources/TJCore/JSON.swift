import Foundation

/// A JSON value. The host adds fields over time, so the app reads replies by name and treats
/// anything missing as null rather than refusing the whole reply.
public enum JSON: Hashable, Sendable {
    case null
    case bool(Bool)
    case int(Int)
    case number(Double)
    case string(String)
    case array([JSON])
    case object([String: JSON])

    public subscript(key: String) -> JSON {
        get {
            if case .object(let fields) = self { fields[key] ?? .null } else { .null }
        }
        set {
            var fields: [String: JSON] = [:]
            if case .object(let current) = self { fields = current }
            fields[key] = newValue
            self = .object(fields)
        }
    }

    public var isNull: Bool { self == .null }
    public var text: String? { if case .string(let s) = self { s } else { nil } }
    /// The string, or empty when it's missing.
    public var string: String { text ?? "" }
    /// The string when it's there and not empty.
    public var filled: String? { string.isEmpty ? nil : string }
    public var bool: Bool { if case .bool(let b) = self { b } else { false } }
    public var int: Int? {
        switch self {
        case .int(let i): i
        case .number(let d): Int(exactly: d.rounded())
        default: nil
        }
    }
    public var double: Double? {
        switch self {
        case .int(let i): Double(i)
        case .number(let d): d
        default: nil
        }
    }
    public var array: [JSON] { if case .array(let a) = self { a } else { [] } }
    public var object: [String: JSON] { if case .object(let o) = self { o } else { [:] } }

    public static func parse(_ data: Data) throws -> JSON { try JSONDecoder().decode(JSON.self, from: data) }

    public func data(pretty: Bool = false) -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = pretty ? [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes] : [.withoutEscapingSlashes]
        // Encoding this type can only fail on a number that isn't finite, which JSON can't hold.
        return (try? encoder.encode(self)) ?? Data("null".utf8)
    }
    public var pretty: String { String(decoding: data(pretty: true), as: UTF8.self) }
}

extension JSON: Codable {
    public init(from decoder: any Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() {
            self = .null
        } else if let v = try? c.decode(Bool.self) {
            self = .bool(v)
        } else if let v = try? c.decode(Int.self) {
            self = .int(v)
        } else if let v = try? c.decode(Double.self) {
            self = .number(v)
        } else if let v = try? c.decode(String.self) {
            self = .string(v)
        } else if let v = try? c.decode([JSON].self) {
            self = .array(v)
        } else {
            self = .object(try c.decode([String: JSON].self))
        }
    }

    public func encode(to encoder: any Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .null: try c.encodeNil()
        case .bool(let v): try c.encode(v)
        case .int(let v): try c.encode(v)
        case .number(let v): try c.encode(v)
        case .string(let v): try c.encode(v)
        case .array(let v): try c.encode(v)
        case .object(let v): try c.encode(v)
        }
    }
}

extension JSON: ExpressibleByStringLiteral, ExpressibleByBooleanLiteral, ExpressibleByIntegerLiteral,
    ExpressibleByArrayLiteral, ExpressibleByDictionaryLiteral, ExpressibleByNilLiteral
{
    public init(stringLiteral v: String) { self = .string(v) }
    public init(booleanLiteral v: Bool) { self = .bool(v) }
    public init(integerLiteral v: Int) { self = .int(v) }
    public init(arrayLiteral v: JSON...) { self = .array(v) }
    public init(dictionaryLiteral v: (String, JSON)...) { self = .object(Dictionary(v) { _, last in last }) }
    public init(nilLiteral: ()) { self = .null }
}
