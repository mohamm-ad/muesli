import AVFoundation
import CoreAudio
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

    func testTimelineWriterRebasesBackwardClockResetAndTracksSubsequentGaps() throws {
        let outputURL = temporaryFileURL(name: "backward-clock-reset.wav")
        let writer = try TimelinePcmWriter(url: outputURL, enabled: true)
        let oneSecondPacket = sampleData(frameCount: 48_000, amplitude: 2_000)
        let tenMsPacket = sampleData(frameCount: 480, amplitude: 2_000)

        // Advance timeline to 2.0s on the first device.
        try writer.append(data: oneSecondPacket, frameCount: 48_000, timestampSeconds: 0.0)
        try writer.append(data: oneSecondPacket, frameCount: 48_000, timestampSeconds: 1.0)
        // Simulate a route switch where the new device resets sampleTime back to 0.0s.
        try writer.append(data: tenMsPacket, frameCount: 480, timestampSeconds: 0.0)
        try writer.append(data: tenMsPacket, frameCount: 480, timestampSeconds: 0.01)
        // Now introduce a real 0.1s dropout on the new device (0.02 -> 0.12).
        try writer.append(data: tenMsPacket, frameCount: 480, timestampSeconds: 0.12)
        try writer.finalize()

        let entry = writer.manifestEntry()
        XCTAssertEqual(entry.discontinuityCount, 1)
        XCTAssertEqual(entry.insertedSilenceFrames, 4_800)
        XCTAssertEqual(entry.totalTimelineFrames, 96_000 + 480 + 480 + 4_800 + 480)
    }

    func testSystemAudioTapRebuildsWhenDefaultOutputDeviceChanges() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let airpods = SystemAudioOutputRoute(deviceID: 20, deviceUID: "airpods", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let sink = try makeSink(name: "switch-route.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        XCTAssertEqual(capture.activeRoute, speakers)
        XCTAssertEqual(backend.startedRoutes, [speakers])

        backend.setCurrentRoute(airpods)
        backend.fireDefaultOutputChanged()

        waitUntil(timeout: 1.0) {
            backend.startedRoutes == [speakers, airpods]
        }

        XCTAssertEqual(capture.activeRoute, airpods)
        XCTAssertEqual(backend.stoppedRoutes, [speakers])

        capture.stop()
        XCTAssertEqual(backend.stoppedRoutes, [speakers, airpods])
        XCTAssertEqual(backend.activeListenerCount, 0)
    }

    func testSystemAudioTapSkipsRebuildWhenDefaultOutputDidNotChange() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let sink = try makeSink(name: "spurious-route.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        backend.fireDefaultOutputChanged()
        Thread.sleep(forTimeInterval: 0.08)

        XCTAssertEqual(backend.startedRoutes, [speakers])
        XCTAssertEqual(backend.stoppedRoutes, [])

        capture.stop()
        XCTAssertEqual(backend.stoppedRoutes, [speakers])
    }

    func testSystemAudioTapRebuildsWhenOutputSampleRateChanges() throws {
        let airpodsA2DP = SystemAudioOutputRoute(deviceID: 20, deviceUID: "airpods", nominalSampleRateHz: 48_000)
        let airpodsHFP = SystemAudioOutputRoute(deviceID: 20, deviceUID: "airpods", nominalSampleRateHz: 16_000)
        let backend = MockSystemAudioTapBackend(initialRoute: airpodsA2DP)
        let sink = try makeSink(name: "sample-rate-switch.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        backend.setCurrentRoute(airpodsHFP)
        backend.fireRouteFormatChanged()

        waitUntil(timeout: 1.0) {
            backend.startedRoutes == [airpodsA2DP, airpodsHFP]
        }

        XCTAssertEqual(capture.activeRoute, airpodsHFP)
        XCTAssertEqual(backend.stoppedRoutes, [airpodsA2DP])
        capture.stop()
    }

    func testSystemAudioTapCoalescesRapidDefaultOutputSwitches() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let display = SystemAudioOutputRoute(deviceID: 15, deviceUID: "display", nominalSampleRateHz: 48_000)
        let airpods = SystemAudioOutputRoute(deviceID: 20, deviceUID: "airpods", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let sink = try makeSink(name: "coalesce-route.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 60_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        backend.setCurrentRoute(display)
        backend.fireDefaultOutputChanged()
        backend.setCurrentRoute(airpods)
        backend.fireDefaultOutputChanged()

        waitUntil(timeout: 1.0) {
            backend.startedRoutes == [speakers, airpods]
        }

        XCTAssertEqual(capture.activeRoute, airpods)
        XCTAssertEqual(backend.stoppedRoutes, [speakers])
        capture.stop()
    }

    func testSystemAudioTapRetriesTransientRebuildFailureAndRecovers() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let airpods = SystemAudioOutputRoute(deviceID: 20, deviceUID: "airpods", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let warnings = WarningRecorder()
        let sink = try makeSink(name: "retry-route.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            onWarning: { warnings.record($0) },
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 30_000_000,
            maxRestartRetries: 2
        )

        try capture.start()
        backend.setNextStartFailures(1)
        backend.setCurrentRoute(airpods)
        backend.fireDefaultOutputChanged()

        waitUntil(timeout: 1.0) {
            capture.activeRoute == airpods
        }

        XCTAssertEqual(backend.startedRoutes, [speakers, airpods])
        XCTAssertEqual(backend.stoppedRoutes, [speakers])
        XCTAssertFalse(warnings.all().isEmpty)
        capture.stop()
    }

    func testSystemAudioTapRefreshesListenersOnCoreAudioServiceRestart() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let sink = try makeSink(name: "service-restart.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        XCTAssertEqual(backend.listenerRegistrationCount, 1)

        backend.fireServiceRestarted()

        waitUntil(timeout: 1.0) {
            backend.startedRoutes.count == 2
        }

        XCTAssertEqual(backend.listenerRegistrationCount, 2)
        XCTAssertEqual(backend.activeListenerCount, 1)
        XCTAssertEqual(backend.stoppedRoutes, [speakers])
        capture.stop()
        XCTAssertEqual(backend.activeListenerCount, 0)
    }

    func testSystemAudioTapStopCancelsPendingRestart() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let airpods = SystemAudioOutputRoute(deviceID: 20, deviceUID: "airpods", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let sink = try makeSink(name: "cancel-restart.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 80_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        backend.setCurrentRoute(airpods)
        backend.fireDefaultOutputChanged()
        capture.stop()

        Thread.sleep(forTimeInterval: 0.14)

        XCTAssertEqual(backend.startedRoutes, [speakers])
        XCTAssertEqual(backend.stoppedRoutes, [speakers])
        XCTAssertNil(capture.activeRoute)
        XCTAssertEqual(backend.activeListenerCount, 0)
    }

    func testSystemAudioTapRetriesListenerRefreshAfterServiceRestartFailure() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let warnings = WarningRecorder()
        let sink = try makeSink(name: "listener-retry.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            onWarning: { warnings.record($0) },
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 30_000_000,
            maxRestartRetries: 2
        )

        try capture.start()
        XCTAssertEqual(backend.listenerRegistrationCount, 1)

        // Simulate coreaudiod restart where listener re-registration fails once while tap rebuild succeeds.
        backend.setNextListenerFailures(1)
        backend.fireServiceRestarted()

        waitUntil(timeout: 1.0) {
            backend.listenerRegistrationCount == 2
        }

        // The healthy rebuilt tap should not be torn down a second time just to retry listeners.
        XCTAssertEqual(backend.startedRoutes.count, 2)
        XCTAssertEqual(backend.stoppedRoutes, [speakers])
        XCTAssertEqual(backend.activeListenerCount, 1)
        XCTAssertFalse(warnings.all().isEmpty)
        capture.stop()
        XCTAssertEqual(backend.activeListenerCount, 0)
    }

    func testSystemAudioTapRetriesBothListenerRefreshAndTapStartAfterServiceRestart() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let sink = try makeSink(name: "both-retry.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 30_000_000,
            maxRestartRetries: 2
        )

        try capture.start()
        XCTAssertEqual(backend.listenerRegistrationCount, 1)

        backend.setNextListenerFailures(1)
        backend.setNextStartFailures(1)
        backend.fireServiceRestarted()

        waitUntil(timeout: 1.0) {
            backend.listenerRegistrationCount == 2 && backend.startedRoutes.count == 2
        }

        XCTAssertEqual(capture.activeRoute, speakers)
        XCTAssertEqual(backend.activeListenerCount, 1)
        capture.stop()
        XCTAssertEqual(backend.activeListenerCount, 0)
    }

    func testSystemAudioTapRebuildsWhenFormatChangesWithUnknownNominalSampleRate() throws {
        let virtualDevice = SystemAudioOutputRoute(deviceID: 30, deviceUID: "virtual-out", nominalSampleRateHz: nil)
        let backend = MockSystemAudioTapBackend(initialRoute: virtualDevice)
        let sink = try makeSink(name: "unknown-rate-format.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        backend.fireRouteFormatChanged(forceRebuild: false)

        waitUntil(timeout: 1.0) {
            backend.startedRoutes.count == 2
        }

        XCTAssertEqual(backend.stoppedRoutes, [virtualDevice])
        capture.stop()
    }

    func testSystemAudioTapRebuildsOnForcedStreamFormatChange() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let sink = try makeSink(name: "forced-stream-format.wav")
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()
        backend.fireRouteFormatChanged(forceRebuild: true)

        waitUntil(timeout: 1.0) {
            backend.startedRoutes.count == 2
        }

        XCTAssertEqual(backend.stoppedRoutes, [speakers])
        capture.stop()
    }

    func testSystemAudioTapStreamsAndAlignsAudioAcrossSampleRateSwitch() throws {
        let speakers = SystemAudioOutputRoute(deviceID: 10, deviceUID: "speakers", nominalSampleRateHz: 48_000)
        let airpodsHFP = SystemAudioOutputRoute(deviceID: 20, deviceUID: "airpods", nominalSampleRateHz: 16_000)
        let backend = MockSystemAudioTapBackend(initialRoute: speakers)
        let outputURL = temporaryFileURL(name: "switch-audio.wav")
        let sink = try SourceArtifactSink(
            source: .systemAudio,
            outputURL: outputURL,
            enabled: true,
            writer: EventWriter(),
            diagnosticsWriter: nil
        )
        let capture = SystemAudioTapCapture(
            sink: sink,
            backend: backend,
            restartDebounceNanoseconds: 20_000_000,
            retryDelayNanoseconds: 20_000_000
        )

        try capture.start()

        // Deliver 10ms of 48kHz stereo float32 audio at t = 10.0s.
        let speakersFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 48_000,
            channels: 2,
            interleaved: false
        )!
        let speakersBuffer = makeFloatPcmBuffer(format: speakersFormat, frameCount: 480, amplitude: 0.4)
        backend.deliverInput(buffer: speakersBuffer, hostTimeSeconds: 10.0)

        // Switch to 16kHz mono Bluetooth HFP and deliver 10ms at t = 10.1s (90ms gap after 10.01s).
        backend.setCurrentRoute(airpodsHFP)
        backend.fireDefaultOutputChanged()
        waitUntil(timeout: 1.0) {
            capture.activeRoute == airpodsHFP
        }

        let airpodsFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 16_000,
            channels: 1,
            interleaved: false
        )!
        let airpodsBuffer = makeFloatPcmBuffer(format: airpodsFormat, frameCount: 160, amplitude: 0.5)
        backend.deliverInput(buffer: airpodsBuffer, hostTimeSeconds: 10.1)

        capture.stop()
        sink.finalize()

        let entry = sink.manifestEntry()
        XCTAssertTrue(entry.recorded)
        XCTAssertEqual(entry.droppedCallbackCount, 0)
        XCTAssertEqual(entry.discontinuityCount, 0)
        XCTAssertEqual(entry.insertedSilenceFrames, 4_320)
        XCTAssertEqual(entry.totalTimelineFrames, 480 + 4_320 + 480)
        let fileData = try Data(contentsOf: outputURL)
        XCTAssertEqual(fileData.count, 44 + Int(entry.totalTimelineFrames) * archiveFrameBytes)
    }

    private func makeFloatPcmBuffer(
        format: AVAudioFormat,
        frameCount: AVAudioFrameCount,
        amplitude: Float
    ) -> AVAudioPCMBuffer {
        let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: frameCount)!
        buffer.frameLength = frameCount
        for channel in 0 ..< Int(format.channelCount) {
            let samples = buffer.floatChannelData![channel]
            for index in 0 ..< Int(frameCount) {
                samples[index] = amplitude * Float(sin(Double(index) * 0.1))
            }
        }
        return buffer
    }

    private func makeSink(name: String) throws -> SourceArtifactSink {
        try SourceArtifactSink(
            source: .systemAudio,
            outputURL: temporaryFileURL(name: name),
            enabled: true,
            writer: EventWriter(),
            diagnosticsWriter: nil
        )
    }

    private func waitUntil(timeout: TimeInterval, condition: () -> Bool) {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if condition() {
                return
            }
            Thread.sleep(forTimeInterval: 0.01)
        }
        XCTFail("timed out waiting for condition")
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

private final class WarningRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var messages: [String] = []

    func record(_ message: String) {
        lock.lock()
        messages.append(message)
        lock.unlock()
    }

    func all() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return messages
    }
}

private final class MockSystemAudioTapBackend: SystemAudioTapBackend, @unchecked Sendable {
    private let lock = NSLock()
    private var currentRoute: SystemAudioOutputRoute
    private var remainingStartFailures = 0
    private var remainingListenerFailures = 0
    private var _startedRoutes: [SystemAudioOutputRoute] = []
    private var _stoppedRoutes: [SystemAudioOutputRoute] = []
    private var _listenerRegistrationCount = 0
    private var _activeListenerCount = 0
    private var defaultOutputChangedHandler: (@Sendable () -> Void)?
    private var serviceRestartedHandler: (@Sendable () -> Void)?
    private var routeFormatChangedHandler: (@Sendable (Bool) -> Void)?
    private var inputHandler: (@Sendable (
        UnsafePointer<AudioBufferList>?,
        UnsafePointer<AudioTimeStamp>?,
        AVAudioFormat
    ) -> Void)?

    init(initialRoute: SystemAudioOutputRoute) {
        self.currentRoute = initialRoute
    }

    var startedRoutes: [SystemAudioOutputRoute] {
        lock.lock()
        defer { lock.unlock() }
        return _startedRoutes
    }

    var stoppedRoutes: [SystemAudioOutputRoute] {
        lock.lock()
        defer { lock.unlock() }
        return _stoppedRoutes
    }

    var listenerRegistrationCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return _listenerRegistrationCount
    }

    var activeListenerCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return _activeListenerCount
    }

    func setCurrentRoute(_ route: SystemAudioOutputRoute) {
        lock.lock()
        currentRoute = route
        lock.unlock()
    }

    func setNextStartFailures(_ count: Int) {
        lock.lock()
        remainingStartFailures = count
        lock.unlock()
    }

    func setNextListenerFailures(_ count: Int) {
        lock.lock()
        remainingListenerFailures = count
        lock.unlock()
    }

    func fireDefaultOutputChanged() {
        lock.lock()
        let handler = defaultOutputChangedHandler
        lock.unlock()
        handler?()
    }

    func fireServiceRestarted() {
        lock.lock()
        let handler = serviceRestartedHandler
        lock.unlock()
        handler?()
    }

    func fireRouteFormatChanged(forceRebuild: Bool = false) {
        lock.lock()
        let handler = routeFormatChangedHandler
        lock.unlock()
        handler?(forceRebuild)
    }

    func deliverInput(buffer: AVAudioPCMBuffer, hostTimeSeconds: Double) {
        lock.lock()
        let handler = inputHandler
        lock.unlock()
        var timestamp = AudioTimeStamp()
        timestamp.mHostTime = AudioConvertNanosToHostTime(UInt64((hostTimeSeconds * 1_000_000_000.0).rounded()))
        timestamp.mFlags = [.hostTimeValid]
        withUnsafePointer(to: &timestamp) { timePtr in
            handler?(buffer.audioBufferList, timePtr, buffer.format)
        }
    }

    func currentDefaultOutputRoute() throws -> SystemAudioOutputRoute {
        lock.lock()
        defer { lock.unlock() }
        return currentRoute
    }

    func startTap(
        for route: SystemAudioOutputRoute,
        controlQueue: DispatchQueue,
        onRouteFormatChanged: @escaping @Sendable (_ forceRebuild: Bool) -> Void,
        onInput: @escaping @Sendable (
            UnsafePointer<AudioBufferList>?,
            UnsafePointer<AudioTimeStamp>?,
            AVAudioFormat
        ) -> Void
    ) throws -> SystemAudioTapSession {
        lock.lock()
        if remainingStartFailures > 0 {
            remainingStartFailures -= 1
            lock.unlock()
            throw HelperError.protocol("transient output device startup failure")
        }
        _startedRoutes.append(route)
        routeFormatChangedHandler = onRouteFormatChanged
        inputHandler = onInput
        lock.unlock()

        return SystemAudioTapSession(route: route) { [weak self] in
            guard let self else { return }
            self.lock.lock()
            self._stoppedRoutes.append(route)
            self.lock.unlock()
        }
    }

    func registerSystemListeners(
        on queue: DispatchQueue,
        onDefaultOutputChanged: @escaping @Sendable () -> Void,
        onServiceRestarted: @escaping @Sendable () -> Void
    ) throws -> @Sendable () -> Void {
        lock.lock()
        if remainingListenerFailures > 0 {
            remainingListenerFailures -= 1
            lock.unlock()
            throw HelperError.protocol("transient Core Audio listener registration failure")
        }
        _listenerRegistrationCount += 1
        _activeListenerCount += 1
        defaultOutputChangedHandler = {
            queue.async {
                onDefaultOutputChanged()
            }
        }
        serviceRestartedHandler = {
            queue.async {
                onServiceRestarted()
            }
        }
        lock.unlock()

        let removed = LockedFlag()
        return { [weak self] in
            guard removed.markOnce(), let self else { return }
            self.lock.lock()
            self._activeListenerCount -= 1
            self.lock.unlock()
        }
    }
}

private final class LockedFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var value = false

    func markOnce() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if value {
            return false
        }
        value = true
        return true
    }
}
