// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

private final class UsageMockURLProtocol: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    private nonisolated(unsafe) static var handler: (@Sendable (URLRequest) throws -> (HTTPURLResponse, Data))?

    static func setHandler(_ block: (@Sendable (URLRequest) throws -> (HTTPURLResponse, Data))?) {
        lock.lock()
        handler = block
        lock.unlock()
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        Self.lock.lock()
        let currentHandler = Self.handler
        Self.lock.unlock()
        guard let currentHandler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        do {
            let (response, data) = try currentHandler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}

@Suite("API Usage & Monthly Credit Budget Models + REST Contract", .serialized)
struct ApiUsageTests {
    private let baseURL = URL(string: "http://192.0.2.10:8080/")!

    private func makeClient() -> QuackAPIClient {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [UsageMockURLProtocol.self]
        return QuackAPIClient(session: URLSession(configuration: config))
    }

    @Test("ApiUsageSnapshot decodes snake_case Rust wire format and round-trips losslessly")
    func usageSnapshotRoundTrip() throws {
        let wireJSON = Data(#"""
        {
          "estimated": true,
          "pricing_note": "Local estimate from model token/image counts.",
          "today_key": "2026-12-08",
          "billing_cycle_start": "2026-12-01",
          "billing_cycle_end": "2026-12-31",
          "monthly_budget_usd": 10.0,
          "budget_reset_day": 1,
          "today_cost_usd": 0.18,
          "month_cost_usd": 2.40,
          "all_time_cost_usd": 8.95,
          "remaining_budget_usd": 7.60,
          "budget_used_ratio": 0.24,
          "today": {
            "input_tokens": 12000,
            "output_tokens": 4200,
            "cached_tokens": 3000,
            "audio_input_tokens": 8000,
            "audio_output_tokens": 3600,
            "turns": 5,
            "image_generations": 1,
            "estimated_cost_usd": 0.18
          },
          "month": {
            "input_tokens": 410000,
            "output_tokens": 132000,
            "cached_tokens": 90000,
            "audio_input_tokens": 270000,
            "audio_output_tokens": 110000,
            "turns": 42,
            "image_generations": 5,
            "estimated_cost_usd": 2.40
          },
          "all_time": {
            "input_tokens": 1500000,
            "output_tokens": 480000,
            "cached_tokens": 320000,
            "audio_input_tokens": 950000,
            "audio_output_tokens": 390000,
            "turns": 155,
            "image_generations": 18,
            "estimated_cost_usd": 8.95
          },
          "models": [
            {
              "provider": "gemini",
              "model": "gemini-4-live",
              "input_tokens": 380000,
              "output_tokens": 120000,
              "cached_tokens": 85000,
              "audio_input_tokens": 270000,
              "audio_output_tokens": 110000,
              "turns": 36,
              "image_generations": 0,
              "estimated_cost_usd": 2.15
            }
          ],
          "updated_at_unix": 1796550000
        }
        """#.utf8)

        let decoded = try JSONDecoder().decode(ApiUsageSnapshot.self, from: wireJSON)
        #expect(decoded.estimated == true)
        #expect(decoded.monthlyBudgetUsd == 10.0)
        #expect(decoded.budgetResetDay == 1)
        #expect(decoded.todayCostUsd == 0.18)
        #expect(decoded.monthCostUsd == 2.40)
        #expect(decoded.remainingBudgetUsd == 7.60)
        #expect(decoded.budgetUsedRatio == 0.24)
        #expect(decoded.month.turns == 42)
        #expect(decoded.month.imageGenerations == 5)
        #expect(decoded.models.count == 1)
        #expect(decoded.models[0].id == "gemini/gemini-4-live")
        #expect(decoded.conciseUsageLine(canSetCap: true) == "Est. $2.40 / $10 this month · $7.60 left")

        let encoded = try JSONEncoder().encode(decoded)
        let roundTripped = try JSONDecoder().decode(ApiUsageSnapshot.self, from: encoded)
        #expect(roundTripped == decoded)
    }

    @Test("Formatting covers unset cap (owner vs member) and over-budget states")
    func conciseUsageFormattingStates() {
        let unset = ApiUsageSnapshot(monthCostUsd: 2.40)
        #expect(unset.conciseUsageLine(canSetCap: true) == "Est. $2.40 this month · Set credit cap")
        #expect(unset.conciseUsageLine(canSetCap: false) == "Est. $2.40 this month")
        #expect(unset.isOverBudget == false)

        let over = ApiUsageSnapshot(
            monthlyBudgetUsd: 10.0,
            monthCostUsd: 11.25,
            remainingBudgetUsd: 0.0,
            budgetUsedRatio: 1.125
        )
        #expect(over.isOverBudget == true)
        #expect(over.clampedProgress == 1.0)
        #expect(over.conciseUsageLine(canSetCap: true) == "Est. $11.25 / $10 this month · $1.25 over")
    }

    @Test("updateApiUsageBudget posts /api/usage/budget and maps HTTP 403 to ownerRequired")
    func updateBudgetRestAndOwnerGuard() async throws {
        UsageMockURLProtocol.setHandler { req in
            #expect(req.httpMethod == "POST")
            #expect(req.url?.path == "/api/usage/budget")
            let auth = req.value(forHTTPHeaderField: "Authorization")
            if auth == "Bearer member-tok" {
                let err = Data(#"{"error":"owner role required"}"#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 403, httpVersion: nil, headerFields: nil)!, err)
            }
            let ok = Data(#"{"ok":true,"api_usage":{"estimated":true,"today_key":"2026-12-08","billing_cycle_start":"2026-12-15","billing_cycle_end":"2027-01-14","monthly_budget_usd":10.0,"budget_reset_day":15,"today_cost_usd":0.10,"month_cost_usd":2.40,"all_time_cost_usd":2.40,"remaining_budget_usd":7.60,"budget_used_ratio":0.24,"today":{},"month":{},"all_time":{},"models":[]}}"#.utf8)
            return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!, ok)
        }
        defer { UsageMockURLProtocol.setHandler(nil) }

        let client = makeClient()
        let updated = try await client.updateApiUsageBudget(
            baseURL: baseURL,
            bearerToken: "owner-tok",
            monthlyBudgetUsd: 10.0,
            budgetResetDay: 15
        )
        #expect(updated.monthlyBudgetUsd == 10.0)
        #expect(updated.budgetResetDay == 15)
        #expect(updated.remainingBudgetUsd == 7.60)

        await #expect(throws: QuackAPIError.ownerRequired) {
            _ = try await client.updateApiUsageBudget(
                baseURL: baseURL,
                bearerToken: "member-tok",
                monthlyBudgetUsd: 25.0,
                budgetResetDay: 1
            )
        }
    }

    @Test("parseMonthlyBudgetInput handles thousands commas, decimal commas, and sub-cent bounds")
    func parseMonthlyBudgetInputHandlesCommasAndSubCentBounds() {
        // Thousands grouping commas must NOT be coerced into decimal points.
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("1,000") == 1000.0)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("$1,000") == 1000.0)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("$ 1,250.75") == 1250.75)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("10,000") == 10_000.0)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("100,000") == 100_000.0)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("100,000.00") == 100_000.0)

        // Single comma with 1–2 trailing digits acts as decimal separator.
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("10,5") == 10.5)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("10,50") == 10.5)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("0,01") == 0.01)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput(",50") == 0.5)

        // Sub-cent rounding boundary matches Rust validate_monthly_budget_usd (>= 0.01 after rounding).
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("0.004") == nil)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("0.0049") == nil)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("0,004") == nil)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("0.005") == 0.01)
        #expect(ApiUsageSnapshot.parseMonthlyBudgetInput("0.01") == 0.01)

        // Reject invalid, zero, negative, malformed comma groupings, and over-limit inputs.
        for invalid in [
            "",
            "   ",
            "$",
            "0",
            "0.00",
            "-5",
            "100,000.01",
            "1,000,000",
            "1,23,45",
            "12.34,56",
            "10.",
            "abc",
            "1e3",
        ] {
            #expect(
                ApiUsageSnapshot.parseMonthlyBudgetInput(invalid) == nil,
                "expected nil for \(invalid)"
            )
        }
    }
}
