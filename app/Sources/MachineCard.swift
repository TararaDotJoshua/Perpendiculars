// One machine: its state, its share of the Mac, and what it may open.

import SwiftUI

struct MachineCard: View {
    let machine: Machine
    let isAlone: Bool

    @Environment(Machines.self) private var machines
    @State private var isExpanded = false
    @State private var asksForPower = false
    @State private var asksForFiles = false

    private var showsDetails: Bool { isExpanded || isAlone }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            title
            if let problem = machines.problems[machine.id] ?? machine.lastError {
                Problem(problem)
            }
            if asksForPower { powerQuestion }
            if machine.needsRestart { restartNote }
            if showsDetails, let catalog = machines.catalogs[machine.id], !catalog.apps.isEmpty {
                Programs(machine: machine, catalog: catalog)
            }
            if showsDetails, let limits = machines.limits {
                Shares(machine: machine, limits: limits, busyCores: machines.busyCores[machine.id])
                if machine.config.guest.os == .windows {
                    files
                    Picker("Clipboard", selection: clipboard) {
                        ForEach(Clipboard.allCases, id: \.self) { Text($0.name) }
                    }
                    .help("Needs the tools in Windows: open the disc \"Perpendiculars Tools\" there, and then \"Set up\"")
                    Toggle("Each window by itself on the Mac", isOn: separateWindows)
                        .help("Shows the windows in Windows among those of the Mac. Needs the tools in Windows")
                    Toggle("Windows programs in Spotlight", isOn: launchers)
                        .help("Makes a Mac app for each of them, in the folder Applications of your home")
                    Toggle("Sound", isOn: sound)
                    Toggle("Mac shortcuts, such as ⌘C to copy", isOn: macShortcuts)
                        .help("The left ⌘ is Control in Windows. The right ⌘ stays the Windows key")
                    Toggle("Retina sharpness", isOn: retina)
                        .help("Set the scale in Windows' display settings to 200% with this")
                }
                Snapshots(machine: machine)
            }
        }
        .padding(12)
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 10))
    }

    private var title: some View {
        HStack(spacing: 10) {
            Image(systemName: machine.config.guest.os.symbol)
                .font(.title3)
                .foregroundStyle(machine.state == .running ? Color.accentColor : .secondary)
                .frame(width: 22)
            VStack(alignment: .leading, spacing: 1) {
                Text(machine.config.name).fontWeight(.medium).lineLimit(1)
                Text(status).font(.caption).foregroundStyle(.secondary)
            }
            .contentShape(.rect)
            .onTapGesture { isExpanded.toggle() }
            .accessibilityAddTraits(.isButton)
            Spacer(minLength: 4)
            controls
        }
    }

    private var status: String {
        if machines.restarting.contains(machine.id) { return "Restarting…" }
        if machine.state == .stopped, machine.needsInstall { return "macOS is not installed" }
        if let progress = machine.installProgress {
            return "Installing, " + progress.formatted(.percent.precision(.fractionLength(0)))
        }
        let word = machine.state.rawValue.capitalized
        return machine.state.isSettled ? word : word + "…"
    }

    @ViewBuilder private var controls: some View {
        switch machine.state {
        case .stopped:
            Button("Start") { machines.start(machine) }
                .buttonStyle(.borderedProminent)
                .disabled(machine.needsInstall || machines.restarting.contains(machine.id))
        case .running:
            Button("Show") { machines.showWindow(machine) }
            menu
        case .paused:
            Button("Resume") { machines.resume(machine) }
            menu
        default:
            ProgressView().controlSize(.small)
            menu
        }
    }

    private var menu: some View {
        Menu {
            if machine.state == .running {
                Button("Pause") { machines.pause(machine) }
                Button("Restart") { machines.restart(machine) }
                Button("Shut down") { machines.shutDown(machine) }
                Divider()
            }
            Button("Turn off…") { asksForPower = true }
        } label: {
            Image(systemName: "ellipsis.circle")
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .accessibilityLabel("More for \(machine.config.name)")
    }

    // Dialogs would close the panel, so questions are asked in place.

    private var powerQuestion: some View {
        Question(
            "Turn off without shutting down? Unsaved work in \(machine.config.name) is lost.",
            confirm: "Turn off"
        ) {
            machines.cutPower(machine)
        } done: {
            asksForPower = false
        }
    }

    private var restartNote: some View {
        HStack {
            Text("New processor and memory settings apply after a restart.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
            Button("Restart now") { machines.restart(machine) }
                .controlSize(.small)
                .disabled(machine.state != .running)
        }
    }

    private var files: some View {
        VStack(alignment: .leading, spacing: 6) {
            Picker("Mac files", selection: fileAccess) {
                ForEach(MacFiles.allCases, id: \.self) { Text($0.name) }
            }
            .pickerStyle(.segmented)
            if asksForFiles {
                Question(
                    "Everything that runs in Windows, malware included, can then change and "
                        + "delete all your files on this Mac.",
                    confirm: "Allow"
                ) {
                    machines.change(machine, files: .full)
                } done: {
                    asksForFiles = false
                }
            } else if machine.config.macFiles != .off {
                HStack(alignment: .firstTextBaseline) {
                    Text("Your files are drive M: in Windows. macOS protects some folders.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    Button("Full Disk Access…") { machines.openFullDiskAccess() }
                        .controlSize(.small)
                }
            }
        }
    }

    private var clipboard: Binding<Clipboard> {
        Binding {
            machine.config.clipboard
        } set: { way in
            machines.change(machine, clipboard: way)
        }
    }

    private var retina: Binding<Bool> {
        Binding {
            machine.config.display.retina
        } set: { isOn in
            machines.change(machine, retina: isOn)
        }
    }

    private var sound: Binding<Bool> {
        Binding {
            machine.config.sound
        } set: { isOn in
            machines.change(machine, sound: isOn)
        }
    }

    private var macShortcuts: Binding<Bool> {
        Binding {
            machine.config.macShortcuts
        } set: { isOn in
            machines.change(machine, macShortcuts: isOn)
        }
    }

    private var launchers: Binding<Bool> {
        Binding {
            machine.config.launchers
        } set: { isOn in
            machines.change(machine, launchers: isOn)
        }
    }

    private var separateWindows: Binding<Bool> {
        Binding {
            machine.config.display.separateWindows
        } set: { isOn in
            machines.change(machine, separateWindows: isOn)
        }
    }

    private var fileAccess: Binding<MacFiles> {
        Binding {
            asksForFiles ? .full : machine.config.macFiles
        } set: { access in
            asksForFiles = access == .full && machine.config.macFiles != .full
            if !asksForFiles, access != machine.config.macFiles {
                machines.change(machine, files: access)
            }
        }
    }
}

struct Question: View {
    let text: String
    let confirm: String
    let action: () -> Void
    let done: () -> Void

    init(
        _ text: String, confirm: String, action: @escaping () -> Void, done: @escaping () -> Void
    ) {
        (self.text, self.confirm, self.action, self.done) = (text, confirm, action, done)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(text).font(.callout).fixedSize(horizontal: false, vertical: true)
            HStack {
                Spacer()
                Button("Cancel", action: done)
                Button(confirm, role: .destructive) {
                    action()
                    done()
                }
            }
            .controlSize(.small)
        }
        .padding(10)
        .background(.orange.opacity(0.15), in: .rect(cornerRadius: 8))
    }
}
