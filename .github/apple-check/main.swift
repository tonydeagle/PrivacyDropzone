// Opens each original and its cleaned copy with Apple's frameworks and checks
// that they show the same picture, or play the same frames.
// Usage: apple-check <originals> <cleaned>

import AVFoundation
import CryptoKit
import Foundation
import ImageIO

struct Failure: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}

/// Hash of a picture's pixels in a fixed layout.
func pixels(_ image: CGImage) throws -> String {
    let row = image.width * 4
    var data = [UInt8](repeating: 0, count: row * image.height)
    try data.withUnsafeMutableBytes { buffer in
        guard
            let context = CGContext(
                data: buffer.baseAddress, width: image.width, height: image.height,
                bitsPerComponent: 8, bytesPerRow: row,
                space: CGColorSpace(name: CGColorSpace.sRGB)!,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else { throw Failure("no drawing context") }
        context.draw(
            image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
    }
    let hash = SHA256.hash(data: data).prefix(8).map { String(format: "%02x", $0) }.joined()
    return "\(image.width)x\(image.height) \(hash)"
}

/// The main picture as stored, and as shown with its rotation applied.
func photo(_ url: URL) throws -> (summary: String, gps: Bool) {
    guard let source = CGImageSourceCreateWithURL(url as CFURL, nil) else {
        throw Failure("cannot open")
    }
    let index = CGImageSourceGetPrimaryImageIndex(source)
    guard let stored = CGImageSourceCreateImageAtIndex(source, index, nil) else {
        throw Failure("cannot decode")
    }
    let options =
        [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: 1024,
        ] as CFDictionary
    guard let shown = CGImageSourceCreateThumbnailAtIndex(source, index, options) else {
        throw Failure("cannot decode upright")
    }
    let properties =
        CGImageSourceCopyPropertiesAtIndex(source, index, nil) as? [CFString: Any] ?? [:]
    let summary = "stored \(try pixels(stored)), shown \(try pixels(shown))"
    return (summary, properties[kCGImagePropertyGPSDictionary] != nil)
}

/// Every decoded frame with its time, plus duration, rotation and sound.
func video(_ url: URL) async throws -> (summary: String, gps: Bool) {
    let asset = AVURLAsset(url: url)
    guard try await asset.load(.isPlayable) else { throw Failure("not playable") }
    let duration = try await asset.load(.duration)
    let sounds = try await asset.loadTracks(withMediaType: .audio).count
    guard let track = try await asset.loadTracks(withMediaType: .video).first else {
        throw Failure("no video track")
    }
    let turn = try await track.load(.preferredTransform)
    let reader = try AVAssetReader(asset: asset)
    let output = AVAssetReaderTrackOutput(
        track: track,
        outputSettings: [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA
        ])
    reader.add(output)
    guard reader.startReading() else {
        throw reader.error ?? Failure("cannot start decoding")
    }
    var frames = 0
    var hasher = SHA256()
    while let sample = output.copyNextSampleBuffer() {
        guard let buffer = CMSampleBufferGetImageBuffer(sample) else { continue }
        let time = CMSampleBufferGetPresentationTimeStamp(sample)
        hasher.update(data: Data("\(time.value)/\(time.timescale)".utf8))
        CVPixelBufferLockBaseAddress(buffer, .readOnly)
        let base = CVPixelBufferGetBaseAddress(buffer)!
        let stride = CVPixelBufferGetBytesPerRow(buffer)
        for y in 0..<CVPixelBufferGetHeight(buffer) {
            hasher.update(
                bufferPointer: UnsafeRawBufferPointer(
                    start: base + y * stride, count: CVPixelBufferGetWidth(buffer) * 4))
        }
        CVPixelBufferUnlockBaseAddress(buffer, .readOnly)
        frames += 1
    }
    guard reader.status == .completed, frames > 0 else {
        throw reader.error ?? Failure("decoding stopped after \(frames) frames")
    }
    let hash = hasher.finalize().prefix(8).map { String(format: "%02x", $0) }.joined()
    var gps = false
    for format in try await asset.load(.availableMetadataFormats) {
        for item in try await asset.loadMetadata(for: format) {
            let name = (item.identifier?.rawValue ?? "").lowercased()
            gps = gps || name.contains("location") || name.contains("xyz")
        }
    }
    let summary =
        "\(frames) frames \(hash), \(duration.value)/\(duration.timescale) s, "
        + "\(sounds) sound, turn [\(turn.a) \(turn.b) \(turn.c) \(turn.d) \(turn.tx) \(turn.ty)]"
    return (summary, gps)
}

func examine(_ url: URL) async throws -> (summary: String, gps: Bool) {
    let isPhoto = ["heic", "heif"].contains(url.pathExtension.lowercased())
    return isPhoto ? try photo(url) : try await video(url)
}

let originals = URL(fileURLWithPath: CommandLine.arguments[1])
let cleaned = URL(fileURLWithPath: CommandLine.arguments[2])
let names = try FileManager.default.contentsOfDirectory(atPath: originals.path).sorted()
var same = 0
var skipped = 0
var failed = 0
for name in names {
    let before: (summary: String, gps: Bool)
    do {
        before = try await examine(originals.appendingPathComponent(name))
    } catch {
        // Says nothing about cleaning: Apple cannot open the original either.
        print("SKIP \(name): original: \(error)")
        skipped += 1
        continue
    }
    do {
        let after = try await examine(cleaned.appendingPathComponent(name))
        if after.summary != before.summary {
            throw Failure("differs\n  before: \(before.summary)\n  after:  \(after.summary)")
        }
        if after.gps { throw Failure("location is still there") }
        print("SAME \(name): \(after.summary); location before: \(before.gps), after: false")
        same += 1
    } catch {
        print("FAIL \(name): \(error)")
        failed += 1
    }
}
print("\(same) same, \(skipped) skipped, \(failed) failed")
// Mostly skipped files would make a pass meaningless.
exit(failed == 0 && same > skipped ? 0 : 1)
