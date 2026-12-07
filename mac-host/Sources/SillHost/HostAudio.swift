import CoreAudio
import CoreMedia
import Foundation
import Network
import StreamProtocol

/// Sill Desktop Host addition: system audio streaming to Sill Viewer (kinds 207–208).
///
/// Clients opt in per connection by sending `AUDIO_CONTROL` (kind 208, `{"enabled": true}`).
/// When at least one client has audio enabled, incoming ScreenCaptureKit audio `CMSampleBuffer`s
/// are converted to interleaved 16-bit signed little-endian PCM and sent as `AUDIO_DATA` (kind 207):
/// `sampleRate(u32 BE) + channels(u8) + bits(u8 = 16) + PCM i16 LE`.
final class HostAudio {
    private struct AudioControl: Decodable {
        let enabled: Bool
    }

    private let server: StreamServer
    private let lock = NSLock()
    private var subscribers: [ObjectIdentifier: NWConnection] = [:]

    init(server: StreamServer) {
        self.server = server
    }

    static func handles(_ kind: StreamMessageKind) -> Bool {
        kind == .audioControl
    }

    func received(_ message: StreamMessage, from connection: NWConnection) {
        guard message.kind == .audioControl,
              let ctrl = try? JSONDecoder().decode(AudioControl.self, from: message.payload)
        else { return }
        let id = ObjectIdentifier(connection)
        lock.lock()
        if ctrl.enabled {
            subscribers[id] = connection
        } else {
            subscribers.removeValue(forKey: id)
        }
        lock.unlock()
        print("Audio: \(ctrl.enabled ? "on" : "off") for \(connection.endpoint)")
    }

    func clientLeft(_ connection: NWConnection) {
        let id = ObjectIdentifier(connection)
        lock.lock()
        subscribers.removeValue(forKey: id)
        lock.unlock()
    }

    /// Encode one ScreenCaptureKit audio sample buffer and forward it to opted-in clients.
    func send(sampleBuffer: CMSampleBuffer) {
        lock.lock()
        let targets = Array(subscribers.values)
        lock.unlock()
        guard !targets.isEmpty else { return }

        guard CMSampleBufferDataIsReady(sampleBuffer),
              let formatDesc = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbdPtr = CMAudioFormatDescriptionGetStreamBasicDescription(formatDesc)
        else { return }

        let asbd = asbdPtr.pointee
        let frameCount = CMSampleBufferGetNumSamples(sampleBuffer)
        guard frameCount > 0, asbd.mFormatID == kAudioFormatLinearPCM else { return }

        let sampleRate = UInt32(max(8_000, min(192_000, asbd.mSampleRate.rounded())))
        let srcChannels = Int(asbd.mChannelsPerFrame)
        guard srcChannels >= 1 else { return }
        let outChannels = min(srcChannels, 2)
        let isFloat = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0
        let isNonInterleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0
        let bits = Int(asbd.mBitsPerChannel)

        var sizeNeeded = 0
        let probe = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: &sizeNeeded,
            bufferListOut: nil,
            bufferListSize: 0,
            blockBufferAllocator: nil,
            blockBufferMemoryAllocator: nil,
            flags: 0,
            blockBufferOut: nil
        )
        guard probe == noErr, sizeNeeded > 0 else { return }

        let rawABL = UnsafeMutableRawPointer.allocate(byteCount: sizeNeeded, alignment: MemoryLayout<AudioBufferList>.alignment)
        defer { rawABL.deallocate() }
        let ablPtr = rawABL.assumingMemoryBound(to: AudioBufferList.self)

        var blockBuffer: CMBlockBuffer?
        let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: nil,
            bufferListOut: ablPtr,
            bufferListSize: sizeNeeded,
            blockBufferAllocator: nil,
            blockBufferMemoryAllocator: nil,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            blockBufferOut: &blockBuffer
        )
        guard status == noErr else { return }

        let buffers = UnsafeMutableAudioBufferListPointer(ablPtr)
        guard !buffers.isEmpty else { return }

        var payload = Data(capacity: 6 + frameCount * outChannels * 2)
        var srBE = sampleRate.bigEndian
        withUnsafeBytes(of: &srBE) { payload.append(contentsOf: $0) }
        payload.append(UInt8(outChannels))
        payload.append(UInt8(16))

        @inline(__always)
        func appendFloat(_ v: Float) {
            let clamped = max(-1.0, min(1.0, v))
            var s = Int16((clamped * 32767.0).rounded()).littleEndian
            withUnsafeBytes(of: &s) { payload.append(contentsOf: $0) }
        }

        if isFloat && bits == 32 {
            if isNonInterleaved {
                guard buffers.count >= outChannels,
                      let ch0Data = buffers[0].mData else { return }
                let ch0 = ch0Data.assumingMemoryBound(to: Float.self)
                let ch0Count = Int(buffers[0].mDataByteSize) / MemoryLayout<Float>.size
                let frames = min(frameCount, ch0Count)
                if outChannels == 1 {
                    for f in 0..<frames { appendFloat(ch0[f]) }
                } else {
                    guard let ch1Data = buffers[1].mData else { return }
                    let ch1 = ch1Data.assumingMemoryBound(to: Float.self)
                    let ch1Count = Int(buffers[1].mDataByteSize) / MemoryLayout<Float>.size
                    let n = min(frames, ch1Count)
                    for f in 0..<n {
                        appendFloat(ch0[f])
                        appendFloat(ch1[f])
                    }
                }
            } else {
                guard let data = buffers[0].mData else { return }
                let samples = data.assumingMemoryBound(to: Float.self)
                let availFrames = Int(buffers[0].mDataByteSize) / (MemoryLayout<Float>.size * srcChannels)
                let frames = min(frameCount, availFrames)
                for f in 0..<frames {
                    let base = f * srcChannels
                    appendFloat(samples[base])
                    if outChannels == 2 { appendFloat(samples[base + 1]) }
                }
            }
        } else if !isFloat && bits == 16 {
            if isNonInterleaved {
                guard buffers.count >= outChannels,
                      let ch0Data = buffers[0].mData else { return }
                let ch0 = ch0Data.assumingMemoryBound(to: Int16.self)
                let ch0Count = Int(buffers[0].mDataByteSize) / MemoryLayout<Int16>.size
                let frames = min(frameCount, ch0Count)
                if outChannels == 1 {
                    for f in 0..<frames {
                        var s = ch0[f].littleEndian
                        withUnsafeBytes(of: &s) { payload.append(contentsOf: $0) }
                    }
                } else {
                    guard let ch1Data = buffers[1].mData else { return }
                    let ch1 = ch1Data.assumingMemoryBound(to: Int16.self)
                    let ch1Count = Int(buffers[1].mDataByteSize) / MemoryLayout<Int16>.size
                    let n = min(frames, ch1Count)
                    for f in 0..<n {
                        var l = ch0[f].littleEndian
                        var r = ch1[f].littleEndian
                        withUnsafeBytes(of: &l) { payload.append(contentsOf: $0) }
                        withUnsafeBytes(of: &r) { payload.append(contentsOf: $0) }
                    }
                }
            } else {
                guard let data = buffers[0].mData else { return }
                let samples = data.assumingMemoryBound(to: Int16.self)
                let availFrames = Int(buffers[0].mDataByteSize) / (MemoryLayout<Int16>.size * srcChannels)
                let frames = min(frameCount, availFrames)
                for f in 0..<frames {
                    let base = f * srcChannels
                    var l = samples[base].littleEndian
                    withUnsafeBytes(of: &l) { payload.append(contentsOf: $0) }
                    if outChannels == 2 {
                        var r = samples[base + 1].littleEndian
                        withUnsafeBytes(of: &r) { payload.append(contentsOf: $0) }
                    }
                }
            }
        } else {
            return
        }

        guard payload.count > 6 else { return }
        let msg = StreamMessage(kind: .audioData, timestamp: Date().timeIntervalSince1970,
                                isKeyframe: false, payload: payload)
        server.sendAudio(msg, to: targets)
    }
}
