// The window that makes a new machine.

import SwiftUI
import UniformTypeIdentifiers

struct NewMachine: View {
    @Environment(Machines.self) private var machines
    @Environment(\.dismiss) private var dismiss
    @State private var name = "Windows 11"
    @State private var system = Machine.System.windows
    @State private var source = Source.disc
    @State private var file: URL?
    @State private var cpus = 4.0
    @State private var memory = 8192.0
    @State private var disk = 128.0
    @State private var picks = false
    @State private var isBusy = false
    @State private var problem: String?

    enum Source: String, CaseIterable {
        case disc = "Installation disc (ISO)"
        case copy = "Copy of another machine"
    }

    var body: some View {
        Form {
            Section {
                TextField("Name", text: $name)
                Picker("System", selection: $system) {
                    Text("Windows").tag(Machine.System.windows)
                    Text("Linux").tag(Machine.System.linux)
                }
                if system == .windows {
                    Picker("Start from", selection: $source) {
                        ForEach(Source.allCases, id: \.self) { Text($0.rawValue) }
                    }
                }
                LabeledContent(isCopy ? "Folder" : "Disc") {
                    HStack {
                        Text(file?.lastPathComponent ?? "None")
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Button("Choose…") { picks = true }
                    }
                }
                if isCopy {
                    Text("Shut that machine down first. The copy shares its space on disk.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            if let limits = machines.limits {
                Section {
                    ShareSlider(
                        name: "Processor", amount: "\(Int(cpus)) of \(limits.maxCpus) cores",
                        value: $cpus,
                        range: Double(limits.minCpus)...Double(max(limits.maxCpus, 2)), step: 1)
                    ShareSlider(
                        name: "Memory", amount: gigabytes(Int(memory)), value: $memory,
                        range: 2048...Double(max(limits.sensibleMemoryMib, 3072)), step: 1024)
                    if !isCopy {
                        ShareSlider(
                            name: "Disk", amount: "\(Int(disk)) GB, used as it fills",
                            value: $disk, range: 32...1024, step: 16)
                    }
                }
            }
            if let problem { Problem(problem) }
        }
        .formStyle(.grouped)
        .frame(width: 440)
        .fixedSize(horizontal: false, vertical: true)
        .safeAreaInset(edge: .bottom) {
            HStack {
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }
                Button("Create") { create() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(name.isEmpty || isBusy || (file == nil && system == .windows))
            }
            .padding()
        }
        .fileImporter(
            isPresented: $picks, allowedContentTypes: isCopy ? [.folder] : [.diskImage, .data]
        ) { result in
            if case .success(let url) = result { file = url }
        }
        .onChange(of: isCopy) { file = nil }
        .onAppear {
            if let limits = machines.limits { cpus = Double(max(limits.maxCpus - 2, 1)) }
        }
    }

    private var isCopy: Bool { system == .windows && source == .copy }

    private func create() {
        var guest: [String: Sendable] = ["os": system.rawValue]
        if isCopy, let file {
            // Made by hand or by the daemon.
            let disk = ["disk.raw", "disk0.img"].map { file.appending(path: $0) }
                .first { FileManager.default.fileExists(atPath: $0.path) }
            guard let disk else {
                problem = "There is no machine in this folder."
                return
            }
            guest["disk_image"] = disk.path
            guest["firmware"] = [
                "variables": file.appending(path: "variables.fd").path,
                "tpm": file.appending(path: "tpm").path,
            ]
        } else {
            guest["iso"] = file?.path
        }
        var spec: [String: Sendable] = [
            "name": name, "guest": guest, "cpus": Int(cpus), "memory_mib": Int(memory),
            "network": true,
        ]
        if !isCopy { spec["disk_bytes"] = Int(disk) << 30 }
        isBusy = true
        problem = nil
        Task { [spec] in
            do {
                try await machines.create(spec)
                dismiss()
            } catch {
                problem = error.localizedDescription
            }
            isBusy = false
        }
    }
}
