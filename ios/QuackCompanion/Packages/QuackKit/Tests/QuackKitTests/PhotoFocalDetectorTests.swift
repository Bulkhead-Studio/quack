// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import CoreGraphics
import CoreVideo
import Foundation
import ImageIO
import Testing
import UniformTypeIdentifiers
import Vision
@testable import QuackKit

@Suite("Photo Focal Point Detection, Orientation Mapping & Backfill Planning")
struct PhotoFocalDetectorTests {

    @Test("Maps Vision bottom-left face coordinates to top-left with upper-headroom bias")
    func visionBoxCoordinateConversionAndSingleFaceHeadroom() {
        // Vision bottom-left box near the top of the image: minY=0.72, height=0.16 (maxY=0.88).
        let topFaceVision = CGRect(x: 0.42, y: 0.72, width: 0.16, height: 0.16)
        let topLeft = PhotoFocalDetector.visionBoxToTopLeft(topFaceVision)
        #expect(abs(topLeft.minX - 0.42) < 1e-6)
        #expect(abs(topLeft.minY - 0.12) < 1e-6)
        #expect(abs(topLeft.width - 0.16) < 1e-6)
        #expect(abs(topLeft.height - 0.16) < 1e-6)

        let topFocal = PhotoFocalDetector.aggregateFaceBoxes([topFaceVision])
        #expect(topFocal != nil)
        #expect(topFocal?.source == .visionFace)
        #expect(topFocal?.faceCount == 1)
        #expect(abs((topFocal?.x ?? 0) - 0.50) < 0.01)
        // Face center is y=0.20; headroom expansion pulls focal_y upward toward eyes/forehead (~0.174).
        #expect((topFocal?.y ?? 1.0) < 0.20)
        #expect((topFocal?.y ?? 0.0) > 0.12)

        // Vision bottom-left box near the bottom-right corner: minX=0.78, minY=0.06, 0.16x0.16.
        let bottomRightVision = CGRect(x: 0.78, y: 0.06, width: 0.16, height: 0.16)
        let brFocal = PhotoFocalDetector.aggregateFaceBoxes([bottomRightVision])
        #expect(brFocal != nil)
        #expect((brFocal?.x ?? 0.0) > 0.80)
        #expect((brFocal?.y ?? 0.0) > 0.78)
    }

    @Test("Aggregates multi-face group shots with upper bias and ignores tiny background bystanders")
    func multiFaceAggregationAndBystanderFiltering() {
        // Tall parent (top-left y=0.10..0.24) + shorter child (top-left y=0.48..0.60)
        let parentVision = CGRect(x: 0.26, y: 1.0 - 0.24, width: 0.14, height: 0.14)
        let childVision = CGRect(x: 0.56, y: 1.0 - 0.60, width: 0.12, height: 0.12)
        // Tiny distant bystander in far corner (<12% of parent area)
        let bystanderVision = CGRect(x: 0.90, y: 0.05, width: 0.03, height: 0.03)

        let groupFocal = PhotoFocalDetector.aggregateFaceBoxes([parentVision, childVision, bystanderVision])
        #expect(groupFocal != nil)
        #expect(groupFocal?.source == .visionFace)
        // Bystander filtered out, keeping both parent and child.
        #expect(groupFocal?.faceCount == 2)
        // Horizontally centered between parent (~0.33) and child (~0.62).
        #expect((groupFocal?.x ?? 0.0) > 0.40 && (groupFocal?.x ?? 1.0) < 0.55)
        // Vertically biased toward upper half so tall parent's head stays framed.
        #expect((groupFocal?.y ?? 1.0) < 0.36)
        #expect((groupFocal?.y ?? 0.0) > 0.18)
    }

    @Test("POSIX header formatting clamps invalid values and never emits locale commas")
    func headerFormattingIsPosixAndBounded() {
        let clamped = PhotoFocalPoint(x: 1.42, y: -0.25, source: .visionFace, faceCount: 2)
        #expect(clamped.x == 1.0)
        #expect(clamped.y == 0.0)
        #expect(clamped.headerX == "1.0000")
        #expect(clamped.headerY == "0.0000")

        let nanSafe = PhotoFocalPoint(x: .nan, y: .infinity, source: .visionDefault)
        #expect(nanSafe.x == 0.5)
        #expect(nanSafe.y == 0.35)
        #expect(nanSafe.headerX == "0.5000")
        #expect(nanSafe.headerY == "0.3500")
    }

    @Test("Apple Vision attention saliency tracks off-center targets across landscape, portrait, and EXIF rotations")
    func visionAttentionAndExifOrientationRoundTrip() throws {
        // 1. Upright Landscape (480x320) with bright subject near right-upper quadrant (x=0.82, y=0.28).
        let landCG = try makeSyntheticSubjectImage(
            width: 480,
            height: 320,
            subjectCenterX: 0.82,
            subjectCenterY: 0.28,
            radius: 44
        )
        let landFocal = PhotoFocalDetector.detect(cgImage: landCG, orientation: .up)
        #expect(landFocal.source == .visionAttention || landFocal.source == .visionFace)
        #expect(landFocal.x > 0.65, "expected landscape right-side subject focal_x > 0.65, got \(landFocal.x)")
        #expect(landFocal.y < 0.50, "expected landscape upper subject focal_y < 0.50, got \(landFocal.y)")

        // 2. Upright Portrait (320x480) with bright subject near top-center (x=0.50, y=0.18).
        let portCG = try makeSyntheticSubjectImage(
            width: 320,
            height: 480,
            subjectCenterX: 0.50,
            subjectCenterY: 0.18,
            radius: 46
        )
        let portFocal = PhotoFocalDetector.detect(cgImage: portCG, orientation: .up)
        #expect(portFocal.source == .visionAttention || portFocal.source == .visionFace)
        #expect(portFocal.y < 0.38, "expected portrait top subject focal_y < 0.38, got \(portFocal.y)")

        // 3. EXIF .right (orientation 6 — standard iPhone portrait photo stored landscape rotated 90° CCW).
        // Rotate the upright portrait pixels 90° CCW into a 480x320 raw buffer and tag EXIF = 6 (.right).
        let rawForExifRight = try rotateCGImage90CCW(portCG)
        #expect(rawForExifRight.width == 480 && rawForExifRight.height == 320)
        let directRotated = PhotoFocalDetector.detect(cgImage: rawForExifRight, orientation: .right)
        #expect(directRotated.y < 0.38, "direct Vision with .right orientation must map top subject to y < 0.38, got \(directRotated.y)")

        let jpegWithExifRight = try encodeJPEG(rawForExifRight, exifOrientation: .right)
        let sourceRight = try #require(CGImageSourceCreateWithData(jpegWithExifRight as CFData, nil))
        let analyzedRight = try #require(PhotoFocalDetector.downscaleAndAnalyze(sourceRight, maxLongEdgePixels: 640))
        #expect(analyzedRight.focal.y < 0.38, "downscaleAndAnalyze with EXIF .right must keep focal_y < 0.38, got \(analyzedRight.focal.y)")
        #expect(abs(analyzedRight.focal.x - directRotated.x) < 0.12)
        #expect(abs(analyzedRight.focal.y - directRotated.y) < 0.12)

        // Confirm output JPEG is physically upright portrait (width < height) and stripped of EXIF orientation.
        let outSource = try #require(CGImageSourceCreateWithData(analyzedRight.jpegData as CFData, nil))
        let outProps = CGImageSourceCopyPropertiesAtIndex(outSource, 0, nil) as? [CFString: Any]
        let outW = outProps?[kCGImagePropertyPixelWidth] as? Int ?? 0
        let outH = outProps?[kCGImagePropertyPixelHeight] as? Int ?? 0
        #expect(outH > outW, "output JPEG must be upright portrait after transform bake, got \(outW)x\(outH)")

        // 4. EXIF .down (orientation 3 — 180° rotated): upright subject at top-left (0.20, 0.22).
        let topLeftCG = try makeSyntheticSubjectImage(
            width: 480,
            height: 320,
            subjectCenterX: 0.20,
            subjectCenterY: 0.22,
            radius: 44
        )
        let rawForExifDown = try rotateCGImage180(topLeftCG)
        let directDown = PhotoFocalDetector.detect(cgImage: rawForExifDown, orientation: .down)
        #expect(directDown.x < 0.40, "EXIF .down top-left subject must have focal_x < 0.40, got \(directDown.x)")
        #expect(directDown.y < 0.45, "EXIF .down top-left subject must have focal_y < 0.45, got \(directDown.y)")

        let jpegWithExifDown = try encodeJPEG(rawForExifDown, exifOrientation: .down)
        let sourceDown = try #require(CGImageSourceCreateWithData(jpegWithExifDown as CFData, nil))
        let analyzedDown = try #require(PhotoFocalDetector.downscaleAndAnalyze(sourceDown, maxLongEdgePixels: 640))
        #expect(analyzedDown.focal.x < 0.40)
        #expect(analyzedDown.focal.y < 0.45)

        // 5. EXIF .left (orientation 8 — 90° CCW display rotation): raw pixels rotated 90° CW.
        let rawForExifLeft = try rotateCGImage90CW(portCG)
        let directLeft = PhotoFocalDetector.detect(cgImage: rawForExifLeft, orientation: .left)
        #expect(directLeft.y < 0.38, "EXIF .left top subject must have focal_y < 0.38, got \(directLeft.y)")
    }

    @Test("Attention saliency CVPixelBuffer heatmap orientation matches Vision top-left mapping")
    func saliencyHeatmapOrientationMatchesRealVisionBuffer() throws {
        // Place a vivid salient patch at the TOP-LEFT (0.18, 0.18) vs BOTTOM-RIGHT (0.82, 0.82)
        // and verify `focalFromAttentionHeatmap` on real Vision `pixelBuffer` agrees with top-left!
        let topLeftImg = try makeSyntheticSubjectImage(
            width: 480,
            height: 320,
            subjectCenterX: 0.18,
            subjectCenterY: 0.18,
            radius: 48
        )
        let bottomRightImg = try makeSyntheticSubjectImage(
            width: 480,
            height: 320,
            subjectCenterX: 0.82,
            subjectCenterY: 0.82,
            radius: 48
        )

        let reqTop = VNGenerateAttentionBasedSaliencyImageRequest()
        try VNImageRequestHandler(cgImage: topLeftImg, orientation: .up, options: [:]).perform([reqTop])
        let obsTop = try #require(reqTop.results?.first)
        let heatTop = try #require(PhotoFocalDetector.focalFromAttentionHeatmap(obsTop.pixelBuffer))
        #expect(heatTop.x < 0.42, "heatmap top-left x should be < 0.42, got \(heatTop.x)")
        #expect(heatTop.y < 0.45, "heatmap top-left y should be < 0.45, got \(heatTop.y)")

        let reqBottom = VNGenerateAttentionBasedSaliencyImageRequest()
        try VNImageRequestHandler(cgImage: bottomRightImg, orientation: .up, options: [:]).perform([reqBottom])
        let obsBottom = try #require(reqBottom.results?.first)
        let heatBottom = try #require(PhotoFocalDetector.focalFromAttentionHeatmap(obsBottom.pixelBuffer))
        #expect(heatBottom.x > 0.58, "heatmap bottom-right x should be > 0.58, got \(heatBottom.x)")
        #expect(heatBottom.y > 0.55, "heatmap bottom-right y should be > 0.55, got \(heatBottom.y)")
    }

    @Test("Manifest-aware PhotoDeltaPlan schedules focal backfill idempotently without re-uploading JPEGs")
    func photoDeltaPlannerBackfillSchedule() {
        let remote: [PhotoManifestEntry] = [
            // Legacy synced photo with no focal metadata -> needs backfill.
            PhotoManifestEntry(assetId: "a-legacy", filename: "11.jpg", sha256: "11", uploadedAt: 1),
            // Saliency-only photo -> upgradeable via Vision backfill.
            PhotoManifestEntry(
                assetId: "a-saliency",
                filename: "22.jpg",
                sha256: "22",
                uploadedAt: 2,
                focalX: 0.5,
                focalY: 0.5,
                focalSource: "saliency"
            ),
            // Already has Vision face focal -> skip (idempotent!).
            PhotoManifestEntry(
                assetId: "a-vision-face",
                filename: "33.jpg",
                sha256: "33",
                uploadedAt: 3,
                focalX: 0.4,
                focalY: 0.2,
                focalSource: "vision_face"
            ),
            // Already evaluated with vision_default -> skip (idempotent!).
            PhotoManifestEntry(
                assetId: "a-vision-default",
                filename: "44.jpg",
                sha256: "44",
                uploadedAt: 4,
                focalX: 0.5,
                focalY: 0.35,
                focalSource: "vision_default"
            ),
            // Removed from local album -> delete.
            PhotoManifestEntry(assetId: "a-deleted", filename: "55.jpg", sha256: "55", uploadedAt: 5),
        ]

        let plan = PhotoDeltaPlan.compute(
            localAssetIds: ["a-legacy", "a-saliency", "a-vision-face", "a-vision-default", "a-new"],
            remoteAssets: remote,
            allowDeletions: true
        )

        #expect(plan.assetIdsToUpload == ["a-new"])
        #expect(plan.assetIdsToBackfillFocal == ["a-legacy", "a-saliency"])
        #expect(plan.assetIdsToDelete == ["a-deleted"])
        #expect(plan.totalOperations == 4)
    }

    // MARK: - Synthetic Test Image Helpers (Upright Top-Left Coordinates)

    private func makeSyntheticSubjectImage(
        width: Int,
        height: Int,
        subjectCenterX: Double,
        subjectCenterY: Double,
        radius: Double
    ) throws -> CGImage {
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue
        let ctx = try #require(CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ))
        // Uniform neutral backdrop so only the subject attracts attention.
        ctx.setFillColor(red: 0.22, green: 0.25, blue: 0.30, alpha: 1.0)
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))

        // CGContext origin is bottom-left; convert desired top-left center to CGContext Y.
        let cx = subjectCenterX * Double(width)
        let cy = (1.0 - subjectCenterY) * Double(height)

        // High-contrast concentric vivid subject (gold outer + crimson core + dark eyes/stripes).
        ctx.setFillColor(red: 0.98, green: 0.80, blue: 0.16, alpha: 1.0)
        ctx.fillEllipse(in: CGRect(x: cx - radius, y: cy - radius, width: radius * 2, height: radius * 2))

        let inner = radius * 0.62
        ctx.setFillColor(red: 0.92, green: 0.18, blue: 0.32, alpha: 1.0)
        ctx.fillEllipse(in: CGRect(x: cx - inner, y: cy - inner, width: inner * 2, height: inner * 2))

        ctx.setFillColor(red: 0.08, green: 0.08, blue: 0.12, alpha: 1.0)
        let dot = radius * 0.18
        ctx.fillEllipse(in: CGRect(x: cx - radius * 0.32 - dot / 2, y: cy + radius * 0.12 - dot / 2, width: dot, height: dot))
        ctx.fillEllipse(in: CGRect(x: cx + radius * 0.32 - dot / 2, y: cy + radius * 0.12 - dot / 2, width: dot, height: dot))

        return try #require(ctx.makeImage())
    }

    private func rotateCGImage90CCW(_ image: CGImage) throws -> CGImage {
        let newW = image.height
        let newH = image.width
        let ctx = try #require(CGContext(
            data: nil,
            width: newW,
            height: newH,
            bitsPerComponent: 8,
            bytesPerRow: newW * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        // Rotate +90° CCW in CGContext coordinates (so EXIF .right = 90° CW restores upright).
        ctx.translateBy(x: CGFloat(newW), y: 0)
        ctx.rotate(by: .pi / 2)
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
        return try #require(ctx.makeImage())
    }

    private func rotateCGImage90CW(_ image: CGImage) throws -> CGImage {
        let newW = image.height
        let newH = image.width
        let ctx = try #require(CGContext(
            data: nil,
            width: newW,
            height: newH,
            bitsPerComponent: 8,
            bytesPerRow: newW * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        // Rotate -90° CW in CGContext coordinates (so EXIF .left = 90° CCW restores upright).
        ctx.translateBy(x: 0, y: CGFloat(newH))
        ctx.rotate(by: -.pi / 2)
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
        return try #require(ctx.makeImage())
    }

    private func rotateCGImage180(_ image: CGImage) throws -> CGImage {
        let ctx = try #require(CGContext(
            data: nil,
            width: image.width,
            height: image.height,
            bitsPerComponent: 8,
            bytesPerRow: image.width * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        ctx.translateBy(x: CGFloat(image.width), y: CGFloat(image.height))
        ctx.rotate(by: .pi)
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
        return try #require(ctx.makeImage())
    }

    private func encodeJPEG(_ image: CGImage, exifOrientation: CGImagePropertyOrientation) throws -> Data {
        let data = NSMutableData()
        let dest = try #require(CGImageDestinationCreateWithData(
            data as CFMutableData,
            UTType.jpeg.identifier as CFString,
            1,
            nil
        ))
        let opts: [CFString: Any] = [
            kCGImageDestinationLossyCompressionQuality: 0.92,
            kCGImagePropertyOrientation: exifOrientation.rawValue
        ]
        CGImageDestinationAddImage(dest, image, opts as CFDictionary)
        #expect(CGImageDestinationFinalize(dest))
        return data as Data
    }
}
