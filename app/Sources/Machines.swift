// Everything the views show, kept up to date from the daemon.

import AppKit
import Observation

@MainActor @Observable
final class Machines {
    private(set) var all: [Machine] = []
    private(set) var busyCores: [String: Double] = [:]
    private(set) var limits: Limits?
    /// The programs in each Windows machine.
    private(set) var catalogs: [String: AppCatalog] = [:]
    /// Why the last command for a machine failed, by its ID. The empty ID is for everything else.
    private(set) var problems: [String: String] = [:]
    /// Machines that turn off to start again.
    private(set) var restarting: Set<String> = []
    private(set) var hasLoaded = false
    /// Whether somebody looks.
    var isOpen = false {
        didSet { if isOpen { wake() } }
    }

    private let daemon = Daemon()
    private var meter = UsageMeter()
    private var sleeper: Task<Void, Never>?

    init() {
        Task {
            while true {
                await refresh()
                let sleeper = Task { _ = try? await Task.sleep(for: isOpen ? .seconds(1) : .seconds(5)) }
                self.sleeper = sleeper
                await sleeper.value
            }
        }
    }

    var isAnyOn: Bool { all.contains { $0.state.isOn } }

    func refresh() async {
        do {
            if limits == nil { limits = try await daemon.limits() }
            show(try await daemon.machines())
            problems[""] = nil
        } catch {
            problems[""] = error.localizedDescription
        }
        hasLoaded = true
    }

    func start(_ machine: Machine) {
        run(machine) { [daemon] in
            try await daemon.perform("start", on: machine.id, ["headless": false])
        }
    }

    func shutDown(_ machine: Machine) {
        run(machine) { [daemon] in try await daemon.shutDown(machine.id) }
    }

    func cutPower(_ machine: Machine) {
        run(machine) { [daemon] in
            try await daemon.perform("stop", on: machine.id, ["how": "force"])
        }
    }

    func restart(_ machine: Machine) {
        restarting.insert(machine.id)
        run(machine) { [daemon] in
            try await daemon.shutDown(machine.id)
            try await daemon.perform("start", on: machine.id, ["headless": false])
        } finally: {
            self.restarting.remove(machine.id)
        }
    }

    func pause(_ machine: Machine) {
        run(machine) { [daemon] in try await daemon.perform("pause", on: machine.id) }
    }

    func resume(_ machine: Machine) {
        run(machine) { [daemon] in try await daemon.perform("resume", on: machine.id) }
    }

    func showWindow(_ machine: Machine) {
        run(machine) { [daemon] in try await daemon.perform("show_window", on: machine.id) }
    }

    /// Starts the machine first if it is off, and waits until somebody has signed in.
    func open(_ app: GuestApp, in machine: Machine) {
        run(machine) { [daemon] in try await daemon.open([app.id], on: machine.id) }
    }

    /// Opens files with the programs that Windows has for them.
    func open(_ files: [URL]) async throws {
        if !hasLoaded { await refresh() }
        let windows = all.filter { $0.config.guest.os == .windows }
        guard let machine = windows.first(where: { $0.state.isOn }) ?? windows.first else {
            throw DaemonError(message: "There is no Windows machine yet.")
        }
        try await daemon.open(files.map(\.path), on: machine.id)
    }

    func change(
        _ machine: Machine, cpus: Int? = nil, memoryMib: Int? = nil, files: MacFiles? = nil,
        clipboard: Clipboard? = nil, retina: Bool? = nil, separateWindows: Bool? = nil,
        sound: Bool? = nil, macShortcuts: Bool? = nil, launchers: Bool? = nil
    ) {
        var change: [String: Sendable] = [:]
        change["cpus"] = cpus
        change["memory_mib"] = memoryMib
        change["mac_files"] = files?.rawValue
        change["clipboard"] = clipboard?.rawValue
        change["retina"] = retina
        change["separate_windows"] = separateWindows
        change["sound"] = sound
        change["mac_shortcuts"] = macShortcuts
        change["launchers"] = launchers
        run(machine) { [daemon, change] in
            try await daemon.perform("configure", on: machine.id, ["change": change])
        }
    }

    func setDisc(_ machine: Machine, to iso: URL?) {
        let change: Sendable = iso.map { ["attach": $0.path] as [String: String] } ?? "eject"
        run(machine) { [daemon] in
            try await daemon.perform(
                "configure", on: machine.id, ["change": ["iso": change] as [String: Sendable]])
        }
    }

    func takeSnapshot(of machine: Machine, named name: String?) {
        var details: [String: Sendable] = [:]
        details["name"] = name
        run(machine) { [daemon, details] in
            try await daemon.perform("take_snapshot", on: machine.id, details)
        }
    }

    func goBack(_ machine: Machine, to snapshot: Machine.Snapshot) {
        run(machine) { [daemon] in
            try await daemon.perform("go_back", on: machine.id, ["snapshot": snapshot.id])
        }
    }

    func delete(_ snapshot: Machine.Snapshot, of machine: Machine) {
        run(machine) { [daemon] in
            try await daemon.perform("delete_snapshot", on: machine.id, ["snapshot": snapshot.id])
        }
    }

    func create(_ spec: [String: Sendable]) async throws {
        _ = try await daemon.create(spec)
        await refresh()
    }

    func openFullDiskAccess() {
        let pane = "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"
        if let url = URL(string: pane) { NSWorkspace.shared.open(url) }
    }

    private func run(
        _ machine: Machine, _ command: @escaping @Sendable () async throws -> Void,
        finally: @escaping @MainActor () -> Void = {}
    ) {
        problems[machine.id] = nil
        Task {
            do {
                try await command()
            } catch {
                problems[machine.id] = error.localizedDescription
            }
            finally()
            await refresh()
        }
        // Shows that something is happening long before the answer.
        Task {
            try? await Task.sleep(for: .milliseconds(100))
            wake()
        }
    }

    private func wake() {
        sleeper?.cancel()
    }

    private func show(_ machines: [Machine]) {
        let machines = machines.sorted {
            $0.config.name.localizedStandardCompare($1.config.name) == .orderedAscending
        }
        if all != machines { all = machines }
        guard isOpen else { return }
        for machine in machines where machine.config.guest.os == .windows {
            if catalogs[machine.id] == nil { catalogs[machine.id] = AppCatalog(machine) }
            catalogs[machine.id]?.load()
        }
        // Apple's framework, which runs the others, does the work in a process of its own.
        let running = machines.filter { $0.config.guest.os == .windows }
            .compactMap { machine in machine.pid.map { (machine.id, $0) } }
        meter.forget(except: Set(running.map(\.1)))
        for (id, pid) in running {
            if let now = meter.busyCores(pid) { busyCores[id] = now }
        }
        let on = Set(running.map(\.0))
        busyCores = busyCores.filter { on.contains($0.key) }
    }
}

extension Daemon {
    /// Gives the guest time to save its work. Installing updates while turning off is slow.
    fileprivate func shutDown(_ machine: String) async throws {
        try await perform("stop", on: machine, ["how": ["graceful": ["timeout_secs": 600]]])
    }
}
