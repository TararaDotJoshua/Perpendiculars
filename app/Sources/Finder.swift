// "Open with Perpendiculars" in the Finder, among the services in the menu of a file.

import AppKit

@MainActor
final class Delegate: NSObject, NSApplicationDelegate {
    var machines: Machines?

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.servicesProvider = self
    }

    /// Info.plist has this name.
    @objc func openFiles(
        _ pasteboard: NSPasteboard, userData: String,
        error: AutoreleasingUnsafeMutablePointer<NSString>
    ) {
        let onlyFiles: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        let files = pasteboard.readObjects(forClasses: [NSURL.self], options: onlyFiles) as? [URL]
        guard let files, !files.isEmpty, let machines else { return }
        Task {
            do {
                try await machines.open(files)
            } catch {
                let alert = NSAlert()
                alert.messageText = "Windows cannot open this"
                alert.informativeText = error.localizedDescription
                // The menu bar app is never in front by itself.
                NSApp.activate()
                alert.runModal()
            }
        }
    }
}
