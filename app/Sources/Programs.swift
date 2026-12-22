// The programs in Windows, to open them from the Mac. Windows need not run for that.

import SwiftUI

/// One of the guest's programs, as crates/perp-config/src/apps.rs keeps it.
struct GuestApp: Decodable, Identifiable, Equatable {
    let id: String
    let name: String
    let icon: String?
}

/// The list of a machine, read again only when it has changed.
@MainActor @Observable
final class AppCatalog {
    private(set) var apps: [GuestApp] = []
    @ObservationIgnored private var icons: [String: NSImage] = [:]
    @ObservationIgnored private var modified: Date?
    private let folder: URL

    init(_ machine: Machine) {
        folder = URL(filePath: machine.path).appending(path: "apps")
    }

    func load() {
        let list = folder.appending(path: "list.json")
        let modified = try? list.resourceValues(forKeys: [.contentModificationDateKey])
            .contentModificationDate
        guard modified != self.modified else { return }
        struct List: Decodable { let apps: [GuestApp] }
        guard let data = try? Data(contentsOf: list),
            let new = try? JSONDecoder().decode(List.self, from: data)
        else { return }
        self.modified = modified
        apps = new.apps
    }

    func icon(_ app: GuestApp) -> NSImage? {
        guard let name = app.icon, !name.contains("/") else { return nil }
        if let icon = icons[name] { return icon }
        let icon = NSImage(contentsOf: folder.appending(path: name))
        icons[name] = icon
        return icon
    }
}

struct Programs: View {
    let machine: Machine
    let catalog: AppCatalog

    @Environment(Machines.self) private var machines
    @State private var search = ""
    @AppStorage("showsPrograms") private var isExpanded = true

    private var found: [GuestApp] {
        search.isEmpty
            ? catalog.apps : catalog.apps.filter { $0.name.localizedStandardContains(search) }
    }

    var body: some View {
        DisclosureGroup("Programs", isExpanded: $isExpanded) {
            VStack(spacing: 6) {
                TextField("Search", text: $search)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { if let first = found.first { open(first) } }
                list
            }
            .padding(.top, 4)
        }
    }

    private var list: some View {
        ScrollView {
            LazyVStack(spacing: 0) {
                ForEach(found) { app in
                    Row(name: app.name, icon: catalog.icon(app)) { open(app) }
                }
            }
        }
        .frame(height: min(CGFloat(max(found.count, 1)) * Row.height, 6.5 * Row.height))
        .overlay {
            if found.isEmpty { Text("Nothing found").font(.callout).foregroundStyle(.secondary) }
        }
    }

    private func open(_ app: GuestApp) {
        search = ""
        machines.open(app, in: machine)
    }
}

private struct Row: View {
    static let height: CGFloat = 26

    let name: String
    let icon: NSImage?
    let action: () -> Void
    @State private var isUnderPointer = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Group {
                    if let icon {
                        Image(nsImage: icon).resizable().interpolation(.high)
                    } else {
                        Image(systemName: "app").foregroundStyle(.secondary)
                    }
                }
                .frame(width: 18, height: 18)
                Text(name).lineLimit(1)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 6)
            .frame(height: Self.height)
            .contentShape(.rect)
        }
        .buttonStyle(.plain)
        .background(.primary.opacity(isUnderPointer ? 0.1 : 0), in: .rect(cornerRadius: 5))
        .onHover { isUnderPointer = $0 }
    }
}
