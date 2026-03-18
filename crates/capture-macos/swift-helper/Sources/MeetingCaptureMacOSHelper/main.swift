@preconcurrency import AVFoundation
import AudioToolbox
import CoreGraphics
import CoreMedia
import Foundation
@preconcurrency import ScreenCaptureKit

let sampleRateHz: Double = 16_000
let channelCount: AVAudioChannelCount = 1
let chunkDurationMs: UInt64 = 250
let chunkSizeBytes = Int(sampleRateHz) * 2 * Int(chunkDurationMs) / 1_000
let fixtureEnv = "MUSELI_CAPTURE_FIXTURE_PCM"
let legacyFixtureEnv = "OSS_MEETING_TUI_CAPTURE_FIXTURE_PCM"
let micDeviceEnv = "MUSELI_MACOS_MIC_DEVICE_ID"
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
            writer.send(ErrorEvent(message: "at least one capture source must be enabled"))
            return
        }

        let environment = ProcessInfo.processInfo.environment
        let fixturePath = environment[fixtureEnv] ?? environment[legacyFixtureEnv]
        if let fixturePath, !fixturePath.isEmpty {
            let fixtureStreamer = try FixtureStreamer(
                path: fixturePath,
                includeSystemAudio: includeSystemAudio,
                includeMicrophone: includeMicrophone,
                writer: writer
            )
            writer.send(ReadyEvent(backendId: "macos", detail: "fixture capture helper running"))
            let task = Task { await fixtureStreamer.stream() }
            try await commandLoop()
            fixtureStreamer.stop()
            _ = await task.value
            writer.send(StoppedEvent())
            return
        }

        let controller = ScreenCaptureController(
            includeSystemAudio: includeSystemAudio,
            includeMicrophone: includeMicrophone,
            writer: writer
        )
        try await controller.start()
        writer.send(ReadyEvent(backendId: "macos", detail: "ScreenCaptureKit helper running"))
        try await commandLoop()
        await controller.stop()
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

final class FixtureStreamer: @unchecked Sendable {
    private let data: Data
    private let includeSystemAudio: Bool
    private let includeMicrophone: Bool
    private let writer: EventWriter
    private let stopLock = NSLock()
    private var stopped = false

    init(
        path: String,
        includeSystemAudio: Bool,
        includeMicrophone: Bool,
        writer: EventWriter
    ) throws {
        self.data = try Data(contentsOf: URL(fileURLWithPath: path))
        self.includeSystemAudio = includeSystemAudio
        self.includeMicrophone = includeMicrophone
        self.writer = writer
    }

    func stop() {
        stopLock.lock()
        stopped = true
        stopLock.unlock()
    }

    func stream() async {
        if includeSystemAudio {
            await streamSource(.systemAudio)
        }
        if includeMicrophone {
            await streamSource(.microphone)
        }
    }

    private func streamSource(_ source: CaptureSourceKind) async {
        var sequence: UInt64 = 0
        var startMs: UInt64 = 0
        for offset in stride(from: 0, to: data.count, by: chunkSizeBytes) {
            if isStopped {
                return
            }
            let end = min(offset + chunkSizeBytes, data.count)
            let chunk = data.subdata(in: offset ..< end)
            emitChunk(data: chunk, source: source, sequence: sequence, startMs: startMs)
            sequence += 1
            let duration = durationMs(for: chunk.count)
            startMs += duration
            try? await Task.sleep(for: .milliseconds(Int(duration)))
        }
    }

    private var isStopped: Bool {
        stopLock.lock()
        defer { stopLock.unlock() }
        return stopped
    }

    private func emitChunk(data: Data, source: CaptureSourceKind, sequence: UInt64, startMs: UInt64) {
        writer.send(
            AudioChunkEvent(
                chunk: CaptureAudioChunk(
                    source: source,
                    sequence: sequence,
                    sampleRateHz: UInt32(sampleRateHz),
                    channels: 1,
                    encoding: "pcm-s16-le",
                    startMs: startMs,
                    durationMs: durationMs(for: data.count),
                    audioBase64: data.base64EncodedString()
                )
            )
        )
        writer.send(
            MeterEvent(
                source: source,
                peak: pcmPeak(data: data),
                sequence: sequence
            )
        )
    }
}

final class ScreenCaptureController: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let includeSystemAudio: Bool
    private let includeMicrophone: Bool
    private let writer: EventWriter
    private let outputQueue = DispatchQueue(label: "museli.sckit.output")
    private let targetFormat = AVAudioFormat(
        commonFormat: .pcmFormatInt16,
        sampleRate: sampleRateHz,
        channels: channelCount,
        interleaved: true
    )!
    private lazy var systemPacketizer = PCMChunkPacketizer(source: .systemAudio, writer: writer)
    private lazy var microphonePacketizer = PCMChunkPacketizer(source: .microphone, writer: writer)
    private var systemConverter: AVAudioConverter?
    private var microphoneConverter: AVAudioConverter?
    private var systemBaseTimestampSeconds: Double?
    private var microphoneBaseTimestampSeconds: Double?
    private var stream: SCStream?

    init(includeSystemAudio: Bool, includeMicrophone: Bool, writer: EventWriter) {
        self.includeSystemAudio = includeSystemAudio
        self.includeMicrophone = includeMicrophone
        self.writer = writer
    }

    func start() async throws {
        guard isSupportedMacOS else {
            throw HelperError.unsupported("ScreenCaptureKit live capture requires macOS 26+")
        }
        if includeSystemAudio && !CGPreflightScreenCaptureAccess() && !CGRequestScreenCaptureAccess() {
            throw HelperError.permissionDenied("screen/system audio capture permission is denied")
        }
        if includeMicrophone {
            let granted = try await ensureMicrophoneAccess()
            if !granted {
                throw HelperError.permissionDenied("microphone capture permission is denied")
            }
        }

        let shareableContent = try await SCShareableContent.current
        guard let display = mainDisplay(from: shareableContent.displays) else {
            throw HelperError.unsupported("no shareable display was available for ScreenCaptureKit")
        }

        let filter = SCContentFilter(display: display, excludingApplications: [], exceptingWindows: [])
        let configuration = SCStreamConfiguration()
        configuration.capturesAudio = includeSystemAudio
        configuration.captureMicrophone = includeMicrophone
        configuration.excludesCurrentProcessAudio = true
        configuration.sampleRate = Int(sampleRateHz)
        configuration.channelCount = Int(channelCount)

        let stream = SCStream(filter: filter, configuration: configuration, delegate: self)
        if includeSystemAudio {
            try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: outputQueue)
        }
        if includeMicrophone {
            try stream.addStreamOutput(self, type: .microphone, sampleHandlerQueue: outputQueue)
        }
        try await stream.startCapture()
        self.stream = stream
    }

    func stop() async {
        if let stream {
            try? await stream.stopCapture()
        }
        systemPacketizer.flush()
        microphonePacketizer.flush()
        self.stream = nil
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        writer.send(ErrorEvent(message: "ScreenCaptureKit stream stopped: \(error.localizedDescription)"))
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard CMSampleBufferIsValid(sampleBuffer) else {
            return
        }

        do {
            switch type {
            case .audio:
                let bytes = try convert(sampleBuffer: sampleBuffer, converter: &systemConverter)
                let startMs = try normalizedStartMs(
                    for: sampleBuffer,
                    baselineSeconds: &systemBaseTimestampSeconds
                )
                systemPacketizer.append(bytes, startMs: startMs)
            case .microphone:
                let bytes = try convert(sampleBuffer: sampleBuffer, converter: &microphoneConverter)
                let startMs = try normalizedStartMs(
                    for: sampleBuffer,
                    baselineSeconds: &microphoneBaseTimestampSeconds
                )
                microphonePacketizer.append(bytes, startMs: startMs)
            default:
                return
            }
        } catch {
            writer.send(ErrorEvent(message: "audio normalization failed: \(error.localizedDescription)"))
        }
    }

    private func normalizedStartMs(
        for sampleBuffer: CMSampleBuffer,
        baselineSeconds: inout Double?
    ) throws -> UInt64 {
        let timestamp = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        guard timestamp.isValid, !timestamp.isIndefinite else {
            throw HelperError.protocol("sample buffer was missing a valid presentation timestamp")
        }
        let seconds = CMTimeGetSeconds(timestamp)
        guard seconds.isFinite else {
            throw HelperError.protocol("sample buffer timestamp could not be converted to seconds")
        }
        return normalizedStartMsFromPresentationTime(
            presentationTimeSeconds: seconds,
            baselineSeconds: &baselineSeconds
        )
    }

    private func convert(
        sampleBuffer: CMSampleBuffer,
        converter: inout AVAudioConverter?
    ) throws -> Data {
        guard let formatDescription = CMSampleBufferGetFormatDescription(sampleBuffer),
              let streamDescription = CMAudioFormatDescriptionGetStreamBasicDescription(formatDescription)
        else {
            throw HelperError.protocol("sample buffer was missing a format description")
        }

        let inputFormat = AVAudioFormat(streamDescription: streamDescription)
            ?? AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: sampleRateHz, channels: 1, interleaved: false)!

        if converter == nil || converter?.inputFormat != inputFormat {
            converter = AVAudioConverter(from: inputFormat, to: targetFormat)
        }
        guard let converter else {
            throw HelperError.protocol("failed to create AVAudioConverter")
        }

        let frameCount = AVAudioFrameCount(CMSampleBufferGetNumSamples(sampleBuffer))
        var audioBufferList = AudioBufferList(
            mNumberBuffers: 1,
            mBuffers: AudioBuffer(mNumberChannels: 0, mDataByteSize: 0, mData: nil)
        )
        var blockBuffer: CMBlockBuffer?
        let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: nil,
            bufferListOut: &audioBufferList,
            bufferListSize: MemoryLayout<AudioBufferList>.size,
            blockBufferAllocator: kCFAllocatorDefault,
            blockBufferMemoryAllocator: kCFAllocatorDefault,
            flags: UInt32(kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment),
            blockBufferOut: &blockBuffer
        )
        guard status == noErr else {
            throw HelperError.protocol("failed to read sample buffer audio data")
        }

        guard let inputBuffer = AVAudioPCMBuffer(
            pcmFormat: inputFormat,
            bufferListNoCopy: &audioBufferList,
            deallocator: nil
        ) else {
            throw HelperError.protocol("failed to create AVAudioPCMBuffer")
        }
        inputBuffer.frameLength = frameCount

        let ratio = targetFormat.sampleRate / inputFormat.sampleRate
        let outputCapacity = max(AVAudioFrameCount(Double(frameCount) * ratio) + 1, 1)
        guard let outputBuffer = AVAudioPCMBuffer(
            pcmFormat: targetFormat,
            frameCapacity: outputCapacity
        ) else {
            throw HelperError.protocol("failed to allocate normalized output buffer")
        }

        let inputState = ConverterInputState(buffer: inputBuffer)
        var conversionError: NSError?
        let statusResult = converter.convert(to: outputBuffer, error: &conversionError) { _, outStatus in
            guard let pendingBuffer = inputState.take() else {
                outStatus.pointee = .noDataNow
                return nil
            }
            outStatus.pointee = .haveData
            return pendingBuffer
        }
        if statusResult == .error || conversionError != nil {
            throw conversionError ?? HelperError.protocol("AVAudioConverter reported an error") as Error
        }

        let frameLength = Int(outputBuffer.frameLength)
        guard frameLength > 0, let channelData = outputBuffer.int16ChannelData else {
            return Data()
        }

        let byteCount = frameLength * Int(targetFormat.channelCount) * MemoryLayout<Int16>.size
        return Data(bytes: channelData.pointee, count: byteCount)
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

final class PCMChunkPacketizer: @unchecked Sendable {
    private let source: CaptureSourceKind
    private let writer: EventWriter
    private var buffer = Data()
    private var sequence: UInt64 = 0
    private var bufferedStartMs: UInt64?

    init(source: CaptureSourceKind, writer: EventWriter) {
        self.source = source
        self.writer = writer
    }

    func append(_ data: Data, startMs: UInt64) {
        guard !data.isEmpty else { return }
        if buffer.isEmpty {
            bufferedStartMs = startMs
        }
        buffer.append(data)
        while buffer.count >= chunkSizeBytes {
            let chunk = buffer.prefix(chunkSizeBytes)
            emit(Data(chunk), startMs: bufferedStartMs ?? startMs)
            buffer.removeFirst(chunkSizeBytes)
            bufferedStartMs = bufferedStartMs.map { $0 + chunkDurationMs }
        }
    }

    func flush() {
        guard !buffer.isEmpty else { return }
        emit(buffer, startMs: bufferedStartMs ?? 0)
        buffer.removeAll(keepingCapacity: false)
        bufferedStartMs = nil
    }

    private func emit(_ data: Data, startMs: UInt64) {
        writer.send(
            AudioChunkEvent(
                chunk: CaptureAudioChunk(
                    source: source,
                    sequence: sequence,
                    sampleRateHz: UInt32(sampleRateHz),
                    channels: 1,
                    encoding: "pcm-s16-le",
                    startMs: startMs,
                    durationMs: durationMs(for: data.count),
                    audioBase64: data.base64EncodedString()
                )
            )
        )
        writer.send(MeterEvent(source: source, peak: pcmPeak(data: data), sequence: sequence))
        sequence += 1
    }
}

final class ConverterInputState: @unchecked Sendable {
    private let lock = NSLock()
    private var buffer: AVAudioPCMBuffer?

    init(buffer: AVAudioPCMBuffer) {
        self.buffer = buffer
    }

    func take() -> AVAudioPCMBuffer? {
        lock.lock()
        defer { lock.unlock() }
        defer { buffer = nil }
        return buffer
    }
}

func probePayload() -> CaptureProbePayload {
    let supported = isSupportedMacOS
    return CaptureProbePayload(
        backendId: "macos",
        platform: "macOS",
        helperBinaryName: "museli-capture-macos-helper",
        supported: supported,
        helperAvailable: true,
        liveCapture: supported,
        supportsSystemAudio: supported,
        supportsMicrophone: supported,
        screenCaptureAccess: supported ? screenCapturePermissionState() : .unsupported,
        microphoneAccess: supported ? microphonePermissionState() : .unsupported,
        detail: supported
            ? "ScreenCaptureKit helper is ready for macOS live capture"
            : "ScreenCaptureKit live capture requires macOS 26+"
    )
}

func screenCapturePermissionState() -> CapturePermissionState {
    CGPreflightScreenCaptureAccess() ? .granted : .notDetermined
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

func mainDisplay(from displays: [SCDisplay]) -> SCDisplay? {
    let mainDisplayId = CGMainDisplayID()
    return displays.first(where: { $0.displayID == mainDisplayId }) ?? displays.first
}

var isSupportedMacOS: Bool {
    let version = ProcessInfo.processInfo.operatingSystemVersion
    return version.majorVersion >= 26
}

func durationMs(for byteCount: Int) -> UInt64 {
    guard byteCount > 0 else { return 0 }
    return (UInt64(byteCount) * 1_000) / UInt64(Int(sampleRateHz) * 2)
}

func normalizedStartMsFromPresentationTime(
    presentationTimeSeconds: Double,
    baselineSeconds: inout Double?
) -> UInt64 {
    if baselineSeconds == nil {
        baselineSeconds = presentationTimeSeconds
    }
    let deltaSeconds = max(0, presentationTimeSeconds - (baselineSeconds ?? presentationTimeSeconds))
    return UInt64((deltaSeconds * 1_000.0).rounded(.towardZero))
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

struct HelperCommand: Decodable {
    let type: String
    let includeSystemAudio: Bool?
    let includeMicrophone: Bool?

    enum CodingKeys: String, CodingKey {
        case type
        case includeSystemAudio = "include_system_audio"
        case includeMicrophone = "include_microphone"
    }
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
    let supportsSystemAudio: Bool
    let supportsMicrophone: Bool
    let screenCaptureAccess: CapturePermissionState
    let microphoneAccess: CapturePermissionState
    let detail: String

    enum CodingKeys: String, CodingKey {
        case backendId = "backend_id"
        case platform
        case helperBinaryName = "helper_binary_name"
        case supported
        case helperAvailable = "helper_available"
        case liveCapture = "live_capture"
        case supportsSystemAudio = "supports_system_audio"
        case supportsMicrophone = "supports_microphone"
        case screenCaptureAccess = "screen_capture_access"
        case microphoneAccess = "microphone_access"
        case detail
    }
}

struct CaptureAudioChunk: Codable {
    let source: CaptureSourceKind
    let sequence: UInt64
    let sampleRateHz: UInt32
    let channels: UInt16
    let encoding: String
    let startMs: UInt64
    let durationMs: UInt64
    let audioBase64: String

    enum CodingKeys: String, CodingKey {
        case source
        case sequence
        case sampleRateHz = "sample_rate_hz"
        case channels
        case encoding
        case startMs = "start_ms"
        case durationMs = "duration_ms"
        case audioBase64 = "audio_base64"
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

struct AudioChunkEvent: Encodable {
    let type = "audio-chunk"
    let chunk: CaptureAudioChunk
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
