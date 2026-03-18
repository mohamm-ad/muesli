import XCTest
@testable import MeetingCaptureMacOSHelper

final class MeetingCaptureMacOSHelperTests: XCTestCase {
    func testChunkDurationMatchesProtocolWindow() {
        XCTAssertEqual(durationMs(for: chunkSizeBytes), chunkDurationMs)
    }

    func testPcmPeakDetectsNormalizedAmplitude() {
        let samples: [Int16] = [0, Int16.max, Int16.min + 1]
        let data = samples.withUnsafeBufferPointer { pointer in
            Data(buffer: UnsafeBufferPointer(start: pointer.baseAddress, count: pointer.count))
        }

        XCTAssertGreaterThan(pcmPeak(data: data), 0.99)
    }

    func testProbePayloadNamesExpectedHelper() {
        let probe = probePayload()
        XCTAssertEqual(probe.backendId, "macos")
        XCTAssertEqual(probe.helperBinaryName, "museli-capture-macos-helper")
        XCTAssertEqual(probe.platform, "macOS")
    }

    func testNormalizedStartMsUsesFirstTimestampAsBaseline() {
        var baseline: Double?

        let first = normalizedStartMsFromPresentationTime(
            presentationTimeSeconds: 12.345,
            baselineSeconds: &baseline
        )
        let second = normalizedStartMsFromPresentationTime(
            presentationTimeSeconds: 12.595,
            baselineSeconds: &baseline
        )

        XCTAssertEqual(first, 0)
        XCTAssertEqual(second, 250)
    }

    func testNormalizedStartMsKeepsSourcesIndependent() {
        var systemBaseline: Double?
        var microphoneBaseline: Double?

        let systemStart = normalizedStartMsFromPresentationTime(
            presentationTimeSeconds: 4.000,
            baselineSeconds: &systemBaseline
        )
        let microphoneStart = normalizedStartMsFromPresentationTime(
            presentationTimeSeconds: 9.500,
            baselineSeconds: &microphoneBaseline
        )
        let microphoneNext = normalizedStartMsFromPresentationTime(
            presentationTimeSeconds: 9.750,
            baselineSeconds: &microphoneBaseline
        )

        XCTAssertEqual(systemStart, 0)
        XCTAssertEqual(microphoneStart, 0)
        XCTAssertEqual(microphoneNext, 250)
    }
}
