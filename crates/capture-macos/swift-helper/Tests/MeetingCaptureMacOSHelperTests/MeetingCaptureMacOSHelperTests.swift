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
        XCTAssertEqual(probe.helperBinaryName, "meeting-capture-macos-helper")
        XCTAssertEqual(probe.platform, "macOS")
    }
}
