// What a machine takes from the Mac right now.

import Foundation

/// Only the processor: macOS counts the memory of a machine twice, once for the guest and once for
/// the program that runs it.
struct UsageMeter {
    private var last: [Int32: (busy: Double, at: ContinuousClock.Instant)] = [:]

    /// How many cores are busy with a process, on average since the last look. Nothing on the first
    /// look, because there is no time span yet.
    mutating func busyCores(_ pid: Int32) -> Double? {
        var info = rusage_info_v2()
        let result = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) {
                proc_pid_rusage(pid, RUSAGE_INFO_V2, $0)
            }
        }
        guard result == 0 else { return nil }
        let busy = Double(info.ri_user_time + info.ri_system_time) * Self.secondsPerTick
        let now = ContinuousClock.now
        defer { last[pid] = (busy, now) }
        guard let (before, at) = last[pid] else { return nil }
        let elapsed = (now - at) / .seconds(1)
        guard elapsed > 0.1 else { return nil }
        return max(busy - before, 0) / elapsed
    }

    mutating func forget(except running: Set<Int32>) {
        last = last.filter { running.contains($0.key) }
    }

    private static let secondsPerTick: Double = {
        var base = mach_timebase_info_data_t()
        mach_timebase_info(&base)
        return Double(base.numer) / Double(base.denom) / 1e9
    }()
}
