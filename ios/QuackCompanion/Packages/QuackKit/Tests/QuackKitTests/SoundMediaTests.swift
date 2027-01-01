// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import CoreGraphics
import Foundation
import ImageIO
import Testing
import UniformTypeIdentifiers
@testable import QuackKit

// A synthetic PCM pulse and solid colors exercise the real decoders. Neither
// the test suite nor the review pipeline needs to open an audio output device.
private func wave(_ n: Int, count: Int = 24_000) -> Data {
    var out = Data("RIFF".utf8)
    func put<T: FixedWidthInteger>(_ value: T) {
        withUnsafeBytes(of: value.littleEndian) { out.append(contentsOf: $0) }
    }
    put(UInt32(36 + 2 * count))
    out.append(Data("WAVEfmt ".utf8))
    put(UInt32(16))
    put(UInt16(1))
    put(UInt16(1))
    put(UInt32(24_000))
    put(UInt32(48_000))
    put(UInt16(2))
    put(UInt16(16))
    out.append(Data("data".utf8))
    put(UInt32(2 * count))
    for i in 0..<count { put(Int16(n == 0 ? 0 : (i % n == 0 ? 3_000 : -2_000))) }
    return out
}

private func picture(_ n: Int) throws -> Data {
    let context = try #require(CGContext(data: nil, width: 1600, height: 1200, bitsPerComponent: 8,
                                         bytesPerRow: 0, space: CGColorSpaceCreateDeviceRGB(),
                                         bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue))
    context.setFillColor(red: CGFloat(n) / 4, green: 0.25, blue: 0.5, alpha: 1)
    context.fill(CGRect(x: 0, y: 0, width: 1600, height: 1200))
    let image = try #require(context.makeImage())
    let data = NSMutableData()
    let destination = try #require(CGImageDestinationCreateWithData(
        data, UTType.png.identifier as CFString, 1, nil))
    CGImageDestinationAddImage(destination, image, nil)
    #expect(CGImageDestinationFinalize(destination))
    return data as Data
}

private actor FixtureSource {
    var received = [SoundPair]()
    var generated = 0
    var savesBeforeEachRequest = [Int]()

    func load(_ request: URLRequest, limit: Int) throws -> Data {
        let url = try #require(request.url)
        #expect(request.value(forHTTPHeaderField: "Authorization") == nil)
        if url.host == "api.elevenlabs.io" {
            #expect(request.httpMethod == "POST")
            #expect(url.query == "output_format=wav_24000")
            #expect(request.value(forHTTPHeaderField: "Accept") == "audio/wav")
            #expect(request.value(forHTTPHeaderField: "xi-api-key") == "test-only")
            savesBeforeEachRequest.append(received.count)
            generated += 1
            return wave(generated + 4)
        }
        #expect(request.value(forHTTPHeaderField: "xi-api-key") == nil)
        if url.host == "upload.wikimedia.org" {
            return try picture(Int(url.deletingPathExtension().lastPathComponent)!)
        }
        if url.host == "cdn.freesound.org" {
            return wave(Int(url.deletingPathExtension().lastPathComponent)!)
        }
        #expect(url.host == "api.openverse.org")
        let photos = url.path.contains("images")
        let results = (1...3).map { n in
            ["title": photos ? "Scene" : "Helicopter hover", "license": "cc0",
             "id": UUID().uuidString.lowercased(), "source": photos ? "wikimedia" : "freesound",
             "url": photos ? "https://upload.wikimedia.org/wikipedia/commons/a/b/\(n).png"
                            : "https://cdn.freesound.org/previews/0/\(n + 4).wav"]
        }
        return try JSONSerialization.data(withJSONObject: ["results": results])
    }

    func save(_ pair: SoundPair) {
        received.append(pair)
    }
}

@Suite("Silent phone media conversion")
struct SoundMediaTests {
    @Test("Canonical media discards metadata, bounds duration, fades edges and rejects silence")
    func encoding() throws {
        let data = try SoundMedia.recording(wave(7, count: 150_000), extension: "wav")
        #expect(data.count == 44 + 132_000 * 2)
        #expect(String(decoding: data.prefix(4), as: UTF8.self) == "RIFF")
        #expect(String(decoding: data[36..<40], as: UTF8.self) == "data")
        #expect(data[44] == 0 && data[45] == 0 && data.suffix(2) == Data([0,0]))
        #expect(throws: SoundMedia.Failure.self) { try SoundMedia.recording(wave(0), extension: "wav") }
        #expect(throws: SoundMedia.Failure.self) { try SoundMedia.recording(wave(2, count: 2000), extension: "wav") }
        #expect(throws: SoundMedia.Failure.self) { try SoundMedia.photo(Data([1,2])) }
        let image = try SoundMedia.photo(picture(1))
        let src = try #require(CGImageSourceCreateWithData(image as CFData, nil))
        let properties = try #require(CGImageSourceCopyPropertiesAtIndex(src, 0, nil) as? [CFString: Any])
        #expect(CGImageSourceGetType(src) as String? == UTType.jpeg.identifier)
        #expect(properties[kCGImagePropertyPixelWidth] as? Int == 1280)
        #expect(properties[kCGImagePropertyPixelHeight] as? Int == 800)
        #expect(properties[kCGImagePropertyGPSDictionary] == nil)
    }

    @Test("Each result is saved before requesting another and recordings never use a paid endpoint",
          arguments: ["helicopter","dragon"])
    func batch(_ name: String) async throws {
        let source = FixtureSource()
        let client = SoundSources { request, limit in try await source.load(request, limit: limit) }
        let group = SoundRequestGroup.merge(["a":[SoundRequest(id: "q", name: name)]])[0]
        var draft = SoundDraft(homeID: "home", group: group)
        draft.reserved = ["a"]
        let started = draft.beginSourcing()
        #expect(started)
        let fantasy = name == "dragon"
        try await client.prepare(draft, key: fantasy ? "test-only" : nil) { pair in await source.save(pair) }
        let results = await source.received
        #expect(results.count == 3)
        #expect(Set(results.map(\.audio)).count == 3)
        #expect(Set(results.map(\.image)).count == 3)
        #expect(results.allSatisfy { $0.imageSource.hasPrefix("openverse:") && !$0.image.isEmpty })
        #expect(results.allSatisfy { $0.source.hasPrefix(fantasy ? "elevenlabs" : "freesound:") })
        #expect(await source.savesBeforeEachRequest == (fantasy ? [0,1,2] : []))
        #expect(await source.generated == (fantasy ? 3 : 0))

        // Optional interop fixture. These are only the generated pulse and
        // solid-color test cards above, never a paired room or phone draft.
        draft.choices = results.map { pair in
            var item = SoundChoice(pair: pair)
            item.auditioned = true
            item.selected = true
            return item
        }
        let approved = draft.approve(rooms: ["a", "b"])
        #expect(approved)
        let package = try #require(draft.publication(room: "b", home: "home", owner: true))
        let encoded = try JSONEncoder().encode(package)
        #expect(encoded.count < 10 * 1024 * 1024)
        if let directory = ProcessInfo.processInfo.environment["QUACK_SOUND_WIRE_DIR"] {
            try encoded.write(to: URL(fileURLWithPath: directory).appendingPathComponent(name + ".json"),
                              options: .atomic)
        }
    }
}
