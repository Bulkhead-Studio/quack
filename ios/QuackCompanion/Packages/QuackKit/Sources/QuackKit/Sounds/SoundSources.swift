// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import Foundation

/// Sourcing runs only on the parent's phone. This client has no display
/// credentials, household URLs, transcripts, or access to the room microphone.
public struct SoundSources: Sendable {
    public enum Failure: Error, Equatable { case notApproved, invalidMedia, unavailable, providerStopped }
    public static let secondsPerEffect = 4
    public static let effectsPerDraft = 3
    public static let estimatedCredits = 40 * secondsPerEffect * effectsPerDraft
    typealias Load = @Sendable (URLRequest, Int) async throws -> Data
    private let load: Load

    public init() { load = Self.fetch }
    init(load: @escaping Load) { self.load = load }

    private static func fetch(_ request: URLRequest, limit: Int) async throws -> Data {
        let config = URLSessionConfiguration.ephemeral
        config.httpShouldSetCookies = false
        config.urlCache = nil
        config.urlCredentialStorage = nil
        config.timeoutIntervalForResource = 45
        let session = URLSession(configuration: config)
        defer { session.invalidateAndCancel() }
        let (bytes, response) = try await session.bytes(for: request, delegate: QuackAPIClient.RejectRedirects())
        guard let http = response as? HTTPURLResponse, http.statusCode == 200,
              http.expectedContentLength <= limit else { throw Failure.unavailable }
        var result = Data()
        for try await byte in bytes {
            guard result.count < limit else { throw Failure.invalidMedia }
            result.append(byte)
        }
        guard !result.isEmpty else { throw Failure.invalidMedia }
        return result
    }

    private struct Search: Decodable { let results: [ResultRow] }
    private struct ResultRow: Decodable {
        struct File: Decodable { let url: String? }
        struct Tag: Decodable { let name: String? }
        let id: String
        let title: String?
        let description: String?
        let url: String?
        let alt_files: [File]?
        let source: String?
        let license: String?
        let duration: Double?
        let mature: Bool?
        let tags: [Tag]?

        var descriptionWords: Set<String> {
            let all = ([title ?? "", description ?? ""] + (tags ?? []).compactMap(\.name)).joined(separator: " ")
            return Set(all.lowercased().split(whereSeparator: { !$0.isLetter }).map(String.init))
        }

        func file(photo: Bool) -> (URL, String)? {
            guard mature != true, license == "cc0" || (photo && license == "pdm") else { return nil }
            let urls = [url].compactMap { $0 } + (alt_files ?? []).compactMap(\.url)
            for raw in urls {
                guard let url = URL(string: raw), url.scheme == "https", url.port == nil,
                      url.user == nil, url.password == nil, url.fragment == nil else { continue }
                if photo, source == "wikimedia", url.host == "upload.wikimedia.org",
                   url.path.hasPrefix("/wikipedia/commons/"), UUID(uuidString: id) != nil,
                   ["jpg","jpeg","png","webp"].contains(url.pathExtension.lowercased()) {
                    return (url, "openverse:" + id)
                }
                if !photo, source == "freesound", url.host == "cdn.freesound.org",
                   url.path.hasPrefix("/previews/"), ["mp3","wav","flac"].contains(url.pathExtension.lowercased()),
                   let number = Int(url.lastPathComponent.prefix(while: \.isNumber)), number > 0,
                   !Self.excluded.contains(number) {
                    return (url, "freesound:\(number)")
                }
            }
            return nil
        }

        // Retired imitation, instrument and synthesizer recordings.
        static let excluded: Set<Int> = [171151,547525,571287,678971,570721,724377,350420,413655]
        static let unsuitable: Set<String> = [
            "music","song","lyrics","synth","synthesizer","synthesiser","synthetic","midi","synthesized",
            "generated","artificial","foley","loop","loops","imitating","imitation","imitate","mimic",
            "processed","pronunciation","speech","talking","conversation","voiceover","piano","guitar","horn",
            "soundtrack","melody","cartoon","game","beat","drums","vocal","vocalist","sampled"
        ]
    }

    func find(_ name: String, photos: Bool) async throws -> [(URL,String)] {
        var parts = URLComponents()
        parts.scheme = "https"
        parts.host = "api.openverse.org"
        parts.path = photos ? "/v1/images/" : "/v1/audio/"
        parts.queryItems = [
            URLQueryItem(name: "q", value: name),
            URLQueryItem(name: "source", value: photos ? "wikimedia" : "freesound"),
            URLQueryItem(name: "license", value: photos ? "cc0,pdm" : "cc0"),
            URLQueryItem(name: "mature", value: "false"),
            URLQueryItem(name: "page_size", value: "20")
        ]
        guard let endpoint = parts.url else { throw Failure.invalidMedia }
        let data = try await load(URLRequest(url: endpoint), 1_048_576)
        let results = try JSONDecoder().decode(Search.self, from: data).results
        var seen = Set<String>()
        let terms = name.lowercased().split(whereSeparator: { !$0.isLetter })
            .map(String.init).filter { $0.count > 2 }
        return results.compactMap { row in
            guard let file = row.file(photo: photos) else { return nil }
            let words = row.descriptionWords
            if !photos {
                guard row.duration.map({ (500...30_000).contains($0) }) ?? true,
                      words.isDisjoint(with: ResultRow.unsuitable), !terms.isEmpty,
                      terms.allSatisfy({ words.contains($0) || words.contains($0 + "s") }) else { return nil }
                if terms.contains("helicopter") && !words.isDisjoint(with: ["airplane","jet","plane"]) { return nil }
            }
            guard seen.insert(file.1).inserted else { return nil }
            return file
        }
    }

    private func generate(_ name: String, variation: String, key: String) async throws -> Data {
        guard let url = URL(string: "https://api.elevenlabs.io/v1/sound-generation?output_format=wav_24000"),
              !key.isEmpty, key.count <= 256, !key.contains(where: \.isWhitespace) else { throw Failure.notApproved }
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.setValue(key, forHTTPHeaderField: "xi-api-key")
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.setValue("audio/wav", forHTTPHeaderField: "Accept")
        req.httpBody = try JSONSerialization.data(withJSONObject: [
            "text": "One gentle child-friendly fictional \(name) sound effect, \(variation). Isolated, natural ending. No speech, music, melody or background.",
            "model_id": "eleven_text_to_sound_v3",
            "duration_seconds": Self.secondsPerEffect,
            "loop": false
        ])
        let bytes = try await load(req, 500_000)
        return try SoundMedia.recording(bytes, extension: "wav")
    }

    /// The caller saves each result immediately. A failed effect request
    /// stops the entire paid batch. No automatic retry, even on a lost reply.
    func prepare(_ draft: SoundDraft, key: String?,
                        receive: @Sendable (SoundPair) async throws -> Void) async throws {
        guard draft.phase == .review, draft.sourcingStarted, draft.choices.isEmpty,
              !draft.request.name.isEmpty, draft.request.name.count <= 40,
              draft.request.name.allSatisfy({ $0.isLetter || " -'’׳".contains($0) }) else { throw Failure.notApproved }
        let name = draft.request.name
        if key != nil && !draft.canGenerate { throw Failure.notApproved }
        let pictures = (try? await find(name, photos: true)) ?? []
        var seenImages = Set<Data>()
        var position = 0
        func picture() async throws -> (Data,String) {
            while position < min(pictures.count, 6) {
                try Task.checkCancellation()
                let (url,source) = pictures[position]
                position += 1
                if let data = try? await load(URLRequest(url: url), 10_485_760),
                   let image = try? SoundMedia.photo(data), seenImages.insert(image).inserted {
                    return (image,source)
                }
            }
            return (Data(),"import")
        }
        if let key {
            let variations = draft.request.key == "dragon"
                ? [("Mountain roar","שאגה בהרים","a warm mountain roar"),
                   ("Wingbeats","משק כנפיים","large leathery wings flapping"),
                   ("Low growl","נהמה עמוקה","one low rumbling growl")]
                : [("Quiet","שקט","a soft distant effect"),
                   ("Up close","מקרוב","a close, playful effect"),
                   ("Deep","עמוק","a short deep rumble")]
            for (english,hebrew,description) in variations {
                // Prepare the optional artwork before spending. A cancelled
                // image search must never discard a completed, billable clip.
                let (image,source) = try await picture()
                try Task.checkCancellation()
                let audio: Data
                do { audio = try await generate(name, variation: description, key: key) }
                catch { throw Failure.providerStopped }
                try await receive(SoundPair(english: english, hebrew: hebrew, source: "elevenlabs",
                                            imageSource: source, audio: audio, image: image))
            }
        } else {
            let files = try await find(name, photos: false)
            var recordings = Set<Data>()
            let labels = [("First recording","הקלטה ראשונה"), ("Second recording","הקלטה שנייה"), ("Third recording","הקלטה שלישית")]
            for (url,source) in files.prefix(6) {
                try Task.checkCancellation()
                guard let data = try? await load(URLRequest(url: url), 8_388_608),
                      let sound = try? SoundMedia.recording(data, extension: url.pathExtension),
                      recordings.insert(sound).inserted else { continue }
                let label = labels[recordings.count - 1]
                let photo = try await picture()
                try await receive(SoundPair(english: label.0, hebrew: label.1, source: source,
                                            imageSource: photo.1, audio: sound, image: photo.0))
                if recordings.count == 3 { break }
            }
        }
    }
}
