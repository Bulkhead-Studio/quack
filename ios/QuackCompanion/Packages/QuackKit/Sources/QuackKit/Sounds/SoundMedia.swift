// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import AudioToolbox
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// Decode locally, discard metadata and cap both the working set and playback length.
/// No audio output device or audio session is opened by conversion.
public enum SoundMedia {
    public enum Failure: Error { case invalidImage, invalidAudio, tooLarge }

    public static func imported(_ url: URL, image: Bool) throws -> Data {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        let file = try FileHandle(forReadingFrom: url)
        defer { try? file.close() }
        let limit = 12 * 1_024 * 1_024
        guard let bytes = try file.read(upToCount: limit + 1), bytes.count <= limit else { throw Failure.tooLarge }
        if image { return try photo(bytes) }
        return try recording(bytes, extension: url.pathExtension)
    }

    public static func photo(_ input: Data) throws -> Data {
        guard input.count <= 12 * 1_024 * 1_024,
              let source = CGImageSourceCreateWithData(input as CFData, nil),
              let info = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = info[kCGImagePropertyPixelWidth] as? Int,
              let height = info[kCGImagePropertyPixelHeight] as? Int,
              (800...16_384).contains(width), (800...16_384).contains(height),
              width * height <= 60_000_000 else { throw Failure.invalidImage }
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: 2560
        ]
        guard let original = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary),
              original.width >= 1280, original.height >= 800,
              let context = CGContext(data: nil, width: 1280, height: 800, bitsPerComponent: 8,
                                      bytesPerRow: 0, space: CGColorSpaceCreateDeviceRGB(),
                                      bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue) else { throw Failure.invalidImage }
        let scale = max(1280 / CGFloat(original.width), 800 / CGFloat(original.height))
        let w = CGFloat(original.width) * scale, h = CGFloat(original.height) * scale
        context.interpolationQuality = .high
        context.draw(original, in: CGRect(x: (1280 - w) / 2, y: (800 - h) / 2, width: w, height: h))
        let data = NSMutableData()
        guard let image = context.makeImage(),
              let output = CGImageDestinationCreateWithData(data, UTType.jpeg.identifier as CFString, 1, nil)
        else { throw Failure.invalidImage }
        CGImageDestinationAddImage(output, image, [kCGImageDestinationLossyCompressionQuality: 0.86] as CFDictionary)
        guard CGImageDestinationFinalize(output), data.length < 2_000_000 else { throw Failure.invalidImage }
        return data as Data
    }

    public static func recording(_ input: Data, extension ext: String) throws -> Data {
        guard !input.isEmpty, input.count <= 12 * 1_024 * 1_024,
              ["mp3","m4a","wav","aif","aiff","flac","caf","aac"].contains(ext.lowercased()) else {
            throw Failure.invalidAudio
        }
        let temp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            .appendingPathExtension(ext.lowercased())
        defer { try? FileManager.default.removeItem(at: temp) }
        try input.write(to: temp, options: .privateSoundFile)
        var reference: ExtAudioFileRef?
        guard ExtAudioFileOpenURL(temp as CFURL, &reference) == noErr, let file = reference else {
            throw Failure.invalidAudio
        }
        defer { ExtAudioFileDispose(file) }
        var format = AudioStreamBasicDescription(
            mSampleRate: 24_000, mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 2, mFramesPerPacket: 1, mBytesPerFrame: 2,
            mChannelsPerFrame: 1, mBitsPerChannel: 16, mReserved: 0)
        guard ExtAudioFileSetProperty(file, kExtAudioFileProperty_ClientDataFormat,
                                      UInt32(MemoryLayout.size(ofValue: format)), &format) == noErr else {
            throw Failure.invalidAudio
        }
        // A short Core Audio read is not necessarily EOF. MP3 and WAV
        // decoders can each return several chunks before the 5.5 s cap.
        let capacity = 132_000
        var samples = [Int16](repeating: 0, count: capacity)
        var frames = 0
        try samples.withUnsafeMutableBytes { buffer in
            while frames < capacity {
                var next = UInt32(min(16_384, capacity - frames))
                var buffers = AudioBufferList(mNumberBuffers: 1, mBuffers: AudioBuffer(
                    mNumberChannels: 1, mDataByteSize: 2 * next, mData: buffer.baseAddress?.advanced(by: 2 * frames)))
                guard ExtAudioFileRead(file, &next, &buffers) == noErr else { throw Failure.invalidAudio }
                if next == 0 { break }
                frames += Int(next)
            }
        }
        guard frames >= 12_000 else { throw Failure.invalidAudio }
        let count = UInt32(frames)
        samples.removeLast(capacity - frames)
        let peak = samples.reduce(0) { max($0, abs(Int($1))) }
        guard peak >= 256, let high = samples.max(), let low = samples.min(),
              Int(high) - Int(low) >= 512 else { throw Failure.invalidAudio }
        let gain = min(3.0, 26_000.0 / Double(peak))
        for i in samples.indices {
            let envelope = min(1.0, Double(i) / 120, Double(samples.count - i - 1) / 720)
            samples[i] = Int16((Double(samples[i]) * gain * envelope).rounded()).littleEndian
        }
        var out = Data("RIFF".utf8)
        func write<T: FixedWidthInteger>(_ n: T) {
            withUnsafeBytes(of: n.littleEndian) { out.append(contentsOf: $0) }
        }
        write(36 + 2 * count)
        out.append(Data("WAVEfmt ".utf8))
        write(UInt32(16))
        write(UInt16(1))
        write(UInt16(1))
        write(UInt32(24_000))
        write(UInt32(48_000))
        write(UInt16(2))
        write(UInt16(16))
        out.append(Data("data".utf8))
        write(2 * count)
        samples.withUnsafeBytes { out.append(contentsOf: $0) }
        return out
    }
}
