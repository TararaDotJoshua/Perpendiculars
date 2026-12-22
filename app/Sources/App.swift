// The menu bar app. It only shows and changes what the daemon keeps, so quitting it stops nothing.

import AppKit
import SwiftUI

@main
struct PerpendicularsApp: App {
    @State private var machines: Machines
    @NSApplicationDelegateAdaptor private var delegate: Delegate

    init() {
        let machines = Machines()
        _machines = State(initialValue: machines)
        delegate.machines = machines
        if let at = CommandLine.arguments.firstIndex(of: "--picture"),
            CommandLine.arguments.indices.contains(at + 1)
        {
            Picture.take(CommandLine.arguments[at + 1])
        }
    }

    var body: some Scene {
        MenuBarExtra {
            Panel()
                .environment(machines)
                .onAppear { machines.isOpen = true }
                .onDisappear { machines.isOpen = false }
        } label: {
            Image(nsImage: Mark.image(isOn: machines.isAnyOn))
                .accessibilityLabel("Perpendiculars")
        }
        .menuBarExtraStyle(.window)

        Window("New Machine", id: "new") {
            NewMachine().environment(machines)
        }
        .windowResizability(.contentSize)
        .restorationBehavior(.disabled)
        .defaultLaunchBehavior(.suppressed)
    }
}

/// Two perpendicular lines. The dot says that a machine is on.
enum Mark {
    static func image(isOn: Bool) -> NSImage {
        let image = NSImage(size: NSSize(width: 18, height: 18), flipped: false) { _ in
            NSColor.black.set()
            let lines = NSBezierPath()
            lines.lineWidth = 2
            lines.lineCapStyle = .round
            lines.move(to: NSPoint(x: 3, y: 3))
            lines.line(to: NSPoint(x: 15, y: 3))
            lines.move(to: NSPoint(x: 9, y: 3))
            lines.line(to: NSPoint(x: 9, y: 15))
            lines.stroke()
            if isOn {
                NSBezierPath(ovalIn: NSRect(x: 12, y: 10, width: 5, height: 5)).fill()
            }
            return true
        }
        image.isTemplate = true
        return image
    }
}
