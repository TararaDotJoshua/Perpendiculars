// How much of the processor and the memory a machine gets, and how much it uses.

import SwiftUI

struct Shares: View {
    let machine: Machine
    let limits: Limits
    let busyCores: Double?

    @Environment(Machines.self) private var machines
    /// Where the sliders are while they move, before anything changes.
    @State private var cpus: Double?
    @State private var memory: Double?

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            ShareSlider(
                name: "Processor",
                amount: "\(Int(cpuValue)) of \(limits.maxCpus) cores",
                value: Binding { cpuValue } set: { cpus = $0 },
                range: Double(limits.minCpus)...Double(max(limits.maxCpus, limits.minCpus + 1)),
                step: 1,
                used: busyCores.map { "\($0.formatted(.number.precision(.fractionLength(1)))) busy" }
            ) {
                let count = Int(cpuValue)
                if count != machine.config.cpus { machines.change(machine, cpus: count) }
            }
            ShareSlider(
                name: "Memory",
                amount: "\(gigabytes(Int(memoryValue))) of \(gigabytes(physicalMib))",
                value: Binding { memoryValue } set: { memory = $0 },
                range: 2048...Double(max(limits.sensibleMemoryMib, machine.config.memoryMib, 3072)),
                step: 1024
            ) {
                let mib = Int(memoryValue)
                if mib != machine.config.memoryMib { machines.change(machine, memoryMib: mib) }
            }
        }
        // The daemon's answer takes over from the slider.
        .onChange(of: machine.config) { (cpus, memory) = (nil, nil) }
        .onChange(of: machines.problems[machine.id]) { (cpus, memory) = (nil, nil) }
    }

    private var cpuValue: Double { cpus ?? Double(machine.config.cpus) }
    private var memoryValue: Double { memory ?? Double(machine.config.memoryMib) }
    private var physicalMib: Int { Int(ProcessInfo.processInfo.physicalMemory >> 20) }
}

struct ShareSlider: View {
    let name: String
    let amount: String
    @Binding var value: Double
    let range: ClosedRange<Double>
    let step: Double
    var used: String?
    var finished: () -> Void = {}

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(alignment: .firstTextBaseline) {
                Text(name)
                Spacer()
                if let used {
                    Text(used).font(.caption).foregroundStyle(.secondary)
                }
                Text(amount)
            }
            .monospacedDigit()
            // Without a step, because the slider would draw a mark for each. The value snaps.
            Slider(value: snapped, in: range) { isMoving in
                if !isMoving { finished() }
            }
            .controlSize(.small)
            .accessibilityLabel(name)
            .accessibilityValue(amount)
        }
    }

    private var snapped: Binding<Double> {
        Binding { value } set: { value = min(($0 / step).rounded() * step, range.upperBound) }
    }
}
