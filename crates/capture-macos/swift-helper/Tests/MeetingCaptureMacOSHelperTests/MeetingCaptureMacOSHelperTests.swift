import AVFoundation
import XCTest
@testable import MeetingCaptureMacOSHelper

final class MeetingCaptureMacOSHelperTests: XCTestCase {
    func testProbePayloadReportsArtifactBackedTransport() {
        let probe = probePayload()

        XCTAssertEqual(probe.backendId, "macos")
        XCTAssertEqual(probe.helperBinaryName, "muesli-capture-macos-helper")
        XCTAssertEqual(probe.platform, "macOS")
        XCTAssertEqual(probe.transport, .artifactBacked)
    }

    func testPcmPeakDetectsNormalizedAmplitude() {
        let data = sampleData(frameCount: 3, amplitude: Int16.max)
        XCTAssertGreaterThan(pcmPeak(data: data), 0.99)
    }

    func testConvertPcmBufferResamplesToArchiveFormat() throws {
        let inputFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 16_000,
            channels: 2,
            interleaved: false
        )!
        let frameCount: AVAudioFrameCount = 1_600
        let buffer = AVAudioPCMBuffer(pcmFormat: inputFormat, frameCapacity: frameCount)!
        buffer.frameLength = frameCount

        for index in 0 ..< Int(frameCount) {
            let sample = Float(index % 32) / 32.0
            buffer.floatChannelData![0][index] = sample
            buffer.floatChannelData![1][index] = sample * 0.5
        }

        let conversion = try convertPCMBuffer(buffer, to: archiveFormat)

        XCTAssertEqual(conversion.inputFrameCount, 1_600)
        XCTAssertEqual(conversion.frameCount, 4_800)
        XCTAssertEqual(
            conversion.data.count,
            conversion.frameCount * MemoryLayout<Int16>.size
        )
        XCTAssertGreaterThan(pcmPeak(data: conversion.data), 0.01)
    }

    func testTimelineWriterInsertsSilenceForGaps() throws {
        let url = temporaryFileURL(name: "gap.wav")
        let writer = try TimelinePcmWriter(url: url, enabled: true)
        let packet = sampleData(frameCount: 480, amplitude: 4_000)

        try writer.append(data: packet, frameCount: 480, timestampSeconds: 0.0)
        try writer.append(data: packet, frameCount: 480, timestampSeconds: 0.020)
        try writer.finalize()

        let manifest = writer.manifestEntry()
        let bytes = try Data(contentsOf: url)

        XCTAssertEqual(manifest.insertedSilenceFrames, 480)
        XCTAssertEqual(manifest.totalTimelineFrames, 1_440)
        XCTAssertEqual(bytes.count, 44 + (1_440 * archiveFrameBytes))
    }

    func testTimelineWriterClampsSmallNegativeJitter() throws {
        let url = temporaryFileURL(name: "jitter.wav")
        let writer = try TimelinePcmWriter(url: url, enabled: true)
        let packet = sampleData(frameCount: 480, amplitude: 4_000)
        let slightlyEarlyStart = Double(480 - Int(jitterToleranceFrames / 2)) / archiveSampleRateHz

        try writer.append(data: packet, frameCount: 480, timestampSeconds: 0.0)
        try writer.append(
            data: packet,
            frameCount: 480,
            timestampSeconds: slightlyEarlyStart
        )
        try writer.finalize()

        let manifest = writer.manifestEntry()

        XCTAssertEqual(manifest.insertedSilenceFrames, 0)
        XCTAssertEqual(manifest.discontinuityCount, 0)
        XCTAssertEqual(manifest.totalTimelineFrames, 960)
    }

    func testTimelineWriterCountsLargeOverlapAsDiscontinuity() throws {
        let url = temporaryFileURL(name: "overlap.wav")
        let writer = try TimelinePcmWriter(url: url, enabled: true)
        let packet = sampleData(frameCount: 480, amplitude: 4_000)

        try writer.append(data: packet, frameCount: 480, timestampSeconds: 0.0)
        try writer.append(data: packet, frameCount: 480, timestampSeconds: 0.005)
        try writer.finalize()

        let manifest = writer.manifestEntry()

        XCTAssertEqual(manifest.insertedSilenceFrames, 0)
        XCTAssertEqual(manifest.discontinuityCount, 1)
        XCTAssertEqual(manifest.totalTimelineFrames, 960)
    }

    func testTimestampSecondsUsesSampleTime() {
        let time = AVAudioTime(sampleTime: 4_800, atRate: 48_000)
        XCTAssertEqual(timestampSeconds(from: time) ?? -1, 0.1, accuracy: 0.0001)
    }

    func testTimestampSecondsPrefersHostTime() {
        let time = AVAudioTime(
            hostTime: AudioConvertNanosToHostTime(250_000_000),
            sampleTime: 4_800,
            atRate: 48_000
        )
        XCTAssertEqual(timestampSeconds(from: time) ?? -1, 0.25, accuracy: 0.0001)
    }

    func testInputTimestampSecondsPrefersHostTime() {
        var timestamp = AudioTimeStamp()
        timestamp.mHostTime = AudioConvertNanosToHostTime(250_000_000)
        timestamp.mSampleTime = 4_800
        timestamp.mFlags = [.hostTimeValid, .sampleTimeValid]

        let value = withUnsafePointer(to: &timestamp) { pointer in
            timestampSeconds(from: pointer, sampleRate: 48_000)
        }

        XCTAssertEqual(value ?? -1, 0.25, accuracy: 0.0001)
    }

    func testInputTimestampSecondsFallsBackToSampleTime() {
        var timestamp = AudioTimeStamp()
        timestamp.mSampleTime = 9_600
        timestamp.mFlags = [.sampleTimeValid]

        let value = withUnsafePointer(to: &timestamp) { pointer in
            timestampSeconds(from: pointer, sampleRate: 48_000)
        }

        XCTAssertEqual(value ?? -1, 0.2, accuracy: 0.0001)
    }

    func testParseAudioObjectIDSupportsDecimalAndHex() {
        XCTAssertEqual(parseAudioObjectID("42"), AudioObjectID(42))
        XCTAssertEqual(parseAudioObjectID("0x2A"), AudioObjectID(42))
        XCTAssertEqual(parseAudioObjectID("  0X2a  "), AudioObjectID(42))
    }

    func testParseAudioObjectIDRejectsBlankAndInvalidValues() {
        XCTAssertNil(parseAudioObjectID(""))
        XCTAssertNil(parseAudioObjectID("   "))
        XCTAssertNil(parseAudioObjectID("built-in-mic"))
    }

    func testTimelineWriterIgnoresLateAppendsAfterFinalize() throws {
        let outputURL = temporaryFileURL(name: "late-append.wav")
        let writer = try TimelinePcmWriter(url: outputURL, enabled: true)

        try writer.append(data: sampleData(frameCount: 480, amplitude: 1_500), frameCount: 480, timestampSeconds: 0.0)
        try writer.finalize()
        try writer.append(data: sampleData(frameCount: 480, amplitude: 2_500), frameCount: 480, timestampSeconds: 0.01)

        let entry = writer.manifestEntry()
        XCTAssertEqual(entry.totalTimelineFrames, 480)
        let fileData = try Data(contentsOf: outputURL)
        XCTAssertEqual(fileData.count, 44 + 480 * archiveFrameBytes)
    }

    func testTimelineWriterIgnoresNonFiniteTimestamps() throws {
        let outputURL = temporaryFileURL(name: "non-finite.wav")
        let writer = try TimelinePcmWriter(url: outputURL, enabled: true)
        let packet = sampleData(frameCount: 480, amplitude: 2_000)

        try writer.append(data: packet, frameCount: 480, timestampSeconds: 1.0)
        try writer.append(data: packet, frameCount: 480, timestampSeconds: .nan)
        try writer.append(data: packet, frameCount: 480, timestampSeconds: .infinity)
        try writer.finalize()

        let entry = writer.manifestEntry()
        XCTAssertEqual(entry.totalTimelineFrames, 1_440)
        XCTAssertEqual(entry.insertedSilenceFrames, 0)
    }

    func testTimelineWriterRebasesImplausibleClockDomainJump() throws {
        let outputURL = temporaryFileURL(name: "clock-jump.wav")
        let writer = try TimelinePcmWriter(url: outputURL, enabled: true)
        let packet = sampleData(frameCount: 480, amplitude: 3_000)

        try writer.append(data: packet, frameCount: 480, timestampSeconds: 1.0)
        // Simulate switching from sampleTime (~1s) to hostTime (~500,000s since boot)
        try writer.append(data: packet, frameCount: 480, timestampSeconds: 500_000.0)
        try writer.append(data: packet, frameCount: 480, timestampSeconds: 500_000.01)
        try writer.finalize()

        let entry = writer.manifestEntry()
        XCTAssertEqual(entry.discontinuityCount, 1)
        XCTAssertEqual(entry.insertedSilenceFrames, 0)
        XCTAssertEqual(entry.totalTimelineFrames, 1_440)
    }

    private func temporaryFileURL(name: String) -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
            .appendingPathComponent(name)
    }

    private func sampleData(frameCount: Int, amplitude: Int16) -> Data {
        let samples = Array(repeating: amplitude, count: frameCount)
        return samples.withUnsafeBufferPointer { pointer in
            Data(buffer: pointer)
        }
    }
}
