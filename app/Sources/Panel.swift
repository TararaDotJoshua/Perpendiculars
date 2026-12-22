// What opens from the menu bar.

import ServiceManagement
import SwiftUI

struct Panel: View {
    @Environment(Machines.self) private var machines
    @Environment(\.openWindow) private var openWindow
    @State private var opensAtLogin = SMAppService.mainApp.status == .enabled
    @State private var loginProblem: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            if let problem = machines.problems[""] {
                Problem(problem)
            }
            if machines.all.isEmpty {
                if machines.hasLoaded { empty } else { ProgressView().frame(maxWidth: .infinity) }
            }
            ForEach(machines.all) { machine in
                MachineCard(machine: machine, isAlone: machines.all.count == 1)
            }
            Divider()
            footer
        }
        .padding(14)
        .frame(width: 340)
    }

    private var header: some View {
        HStack {
            Text("Perpendiculars").font(.headline)
            Spacer()
            Button("New machine", systemImage: "plus") {
                openWindow(id: "new")
                NSApp.activate()
            }
            .labelStyle(.iconOnly)
            .buttonStyle(.borderless)
            .help("New machine")
        }
    }

    private var empty: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("No machines yet")
            Text("Use + to make one from an installation disc or from a copy of another machine.")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
    }

    private var footer: some View {
        VStack(alignment: .leading, spacing: 8) {
            Toggle("Open at login", isOn: $opensAtLogin)
                .toggleStyle(.checkbox)
                .onChange(of: opensAtLogin) { _, isOn in setLogin(isOn) }
            if let loginProblem {
                Problem(loginProblem)
            }
            HStack {
                Text("Machines keep running when you quit.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                Button("Quit") { NSApp.terminate(nil) }
            }
        }
    }

    private func setLogin(_ isOn: Bool) {
        guard isOn != (SMAppService.mainApp.status == .enabled) else { return }
        do {
            loginProblem = nil
            if isOn {
                try SMAppService.mainApp.register()
            } else {
                try SMAppService.mainApp.unregister()
            }
        } catch {
            loginProblem = error.localizedDescription
            opensAtLogin = SMAppService.mainApp.status == .enabled
        }
    }
}

struct Problem: View {
    let text: String

    init(_ text: String) { self.text = text }

    var body: some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .font(.callout)
            .foregroundStyle(.orange)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
    }
}
