import XCTest
@testable import LanemuxAppleCore

final class HTTPTests: XCTestCase {
    func testParsesGetRequest() throws {
        let raw = Data("GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".utf8)
        guard case .complete(let request) = try parseHTTPRequest(raw) else {
            return XCTFail("expected a complete request")
        }
        XCTAssertEqual(request.method, "GET")
        XCTAssertEqual(request.path, "/health")
        XCTAssertEqual(request.body.count, 0)
    }

    func testParsesPostBodyWithContentLength() throws {
        let body = Data(#"{"messages":[{"role":"user","content":"hi"}]}"#.utf8)
        var raw = Data("POST /v1/chat/completions?x=1 HTTP/1.1\r\nContent-Length: \(body.count)\r\n\r\n".utf8)
        raw.append(body)
        guard case .complete(let request) = try parseHTTPRequest(raw) else {
            return XCTFail("expected a complete request")
        }
        XCTAssertEqual(request.method, "POST")
        XCTAssertEqual(request.path, "/v1/chat/completions")
        XCTAssertEqual(request.body, body)
    }

    func testIncompleteBodiesAskForMore() throws {
        let raw = Data("POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 10\r\n\r\n{}".utf8)
        XCTAssertEqual(try parseHTTPRequest(raw), .incomplete)
    }

    func testMalformedRequestLineIsRejected() {
        XCTAssertThrowsError(try parseHTTPRequest(Data("nope\r\n\r\n".utf8)))
    }
}

final class ErrorShapeTests: XCTestCase {
    func testErrorJSONIsOpenAIShaped() throws {
        let data = BridgeError.invalid("unsupported_tools", "tools are not supported").json
        let object = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        let error = object?["error"] as? [String: Any]
        XCTAssertEqual(error?["message"] as? String, "tools are not supported")
        XCTAssertEqual(error?["type"] as? String, "invalid_request_error")
        XCTAssertEqual(error?["code"] as? String, "unsupported_tools")
    }

    func testQueueTimeoutHasRetryAfter() {
        let error = BridgeError.queueTimeout()
        XCTAssertEqual(error.status, 503)
        XCTAssertEqual(error.retryAfter, 10)
    }
}

final class ChatParsingTests: XCTestCase {
    func testToolsAreRejected() throws {
        let body = Data(
            #"{"tools":[{"type":"function","function":{"name":"x"}}],"messages":[{"role":"user","content":"hi"}]}"#.utf8
        )
        XCTAssertThrowsError(try decodeChatRequest(body)) { error in
            XCTAssertEqual((error as? BridgeError)?.code, "unsupported_tools")
        }
    }

    func testVisionIsRejected() throws {
        let body = Data(
            #"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"x"}}]}]}"#.utf8
        )
        XCTAssertThrowsError(try decodeChatRequest(body)) { error in
            XCTAssertEqual((error as? BridgeError)?.code, "unsupported_vision")
        }
    }

    func testTextPromptIsBuiltFromMessages() throws {
        let body = Data(
            #"{"messages":[{"role":"system","content":"Be terse."},{"role":"user","content":"Hi"}]}"#.utf8
        )
        let chat = try decodeChatRequest(body)
        let plan = try planChat(chat)
        XCTAssertEqual(plan.prompt, "System: Be terse.\n\nUser: Hi")
        XCTAssertGreaterThan(plan.promptTokens, 0)
    }
}

final class TokenGuardTests: XCTestCase {
    func testDocumentedThresholdIsInclusive() throws {
        // 3 bytes per token. The prompt adds the "User: " label, so subtract
        // its bytes to land exactly on 3,500 estimated tokens.
        let atLimit = String(repeating: "a", count: appleInputLimit * 3 - "User: ".utf8.count)
        let chat = ChatRequest(
            messages: [ChatMessage(role: "user", text: atLimit)],
            stream: false,
            maxTokens: 16
        )
        let plan = try planChat(chat)
        XCTAssertEqual(plan.promptTokens, appleInputLimit)

        let over = String(repeating: "a", count: appleInputLimit * 3 + 1)
        let overChat = ChatRequest(
            messages: [ChatMessage(role: "user", text: over)],
            stream: false,
            maxTokens: 16
        )
        XCTAssertThrowsError(try planChat(overChat)) { error in
            let bridge = error as? BridgeError
            XCTAssertEqual(bridge?.code, "context_length_exceeded")
            XCTAssertTrue(bridge?.message.contains("3500") == true)
        }
    }
}

final class AvailabilityPayloadTests: XCTestCase {
    func testUnavailableCatalogIsEmptyAndHealthExplainsWhy() throws {
        let models = try JSONSerialization.jsonObject(with: modelsPayload(available: false)) as? [String: Any]
        XCTAssertEqual((models?["data"] as? [Any])?.count, 0)

        let health = try JSONSerialization.jsonObject(
            with: healthPayload(
                available: false,
                reason: "appleIntelligenceNotEnabled",
                message: "Apple Intelligence is not enabled in System Settings"
            )
        ) as? [String: Any]
        XCTAssertEqual(health?["status"] as? String, "unavailable")
        XCTAssertEqual(health?["reason"] as? String, "appleIntelligenceNotEnabled")
        XCTAssertTrue((health?["message"] as? String)?.contains("not enabled") == true)
    }

    func testAvailableCatalogAdvertisesNoToolsAndShortContext() throws {
        let models = try JSONSerialization.jsonObject(with: modelsPayload(available: true)) as? [String: Any]
        let data = models?["data"] as? [[String: Any]]
        XCTAssertEqual(data?.count, 1)
        XCTAssertEqual(data?.first?["id"] as? String, appleModelID)
        XCTAssertEqual(data?.first?["context_length"] as? Int, appleContextWindow)
        XCTAssertEqual((data?.first?["supported_parameters"] as? [String])?.count, 0)
    }

    func testStreamingPayloadEndsWithDone() {
        let data = streamPayload(content: "ok", promptTokens: 1, completionTokens: 1)
        let text = String(data: data, encoding: .utf8) ?? ""
        XCTAssertTrue(text.hasPrefix("data: "))
        XCTAssertTrue(text.hasSuffix("data: [DONE]\n\n"))
    }
}
