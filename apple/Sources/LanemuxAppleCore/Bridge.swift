import Foundation

/// The model id the bridge advertises. The gateway routes to whatever this
/// catalog reports, so the id is stable and vendor-neutral.
public let appleModelID = "apple-intelligence"
public let appleContextWindow = 3_800
public let appleInputLimit = 3_500
public let appleMaxOutputTokens = 1_024

// MARK: - HTTP/1.1 request parsing

public struct HTTPRequest: Equatable, Sendable {
    public let method: String
    public let path: String
    public let headers: [String: String]
    public let body: Data

    public init(method: String, path: String, headers: [String: String], body: Data) {
        self.method = method
        self.path = path
        self.headers = headers
        self.body = body
    }
}

public enum HTTPParseOutcome: Equatable, Sendable {
    case incomplete
    case complete(HTTPRequest)
}

public enum HTTPParseError: Error, Equatable, Sendable {
    case malformedRequestLine
    case malformedHeader
    case invalidContentLength
    case bodyTooLarge
}

public func parseHTTPRequest(
    _ data: Data,
    maxBodyBytes: Int = 32 * 1_024 * 1_024
) throws -> HTTPParseOutcome {
    let separator = Data([13, 10, 13, 10])
    guard let headerRange = data.range(of: separator) else {
        return .incomplete
    }

    let headerData = data[..<headerRange.lowerBound]
    guard let headerText = String(data: headerData, encoding: .utf8) else {
        throw HTTPParseError.malformedHeader
    }
    let lines = headerText.components(separatedBy: "\r\n")
    guard let requestLine = lines.first else {
        throw HTTPParseError.malformedRequestLine
    }
    let parts = requestLine.split(separator: " ", omittingEmptySubsequences: true)
    guard parts.count == 3,
          parts[2].hasPrefix("HTTP/1."),
          !parts[0].isEmpty
    else {
        throw HTTPParseError.malformedRequestLine
    }
    let method = String(parts[0]).uppercased()
    let path = String(parts[1].split(separator: "?", maxSplits: 1).first ?? parts[1])

    var headers: [String: String] = [:]
    for line in lines.dropFirst() where !line.isEmpty {
        guard let colon = line.firstIndex(of: ":") else {
            throw HTTPParseError.malformedHeader
        }
        let name = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
        let value = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
        guard !name.isEmpty else {
            throw HTTPParseError.malformedHeader
        }
        headers[name] = value
    }

    let contentLength: Int
    if let raw = headers["content-length"] {
        guard let parsed = Int(raw), parsed >= 0 else {
            throw HTTPParseError.invalidContentLength
        }
        contentLength = parsed
    } else {
        contentLength = 0
    }
    guard contentLength <= maxBodyBytes else {
        throw HTTPParseError.bodyTooLarge
    }

    let bodyStart = headerRange.upperBound
    let available = data.count - bodyStart
    guard available >= contentLength else {
        return .incomplete
    }
    let body = data.subdata(in: bodyStart..<(bodyStart + contentLength))
    return .complete(HTTPRequest(method: method, path: path, headers: headers, body: body))
}

// MARK: - OpenAI request

public struct ChatMessage: Equatable, Sendable {
    public let role: String
    public let text: String
    public let hasImage: Bool
    public let hasToolCall: Bool

    public init(role: String, text: String, hasImage: Bool = false, hasToolCall: Bool = false) {
        self.role = role
        self.text = text
        self.hasImage = hasImage
        self.hasToolCall = hasToolCall
    }
}

public struct ChatRequest: Equatable, Sendable {
    public let messages: [ChatMessage]
    public let stream: Bool
    public let maxTokens: Int?

    public init(messages: [ChatMessage], stream: Bool, maxTokens: Int?) {
        self.messages = messages
        self.stream = stream
        self.maxTokens = maxTokens
    }
}

public struct ChatPlan: Equatable, Sendable {
    public let prompt: String
    public let promptTokens: Int
    public let stream: Bool
    public let maxOutputTokens: Int
}

public struct BridgeError: Error, Equatable, Sendable {
    public let status: Int
    public let type: String
    public let code: String
    public let message: String
    public let retryAfter: Int?

    public init(
        status: Int,
        type: String,
        code: String,
        message: String,
        retryAfter: Int? = nil
    ) {
        self.status = status
        self.type = type
        self.code = code
        self.message = message
        self.retryAfter = retryAfter
    }

    public static func invalid(_ code: String, _ message: String) -> BridgeError {
        BridgeError(
            status: 400,
            type: "invalid_request_error",
            code: code,
            message: message
        )
    }

    public static func unavailable(_ message: String) -> BridgeError {
        BridgeError(
            status: 503,
            type: "service_unavailable",
            code: "model_unavailable",
            message: message,
            retryAfter: 30
        )
    }

    public static func queueTimeout() -> BridgeError {
        BridgeError(
            status: 503,
            type: "service_unavailable",
            code: "queue_timeout",
            message: "the on-device model is busy; retry shortly",
            retryAfter: 10
        )
    }

    public static func generationFailed(_ message: String) -> BridgeError {
        BridgeError(
            status: 500,
            type: "server_error",
            code: "generation_failed",
            message: message
        )
    }

    public var json: Data {
        let payload: [String: Any] = [
            "error": [
                "message": message,
                "type": type,
                "code": code,
            ],
        ]
        return JSON.data(payload)
    }
}

public enum JSON {
    public static func data(_ object: Any) -> Data {
        (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]))
            ?? Data("{}".utf8)
    }
}

public func decodeChatRequest(_ body: Data) throws -> ChatRequest {
    let object: Any
    do {
        object = try JSONSerialization.jsonObject(with: body)
    } catch {
        throw BridgeError.invalid("invalid_json", "request body is not valid JSON")
    }
    guard let root = object as? [String: Any] else {
        throw BridgeError.invalid("invalid_json", "request body must be a JSON object")
    }

    if let tools = root["tools"] as? [Any], !tools.isEmpty {
        throw BridgeError.invalid("unsupported_tools", "tools are not supported by the on-device model")
    }
    if root["tool_choice"] != nil || root["functions"] != nil {
        throw BridgeError.invalid("unsupported_tools", "tools are not supported by the on-device model")
    }
    if root["response_format"] != nil {
        throw BridgeError.invalid(
            "unsupported_response_format",
            "structured output is not supported by the on-device model"
        )
    }

    guard let rawMessages = root["messages"] as? [[String: Any]], !rawMessages.isEmpty else {
        throw BridgeError.invalid("invalid_messages", "messages must be a non-empty array")
    }

    var messages: [ChatMessage] = []
    var sawImage = false
    var sawTool = false
    for raw in rawMessages {
        let role = (raw["role"] as? String) ?? "user"
        if role == "tool" {
            sawTool = true
        }
        if let calls = raw["tool_calls"] as? [Any], !calls.isEmpty {
            sawTool = true
        }

        var text = ""
        var messageImage = false
        switch raw["content"] {
        case let value as String:
            text = value
        case let parts as [[String: Any]]:
            for part in parts {
                if let value = part["text"] as? String {
                    text += value
                }
                if let type = part["type"] as? String,
                   ["image", "image_url", "input_image"].contains(type)
                {
                    messageImage = true
                }
                if let image = part["image_url"], !(image is NSNull) {
                    messageImage = true
                }
            }
        case is NSNull, nil:
            text = ""
        default:
            throw BridgeError.invalid("invalid_messages", "message content must be a string or content parts")
        }

        sawImage = sawImage || messageImage
        messages.append(
            ChatMessage(
                role: role,
                text: text,
                hasImage: messageImage,
                hasToolCall: sawTool
            )
        )
    }

    if sawImage {
        throw BridgeError.invalid("unsupported_vision", "vision is not supported by the on-device model")
    }
    if sawTool {
        throw BridgeError.invalid(
            "unsupported_tools",
            "tool calls and tool results are not supported by the on-device model"
        )
    }

    let stream = (root["stream"] as? Bool) ?? false
    let maxTokens = (root["max_tokens"] as? Int) ?? (root["max_completion_tokens"] as? Int)
    return ChatRequest(messages: messages, stream: stream, maxTokens: maxTokens)
}

public func estimatedTokens(_ text: String) -> Int {
    // Three bytes per token is deliberately pessimistic. The model may be
    // cheaper than this; the guard must never overrun the real window.
    let bytes = text.utf8.count
    return Int(ceil(Double(bytes) / 3.0))
}

public func planChat(_ request: ChatRequest) throws -> ChatPlan {
    let prompt = request.messages.map { message in
        let label: String
        switch message.role {
        case "system": label = "System"
        case "assistant": label = "Assistant"
        case "developer": label = "Developer"
        case "tool": label = "Tool"
        default: label = "User"
        }
        return "\(label): \(message.text)"
    }.joined(separator: "\n\n")

    let tokens = estimatedTokens(prompt)
    if tokens > appleInputLimit {
        throw BridgeError.invalid(
            "context_length_exceeded",
            "input is about \(tokens) tokens; Apple Intelligence accepts at most \(appleInputLimit) estimated input tokens"
        )
    }

    let requested = request.maxTokens ?? 512
    let maxOutput = max(1, min(requested, appleMaxOutputTokens))
    return ChatPlan(
        prompt: prompt,
        promptTokens: tokens,
        stream: request.stream,
        maxOutputTokens: maxOutput
    )
}

// MARK: - OpenAI responses

public func modelsPayload(available: Bool) -> Data {
    guard available else {
        return JSON.data(["object": "list", "data": [Any]()])
    }
    let model: [String: Any] = [
        "id": appleModelID,
        "object": "model",
        "created": 0,
        "owned_by": "apple",
        "context_length": appleContextWindow,
        "max_output_tokens": appleMaxOutputTokens,
        "pricing": ["prompt": "0", "completion": "0"],
        "supported_parameters": [String](),
    ]
    return JSON.data(["object": "list", "data": [model]])
}

public func healthPayload(
    available: Bool,
    reason: String? = nil,
    message: String? = nil
) -> Data {
    var payload: [String: Any] = [
        "status": available ? "available" : "unavailable",
        "model": appleModelID,
        "context_window": appleContextWindow,
        "input_limit": appleInputLimit,
    ]
    if let reason {
        payload["reason"] = reason
    }
    if let message {
        payload["message"] = message
    }
    return JSON.data(payload)
}

public func completionPayload(
    content: String,
    promptTokens: Int,
    completionTokens: Int
) -> Data {
    let created = Int(Date().timeIntervalSince1970)
    let payload: [String: Any] = [
        "id": "chatcmpl-apple-\(UUID().uuidString.lowercased())",
        "object": "chat.completion",
        "created": created,
        "model": appleModelID,
        "choices": [
            [
                "index": 0,
                "message": ["role": "assistant", "content": content],
                "finish_reason": "stop",
            ],
        ],
        "usage": [
            "prompt_tokens": promptTokens,
            "completion_tokens": completionTokens,
            "total_tokens": promptTokens + completionTokens,
        ],
    ]
    return JSON.data(payload)
}

public func streamPayload(
    content: String,
    promptTokens: Int,
    completionTokens: Int
) -> Data {
    let created = Int(Date().timeIntervalSince1970)
    let id = "chatcmpl-apple-\(UUID().uuidString.lowercased())"
    let first: [String: Any] = [
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": appleModelID,
        "choices": [
            [
                "index": 0,
                "delta": ["role": "assistant", "content": content],
                "finish_reason": NSNull(),
            ],
        ],
        "usage": [
            "prompt_tokens": promptTokens,
            "completion_tokens": completionTokens,
            "total_tokens": promptTokens + completionTokens,
        ],
    ]
    let last: [String: Any] = [
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": appleModelID,
        "choices": [
            [
                "index": 0,
                "delta": [String: Any](),
                "finish_reason": "stop",
            ],
        ],
    ]
    var body = Data()
    body.append(Data("data: ".utf8))
    body.append(JSON.data(first))
    body.append(Data("\n\n".utf8))
    body.append(Data("data: ".utf8))
    body.append(JSON.data(last))
    body.append(Data("\n\n".utf8))
    body.append(Data("data: [DONE]\n\n".utf8))
    return body
}
