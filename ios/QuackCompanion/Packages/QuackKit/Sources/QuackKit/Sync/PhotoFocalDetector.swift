// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import CoreGraphics
import CoreVideo
import Foundation
import ImageIO
import UniformTypeIdentifiers
import Vision
#if canImport(UIKit)
import UIKit
#endif

/// Canonical zero-PII provenance tag for photo focal points (mirrors Rust `screensaver.rs`).
public enum PhotoFocalSource: String, Codable, Hashable, Sendable {
    case visionFace = "vision_face"
    case visionAttention = "vision_attention"
    case visionDefault = "vision_default"
    case manual = "manual"
    case saliency = "saliency"
    case `default` = "default"

    public var isVisionDerived: Bool {
        switch self {
        case .visionFace, .visionAttention, .visionDefault:
            return true
        case .manual, .saliency, .default:
            return false
        }
    }

    public var isClientAuthoritative: Bool {
        isVisionDerived || self == .manual
    }
}

/// Normalized top-left focal point (`x: 0..1` left->right, `y: 0..1` top->bottom) in the upright
/// display orientation of the photo.
public struct PhotoFocalPoint: Codable, Hashable, Sendable {
    public let x: Double
    public let y: Double
    public let source: PhotoFocalSource
    public let faceCount: Int

    public init(x: Double, y: Double, source: PhotoFocalSource, faceCount: Int = 0) {
        self.x = Self.clampUnit(x, fallback: 0.5)
        self.y = Self.clampUnit(y, fallback: 0.35)
        self.source = source
        self.faceCount = max(0, faceCount)
    }

    /// POSIX decimal string (`0.0000`..`1.0000`) safe for HTTP headers in every device locale.
    public var headerX: String {
        Self.formatHeaderCoord(x)
    }

    /// POSIX decimal string (`0.0000`..`1.0000`) safe for HTTP headers in every device locale.
    public var headerY: String {
        Self.formatHeaderCoord(y)
    }

    public static func defaultFor(
        width: Int,
        height: Int,
        source: PhotoFocalSource = .visionDefault
    ) -> PhotoFocalPoint {
        let fy = height > width ? 0.30 : 0.38
        return PhotoFocalPoint(x: 0.5, y: fy, source: source, faceCount: 0)
    }

    private static func clampUnit(_ value: Double, fallback: Double) -> Double {
        guard value.isFinite else { return fallback }
        return min(max(value, 0.0), 1.0)
    }

    private static func formatHeaderCoord(_ value: Double) -> String {
        String(format: "%.4f", locale: Locale(identifier: "en_US_POSIX"), value)
    }
}

public struct PhotoFocalUpdateItem: Codable, Hashable, Sendable {
    public let assetId: String
    public let focalX: Double
    public let focalY: Double
    public let focalSource: String

    enum CodingKeys: String, CodingKey {
        case assetId = "asset_id"
        case focalX = "focal_x"
        case focalY = "focal_y"
        case focalSource = "focal_source"
    }

    public init(assetId: String, focal: PhotoFocalPoint) {
        self.assetId = assetId
        self.focalX = focal.x
        self.focalY = focal.y
        self.focalSource = focal.source.rawValue
    }

    public init(assetId: String, focalX: Double, focalY: Double, focalSource: String) {
        self.assetId = assetId
        self.focalX = focalX
        self.focalY = focalY
        self.focalSource = focalSource
    }
}

public struct PhotoFocalBackfillResponse: Codable, Hashable, Sendable {
    public let ok: Bool
    public let albumId: String?
    public let updated: Int
    public let unchanged: Int
    public let skipped: Int

    enum CodingKeys: String, CodingKey {
        case ok, updated, unchanged, skipped
        case albumId = "album_id"
    }

    public init(ok: Bool = true, albumId: String? = nil, updated: Int = 0, unchanged: Int = 0, skipped: Int = 0) {
        self.ok = ok
        self.albumId = albumId
        self.updated = updated
        self.unchanged = unchanged
        self.skipped = skipped
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ok = try c.decodeIfPresent(Bool.self, forKey: .ok) ?? false
        albumId = try c.decodeIfPresent(String.self, forKey: .albumId)
        updated = try c.decodeIfPresent(Int.self, forKey: .updated) ?? 0
        unchanged = try c.decodeIfPresent(Int.self, forKey: .unchanged) ?? 0
        skipped = try c.decodeIfPresent(Int.self, forKey: .skipped) ?? 0
    }
}

/// On-device Apple Vision people-first focal-point detector (Neural Engine, zero cloud / zero deps).
///
/// Detection order:
/// 1. `VNDetectFaceRectanglesRequest` -> area-weighted centroid blended with group union box and
///    upper-headroom expansion so foreheads/hair stay framed in both 16:10 Landscape and 10:16 Portrait.
/// 2. Fallback when no faces are found: `VNGenerateAttentionBasedSaliencyImageRequest` (salient
///    objects first, then attention heatmap centroid).
/// 3. Orientation-aware upper-center default (`y = 0.30` portrait, `0.38` landscape).
public enum PhotoFocalDetector {

    /// Convert a Vision normalized bounding box (origin at bottom-left, `y` increases upward)
    /// into top-left normalized coordinates (origin at top-left, `y` increases downward).
    public static func visionBoxToTopLeft(_ box: CGRect) -> CGRect {
        let minX = clamp01(box.minX)
        let maxX = clamp01(box.maxX)
        let topY = clamp01(1.0 - box.maxY)
        let bottomY = clamp01(1.0 - box.minY)
        return CGRect(
            x: minX,
            y: topY,
            width: max(0.0, maxX - minX),
            height: max(0.0, bottomY - topY)
        )
    }

    /// Aggregate one or more Vision bottom-left face bounding boxes into a single top-left
    /// normalized focal point with upper-headroom bias for foreheads and hair.
    public static func aggregateFaceBoxes(_ visionBoxes: [CGRect]) -> PhotoFocalPoint? {
        let topLeftBoxes = visionBoxes
            .map(visionBoxToTopLeft)
            .filter { $0.width > 0.001 && $0.height > 0.001 }
        guard !topLeftBoxes.isEmpty else { return nil }

        let maxArea = topLeftBoxes.map { Double($0.width * $0.height) }.max() ?? 0.0
        guard maxArea > 0.0 else { return nil }

        // Drop tiny background bystanders / poster faces (<12% of largest face area) so primary
        // subjects remain anchored while keeping close multi-person groups (e.g. parent + child).
        let areaFloor = max(0.0004, maxArea * 0.12)
        let kept = topLeftBoxes.filter { Double($0.width * $0.height) >= areaFloor }
        guard !kept.isEmpty else { return nil }

        var totalWeight = 0.0
        var sumX = 0.0
        var sumY = 0.0
        var unionMinX = 1.0
        var unionMaxX = 0.0
        var unionMinY = 1.0
        var unionMaxY = 0.0

        for face in kept {
            let area = Double(face.width * face.height)
            // Expand each tight face box upward (+42% height for forehead/hair) and slightly
            // downward (+10% for chin) & sideways (+12%) to build a head-safe box.
            let headMinX = max(0.0, Double(face.minX) - 0.12 * Double(face.width))
            let headMaxX = min(1.0, Double(face.maxX) + 0.12 * Double(face.width))
            let headMinY = max(0.0, Double(face.minY) - 0.42 * Double(face.height))
            let headMaxY = min(1.0, Double(face.maxY) + 0.10 * Double(face.height))

            let headCenterX = (headMinX + headMaxX) * 0.5
            let headCenterY = (headMinY + headMaxY) * 0.5

            totalWeight += area
            sumX += area * headCenterX
            sumY += area * headCenterY

            unionMinX = min(unionMinX, headMinX)
            unionMaxX = max(unionMaxX, headMaxX)
            unionMinY = min(unionMinY, headMinY)
            unionMaxY = max(unionMaxY, headMaxY)
        }

        guard totalWeight > 0.0 else { return nil }
        let centroidX = sumX / totalWeight
        let centroidY = sumY / totalWeight

        if kept.count == 1 {
            return PhotoFocalPoint(x: centroidX, y: centroidY, source: .visionFace, faceCount: 1)
        }

        // For group shots, blend area-weighted centroid with union box center (slight upper bias
        // on Y so tall subjects' heads aren't sliced when standing next to shorter kids).
        let unionCenterX = (unionMinX + unionMaxX) * 0.5
        let unionAnchorY = unionMinY + (unionMaxY - unionMinY) * 0.44
        let fx = 0.60 * centroidX + 0.40 * unionCenterX
        let fy = 0.55 * centroidY + 0.45 * unionAnchorY
        return PhotoFocalPoint(x: fx, y: fy, source: .visionFace, faceCount: kept.count)
    }

    /// Aggregate Vision attention-saliency salient object rectangles (bottom-left normalized) into
    /// a top-left normalized focal point with gentle headroom bias.
    public static func aggregateSalientBoxes(_ visionBoxes: [CGRect]) -> PhotoFocalPoint? {
        let topLeftBoxes = visionBoxes
            .map(visionBoxToTopLeft)
            .filter { $0.width > 0.005 && $0.height > 0.005 }
        guard !topLeftBoxes.isEmpty else { return nil }

        var totalWeight = 0.0
        var sumX = 0.0
        var sumY = 0.0
        var unionMinX = 1.0
        var unionMaxX = 0.0
        var unionMinY = 1.0
        var unionMaxY = 0.0

        for box in topLeftBoxes {
            let area = Double(box.width * box.height)
            let cx = Double(box.midX)
            // Mild upward nudge (-5% of box height) protects heads on pets/people turned away.
            let cy = max(0.0, Double(box.midY) - 0.05 * Double(box.height))

            totalWeight += area
            sumX += area * cx
            sumY += area * cy

            unionMinX = min(unionMinX, Double(box.minX))
            unionMaxX = max(unionMaxX, Double(box.maxX))
            unionMinY = min(unionMinY, Double(box.minY))
            unionMaxY = max(unionMaxY, Double(box.maxY))
        }

        guard totalWeight > 0.0 else { return nil }
        let centroidX = sumX / totalWeight
        let centroidY = sumY / totalWeight
        let unionX = (unionMinX + unionMaxX) * 0.5
        let unionY = unionMinY + (unionMaxY - unionMinY) * 0.46

        let fx = topLeftBoxes.count == 1 ? centroidX : (0.65 * centroidX + 0.35 * unionX)
        let fy = topLeftBoxes.count == 1 ? centroidY : (0.65 * centroidY + 0.35 * unionY)
        return PhotoFocalPoint(x: fx, y: fy, source: .visionAttention, faceCount: 0)
    }

    /// Extract a top-left normalized focal point from `VNSaliencyImageObservation.pixelBuffer`
    /// (`OneComponent32Float` CoreVideo heatmap whose memory row 0 is the top edge of the oriented
    /// image, i.e. top-left scanline origin).
    public static func focalFromAttentionHeatmap(_ pixelBuffer: CVPixelBuffer) -> PhotoFocalPoint? {
        guard CVPixelBufferGetPixelFormatType(pixelBuffer) == kCVPixelFormatType_OneComponent32Float else {
            return nil
        }
        CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }

        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        guard width > 0, height > 0, let baseAddress = CVPixelBufferGetBaseAddress(pixelBuffer) else {
            return nil
        }
        let bytesPerRow = CVPixelBufferGetBytesPerRow(pixelBuffer)

        var maxVal: Float = 0.0
        for row in 0..<height {
            let rowPtr = baseAddress.advanced(by: row * bytesPerRow).assumingMemoryBound(to: Float.self)
            for col in 0..<width {
                let v = rowPtr[col]
                if v.isFinite && v > maxVal {
                    maxVal = v
                }
            }
        }
        guard maxVal > 0.15 else { return nil }

        let threshold = maxVal * 0.60
        var weightSum = 0.0
        var wxSum = 0.0
        var wySum = 0.0
        for row in 0..<height {
            let rowPtr = baseAddress.advanced(by: row * bytesPerRow).assumingMemoryBound(to: Float.self)
            // CoreVideo CVPixelBuffer memory row 0 is the TOP edge of the oriented image.
            let ny = (Double(row) + 0.5) / Double(height)
            for col in 0..<width {
                let v = rowPtr[col]
                if v.isFinite && v >= threshold {
                    let w = Double(v - threshold) + 0.02
                    let nx = (Double(col) + 0.5) / Double(width)
                    weightSum += w
                    wxSum += w * nx
                    wySum += w * ny
                }
            }
        }
        guard weightSum > 0.0 else { return nil }
        return PhotoFocalPoint(
            x: wxSum / weightSum,
            y: wySum / weightSum,
            source: .visionAttention,
            faceCount: 0
        )
    }

    /// Return upright display `(width, height)` after applying an EXIF orientation transform.
    public static func orientedDimensions(
        width: Int,
        height: Int,
        orientation: CGImagePropertyOrientation
    ) -> (width: Int, height: Int) {
        switch orientation {
        case .left, .right, .leftMirrored, .rightMirrored:
            return (height, width)
        case .up, .down, .upMirrored, .downMirrored:
            return (width, height)
        @unknown default:
            return (width, height)
        }
    }

    /// Map an EXIF orientation tag (`1...8`) to `CGImagePropertyOrientation`.
    public static func cgImageOrientation(fromExifRawValue rawValue: UInt32?) -> CGImagePropertyOrientation {
        guard let rawValue, let orientation = CGImagePropertyOrientation(rawValue: rawValue) else {
            return .up
        }
        return orientation
    }

    #if canImport(UIKit)
    /// Map `UIImage.Orientation` to `CGImagePropertyOrientation` for Vision requests.
    public static func cgImageOrientation(from uiOrientation: UIImage.Orientation) -> CGImagePropertyOrientation {
        switch uiOrientation {
        case .up: return .up
        case .down: return .down
        case .left: return .left
        case .right: return .right
        case .upMirrored: return .upMirrored
        case .downMirrored: return .downMirrored
        case .leftMirrored: return .leftMirrored
        case .rightMirrored: return .rightMirrored
        @unknown default: return .up
        }
    }
    #endif

    /// Run Apple Vision face detection with attention-saliency fallback on a `CGImage`.
    /// When `orientation` is supplied, Vision returns normalized bounding boxes already rotated
    /// into upright display coordinates.
    public static func detect(
        cgImage: CGImage,
        orientation: CGImagePropertyOrientation = .up
    ) -> PhotoFocalPoint {
        let (orientedW, orientedH) = orientedDimensions(
            width: cgImage.width,
            height: cgImage.height,
            orientation: orientation
        )
        let handler = VNImageRequestHandler(cgImage: cgImage, orientation: orientation, options: [:])

        let faceRequest = VNDetectFaceRectanglesRequest()
        do {
            try handler.perform([faceRequest])
            if let faces = faceRequest.results, !faces.isEmpty {
                let boxes = faces.map(\.boundingBox)
                if let point = aggregateFaceBoxes(boxes) {
                    return point
                }
            }
        } catch {
            // Fall through to attention-based saliency.
        }

        let saliencyRequest = VNGenerateAttentionBasedSaliencyImageRequest()
        do {
            try handler.perform([saliencyRequest])
            if let observation = saliencyRequest.results?.first {
                // Prefer the continuous attention heatmap peak (tightly localized on off-center
                // subjects), falling back to coarse `salientObjects` bounding boxes.
                if let point = focalFromAttentionHeatmap(observation.pixelBuffer) {
                    return point
                }
                if let objects = observation.salientObjects, !objects.isEmpty {
                    let boxes = objects.map(\.boundingBox)
                    if let point = aggregateSalientBoxes(boxes) {
                        return point
                    }
                }
            }
        } catch {
            // Fall through to orientation-aware default.
        }

        return PhotoFocalPoint.defaultFor(width: orientedW, height: orientedH, source: .visionDefault)
    }

    /// Analyze a `CGImageSource` by baking EXIF orientation into a bounded thumbnail before Vision.
    public static func detect(imageSource: CGImageSource, maxPixelSize: Int = 640) -> PhotoFocalPoint? {
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceThumbnailMaxPixelSize: max(64, maxPixelSize),
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true
        ]
        guard let cgImage = CGImageSourceCreateThumbnailAtIndex(imageSource, 0, options as CFDictionary) else {
            return nil
        }
        return detect(cgImage: cgImage, orientation: .up)
    }

    /// Single-pass downscale + EXIF-orientation bake + Vision focal analysis + EXIF-stripped JPEG
    /// encoding so uploaded pixels and computed focal coordinates are guaranteed to share the exact
    /// same upright coordinate space.
    public static func downscaleAndAnalyze(
        _ source: CGImageSource,
        maxLongEdgePixels: Int = 1600,
        jpegQuality: CGFloat = 0.85
    ) -> (jpegData: Data, focal: PhotoFocalPoint)? {
        let thumbnailOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceThumbnailMaxPixelSize: maxLongEdgePixels,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true
        ]
        guard let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, thumbnailOptions as CFDictionary) else {
            return nil
        }

        let focal = detect(cgImage: cgImage, orientation: .up)

        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            output as CFMutableData,
            UTType.jpeg.identifier as CFString,
            1,
            nil
        ) else {
            return nil
        }
        let destinationOptions: [CFString: Any] = [
            kCGImageDestinationLossyCompressionQuality: jpegQuality
        ]
        CGImageDestinationAddImage(destination, cgImage, destinationOptions as CFDictionary)
        guard CGImageDestinationFinalize(destination) else {
            return nil
        }
        return (output as Data, focal)
    }

    private static func clamp01(_ value: CGFloat) -> CGFloat {
        guard value.isFinite else { return 0.0 }
        return min(max(value, 0.0), 1.0)
    }
}
