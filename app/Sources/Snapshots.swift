// Saved states of a machine: save one, go back to one, delete one.

import SwiftUI

struct Snapshots: View {
    let machine: Machine

    @Environment(Machines.self) private var machines
    @State private var isOpen = false
    @State private var name = ""
    @State private var question: Asked?

    private enum Asked: Equatable {
        case goBack(Machine.Snapshot)
        case delete(Machine.Snapshot)
    }

    private var isOff: Bool { machine.state == .stopped }

    var body: some View {
        DisclosureGroup(isExpanded: $isOpen) {
            VStack(alignment: .leading, spacing: 8) {
                if isOff { newOne } else { hint }
                // The newest is the most likely one.
                ForEach(machine.snapshots.reversed()) { row($0) }
                if let question { ask(question) }
            }
            .padding(.top, 6)
        } label: {
            HStack {
                Text("Snapshots")
                Spacer()
                if !machine.snapshots.isEmpty {
                    Text(machine.snapshots.count.formatted()).foregroundStyle(.secondary)
                }
            }
            .contentShape(.rect)
            .onTapGesture { isOpen.toggle() }
        }
    }

    private var newOne: some View {
        HStack {
            TextField("Name", text: $name, prompt: Text("Name, if you like"))
                .labelsHidden()
                .textFieldStyle(.roundedBorder)
                .onSubmit(save)
            Button("Save state", action: save)
        }
        .controlSize(.small)
    }

    private var hint: some View {
        Text("Shut the machine down to save its state or to go back to one.")
            .font(.caption)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }

    private func save() {
        let name = name.trimmingCharacters(in: .whitespaces)
        machines.takeSnapshot(of: machine, named: name.isEmpty ? nil : name)
        self.name = ""
    }

    private func row(_ snapshot: Machine.Snapshot) -> some View {
        HStack {
            VStack(alignment: .leading, spacing: 1) {
                Text(snapshot.name).lineLimit(1)
                HStack(spacing: 4) {
                    Text(snapshot.date.formatted(date: .abbreviated, time: .shortened))
                    if machine.origin == snapshot.id { Text("· started from this") }
                }
                .font(.caption)
                .foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            Menu {
                Button("Go back to this…") { question = .goBack(snapshot) }.disabled(!isOff)
                Button("Delete…") { question = .delete(snapshot) }
            } label: {
                Image(systemName: "ellipsis.circle")
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .accessibilityLabel("More for \(snapshot.name)")
        }
    }

    @ViewBuilder private func ask(_ asked: Asked) -> some View {
        switch asked {
        case .goBack(let snapshot):
            Question(
                "Go back to “\(snapshot.name)”? Everything that has changed in the machine since "
                    + "then is lost, unless you save its state first.",
                confirm: "Go back"
            ) {
                machines.goBack(machine, to: snapshot)
            } done: {
                question = nil
            }
        case .delete(let snapshot):
            Question(
                "Delete “\(snapshot.name)”? The machine itself and its other snapshots stay.",
                confirm: "Delete"
            ) {
                machines.delete(snapshot, of: machine)
            } done: {
                question = nil
            }
        }
    }
}
