// Draws the panel into a file and quits, to look at it without anybody at the screen.

import SwiftUI

@MainActor
enum Picture {
    static func take(_ path: String) {
        let machines = Machines()
        machines.isOpen = true
        NSApplication.shared.setActivationPolicy(.prohibited)
        Task {
            // Two looks at the processes, for their usage.
            try? await Task.sleep(for: .seconds(3))
            let view = NSHostingView(
                rootView: Panel()
                    .environment(machines)
                    .background(Color(nsColor: .windowBackgroundColor)))
            view.appearance = NSAppearance(named: .darkAqua)
            view.setFrameSize(view.fittingSize)
            let window = NSWindow(
                contentRect: view.frame, styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            try? await Task.sleep(for: .milliseconds(300))
            guard let bitmap = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { exit(1) }
            view.cacheDisplay(in: view.bounds, to: bitmap)
            let png = bitmap.representation(using: .png, properties: [:])
            exit(FileManager.default.createFile(atPath: path, contents: png) ? 0 : 1)
        }
        NSApplication.shared.run()
    }
}
