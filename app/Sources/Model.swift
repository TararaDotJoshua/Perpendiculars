// What the daemon says about machines. The other side is in crates/perp-proto/src/api.rs.

import Foundation

struct Machine: Decodable, Identifiable, Equatable {
    let state: State
    let lastError: String?
    let installProgress: Double?
    let needsInstall: Bool
    let path: String
    let pid: Int32?
    let allocation: Allocation?
    /// From old to new.
    let snapshots: [Snapshot]
    /// The one that the present state comes from.
    let origin: String?
    let config: Config

    var id: String { config.id }

    /// Whether it has something else than its settings say, until it starts again.
    var needsRestart: Bool {
        guard let allocation else { return false }
        return allocation != Allocation(cpus: config.cpus, memoryMib: config.memoryMib)
    }

    struct Snapshot: Decodable, Identifiable, Equatable {
        let id: String
        let name: String
        let createdMs: Double

        var date: Date { Date(timeIntervalSince1970: createdMs / 1000) }
    }

    enum State: String, Decodable {
        case stopped, installing, starting, running, pausing, paused, resuming, stopping

        var isOn: Bool { self != .stopped }
        /// Whether it stays like this until somebody asks for something.
        var isSettled: Bool { self == .stopped || self == .running || self == .paused }
    }

    struct Config: Decodable, Equatable {
        let id: String
        let name: String
        let guest: Guest
        let cpus: Int
        let memoryMib: Int
        let disks: [Disk]
        let macFiles: MacFiles
        let clipboard: Clipboard
        let sound: Bool
        let macShortcuts: Bool
        let launchers: Bool
        let display: Display
    }

    struct Guest: Decodable, Equatable {
        let os: System
        let iso: String?
    }

    enum System: String, Decodable, CaseIterable {
        case windows, linux, macos

        var name: String {
            switch self {
            case .windows: "Windows"
            case .linux: "Linux"
            case .macos: "macOS"
            }
        }

        var symbol: String {
            switch self {
            case .windows: "square.grid.2x2.fill"
            case .linux: "terminal.fill"
            case .macos: "macwindow"
            }
        }
    }

    struct Display: Decodable, Equatable {
        let retina: Bool
        let separateWindows: Bool
    }

    struct Disk: Decodable, Equatable {
        let sizeBytes: Int
    }
}

struct Allocation: Decodable, Equatable {
    var cpus: Int
    var memoryMib: Int
}

enum MacFiles: String, Decodable, CaseIterable {
    case off
    case readOnly = "read_only"
    case full

    var name: String {
        switch self {
        case .off: "Off"
        case .readOnly: "Read only"
        case .full: "Full"
        }
    }
}

enum Clipboard: String, Decodable, CaseIterable {
    case both
    case macToGuest = "mac_to_guest"
    case guestToMac = "guest_to_mac"
    case off

    var name: String {
        switch self {
        case .both: "Both ways"
        case .macToGuest: "Mac to Windows"
        case .guestToMac: "Windows to Mac"
        case .off: "Off"
        }
    }
}

struct Limits: Decodable, Equatable {
    let minCpus: Int
    let maxCpus: Int
    let minMemoryMib: Int
    let maxMemoryMib: Int

    /// The most memory to offer. The Mac slows to a crawl without some for itself.
    var sensibleMemoryMib: Int {
        let physical = Int(ProcessInfo.processInfo.physicalMemory >> 20)
        return max(min(maxMemoryMib, physical - 4096), 2048)
    }
}

func gigabytes(_ mib: Int) -> String {
    let value = Double(mib) / 1024
    return value.formatted(.number.precision(.fractionLength(0...1))) + " GB"
}
