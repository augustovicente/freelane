import Foundation
import FoundationModels
import Network

import LanemuxAppleCore

// MARK: - Availability

enum AppleAvailability {
    case available
    case unavailable(reason: String, message: String)

    var isAvailable: Bool {
        if case .available = self { return true }
        return false
    }

    var reason: String? {
        if case .unavailable(let reason, _) = self { return reason }
        return nil
    }

    var message: String? {
        if case .unavailable(_, let message) = self { return message }
        return nil
    }
}

@available(macOS 26.0, *)
func currentAvailability() -> AppleAvailability {
    switch SystemLanguageModel.default.availability {
    case .available:
        return .available
    case .unavailable(let reason):
        switch reason {
        case .deviceNotEligible:
            return .unavailable(
                reason: "deviceNotEligible",
                message: "this device does not support Apple Intelligence"
            )
        case .appleIntelligenceNotEnabled:
            return .unavailable(
                reason: "appleIntelligenceNotEnabled",
                message: "Apple Intelligence is not enabled in System Settings"
            )
        case .modelNotReady:
            return .unavailable(
                reason: "modelNotReady",
                message: "the on-device model is still downloading or preparing"
            )
        @unknown default:
            return .unavailable(
                reason: "unknown",
                message: "Apple Intelligence reported an unknown unavailable state"
            )
        }
    }
}

// MARK: - Serialized model runner

@available(macOS 26.0, *)
actor AppleModelRunner {
    private var busy = false
    private let queueTimeout: Duration = .seconds(10)

    func respond(prompt: String, maxTokens: Int) async throws -> String {
        let started = ContinuousClock.now
        while busy {
            if started.duration(to: .now) > queueTimeout {
                throw BridgeError.queueTimeout()
            }
            try await Task.sleep(for: .milliseconds(50))
        }
        busy = true
        defer { busy = false }

        let session = LanguageModelSession(model: .default)
        do {
            let response = try await session.respond(
                to: prompt,
                options: GenerationOptions(temperature: 0.2, maximumResponseTokens: maxTokens)
            )
            return response.content
        } catch let error as LanguageModelSession.GenerationError {
            throw mapGenerationError(error)
        } catch {
            throw BridgeError.generationFailed(error.localizedDescription)
        }
    }

    private func mapGenerationError(_ error: LanguageModelSession.GenerationError) -> BridgeError {
        switch error {
        case .exceededContextWindowSize:
            return BridgeError.invalid(
                "context_length_exceeded",
                "the prompt exceeded the on-device model context window"
            )
        case .rateLimited, .concurrentRequests:
            return BridgeError.queueTimeout()
        case .assetsUnavailable:
            return BridgeError.unavailable(
                "the on-device model assets are unavailable; Apple Intelligence may still be preparing"
            )
        case .guardrailViolation, .refusal:
            return BridgeError.invalid(
                "guardrail_violation",
                "the on-device model refused this request"
            )
        case .unsupportedLanguageOrLocale:
            return BridgeError.invalid(
                "unsupported_locale",
                "the on-device model does not support this language or locale"
            )
        case .decodingFailure, .unsupportedGuide:
            return BridgeError.generationFailed(error.localizedDescription)
        @unknown default:
            return BridgeError.generationFailed(error.localizedDescription)
        }
    }
}

// MARK: - HTTP server

final class BridgeServer: @unchecked Sendable {
    private let port: UInt16
    private let runner: AppleModelRunner
    private let queue = DispatchQueue(label: "dev.lanemux.apple.http")

    init(port: UInt16) {
        self.port = port
        self.runner = AppleModelRunner()
    }

    func run() throws {
        let parameters = NWParameters.tcp
        parameters.allowLocalEndpointReuse = true
        guard let endpointPort = NWEndpoint.Port(rawValue: port) else {
            throw BridgeStartupError.invalidPort(port)
        }
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: endpointPort)

        let listener = try NWListener(using: parameters)
        let listeningPort = port
        listener.newConnectionHandler = { [weak self] connection in
            self?.handle(connection)
        }
        listener.stateUpdateHandler = { state in
            switch state {
            case .ready:
                FileHandle.standardError.write(
                    Data("lanemux-apple listening on http://127.0.0.1:\(listeningPort)/v1\n".utf8)
                )
            case .failed(let error):
                FileHandle.standardError.write(
                    Data("lanemux-apple listener failed: \(error)\n".utf8)
                )
                exit(1)
            default:
                break
            }
        }
        listener.start(queue: queue)
        dispatchMain()
    }

    private func handle(_ connection: NWConnection) {
        connection.start(queue: queue)
        receive(connection, buffer: Data())
    }

    private func receive(_ connection: NWConnection, buffer: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 1 << 20) {
            [weak self] data, _, isComplete, error in
            guard let self else { return }
            if error != nil {
                connection.cancel()
                return
            }
            var buffer = buffer
            if let data {
                buffer.append(data)
            }

            do {
                switch try parseHTTPRequest(buffer) {
                case .incomplete:
                    if isComplete {
                        connection.cancel()
                    } else {
                        self.receive(connection, buffer: buffer)
                    }
                case .complete(let request):
                    Task {
                        await self.route(request, connection: connection)
                    }
                }
            } catch {
                self.sendError(
                    connection,
                    BridgeError.invalid("bad_request", "malformed HTTP request")
                )
            }
        }
    }

    private func route(_ request: HTTPRequest, connection: NWConnection) async {
        let availability = currentAvailability()
        switch (request.method, request.path) {
        case ("GET", "/health"):
            send(
                connection,
                status: 200,
                contentType: "application/json",
                body: healthPayload(
                    available: availability.isAvailable,
                    reason: availability.reason,
                    message: availability.message
                )
            )

        case ("GET", "/v1/models"):
            send(
                connection,
                status: 200,
                contentType: "application/json",
                body: modelsPayload(available: availability.isAvailable)
            )

        case ("POST", "/v1/chat/completions"):
            guard availability.isAvailable else {
                sendError(
                    connection,
                    BridgeError.unavailable(
                        availability.message ?? "Apple Intelligence is unavailable"
                    )
                )
                return
            }
            do {
                let chat = try decodeChatRequest(request.body)
                let plan = try planChat(chat)
                let content = try await runner.respond(
                    prompt: plan.prompt,
                    maxTokens: plan.maxOutputTokens
                )
                let completionTokens = estimatedTokens(content)
                if plan.stream {
                    send(
                        connection,
                        status: 200,
                        contentType: "text/event-stream",
                        body: streamPayload(
                            content: content,
                            promptTokens: plan.promptTokens,
                            completionTokens: completionTokens
                        )
                    )
                } else {
                    send(
                        connection,
                        status: 200,
                        contentType: "application/json",
                        body: completionPayload(
                            content: content,
                            promptTokens: plan.promptTokens,
                            completionTokens: completionTokens
                        )
                    )
                }
            } catch let error as BridgeError {
                sendError(connection, error)
            } catch {
                sendError(connection, BridgeError.generationFailed(error.localizedDescription))
            }

        default:
            sendError(
                connection,
                BridgeError(
                    status: 404,
                    type: "invalid_request_error",
                    code: "not_found",
                    message: "no route for \(request.method) \(request.path)"
                )
            )
        }
    }

    private func send(
        _ connection: NWConnection,
        status: Int,
        contentType: String,
        body: Data,
        extraHeaders: [String: String] = [:]
    ) {
        var header = "HTTP/1.1 \(status) \(reason(status))\r\n"
        header += "Content-Type: \(contentType)\r\n"
        header += "Content-Length: \(body.count)\r\n"
        header += "Connection: close\r\n"
        for (name, value) in extraHeaders {
            header += "\(name): \(value)\r\n"
        }
        header += "\r\n"

        var response = Data(header.utf8)
        response.append(body)
        connection.send(
            content: response,
            completion: .contentProcessed { _ in connection.cancel() }
        )
    }

    private func sendError(_ connection: NWConnection, _ error: BridgeError) {
        var headers: [String: String] = [:]
        if let retryAfter = error.retryAfter {
            headers["Retry-After"] = String(retryAfter)
        }
        send(
            connection,
            status: error.status,
            contentType: "application/json",
            body: error.json,
            extraHeaders: headers
        )
    }

    private func reason(_ status: Int) -> String {
        switch status {
        case 200: return "OK"
        case 400: return "Bad Request"
        case 404: return "Not Found"
        case 405: return "Method Not Allowed"
        case 503: return "Service Unavailable"
        default: return "Internal Server Error"
        }
    }
}

enum BridgeStartupError: Error {
    case invalidPort(UInt16)
}

// MARK: - CLI

@available(macOS 26.0, *)
func runCLI() {
    var port: UInt16 = 8_790
    if let raw = ProcessInfo.processInfo.environment["LANEMUX_APPLE_PORT"],
       let parsed = UInt16(raw)
    {
        port = parsed
    }

    var probe = false
    var index = 1
    let arguments = CommandLine.arguments
    while index < arguments.count {
        switch arguments[index] {
        case "--probe":
            probe = true
        case "--port":
            index += 1
            if index < arguments.count, let parsed = UInt16(arguments[index]) {
                port = parsed
            }
        case "--help", "-h":
            print("usage: lanemux-apple [--port N] [--probe]")
            exit(0)
        default:
            FileHandle.standardError.write(
                Data("lanemux-apple: unknown argument \(arguments[index])\n".utf8)
            )
            exit(2)
        }
        index += 1
    }

    if probe {
        let availability = currentAvailability()
        FileHandle.standardOutput.write(
            healthPayload(
                available: availability.isAvailable,
                reason: availability.reason,
                message: availability.message
            )
        )
        FileHandle.standardOutput.write(Data("\n".utf8))
        exit(availability.isAvailable ? 0 : 1)
    }

    do {
        let server = BridgeServer(port: port)
        try server.run()
    } catch {
        FileHandle.standardError.write(
            Data("lanemux-apple: \(error.localizedDescription)\n".utf8)
        )
        exit(1)
    }
}

if #available(macOS 26.0, *) {
    runCLI()
} else {
    FileHandle.standardError.write(
        Data("lanemux-apple: requires macOS 26 or newer\n".utf8)
    )
    exit(1)
}
