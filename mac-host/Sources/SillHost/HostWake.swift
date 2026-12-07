import AppKit
import Darwin
import Foundation
import IOKit.pwr_mgt

/// Sill Desktop Host addition: wake the Mac's screens for a viewer, and keep them awake while one
/// is connected.
///
/// A sleeping display gives ScreenCaptureKit no frames, so a viewer waits for a picture forever.
/// A device arriving, and its input, count as user activity (the same as a local key press: the
/// screens wake, and the idle timer starts again). While a device is connected, display sleep is
/// held off. When the screens wake, the coordinator restarts the stream, since a capture started
/// on a sleeping display may never deliver.
///
/// Needs the Mac itself awake (or woken by the network: System Settings › Battery or Energy ›
/// "Wake for network access"). A locked Mac wakes to its lock screen.
@MainActor
final class HostWake {
    private var hold: IOPMAssertionID = 0
    private var activityID: IOPMAssertionID = 0
    private var lastActivity: TimeInterval = 0
    private var observer: NSObjectProtocol?
    /// The screens woke up (from display sleep or system sleep).
    var onScreensWoke: (() -> Void)?

    init() {
        observer = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.screensDidWakeNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                print("Wake: the screens woke up")
                self?.onScreensWoke?()
            }
        }
    }

    /// Devices connected (true) or none left (false).
    func devicesPresent(_ any: Bool) {
        if any {
            activity(force: true)
            if hold == 0 {
                let r = IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleDisplaySleep as CFString,
                                                    IOPMAssertionLevel(kIOPMAssertionLevelOn),
                                                    "Sill Desktop Host: a viewer is connected" as CFString, &hold)
                if r != kIOReturnSuccess { hold = 0; print("Wake: could not hold off display sleep (\(r))") }
            }
        } else if hold != 0 {
            IOPMAssertionRelease(hold)
            hold = 0
        }
    }

    /// Input from a device: user activity, at most every 2 s.
    func activity(force: Bool = false) {
        let now = ProcessInfo.processInfo.systemUptime
        if !force, now - lastActivity < 2 { return }
        lastActivity = now
        let r = IOPMAssertionDeclareUserActivity("Sill Desktop Host: viewer input" as CFString,
                                                 kIOPMUserActiveLocal, &activityID)
        if r != kIOReturnSuccess { print("Wake: could not declare user activity (\(r))") }
    }

    /// Primary active physical Ethernet/Wi-Fi MAC address (`AA:BB:CC:DD:EE:FF`) for Wake-on-LAN.
    nonisolated static func primaryMAC() -> String? {
        var ifaddrPtr: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&ifaddrPtr) == 0, let first = ifaddrPtr else { return nil }
        defer { freeifaddrs(first) }

        var macByName: [String: String] = [:]
        var hasIPv4: Set<String> = []
        var cur: UnsafeMutablePointer<ifaddrs>? = first
        while let ptr = cur {
            let ifa = ptr.pointee
            let name = String(cString: ifa.ifa_name)
            let flags = Int32(ifa.ifa_flags)
            let isUp = (flags & IFF_UP) != 0 && (flags & IFF_RUNNING) != 0 && (flags & IFF_LOOPBACK) == 0
            if isUp, name.hasPrefix("en"), let addr = ifa.ifa_addr {
                let family = Int32(addr.pointee.sa_family)
                if family == AF_LINK {
                    let dl = addr.withMemoryRebound(to: sockaddr_dl.self, capacity: 1) { $0.pointee }
                    let alen = Int(dl.sdl_alen)
                    if alen == 6 {
                        let base = UnsafeRawPointer(addr)
                        let offset = MemoryLayout<sockaddr_dl>.offset(of: \.sdl_data)! + Int(dl.sdl_nlen)
                        let bytes = (0..<6).map { base.load(fromByteOffset: offset + $0, as: UInt8.self) }
                        let allZero = bytes.allSatisfy { $0 == 0 }
                        let allFF = bytes.allSatisfy { $0 == 0xFF }
                        if !allZero && !allFF {
                            macByName[name] = bytes.map { String(format: "%02X", $0) }.joined(separator: ":")
                        }
                    }
                } else if family == AF_INET {
                    let sin = addr.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { $0.pointee }
                    let ip = UInt32(bigEndian: sin.sin_addr.s_addr)
                    let isLinkLocal = (ip & 0xFFFF_0000) == 0xA9FE_0000 // 169.254.0.0/16
                    if !isLinkLocal {
                        hasIPv4.insert(name)
                    }
                }
            }
            cur = ifa.ifa_next
        }
        let ranked = macByName.sorted { a, b in
            let aHas = hasIPv4.contains(a.key)
            let bHas = hasIPv4.contains(b.key)
            if aHas != bHas { return aHas }
            return a.key.localizedStandardCompare(b.key) == .orderedAscending
        }
        return ranked.first?.value
    }
}
