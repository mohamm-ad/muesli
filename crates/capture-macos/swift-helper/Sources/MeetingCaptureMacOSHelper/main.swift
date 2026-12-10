@preconcurrency import AVFoundation
import AudioToolbox
import CoreAudio
import Dispatch
import Foundation

let archiveSampleRateHz: Double = 48_000
let archiveChannelCount: AVAudioChannelCount = 1
let archiveFrameBytes = Int(archiveChannelCount) * MemoryLayout<Int16>.size
let jitterToleranceFrames: UInt64 = 48
let maxBackwardOverlapBeforeRebaseFrames: UInt64 = 4_800
let maxSilenceGapSeconds: Double = 60.0
let maxSilenceGapFrames = UInt64(maxSilenceGapSeconds * archiveSampleRateHz)
let archiveFormat = AVAudioFormat(
    commonFormat: .pcmFormatInt16,
    sampleRate: archiveSampleRateHz,
    channels: archiveChannelCount,
    interleaved: true
)!
let systemSourceFileName = "source-system.wav"
let microphoneSourceFileName = "source-microphone.wav"
let sourceManifestFileName = "source-manifest.json"
let diagnosticsFileName = "capture-diagnostics.jsonl"
let micDeviceEnv = "MUESLI_MACOS_MIC_DEVICE_ID"
let legacyMicDeviceEnv = "OSS_MEETING_TUI_MACOS_MIC_DEVICE_ID"

@main
enum MeetingCaptureMacOSHelperMain {
    static func main() async {
        let writer = EventWriter()
        do {
            let runner = HelperRunner(writer: writer)
            try await runner.run()
        } catch {
            writer.send(ErrorEvent(message: error.localizedDescription))
        }
    }
}

final class HelperRunner {
    private let writer: EventWriter
    private let decoder = JSONDecoder()

    init(writer: EventWriter) {
        self.writer = writer
    }

    func run() async throws {
        guard let command = try readCommand() else {
            return
        }

        switch command.type {
        case "probe":
            writer.send(ProbedEvent(probe: probePayload()))
        case "start-capture":
            try await runCapture(command: command)
        case "stop-capture":
            writer.send(ErrorEvent(message: "received stop before start"))
        default:
            writer.send(ErrorEvent(message: "unknown helper command \(command.type)"))
        }
    }

    private func runCapture(command: HelperCommand) async throws {
        let includeSystemAudio = command.includeSystemAudio ?? false
        let includeMicrophone = command.includeMicrophone ?? false
        guard includeSystemAudio || includeMicrophone else {
            throw HelperError.protocol("at least one capture source must be enabled")
        }
        guard let artifactDir = command.artifactDir, !artifactDir.isEmpty else {
            throw HelperError.protocol("capture helper requires an artifact_dir")
        }

        let controller = try FileBackedCaptureController(
            includeSystemAudio: includeSystemAudio,
            includeMicrophone: includeMicrophone,
            audioDir: URL(fileURLWithPath: artifactDir),
            retainDebugArtifacts: command.retainDebugArtifacts ?? false,
            writer: writer
        )
        try await controller.start()
        writer.send(
            ReadyEvent(
                backendId: "macos",
                detail: "Core Audio capture helper running"
            )
        )
        try await commandLoop()
        controller.stop()
        writer.send(StoppedEvent())
    }

    private func commandLoop() async throws {
        while let command = try readCommand() {
            switch command.type {
            case "stop-capture":
                return
            case "probe", "start-capture":
                writer.send(WarningEvent(message: "capture already started"))
            default:
                writer.send(WarningEvent(message: "ignoring unknown command \(command.type)"))
            }
        }
    }

    private func readCommand() throws -> HelperCommand? {
        guard let line = Swift.readLine(strippingNewline: true) else {
            return nil
        }
        guard let data = line.data(using: .utf8) else {
            throw HelperError.protocol("stdin command was not valid utf8")
        }
        return try decoder.decode(HelperCommand.self, from: data)
    }
}

final class FileBackedCaptureController {
    private let includeSystemAudio: Bool
    private let includeMicrophone: Bool
    private let audioDir: URL
    private let retainDebugArtifacts: Bool
    private let writer: EventWriter
    private let diagnosticsWriter: CaptureDiagnosticsWriter?
    private let systemSink: SourceArtifactSink
    private let microphoneSink: SourceArtifactSink
    private var systemCapture: SystemAudioTapCapture?
    private var microphoneCapture: MicrophoneCapture?

    init(
        includeSystemAudio: Bool,
        includeMicrophone: Bool,
        audioDir: URL,
        retainDebugArtifacts: Bool,
        writer: EventWriter
    ) throws {
        self.includeSystemAudio = includeSystemAudio
        self.includeMicrophone = includeMicrophone
        self.audioDir = audioDir
        self.retainDebugArtifacts = retainDebugArtifacts
        self.writer = writer
        self.diagnosticsWriter = retainDebugArtifacts
            ? CaptureDiagnosticsWriter(url: audioDir.appendingPathComponent(diagnosticsFileName))
            : nil
        self.systemSink = try SourceArtifactSink(
            source: .systemAudio,
            outputURL: audioDir.appendingPathComponent(systemSourceFileName),
            enabled: includeSystemAudio,
            writer: writer,
            diagnosticsWriter: diagnosticsWriter
        )
        self.microphoneSink = try SourceArtifactSink(
            source: .microphone,
            outputURL: audioDir.appendingPathComponent(microphoneSourceFileName),
            enabled: includeMicrophone,
            writer: writer,
            diagnosticsWriter: diagnosticsWriter
        )
    }

    func start() async throws {
        guard isSupportedMacOS else {
            throw HelperError.unsupported("Core Audio live capture requires modern macOS")
        }

        try FileManager.default.createDirectory(
            at: audioDir,
            withIntermediateDirectories: true
        )

        if includeMicrophone {
            let granted = try await ensureMicrophoneAccess()
            if !granted {
                throw HelperError.permissionDenied("microphone capture permission is denied")
            }
        }

        do {
            if includeSystemAudio {
                let systemCapture = SystemAudioTapCapture(sink: systemSink, writer: writer)
                try systemCapture.start()
                self.systemCapture = systemCapture
            }
            if includeMicrophone {
                let microphoneCapture = MicrophoneCapture(sink: microphoneSink, writer: writer)
                try await microphoneCapture.start()
                self.microphoneCapture = microphoneCapture
            }
        } catch {
            stop()
            throw error
        }
    }

    func stop() {
        systemCapture?.stop()
        microphoneCapture?.stop()
        systemCapture = nil
        microphoneCapture = nil
        systemSink.finalize()
        microphoneSink.finalize()
        diagnosticsWriter?.close()
        writeManifest()
    }

    private func writeManifest() {
        let manifest = SourceArtifactManifestPayload(
            systemAudio: systemSink.manifestEntry(),
            microphone: microphoneSink.manifestEntry()
        )
        let manifestURL = audioDir.appendingPathComponent(sourceManifestFileName)
        do {
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
            let data = try encoder.encode(manifest)
            try FileManager.default.createDirectory(
                at: manifestURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try data.write(to: manifestURL, options: .atomic)
        } catch {
            writer.send(ErrorEvent(message: "failed to write source manifest: \(error.localizedDescription)"))
        }
    }

    private func ensureMicrophoneAccess() async throws -> Bool {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            return true
        case .denied, .restricted:
            return false
        case .notDetermined:
            return await withCheckedContinuation { continuation in
                AVCaptureDevice.requestAccess(for: .audio) { granted in
                    continuation.resume(returning: granted)
                }
            }
        @unknown default:
            return false
        }
    }
}

final class SourceArtifactSink: @unchecked Sendable {
    private let source: CaptureSourceKind
    private let enabled: Bool
    private let writer: EventWriter
    private let diagnosticsWriter: CaptureDiagnosticsWriter?
    private let timelineWriter: TimelinePcmWriter?
    private let lock = NSLock()
    private var meterSequence: UInt64 = 0

    init(
        source: CaptureSourceKind,
        outputURL: URL,
        enabled: Bool,
        writer: EventWriter,
        diagnosticsWriter: CaptureDiagnosticsWriter?
    ) throws {
        self.source = source
        self.enabled = enabled
        self.writer = writer
        self.diagnosticsWriter = diagnosticsWriter
        self.timelineWriter = enabled ? try TimelinePcmWriter(url: outputURL, enabled: enabled) : nil
    }

    func append(buffer: AVAudioPCMBuffer, timestampSeconds: Double?) throws {
        guard enabled else { return }
        let inputFormat = buffer.format
        let conversion = try convertPCMBuffer(buffer, to: archiveFormat)
        try appendConvertedData(
            conversion,
            timestampSeconds: timestampSeconds,
            inputSampleRateHz: inputFormat.sampleRate,
            inputChannels: UInt32(inputFormat.channelCount),
            inputFrames: Int(buffer.frameLength)
        )
    }

    func append(
        audioBufferList: UnsafePointer<AudioBufferList>,
        inputFormat: AVAudioFormat,
        timestampSeconds: Double?
    ) throws {
        guard enabled else { return }
        let conversion = try convertAudioBufferList(
            audioBufferList,
            inputFormat: inputFormat,
            targetFormat: archiveFormat
        )
        try appendConvertedData(
            conversion,
            timestampSeconds: timestampSeconds,
            inputSampleRateHz: inputFormat.sampleRate,
            inputChannels: UInt32(inputFormat.channelCount),
            inputFrames: conversion.inputFrameCount
        )
    }

    func reportDroppedCallback() {
        timelineWriter?.recordDroppedCallback()
    }

    func finalize() {
        do {
            try timelineWriter?.finalize()
        } catch {
            writer.send(ErrorEvent(message: "failed to finalize \(source.rawValue) capture: \(error.localizedDescription)"))
        }
    }

    func manifestEntry() -> SourceArtifactDescriptorPayload {
        timelineWriter?.manifestEntry() ?? SourceArtifactDescriptorPayload(
            enabled: enabled,
            recorded: false,
            sampleRateHz: UInt32(archiveSampleRateHz),
            channels: UInt16(archiveChannelCount),
            totalTimelineFrames: 0,
            firstCallbackSeconds: nil,
            lastCallbackSeconds: nil,
            insertedSilenceFrames: 0,
            discontinuityCount: 0,
            droppedCallbackCount: 0
        )
    }

    private func appendConvertedData(
        _ conversion: PCMConversionResult,
        timestampSeconds: Double?,
        inputSampleRateHz: Double,
        inputChannels: UInt32,
        inputFrames: Int
    ) throws {
        guard conversion.frameCount > 0, !conversion.data.isEmpty else { return }
        try timelineWriter?.append(
            data: conversion.data,
            frameCount: conversion.frameCount,
            timestampSeconds: timestampSeconds
        )
        emitMeter(data: conversion.data)
        diagnosticsWriter?.append(
            CaptureDiagnostics(
                source: source,
                inputSampleRateHz: inputSampleRateHz,
                inputChannels: inputChannels,
                inputFrames: inputFrames,
                outputFrames: conversion.frameCount,
                timestampSeconds: timestampSeconds,
                emittedBytes: conversion.data.count
            )
        )
    }

    private func emitMeter(data: Data) {
        lock.lock()
        let sequence = meterSequence
        meterSequence += 1
        lock.unlock()
        writer.send(MeterEvent(source: source, peak: pcmPeak(data: data), sequence: sequence))
    }
}

final class TimelinePcmWriter: @unchecked Sendable {
    private let url: URL
    private let enabled: Bool
    private let lock = NSLock()
    private let handle: FileHandle
    private var finalized = false
    private var totalTimelineFrames: UInt64 = 0
    private var firstCallbackSeconds: Double?
    private var lastCallbackSeconds: Double?
    private var baseTimestampSeconds: Double?
    private var insertedSilenceFrames: UInt64 = 0
    private var discontinuityCount: UInt64 = 0
    private var droppedCallbackCount: UInt64 = 0

    init(url: URL, enabled: Bool) throws {
        self.url = url
        self.enabled = enabled
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        if FileManager.default.fileExists(atPath: url.path) {
            try FileManager.default.removeItem(at: url)
        }
        FileManager.default.createFile(atPath: url.path, contents: nil)
        self.handle = try FileHandle(forWritingTo: url)
        try writeWaveHeader(dataByteCount: 0)
    }

    func append(data: Data, frameCount: Int, timestampSeconds: Double?) throws {
        guard enabled, frameCount > 0 else { return }

        lock.lock()
        defer { lock.unlock() }
        guard !finalized else { return }

        let expectedStartFrame = totalTimelineFrames
        let incomingStartFrame = startFrame(
            for: timestampSeconds,
            expectedStartFrame: expectedStartFrame
        ) ?? expectedStartFrame
        let clampedStartFrame = clampStartFrame(
            incomingStartFrame: incomingStartFrame,
            expectedStartFrame: expectedStartFrame
        )
        if clampedStartFrame > expectedStartFrame {
            let silenceFrames = clampedStartFrame - expectedStartFrame
            if silenceFrames > maxSilenceGapFrames {
                discontinuityCount += 1
                if let timestampSeconds, timestampSeconds.isFinite {
                    baseTimestampSeconds = timestampSeconds - (Double(expectedStartFrame) / archiveSampleRateHz)
                }
            } else {
                try writeSilence(frames: silenceFrames)
                totalTimelineFrames += silenceFrames
                insertedSilenceFrames += silenceFrames
            }
        } else if incomingStartFrame + jitterToleranceFrames < expectedStartFrame {
            discontinuityCount += 1
            if expectedStartFrame - incomingStartFrame >= maxBackwardOverlapBeforeRebaseFrames,
               let timestampSeconds,
               timestampSeconds.isFinite
            {
                baseTimestampSeconds = timestampSeconds - (Double(expectedStartFrame) / archiveSampleRateHz)
            }
        }

        try handle.write(contentsOf: data)
        totalTimelineFrames += UInt64(frameCount)
    }

    func recordDroppedCallback() {
        lock.lock()
        droppedCallbackCount += 1
        lock.unlock()
    }

    func finalize() throws {
        lock.lock()
        defer { lock.unlock() }
        guard !finalized else { return }
        finalized = true
        try writeWaveHeader(dataByteCount: Int(totalTimelineFrames) * archiveFrameBytes)
        try? handle.synchronize()
        try? handle.close()
    }

    func manifestEntry() -> SourceArtifactDescriptorPayload {
        lock.lock()
        defer { lock.unlock() }
        return SourceArtifactDescriptorPayload(
            enabled: enabled,
            recorded: totalTimelineFrames > 0,
            sampleRateHz: UInt32(archiveSampleRateHz),
            channels: UInt16(archiveChannelCount),
            totalTimelineFrames: totalTimelineFrames,
            firstCallbackSeconds: firstCallbackSeconds,
            lastCallbackSeconds: lastCallbackSeconds,
            insertedSilenceFrames: insertedSilenceFrames,
            discontinuityCount: discontinuityCount,
            droppedCallbackCount: droppedCallbackCount
        )
    }

    private func startFrame(
        for timestampSeconds: Double?,
        expectedStartFrame: UInt64
    ) -> UInt64? {
        guard let timestampSeconds, timestampSeconds.isFinite else {
            return nil
        }
        if firstCallbackSeconds == nil {
            firstCallbackSeconds = timestampSeconds
        }
        lastCallbackSeconds = timestampSeconds
        if baseTimestampSeconds == nil {
            baseTimestampSeconds = timestampSeconds
        }
        let rawDeltaSeconds = timestampSeconds - (baseTimestampSeconds ?? timestampSeconds)
        if rawDeltaSeconds < 0 {
            discontinuityCount += 1
            baseTimestampSeconds = timestampSeconds - (Double(expectedStartFrame) / archiveSampleRateHz)
            return expectedStartFrame
        }
        let maxRepresentableSeconds = Double(UInt64.max / UInt64(archiveSampleRateHz))
        if !rawDeltaSeconds.isFinite || rawDeltaSeconds > maxRepresentableSeconds {
            discontinuityCount += 1
            baseTimestampSeconds = timestampSeconds - (Double(expectedStartFrame) / archiveSampleRateHz)
            return expectedStartFrame
        }
        return UInt64((rawDeltaSeconds * archiveSampleRateHz).rounded())
    }

    private func clampStartFrame(incomingStartFrame: UInt64, expectedStartFrame: UInt64) -> UInt64 {
        if incomingStartFrame > expectedStartFrame {
            return incomingStartFrame
        }
        if expectedStartFrame - incomingStartFrame <= jitterToleranceFrames {
            return expectedStartFrame
        }
        return expectedStartFrame
    }

    private func writeSilence(frames: UInt64) throws {
        guard frames > 0 else { return }
        let silenceChunkFrames = 4_096
        let silenceChunk = Data(count: silenceChunkFrames * archiveFrameBytes)
        var framesRemaining = frames
        while framesRemaining > 0 {
            let framesToWrite = min(Int(framesRemaining), silenceChunkFrames)
            try handle.write(contentsOf: silenceChunk.prefix(framesToWrite * archiveFrameBytes))
            framesRemaining -= UInt64(framesToWrite)
        }
    }

    private func writeWaveHeader(dataByteCount: Int) throws {
        let header = waveHeader(dataByteCount: dataByteCount, sampleRateHz: UInt32(archiveSampleRateHz))
        try handle.seek(toOffset: 0)
        try handle.write(contentsOf: header)
        _ = try handle.seekToEnd()
    }
}

final class CaptureDiagnosticsWriter: @unchecked Sendable {
    private let encoder = JSONEncoder()
    private let lock = NSLock()
    private let handle: FileHandle
    private var closed = false

    init?(url: URL) {
        try? FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        if FileManager.default.fileExists(atPath: url.path) {
            try? FileManager.default.removeItem(at: url)
        }
        FileManager.default.createFile(atPath: url.path, contents: nil)
        guard let handle = try? FileHandle(forWritingTo: url) else {
            return nil
        }
        self.handle = handle
    }

    func append(_ entry: CaptureDiagnostics) {
        lock.lock()
        defer { lock.unlock() }
        guard !closed else { return }
        guard let data = try? encoder.encode(entry) else {
            return
        }
        try? handle.write(contentsOf: data)
        try? handle.write(contentsOf: Data([0x0A]))
    }

    func close() {
        lock.lock()
        defer { lock.unlock() }
        guard !closed else { return }
        closed = true
        try? handle.synchronize()
        try? handle.close()
    }
}

private struct AudioPropertyListenerRegistration {
    let objectID: AudioObjectID
    let address: AudioObjectPropertyAddress
    let queue: DispatchQueue
    let listener: AudioObjectPropertyListenerBlock
}

private func removeAudioPropertyListeners(_ registrations: [AudioPropertyListenerRegistration]) {
    for registration in registrations {
        var address = registration.address
        _ = AudioObjectRemovePropertyListenerBlock(
            registration.objectID,
            &address,
            registration.queue,
            registration.listener
        )
    }
}

private final class ListenerRegistrationBag: @unchecked Sendable {
    private let lock = NSLock()
    private var registrations: [AudioPropertyListenerRegistration]

    init(_ registrations: [AudioPropertyListenerRegistration]) {
        self.registrations = registrations
    }

    func removeAll() {
        lock.lock()
        let current = registrations
        registrations.removeAll()
        lock.unlock()
        removeAudioPropertyListeners(current)
    }
}

struct SystemAudioOutputRoute: Equatable, Sendable {
    let deviceID: AudioObjectID
    let deviceUID: String
    let nominalSampleRateHz: Double?

    init(
        deviceID: AudioObjectID,
        deviceUID: String,
        nominalSampleRateHz: Double? = nil
    ) {
        self.deviceID = deviceID
        self.deviceUID = deviceUID
        self.nominalSampleRateHz = nominalSampleRateHz
    }
}

final class SystemAudioTapSession: @unchecked Sendable {
    let route: SystemAudioOutputRoute
    private let lock = NSLock()
    private var stopped = false
    private let stopHandler: @Sendable () -> Void

    init(route: SystemAudioOutputRoute, stopHandler: @escaping @Sendable () -> Void) {
        self.route = route
        self.stopHandler = stopHandler
    }

    func stopAndDestroy() {
        lock.lock()
        let shouldStop = !stopped
        stopped = true
        lock.unlock()
        if shouldStop {
            stopHandler()
        }
    }
}

struct CapturedAudioStreamFormat: Equatable, Sendable {
    let sampleRate: Float64
    let formatID: AudioFormatID
    let formatFlags: AudioFormatFlags
    let bytesPerPacket: UInt32
    let framesPerPacket: UInt32
    let bytesPerFrame: UInt32
    let channelsPerFrame: UInt32
    let bitsPerChannel: UInt32

    init(_ description: AudioStreamBasicDescription) {
        self.sampleRate = description.mSampleRate
        self.formatID = description.mFormatID
        self.formatFlags = description.mFormatFlags
        self.bytesPerPacket = description.mBytesPerPacket
        self.framesPerPacket = description.mFramesPerPacket
        self.bytesPerFrame = description.mBytesPerFrame
        self.channelsPerFrame = description.mChannelsPerFrame
        self.bitsPerChannel = description.mBitsPerChannel
    }
}

protocol SystemAudioTapBackend: AnyObject, Sendable {
    func currentDefaultOutputRoute() throws -> SystemAudioOutputRoute
    func startTap(
        for route: SystemAudioOutputRoute,
        controlQueue: DispatchQueue,
        onRouteFormatChanged: @escaping @Sendable (_ forceRebuild: Bool) -> Void,
        onInput: @escaping @Sendable (
            UnsafePointer<AudioBufferList>?,
            UnsafePointer<AudioTimeStamp>?,
            AVAudioFormat
        ) -> Void
    ) throws -> SystemAudioTapSession
    func registerSystemListeners(
        on queue: DispatchQueue,
        onDefaultOutputChanged: @escaping @Sendable () -> Void,
        onServiceRestarted: @escaping @Sendable () -> Void
    ) throws -> @Sendable () -> Void
}

private final class ActiveCoreAudioTapHandle: @unchecked Sendable {
    private var tapDescription: CATapDescription?
    private var tapID: AudioObjectID
    private var aggregateDeviceID: AudioObjectID
    private var ioProcID: AudioDeviceIOProcID?
    private var deviceListeners: [AudioPropertyListenerRegistration]

    init(
        tapDescription: CATapDescription?,
        tapID: AudioObjectID,
        aggregateDeviceID: AudioObjectID,
        ioProcID: AudioDeviceIOProcID?,
        deviceListeners: [AudioPropertyListenerRegistration]
    ) {
        self.tapDescription = tapDescription
        self.tapID = tapID
        self.aggregateDeviceID = aggregateDeviceID
        self.ioProcID = ioProcID
        self.deviceListeners = deviceListeners
    }

    func teardown() {
        removeAudioPropertyListeners(deviceListeners)
        deviceListeners.removeAll()
        if let ioProcID, aggregateDeviceID != 0 {
            _ = AudioDeviceStop(aggregateDeviceID, ioProcID)
            _ = AudioDeviceDestroyIOProcID(aggregateDeviceID, ioProcID)
            self.ioProcID = nil
        }
        if aggregateDeviceID != 0 {
            _ = AudioHardwareDestroyAggregateDevice(aggregateDeviceID)
            aggregateDeviceID = 0
        }
        if tapID != 0 {
            _ = AudioHardwareDestroyProcessTap(tapID)
            tapID = 0
        }
        tapDescription = nil
    }
}

final class CoreAudioSystemAudioTapBackend: SystemAudioTapBackend, @unchecked Sendable {
    func currentDefaultOutputRoute() throws -> SystemAudioOutputRoute {
        let outputDeviceID = try defaultOutputDeviceID()
        guard outputDeviceID != AudioObjectID(kAudioObjectUnknown) else {
            throw HelperError.unsupported("no default output device is available")
        }
        let outputDeviceUID = try deviceUID(for: outputDeviceID)
        return SystemAudioOutputRoute(
            deviceID: outputDeviceID,
            deviceUID: outputDeviceUID,
            nominalSampleRateHz: nominalSampleRate(for: outputDeviceID)
        )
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
        var tapDescription: CATapDescription?
        var tapID: AudioObjectID = 0
        var aggregateDeviceID: AudioObjectID = 0
        var ioProcID: AudioDeviceIOProcID?
        var deviceListeners: [AudioPropertyListenerRegistration] = []

        do {
            let description = CATapDescription()
            description.name = "Muesli System Audio Tap"
            description.uuid = UUID()
            description.processes = []
            description.isMono = true
            description.isExclusive = true
            description.isMixdown = true
            description.isPrivate = true
            description.muteBehavior = .unmuted
            description.deviceUID = route.deviceUID
            description.stream = 0

            try checkStatus(
                AudioHardwareCreateProcessTap(description, &tapID),
                "create system audio tap"
            )
            tapDescription = description

            aggregateDeviceID = try createAggregateTapDevice(
                tapUUID: description.uuid.uuidString,
                outputDeviceUID: route.deviceUID
            )

            var streamDescription = try streamFormat(
                for: aggregateDeviceID,
                scope: kAudioDevicePropertyScopeInput
            )
            guard let inputFormat = AVAudioFormat(streamDescription: &streamDescription),
                  inputFormat.sampleRate.isFinite,
                  inputFormat.sampleRate > 0,
                  inputFormat.channelCount > 0
            else {
                throw HelperError.protocol("system audio tap did not expose a valid input format")
            }

            try checkStatus(
                AudioDeviceCreateIOProcIDWithBlock(
                    &ioProcID,
                    aggregateDeviceID,
                    nil
                ) { _, inInputData, inInputTime, _, _ in
                    onInput(inInputData, inInputTime, inputFormat)
                },
                "create system audio io proc"
            )

            try checkStatus(
                AudioDeviceStart(aggregateDeviceID, ioProcID),
                "start system audio tap"
            )

            let capturedStreamFormat = CapturedAudioStreamFormat(streamDescription)
            let capturedAggregateDeviceID = aggregateDeviceID

            if let listener = try? registerPropertyListener(
                objectID: route.deviceID,
                selector: kAudioDevicePropertyNominalSampleRate,
                scope: kAudioObjectPropertyScopeGlobal,
                element: kAudioObjectPropertyElementMain,
                queue: controlQueue,
                handler: {
                    onRouteFormatChanged(false)
                }
            ) {
                deviceListeners.append(listener)
            }

            if let listener = try? registerPropertyListener(
                objectID: aggregateDeviceID,
                selector: kAudioDevicePropertyStreamFormat,
                scope: kAudioDevicePropertyScopeInput,
                element: kAudioObjectPropertyElementMain,
                queue: controlQueue,
                handler: {
                    guard let currentDescription = try? streamFormat(
                        for: capturedAggregateDeviceID,
                        scope: kAudioDevicePropertyScopeInput
                    ) else {
                        onRouteFormatChanged(true)
                        return
                    }
                    if CapturedAudioStreamFormat(currentDescription) != capturedStreamFormat {
                        onRouteFormatChanged(true)
                    }
                }
            ) {
                deviceListeners.append(listener)
            }

            let handle = ActiveCoreAudioTapHandle(
                tapDescription: tapDescription,
                tapID: tapID,
                aggregateDeviceID: aggregateDeviceID,
                ioProcID: ioProcID,
                deviceListeners: deviceListeners
            )
            return SystemAudioTapSession(route: route) {
                handle.teardown()
            }
        } catch {
            let handle = ActiveCoreAudioTapHandle(
                tapDescription: tapDescription,
                tapID: tapID,
                aggregateDeviceID: aggregateDeviceID,
                ioProcID: ioProcID,
                deviceListeners: deviceListeners
            )
            handle.teardown()
            throw error
        }
    }

    func registerSystemListeners(
        on queue: DispatchQueue,
        onDefaultOutputChanged: @escaping @Sendable () -> Void,
        onServiceRestarted: @escaping @Sendable () -> Void
    ) throws -> @Sendable () -> Void {
        var registrations: [AudioPropertyListenerRegistration] = []
        do {
            registrations.append(
                try registerPropertyListener(
                    objectID: AudioObjectID(kAudioObjectSystemObject),
                    selector: kAudioHardwarePropertyServiceRestarted,
                    scope: kAudioObjectPropertyScopeGlobal,
                    element: kAudioObjectPropertyElementMain,
                    queue: queue,
                    handler: onServiceRestarted
                )
            )
            registrations.append(
                try registerPropertyListener(
                    objectID: AudioObjectID(kAudioObjectSystemObject),
                    selector: kAudioHardwarePropertyDefaultOutputDevice,
                    scope: kAudioObjectPropertyScopeGlobal,
                    element: kAudioObjectPropertyElementMain,
                    queue: queue,
                    handler: onDefaultOutputChanged
                )
            )
        } catch {
            removeAudioPropertyListeners(registrations)
            throw error
        }

        let bag = ListenerRegistrationBag(registrations)
        return {
            bag.removeAll()
        }
    }

    private func registerPropertyListener(
        objectID: AudioObjectID,
        selector: AudioObjectPropertySelector,
        scope: AudioObjectPropertyScope,
        element: AudioObjectPropertyElement,
        queue: DispatchQueue,
        handler: @escaping @Sendable () -> Void
    ) throws -> AudioPropertyListenerRegistration {
        var address = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: scope,
            mElement: element
        )
        let listener: AudioObjectPropertyListenerBlock = { _, _ in
            handler()
        }
        try checkStatus(
            AudioObjectAddPropertyListenerBlock(
                objectID,
                &address,
                queue,
                listener
            ),
            "register Core Audio listener \(selector)"
        )
        return AudioPropertyListenerRegistration(
            objectID: objectID,
            address: address,
            queue: queue,
            listener: listener
        )
    }
}

final class SystemAudioTapCapture: @unchecked Sendable {
    private let sink: SourceArtifactSink
    private let backend: any SystemAudioTapBackend
    private let onWarning: @Sendable (String) -> Void
    private let restartDebounceNanoseconds: UInt64
    private let retryDelayNanoseconds: UInt64
    private let maxRestartRetries: Int
    private let controlQueue = DispatchQueue(label: "com.muesli.capture.macos.system-audio-control")
    private let controlQueueKey = DispatchSpecificKey<UInt8>()
    private var activeSession: SystemAudioTapSession?
    private var removeSystemListeners: (@Sendable () -> Void)?
    private var pendingRestartWorkItem: DispatchWorkItem?
    private var pendingRestartReason: String?
    private var needsSystemListenerRefresh = false
    private var pendingForceRebuild = false
    private var pendingRequireVerifiedFormat = false
    private var isRunning = false

    convenience init(sink: SourceArtifactSink, writer: EventWriter) {
        self.init(
            sink: sink,
            backend: CoreAudioSystemAudioTapBackend(),
            onWarning: { message in
                writer.send(WarningEvent(message: message))
            }
        )
    }

    init(
        sink: SourceArtifactSink,
        backend: any SystemAudioTapBackend,
        onWarning: @escaping @Sendable (String) -> Void = { _ in },
        restartDebounceNanoseconds: UInt64 = 250_000_000,
        retryDelayNanoseconds: UInt64 = 500_000_000,
        maxRestartRetries: Int = 2
    ) {
        self.sink = sink
        self.backend = backend
        self.onWarning = onWarning
        self.restartDebounceNanoseconds = restartDebounceNanoseconds
        self.retryDelayNanoseconds = retryDelayNanoseconds
        self.maxRestartRetries = max(0, maxRestartRetries)
        controlQueue.setSpecific(key: controlQueueKey, value: 1)
    }

    var activeRoute: SystemAudioOutputRoute? {
        onControlQueue {
            activeSession?.route
        }
    }

    func start() throws {
        try onControlQueue {
            guard !isRunning else {
                return
            }

            do {
                needsSystemListenerRefresh = false
                do {
                    try replaceSystemListenersLocked(force: true)
                } catch {
                    needsSystemListenerRefresh = true
                    onWarning("failed to register system audio route listeners: \(error.localizedDescription)")
                }

                let route = try backend.currentDefaultOutputRoute()
                activeSession = try startTapLocked(for: route)
                isRunning = true
                if needsSystemListenerRefresh, maxRestartRetries > 0 {
                    scheduleRetryLocked(
                        reason: "initial system audio route listener registration",
                        forceRebuild: false,
                        requireVerifiedFormat: false,
                        retryAttempt: 1
                    )
                }
            } catch {
                needsSystemListenerRefresh = false
                cancelPendingRestartLocked()
                removeSystemListenersLocked()
                teardownActiveSessionLocked()
                throw error
            }
        }
    }

    func stop() {
        onControlQueue {
            isRunning = false
            needsSystemListenerRefresh = false
            cancelPendingRestartLocked()
            removeSystemListenersLocked()
            teardownActiveSessionLocked()
        }
    }

    private func onControlQueue<T>(_ body: () throws -> T) rethrows -> T {
        if DispatchQueue.getSpecific(key: controlQueueKey) != nil {
            return try body()
        }
        return try controlQueue.sync(execute: body)
    }

    private func startTapLocked(for route: SystemAudioOutputRoute) throws -> SystemAudioTapSession {
        try backend.startTap(
            for: route,
            controlQueue: controlQueue,
            onRouteFormatChanged: { [weak self] forceRebuild in
                self?.scheduleRestart(
                    reason: "default audio output format changed",
                    refreshSystemListeners: false,
                    forceRebuild: forceRebuild,
                    requireVerifiedFormat: !forceRebuild
                )
            },
            onInput: { [weak self] inInputData, inInputTime, inputFormat in
                self?.handleInput(
                    inInputData: inInputData,
                    inputTime: inInputTime,
                    inputFormat: inputFormat
                )
            }
        )
    }

    private func teardownActiveSessionLocked() {
        activeSession?.stopAndDestroy()
        activeSession = nil
    }

    private func replaceSystemListenersLocked(force: Bool) throws {
        if !force, removeSystemListeners != nil {
            return
        }

        let newRemover = try backend.registerSystemListeners(
            on: controlQueue,
            onDefaultOutputChanged: { [weak self] in
                self?.scheduleRestart(
                    reason: "default audio output changed",
                    refreshSystemListeners: false,
                    forceRebuild: false,
                    requireVerifiedFormat: false
                )
            },
            onServiceRestarted: { [weak self] in
                self?.scheduleRestart(
                    reason: "Core Audio service restarted",
                    refreshSystemListeners: true,
                    forceRebuild: true,
                    requireVerifiedFormat: false
                )
            }
        )
        let oldRemover = removeSystemListeners
        removeSystemListeners = newRemover
        oldRemover?()
    }

    private func removeSystemListenersLocked() {
        removeSystemListeners?()
        removeSystemListeners = nil
    }

    private func cancelPendingRestartLocked() {
        pendingRestartWorkItem?.cancel()
        pendingRestartWorkItem = nil
        pendingRestartReason = nil
        pendingForceRebuild = false
        pendingRequireVerifiedFormat = false
    }

    private func scheduleRestart(
        reason: String,
        refreshSystemListeners: Bool,
        forceRebuild: Bool,
        requireVerifiedFormat: Bool
    ) {
        if DispatchQueue.getSpecific(key: controlQueueKey) != nil {
            scheduleRestartLocked(
                reason: reason,
                refreshSystemListeners: refreshSystemListeners,
                forceRebuild: forceRebuild,
                requireVerifiedFormat: requireVerifiedFormat
            )
            return
        }
        controlQueue.async { [weak self] in
            self?.scheduleRestartLocked(
                reason: reason,
                refreshSystemListeners: refreshSystemListeners,
                forceRebuild: forceRebuild,
                requireVerifiedFormat: requireVerifiedFormat
            )
        }
    }

    private func scheduleRestartLocked(
        reason: String,
        refreshSystemListeners: Bool,
        forceRebuild: Bool,
        requireVerifiedFormat: Bool
    ) {
        guard isRunning else {
            return
        }

        pendingRestartReason = reason
        if refreshSystemListeners {
            needsSystemListenerRefresh = true
        }
        pendingForceRebuild = pendingForceRebuild || forceRebuild
        pendingRequireVerifiedFormat = pendingRequireVerifiedFormat || requireVerifiedFormat
        pendingRestartWorkItem?.cancel()

        let workItem = DispatchWorkItem { [weak self] in
            guard let self else { return }
            let resolvedReason = self.pendingRestartReason ?? reason
            let shouldForceRebuild = self.pendingForceRebuild
            let shouldRequireVerifiedFormat = self.pendingRequireVerifiedFormat
            self.pendingRestartWorkItem = nil
            self.pendingRestartReason = nil
            self.pendingForceRebuild = false
            self.pendingRequireVerifiedFormat = false
            self.performRestartLocked(
                reason: resolvedReason,
                forceRebuild: shouldForceRebuild,
                requireVerifiedFormat: shouldRequireVerifiedFormat,
                retryAttempt: 0
            )
        }
        pendingRestartWorkItem = workItem
        let delayNs = Int(min(restartDebounceNanoseconds, UInt64(Int.max)))
        controlQueue.asyncAfter(deadline: .now() + .nanoseconds(delayNs), execute: workItem)
    }

    private func scheduleRetryLocked(
        reason: String,
        forceRebuild: Bool,
        requireVerifiedFormat: Bool,
        retryAttempt: Int
    ) {
        guard isRunning else {
            return
        }

        pendingRestartWorkItem?.cancel()
        let workItem = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.pendingRestartWorkItem = nil
            self.performRestartLocked(
                reason: reason,
                forceRebuild: forceRebuild,
                requireVerifiedFormat: requireVerifiedFormat,
                retryAttempt: retryAttempt
            )
        }
        pendingRestartWorkItem = workItem
        let (multiplied, overflow) = retryDelayNanoseconds.multipliedReportingOverflow(
            by: UInt64(retryAttempt)
        )
        let delayNs = Int(min(overflow ? retryDelayNanoseconds : multiplied, UInt64(Int.max)))
        controlQueue.asyncAfter(deadline: .now() + .nanoseconds(delayNs), execute: workItem)
    }

    private func performRestartLocked(
        reason: String,
        forceRebuild: Bool,
        requireVerifiedFormat: Bool,
        retryAttempt: Int
    ) {
        guard isRunning else {
            return
        }

        var listenerRefreshFailed = false
        if needsSystemListenerRefresh {
            do {
                try replaceSystemListenersLocked(force: true)
                needsSystemListenerRefresh = false
            } catch {
                listenerRefreshFailed = true
                onWarning(
                    "failed to refresh system audio route listeners after \(reason): \(error.localizedDescription)"
                )
            }
        }

        do {
            let newRoute = try backend.currentDefaultOutputRoute()
            let routeUnchanged = !forceRebuild
                && activeSession?.route == newRoute
                && (!requireVerifiedFormat || newRoute.nominalSampleRateHz != nil)
            if routeUnchanged {
                if listenerRefreshFailed, retryAttempt < maxRestartRetries {
                    scheduleRetryLocked(
                        reason: reason,
                        forceRebuild: false,
                        requireVerifiedFormat: false,
                        retryAttempt: retryAttempt + 1
                    )
                }
                return
            }

            teardownActiveSessionLocked()
            activeSession = try startTapLocked(for: newRoute)
            if listenerRefreshFailed, retryAttempt < maxRestartRetries {
                scheduleRetryLocked(
                    reason: reason,
                    forceRebuild: false,
                    requireVerifiedFormat: false,
                    retryAttempt: retryAttempt + 1
                )
            }
        } catch {
            teardownActiveSessionLocked()
            onWarning(
                "failed to restart system audio capture after \(reason): \(error.localizedDescription)"
            )
            if retryAttempt < maxRestartRetries {
                scheduleRetryLocked(
                    reason: reason,
                    forceRebuild: true,
                    requireVerifiedFormat: requireVerifiedFormat,
                    retryAttempt: retryAttempt + 1
                )
            }
        }
    }

    private func handleInput(
        inInputData: UnsafePointer<AudioBufferList>?,
        inputTime: UnsafePointer<AudioTimeStamp>?,
        inputFormat: AVAudioFormat
    ) {
        guard let inInputData else {
            sink.reportDroppedCallback()
            return
        }

        do {
            try sink.append(
                audioBufferList: inInputData,
                inputFormat: inputFormat,
                timestampSeconds: timestampSeconds(from: inputTime, sampleRate: inputFormat.sampleRate)
            )
        } catch {
            sink.reportDroppedCallback()
        }
    }
}

final class MicrophoneCapture: @unchecked Sendable {
    private let sink: SourceArtifactSink
    private let writer: EventWriter
    private let configuredDeviceValue: String?
    private let engine = AVAudioEngine()
    private let controlQueue = DispatchQueue(label: "com.muesli.capture.macos.microphone-control")
    private let controlQueueKey = DispatchSpecificKey<UInt8>()
    private var systemListenerRegistrations: [AudioPropertyListenerRegistration] = []
    private var configurationObserver: NSObjectProtocol?
    private var pendingRestartWorkItem: DispatchWorkItem?
    private var pendingRestartReason: String?
    private var pendingSystemListenerRefresh = false
    private var isRunning = false
    private var tapInstalled = false

    init(sink: SourceArtifactSink, writer: EventWriter) {
        self.sink = sink
        self.writer = writer
        self.configuredDeviceValue = configuredMicrophoneDeviceValue()
        controlQueue.setSpecific(key: controlQueueKey, value: 1)
    }

    func start() async throws {
        try onControlQueue {
            guard !isRunning else {
                return
            }

            do {
                registerConfigurationObserverLocked()
                do {
                    try replaceSystemListenersLocked(force: true)
                } catch {
                    writer.send(
                        WarningEvent(
                            message: "failed to register microphone route listeners: \(error.localizedDescription)"
                        )
                    )
                }

                try startEngineLocked()
                isRunning = true
            } catch {
                cancelPendingRestartLocked()
                removeConfigurationObserverLocked()
                removeAllListenersLocked()
                teardownEngineLocked()
                throw error
            }
        }
    }

    func stop() {
        onControlQueue {
            isRunning = false
            cancelPendingRestartLocked()
            removeConfigurationObserverLocked()
            removeAllListenersLocked()
            teardownEngineLocked()
        }
    }

    private func handle(buffer: AVAudioPCMBuffer, when: AVAudioTime) {
        do {
            try sink.append(buffer: buffer, timestampSeconds: timestampSeconds(from: when))
        } catch {
            sink.reportDroppedCallback()
        }
    }

    private func onControlQueue<T>(_ body: () throws -> T) rethrows -> T {
        if DispatchQueue.getSpecific(key: controlQueueKey) != nil {
            return try body()
        }
        return try controlQueue.sync(execute: body)
    }

    private func registerConfigurationObserverLocked() {
        guard configurationObserver == nil else {
            return
        }

        configurationObserver = NotificationCenter.default.addObserver(
            forName: NSNotification.Name.AVAudioEngineConfigurationChange,
            object: engine,
            queue: nil
        ) { [weak self] _ in
            self?.controlQueue.async { [weak self] in
                self?.scheduleRestartLocked(
                    reason: "audio engine configuration changed",
                    refreshSystemListeners: false
                )
            }
        }
    }

    private func removeConfigurationObserverLocked() {
        if let configurationObserver {
            NotificationCenter.default.removeObserver(configurationObserver)
            self.configurationObserver = nil
        }
    }

    private func startEngineLocked() throws {
        let configuredDeviceID = try configuredDeviceValue.map {
            try resolveMicrophoneInputDeviceID(configuredValue: $0)
        }
        do {
            try startEngineWithVoiceProcessingLocked(
                enabled: true,
                configuredDeviceID: configuredDeviceID
            )
        } catch {
            teardownEngineLocked()
            writer.send(
                WarningEvent(
                    message: "voice-processed microphone capture failed (\(error.localizedDescription)); retrying without voice processing"
                )
            )
            try startEngineWithVoiceProcessingLocked(
                enabled: false,
                configuredDeviceID: configuredDeviceID
            )
        }
    }

    private func startEngineWithVoiceProcessingLocked(
        enabled: Bool,
        configuredDeviceID: AudioObjectID?
    ) throws {
        let inputNode = engine.inputNode
        try inputNode.setVoiceProcessingEnabled(enabled)

        if let configuredDeviceID, let configuredDeviceValue {
            var deviceID = configuredDeviceID
            guard let audioUnit = inputNode.audioUnit else {
                throw HelperError.protocol("microphone input node did not expose an audio unit")
            }
            try checkStatus(
                AudioUnitSetProperty(
                    audioUnit,
                    kAudioOutputUnitProperty_CurrentDevice,
                    kAudioUnitScope_Global,
                    0,
                    &deviceID,
                    UInt32(MemoryLayout<AudioObjectID>.size)
                ),
                "select configured microphone device '\(configuredDeviceValue)'"
            )
        }

        let inputFormat = inputNode.outputFormat(forBus: 0)
        guard inputFormat.sampleRate.isFinite,
              inputFormat.sampleRate > 0,
              inputFormat.channelCount > 0
        else {
            throw HelperError.protocol("microphone input node did not expose a valid input format")
        }

        if tapInstalled {
            inputNode.removeTap(onBus: 0)
            tapInstalled = false
        }
        inputNode.installTap(onBus: 0, bufferSize: 1_024, format: inputFormat) {
            [weak self] buffer, when in
            self?.handle(buffer: buffer, when: when)
        }
        tapInstalled = true

        do {
            try engine.start()
        } catch {
            if tapInstalled {
                inputNode.removeTap(onBus: 0)
                tapInstalled = false
            }
            throw normalizeMicrophoneEngineError(error)
        }
    }

    private func teardownEngineLocked() {
        if tapInstalled {
            engine.inputNode.removeTap(onBus: 0)
            tapInstalled = false
        }
        engine.stop()
        engine.reset()
    }

    private func replaceSystemListenersLocked(force: Bool) throws {
        if !force, !systemListenerRegistrations.isEmpty {
            return
        }

        let newRegistrations = try makeSystemListenerRegistrationsLocked()
        let oldRegistrations = systemListenerRegistrations
        systemListenerRegistrations = newRegistrations
        removeListenerRegistrations(oldRegistrations)
    }

    private func makeSystemListenerRegistrationsLocked() throws -> [AudioPropertyListenerRegistration] {
        var registrations: [AudioPropertyListenerRegistration] = []
        do {
            registrations.append(
                try addPropertyListenerLocked(
                    objectID: AudioObjectID(kAudioObjectSystemObject),
                    selector: kAudioHardwarePropertyServiceRestarted,
                    scope: kAudioObjectPropertyScopeGlobal,
                    element: kAudioObjectPropertyElementMain,
                    reason: "Core Audio service restarted",
                    refreshSystemListeners: true
                )
            )

            if configuredDeviceValue == nil {
                registrations.append(
                    try addPropertyListenerLocked(
                        objectID: AudioObjectID(kAudioObjectSystemObject),
                        selector: kAudioHardwarePropertyDefaultInputDevice,
                        scope: kAudioObjectPropertyScopeGlobal,
                        element: kAudioObjectPropertyElementMain,
                        reason: "default microphone input changed",
                        refreshSystemListeners: false
                    )
                )
            }

            return registrations
        } catch {
            removeListenerRegistrations(registrations)
            throw error
        }
    }

    private func addPropertyListenerLocked(
        objectID: AudioObjectID,
        selector: AudioObjectPropertySelector,
        scope: AudioObjectPropertyScope,
        element: AudioObjectPropertyElement,
        reason: String,
        refreshSystemListeners: Bool
    ) throws -> AudioPropertyListenerRegistration {
        var address = AudioObjectPropertyAddress(
            mSelector: selector,
            mScope: scope,
            mElement: element
        )
        let listener: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            self?.scheduleRestartLocked(
                reason: reason,
                refreshSystemListeners: refreshSystemListeners
            )
        }
        try checkStatus(
            AudioObjectAddPropertyListenerBlock(
                objectID,
                &address,
                controlQueue,
                listener
            ),
            "register Core Audio listener \(selector)"
        )
        return AudioPropertyListenerRegistration(
            objectID: objectID,
            address: address,
            queue: controlQueue,
            listener: listener
        )
    }

    private func removeAllListenersLocked() {
        removeListenerRegistrations(systemListenerRegistrations)
        systemListenerRegistrations.removeAll()
    }

    private func removeListenerRegistrations(_ registrations: [AudioPropertyListenerRegistration]) {
        removeAudioPropertyListeners(registrations)
    }

    private func cancelPendingRestartLocked() {
        pendingRestartWorkItem?.cancel()
        pendingRestartWorkItem = nil
        pendingRestartReason = nil
        pendingSystemListenerRefresh = false
    }

    private func scheduleRestartLocked(
        reason: String,
        refreshSystemListeners: Bool
    ) {
        guard isRunning else {
            return
        }

        pendingRestartReason = reason
        pendingSystemListenerRefresh = pendingSystemListenerRefresh || refreshSystemListeners
        pendingRestartWorkItem?.cancel()

        let workItem = DispatchWorkItem { [weak self] in
            guard let self else { return }
            let reason = self.pendingRestartReason ?? reason
            let refreshSystemListeners = self.pendingSystemListenerRefresh
            self.pendingRestartWorkItem = nil
            self.pendingRestartReason = nil
            self.pendingSystemListenerRefresh = false
            self.performRestartLocked(
                reason: reason,
                refreshSystemListeners: refreshSystemListeners
            )
        }
        pendingRestartWorkItem = workItem
        controlQueue.asyncAfter(deadline: .now() + .milliseconds(250), execute: workItem)
    }

    private func performRestartLocked(
        reason: String,
        refreshSystemListeners: Bool
    ) {
        guard isRunning else {
            return
        }

        teardownEngineLocked()
        do {
            if refreshSystemListeners {
                do {
                    try replaceSystemListenersLocked(force: true)
                } catch {
                    writer.send(
                        WarningEvent(
                            message: "failed to refresh microphone route listeners after \(reason): \(error.localizedDescription)"
                        )
                    )
                }
            }

            try startEngineLocked()
        } catch {
            writer.send(
                WarningEvent(
                    message: "failed to restart microphone capture after \(reason): \(error.localizedDescription)"
                )
            )
        }
    }
}

struct PCMConversionResult {
    let data: Data
    let frameCount: Int
    let inputFrameCount: Int
}

final class ConverterInputState: @unchecked Sendable {
    private var suppliedInput = false

    func take(_ buffer: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        guard !suppliedInput else { return nil }
        suppliedInput = true
        return buffer
    }
}

struct CaptureDiagnostics: Encodable {
    let source: CaptureSourceKind
    let inputSampleRateHz: Double
    let inputChannels: UInt32
    let inputFrames: Int
    let outputFrames: Int
    let timestampSeconds: Double?
    let emittedBytes: Int

    enum CodingKeys: String, CodingKey {
        case source
        case inputSampleRateHz = "input_sample_rate_hz"
        case inputChannels = "input_channels"
        case inputFrames = "input_frames"
        case outputFrames = "output_frames"
        case timestampSeconds = "timestamp_seconds"
        case emittedBytes = "emitted_bytes"
    }
}

func probePayload() -> CaptureProbePayload {
    let supported = isSupportedMacOS
    return CaptureProbePayload(
        backendId: "macos",
        platform: "macOS",
        helperBinaryName: "muesli-capture-macos-helper",
        supported: supported,
        helperAvailable: true,
        liveCapture: supported,
        transport: .artifactBacked,
        supportsSystemAudio: supported,
        supportsMicrophone: supported,
        systemAudioAccess: supported ? .notDetermined : .unsupported,
        microphoneAccess: supported ? microphonePermissionState() : .unsupported,
        detail: supported
            ? "Core Audio system-audio taps and microphone capture are ready"
            : "Core Audio capture requires modern macOS"
    )
}

func microphonePermissionState() -> CapturePermissionState {
    switch AVCaptureDevice.authorizationStatus(for: .audio) {
    case .authorized:
        return .granted
    case .denied, .restricted:
        return .denied
    case .notDetermined:
        return .notDetermined
    @unknown default:
        return .denied
    }
}

var isSupportedMacOS: Bool {
    let version = ProcessInfo.processInfo.operatingSystemVersion
    return version.majorVersion >= 26
}

func pcmPeak(data: Data) -> Float {
    guard !data.isEmpty else { return 0 }
    return data.withUnsafeBytes { rawBuffer in
        let samples = rawBuffer.bindMemory(to: Int16.self)
        guard !samples.isEmpty else { return 0 }
        return samples.reduce(0 as Float) { peak, sample in
            max(peak, abs(Float(sample)) / Float(Int16.max))
        }
    }
}

func timestampSeconds(from audioTime: AVAudioTime) -> Double? {
    if audioTime.isHostTimeValid {
        return Double(AudioConvertHostTimeToNanos(audioTime.hostTime)) / 1_000_000_000.0
    }
    guard audioTime.isSampleTimeValid, audioTime.sampleRate > 0 else {
        return nil
    }
    return Double(audioTime.sampleTime) / audioTime.sampleRate
}

func timestampSeconds(
    from inputTime: UnsafePointer<AudioTimeStamp>?,
    sampleRate: Double
) -> Double? {
    guard let inputTime else { return nil }
    let timestamp = inputTime.pointee
    if timestamp.mFlags.contains(.hostTimeValid) {
        return Double(AudioConvertHostTimeToNanos(timestamp.mHostTime)) / 1_000_000_000.0
    }
    guard sampleRate > 0,
          timestamp.mFlags.contains(.sampleTimeValid)
    else {
        return nil
    }
    return timestamp.mSampleTime / sampleRate
}

func convertAudioBufferList(
    _ audioBufferList: UnsafePointer<AudioBufferList>,
    inputFormat: AVAudioFormat,
    targetFormat: AVAudioFormat
) throws -> PCMConversionResult {
    let ownedBufferList = copyAudioBufferListStructure(audioBufferList)
    defer { ownedBufferList.deallocate() }

    guard let buffer = AVAudioPCMBuffer(
        pcmFormat: inputFormat,
        bufferListNoCopy: ownedBufferList,
        deallocator: nil
    ) else {
        throw HelperError.protocol("failed to create AVAudioPCMBuffer from system audio callback")
    }
    buffer.frameLength = frameLength(
        for: UnsafePointer(ownedBufferList),
        format: inputFormat
    )
    return try convertPCMBuffer(buffer, to: targetFormat)
}

func convertPCMBuffer(
    _ inputBuffer: AVAudioPCMBuffer,
    to targetFormat: AVAudioFormat
) throws -> PCMConversionResult {
    guard targetFormat.commonFormat == .pcmFormatInt16,
          targetFormat.channelCount == 1,
          targetFormat.isInterleaved
    else {
        throw HelperError.protocol("expected int16 mono interleaved target format")
    }

    let inputFormat = inputBuffer.format
    guard let converter = AVAudioConverter(from: inputFormat, to: targetFormat) else {
        throw HelperError.protocol("failed to create AVAudioConverter")
    }

    let estimatedFrameCount = max(
        Int(
            ceil(
                Double(inputBuffer.frameLength) * targetFormat.sampleRate / inputFormat.sampleRate
            )
        ) + 64,
        1_024
    )
    guard let outputBuffer = AVAudioPCMBuffer(
        pcmFormat: targetFormat,
        frameCapacity: AVAudioFrameCount(estimatedFrameCount)
    ) else {
        throw HelperError.protocol("failed to allocate normalized output buffer")
    }

    let inputState = ConverterInputState()
    var output = Data()
    var totalFrames = 0

    while true {
        outputBuffer.frameLength = 0
        var conversionError: NSError?
        let status = converter.convert(to: outputBuffer, error: &conversionError) { _, outStatus in
            guard let buffer = inputState.take(inputBuffer) else {
                outStatus.pointee = .endOfStream
                return nil
            }
            outStatus.pointee = .haveData
            return buffer
        }

        if status == .error || conversionError != nil {
            throw conversionError ?? HelperError.protocol("AVAudioConverter reported an error") as Error
        }

        let frameCount = Int(outputBuffer.frameLength)
        if frameCount > 0 {
            guard let channelData = outputBuffer.int16ChannelData else {
                throw HelperError.protocol("normalized audio buffer was not int16 PCM")
            }
            output.append(
                Data(
                    bytes: channelData.pointee,
                    count: frameCount * MemoryLayout<Int16>.size
                )
            )
            totalFrames += frameCount
        }

        switch status {
        case .haveData:
            continue
        case .inputRanDry, .endOfStream:
            return PCMConversionResult(
                data: output,
                frameCount: totalFrames,
                inputFrameCount: Int(inputBuffer.frameLength)
            )
        case .error:
            throw HelperError.protocol("AVAudioConverter reported an error")
        @unknown default:
            return PCMConversionResult(
                data: output,
                frameCount: totalFrames,
                inputFrameCount: Int(inputBuffer.frameLength)
            )
        }
    }
}

func copyAudioBufferListStructure(
    _ source: UnsafePointer<AudioBufferList>
) -> UnsafeMutablePointer<AudioBufferList> {
    let bufferCount = Int(source.pointee.mNumberBuffers)
    let byteCount = MemoryLayout<AudioBufferList>.size
        + max(0, bufferCount - 1) * MemoryLayout<AudioBuffer>.stride
    let raw = UnsafeMutableRawPointer.allocate(
        byteCount: byteCount,
        alignment: MemoryLayout<AudioBufferList>.alignment
    )
    raw.copyMemory(from: UnsafeRawPointer(source), byteCount: byteCount)
    return raw.assumingMemoryBound(to: AudioBufferList.self)
}

func frameLength(
    for audioBufferList: UnsafePointer<AudioBufferList>,
    format: AVAudioFormat
) -> AVAudioFrameCount {
    let bufferPointer = UnsafeMutableAudioBufferListPointer(
        UnsafeMutablePointer(mutating: audioBufferList)
    )
    guard let firstBuffer = bufferPointer.first else {
        return 0
    }
    let bytesPerFrame = max(Int(format.streamDescription.pointee.mBytesPerFrame), 1)
    return AVAudioFrameCount(Int(firstBuffer.mDataByteSize) / bytesPerFrame)
}

func waveHeader(dataByteCount: Int, sampleRateHz: UInt32) -> Data {
    let dataLength = UInt32(clamping: max(0, dataByteCount))
    let riffLength = dataLength.addingReportingOverflow(36).overflow ? UInt32.max : 36 + dataLength
    var header = Data()
    header.append(contentsOf: "RIFF".utf8)
    header.append(contentsOf: riffLength.littleEndianBytes)
    header.append(contentsOf: "WAVE".utf8)
    header.append(contentsOf: "fmt ".utf8)
    header.append(contentsOf: UInt32(16).littleEndianBytes)
    header.append(contentsOf: UInt16(1).littleEndianBytes)
    header.append(contentsOf: UInt16(archiveChannelCount).littleEndianBytes)
    header.append(contentsOf: sampleRateHz.littleEndianBytes)
    header.append(contentsOf: (sampleRateHz * UInt32(archiveFrameBytes)).littleEndianBytes)
    header.append(contentsOf: UInt16(archiveFrameBytes).littleEndianBytes)
    header.append(contentsOf: UInt16(16).littleEndianBytes)
    header.append(contentsOf: "data".utf8)
    header.append(contentsOf: dataLength.littleEndianBytes)
    return header
}

func defaultOutputDeviceID() throws -> AudioObjectID {
    try audioObjectIDProperty(
        objectID: AudioObjectID(kAudioObjectSystemObject),
        selector: kAudioHardwarePropertyDefaultOutputDevice,
        scope: kAudioObjectPropertyScopeGlobal,
        element: kAudioObjectPropertyElementMain
    )
}

func defaultInputDeviceID() throws -> AudioObjectID {
    try audioObjectIDProperty(
        objectID: AudioObjectID(kAudioObjectSystemObject),
        selector: kAudioHardwarePropertyDefaultInputDevice,
        scope: kAudioObjectPropertyScopeGlobal,
        element: kAudioObjectPropertyElementMain
    )
}

func configuredMicrophoneDeviceValue() -> String? {
    guard let rawValue = ProcessInfo.processInfo.environment[micDeviceEnv]
        ?? ProcessInfo.processInfo.environment[legacyMicDeviceEnv]
    else {
        return nil
    }
    let trimmed = rawValue.trimmingCharacters(in: .whitespacesAndNewlines)
    return trimmed.isEmpty ? nil : trimmed
}

func resolveMicrophoneInputDeviceID(configuredValue: String?) throws -> AudioObjectID {
    let deviceID: AudioObjectID
    if let configuredValue {
        guard let configuredDeviceID = try resolveConfiguredAudioDeviceID(configuredValue) else {
            throw HelperError.protocol("configured microphone device '\(configuredValue)' was not found")
        }
        deviceID = configuredDeviceID
    } else {
        deviceID = try defaultInputDeviceID()
        guard deviceID != AudioObjectID(kAudioObjectUnknown) else {
            throw HelperError.unsupported("no default microphone input device is available")
        }
    }

    guard try inputChannelCount(for: deviceID) > 0 else {
        if let configuredValue {
            throw HelperError.protocol("configured microphone device '\(configuredValue)' has no input channels")
        }
        throw HelperError.unsupported("default microphone input device has no input channels")
    }
    return deviceID
}

func resolveConfiguredAudioDeviceID(_ configuredValue: String) throws -> AudioObjectID? {
    if let numericID = parseAudioObjectID(configuredValue) {
        return numericID == AudioObjectID(kAudioObjectUnknown) ? nil : numericID
    }

    for deviceID in try availableAudioDeviceIDs() {
        if try deviceUID(for: deviceID) == configuredValue {
            return deviceID
        }
    }
    return nil
}

func parseAudioObjectID(_ value: String) -> AudioObjectID? {
    let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else {
        return nil
    }
    if trimmed.hasPrefix("0x") || trimmed.hasPrefix("0X") {
        return UInt32(trimmed.dropFirst(2), radix: 16).map { AudioObjectID($0) }
    }
    return UInt32(trimmed).map { AudioObjectID($0) }
}

func availableAudioDeviceIDs() throws -> [AudioObjectID] {
    try audioObjectIDArrayProperty(
        objectID: AudioObjectID(kAudioObjectSystemObject),
        selector: kAudioHardwarePropertyDevices,
        scope: kAudioObjectPropertyScopeGlobal,
        element: kAudioObjectPropertyElementMain
    )
}

func deviceUID(for objectID: AudioObjectID) throws -> String {
    try audioObjectStringProperty(
        objectID: objectID,
        selector: kAudioDevicePropertyDeviceUID,
        scope: kAudioObjectPropertyScopeGlobal,
        element: kAudioObjectPropertyElementMain
    )
}

func nominalSampleRate(for objectID: AudioObjectID) -> Double? {
    var address = AudioObjectPropertyAddress(
        mSelector: kAudioDevicePropertyNominalSampleRate,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    var value: Float64 = 0
    var dataSize = UInt32(MemoryLayout<Float64>.size)
    let status = AudioObjectGetPropertyData(
        objectID,
        &address,
        0,
        nil,
        &dataSize,
        &value
    )
    guard status == noErr, value.isFinite, value > 0 else {
        return nil
    }
    return value
}

func streamFormat(
    for objectID: AudioObjectID,
    scope: AudioObjectPropertyScope
) throws -> AudioStreamBasicDescription {
    try audioObjectStreamFormatProperty(
        objectID: objectID,
        selector: kAudioDevicePropertyStreamFormat,
        scope: scope,
        element: kAudioObjectPropertyElementMain
    )
}

func createAggregateTapDevice(
    tapUUID: String,
    outputDeviceUID: String
) throws -> AudioObjectID {
    let aggregateUID = "com.muesli.system-audio.\(UUID().uuidString)"
    let description: [String: Any] = [
        kAudioAggregateDeviceUIDKey as String: aggregateUID,
        kAudioAggregateDeviceNameKey as String: "Muesli System Audio Aggregate",
        kAudioAggregateDeviceMainSubDeviceKey as String: outputDeviceUID,
        kAudioAggregateDeviceIsPrivateKey as String: true,
        kAudioAggregateDeviceTapAutoStartKey as String: true,
        kAudioAggregateDeviceTapListKey as String: [[
            kAudioSubTapUIDKey as String: tapUUID,
            kAudioSubTapDriftCompensationKey as String: true,
            kAudioSubTapDriftCompensationQualityKey as String: kAudioAggregateDriftCompensationHighQuality,
        ]],
    ]
    var deviceID: AudioObjectID = 0
    try checkStatus(
        AudioHardwareCreateAggregateDevice(description as CFDictionary, &deviceID),
        "create aggregate device for system audio tap"
    )
    return deviceID
}

func inputChannelCount(for objectID: AudioObjectID) throws -> UInt32 {
    var address = AudioObjectPropertyAddress(
        mSelector: kAudioDevicePropertyStreamConfiguration,
        mScope: kAudioDevicePropertyScopeInput,
        mElement: kAudioObjectPropertyElementMain
    )
    var dataSize: UInt32 = 0
    try checkStatus(
        AudioObjectGetPropertyDataSize(
            objectID,
            &address,
            0,
            nil,
            &dataSize
        ),
        "read Core Audio property size \(kAudioDevicePropertyStreamConfiguration)"
    )
    guard dataSize >= UInt32(MemoryLayout<AudioBufferList>.size) else {
        return 0
    }

    let rawBuffer = UnsafeMutableRawPointer.allocate(
        byteCount: Int(dataSize),
        alignment: MemoryLayout<AudioBufferList>.alignment
    )
    defer { rawBuffer.deallocate() }
    try checkStatus(
        AudioObjectGetPropertyData(
            objectID,
            &address,
            0,
            nil,
            &dataSize,
            rawBuffer
        ),
        "read Core Audio property \(kAudioDevicePropertyStreamConfiguration)"
    )

    let audioBufferList = rawBuffer.assumingMemoryBound(to: AudioBufferList.self)
    let buffers = UnsafeMutableAudioBufferListPointer(audioBufferList)
    return buffers.reduce(0) { total, buffer in
        total + buffer.mNumberChannels
    }
}

func audioObjectIDProperty(
    objectID: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
    element: AudioObjectPropertyElement
) throws -> AudioObjectID {
    var address = AudioObjectPropertyAddress(
        mSelector: selector,
        mScope: scope,
        mElement: element
    )
    var value: AudioObjectID = 0
    var dataSize = UInt32(MemoryLayout<AudioObjectID>.size)
    try checkStatus(
        AudioObjectGetPropertyData(
            objectID,
            &address,
            0,
            nil,
            &dataSize,
            &value
        ),
        "read Core Audio property \(selector)"
    )
    return value
}

func audioObjectIDArrayProperty(
    objectID: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
    element: AudioObjectPropertyElement
) throws -> [AudioObjectID] {
    var address = AudioObjectPropertyAddress(
        mSelector: selector,
        mScope: scope,
        mElement: element
    )
    var dataSize: UInt32 = 0
    try checkStatus(
        AudioObjectGetPropertyDataSize(
            objectID,
            &address,
            0,
            nil,
            &dataSize
        ),
        "read Core Audio property size \(selector)"
    )

    let count = Int(dataSize) / MemoryLayout<AudioObjectID>.size
    guard count > 0 else {
        return []
    }

    var values = Array(repeating: AudioObjectID(kAudioObjectUnknown), count: count)
    try values.withUnsafeMutableBytes { rawBuffer in
        guard let baseAddress = rawBuffer.baseAddress else {
            return
        }
        try checkStatus(
            AudioObjectGetPropertyData(
                objectID,
                &address,
                0,
                nil,
                &dataSize,
                baseAddress
            ),
            "read Core Audio property \(selector)"
        )
    }
    return values
}

func audioObjectStreamFormatProperty(
    objectID: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
    element: AudioObjectPropertyElement
) throws -> AudioStreamBasicDescription {
    var address = AudioObjectPropertyAddress(
        mSelector: selector,
        mScope: scope,
        mElement: element
    )
    var value = AudioStreamBasicDescription()
    var dataSize = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
    try checkStatus(
        AudioObjectGetPropertyData(
            objectID,
            &address,
            0,
            nil,
            &dataSize,
            &value
        ),
        "read Core Audio property \(selector)"
    )
    return value
}

func audioObjectStringProperty(
    objectID: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
    element: AudioObjectPropertyElement
) throws -> String {
    var address = AudioObjectPropertyAddress(
        mSelector: selector,
        mScope: scope,
        mElement: element
    )
    let storage = UnsafeMutablePointer<Unmanaged<CFString>?>.allocate(capacity: 1)
    defer { storage.deallocate() }
    storage.initialize(to: nil)
    var dataSize = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
    try checkStatus(
        AudioObjectGetPropertyData(
            objectID,
            &address,
            0,
            nil,
            &dataSize,
            storage
        ),
        "read Core Audio property \(selector)"
    )
    guard let value = storage.pointee?.takeRetainedValue() else {
        throw HelperError.protocol("Core Audio property \(selector) was missing")
    }
    return value as String
}

func checkStatus(_ status: OSStatus, _ operation: String) throws {
    guard status == noErr else {
        throw HelperError.protocol("\(operation) failed (\(status))")
    }
}

func normalizeMicrophoneEngineError(_ error: Error) -> Error {
    let nsError = error as NSError
    guard nsError.domain == NSOSStatusErrorDomain else {
        return error
    }

    let code = Int64(nsError.code)
    let status = Int32(truncatingIfNeeded: code)
    let unsignedStatus = UInt32(bitPattern: status)
    let detail = osStatusDescription(status)
    if unsignedStatus == 0x21726563 || unsignedStatus == 0x77686174 {
        return HelperError.unsupported(
            "microphone capture could not start on the current macOS call audio route (\(detail))"
        )
    }

    return HelperError.protocol("microphone capture could not start (\(detail))")
}

func osStatusDescription(_ status: OSStatus) -> String {
    let value = UInt32(bitPattern: status)
    let bytes = [
        UInt8((value >> 24) & 0xFF),
        UInt8((value >> 16) & 0xFF),
        UInt8((value >> 8) & 0xFF),
        UInt8(value & 0xFF),
    ]
    let printable = bytes.allSatisfy { $0 >= 32 && $0 < 127 }
    if printable {
        let code = String(decoding: bytes, as: UTF8.self)
        return "'\(code)' / \(status)"
    }
    return "\(status)"
}

struct HelperCommand: Decodable {
    let type: String
    let includeSystemAudio: Bool?
    let includeMicrophone: Bool?
    let artifactDir: String?
    let retainDebugArtifacts: Bool?

    enum CodingKeys: String, CodingKey {
        case type
        case includeSystemAudio = "include_system_audio"
        case includeMicrophone = "include_microphone"
        case artifactDir = "artifact_dir"
        case retainDebugArtifacts = "retain_debug_artifacts"
    }
}

enum CaptureTransport: String, Codable {
    case streamingChunks = "streaming-chunks"
    case artifactBacked = "artifact-backed"
}

enum CaptureSourceKind: String, Codable {
    case systemAudio = "system-audio"
    case microphone = "microphone"
}

enum CapturePermissionState: String, Codable {
    case granted
    case denied
    case notDetermined = "not-determined"
    case notRequired = "not-required"
    case unsupported
}

struct CaptureProbePayload: Codable {
    let backendId: String
    let platform: String
    let helperBinaryName: String
    let supported: Bool
    let helperAvailable: Bool
    let liveCapture: Bool
    let transport: CaptureTransport
    let supportsSystemAudio: Bool
    let supportsMicrophone: Bool
    let systemAudioAccess: CapturePermissionState
    let microphoneAccess: CapturePermissionState
    let detail: String

    enum CodingKeys: String, CodingKey {
        case backendId = "backend_id"
        case platform
        case helperBinaryName = "helper_binary_name"
        case supported
        case helperAvailable = "helper_available"
        case liveCapture = "live_capture"
        case transport
        case supportsSystemAudio = "supports_system_audio"
        case supportsMicrophone = "supports_microphone"
        case systemAudioAccess = "system_audio_access"
        case microphoneAccess = "microphone_access"
        case detail
    }
}

struct SourceArtifactManifestPayload: Encodable {
    let systemAudio: SourceArtifactDescriptorPayload
    let microphone: SourceArtifactDescriptorPayload

    enum CodingKeys: String, CodingKey {
        case systemAudio = "system_audio"
        case microphone
    }
}

struct SourceArtifactDescriptorPayload: Encodable {
    let enabled: Bool
    let recorded: Bool
    let sampleRateHz: UInt32
    let channels: UInt16
    let totalTimelineFrames: UInt64
    let firstCallbackSeconds: Double?
    let lastCallbackSeconds: Double?
    let insertedSilenceFrames: UInt64
    let discontinuityCount: UInt64
    let droppedCallbackCount: UInt64

    enum CodingKeys: String, CodingKey {
        case enabled
        case recorded
        case sampleRateHz = "sample_rate_hz"
        case channels
        case totalTimelineFrames = "total_timeline_frames"
        case firstCallbackSeconds = "first_callback_seconds"
        case lastCallbackSeconds = "last_callback_seconds"
        case insertedSilenceFrames = "inserted_silence_frames"
        case discontinuityCount = "discontinuity_count"
        case droppedCallbackCount = "dropped_callback_count"
    }
}

struct ProbedEvent: Encodable {
    let type = "probed"
    let probe: CaptureProbePayload
}

struct ReadyEvent: Encodable {
    let type = "ready"
    let backendId: String
    let detail: String

    enum CodingKeys: String, CodingKey {
        case type
        case backendId = "backend_id"
        case detail
    }
}

struct MeterEvent: Encodable {
    let type = "meter"
    let source: CaptureSourceKind
    let peak: Float
    let sequence: UInt64
}

struct WarningEvent: Encodable {
    let type = "warning"
    let message: String
}

struct ErrorEvent: Encodable {
    let type = "error"
    let message: String
}

struct StoppedEvent: Encodable {
    let type = "stopped"
}

final class EventWriter: @unchecked Sendable {
    private let encoder = JSONEncoder()
    private let lock = NSLock()

    func send<T: Encodable>(_ event: T) {
        lock.lock()
        defer { lock.unlock() }

        do {
            let data = try encoder.encode(event)
            FileHandle.standardOutput.write(data)
            FileHandle.standardOutput.write(Data([0x0A]))
        } catch {
            let fallback = "{\"type\":\"error\",\"message\":\"failed to encode helper event\"}\n"
            FileHandle.standardOutput.write(Data(fallback.utf8))
        }
    }
}

enum HelperError: LocalizedError {
    case unsupported(String)
    case permissionDenied(String)
    case `protocol`(String)

    var errorDescription: String? {
        switch self {
        case .unsupported(let message), .permissionDenied(let message), .protocol(let message):
            return message
        }
    }
}

private extension FixedWidthInteger {
    var littleEndianBytes: [UInt8] {
        withUnsafeBytes(of: littleEndian, Array.init)
    }
}
