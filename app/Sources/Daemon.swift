// The connection to perpd, which is started when it is not running. It speaks JSON, one message
// a line, over a socket in the user's own folder.

import Foundation

struct DaemonError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

struct Daemon: Sendable {
    static let version = 4

    let root: URL
    let program: URL

    init() {
        let environment = ProcessInfo.processInfo.environment
        if let home = environment["PERP_HOME"], !home.isEmpty {
            root = URL(filePath: home)
        } else {
            root = URL.applicationSupportDirectory.appending(path: "Perpendiculars")
        }
        // The daemon and the engines are in the app, next to this program.
        let folder = Bundle.main.executableURL?.deletingLastPathComponent()
        program = (folder ?? URL(filePath: "/")).appending(path: "perpd")
    }

    func machines() async throws -> [Machine] {
        try await call(["cmd": "list"]).vms ?? []
    }

    func limits() async throws -> Limits? {
        try await call(["cmd": "limits"]).limits
    }

    /// Commands that answer with the machine or with nothing.
    @discardableResult
    func perform(_ command: String, on machine: String, _ details: [String: Sendable] = [:])
        async throws -> Machine?
    {
        try await call(["cmd": command, "vm": machine].merging(details) { $1 }).vm
    }

    func create(_ spec: [String: Sendable]) async throws -> Machine? {
        try await call(["cmd": "create", "spec": spec]).vm
    }

    /// The `perp` command knows how to do this, and whether it worked. `what` is the ID of a program,
    /// or the full path of a file, and then there can be more of them.
    func open(_ what: [String], on machine: String) async throws {
        let perp = Process()
        perp.executableURL = program.deletingLastPathComponent().appending(path: "perp")
        perp.arguments = ["open", "--", machine] + what
        let errors = Pipe()
        perp.standardInput = FileHandle.nullDevice
        perp.standardOutput = FileHandle.nullDevice
        perp.standardError = errors
        let said = try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                continuation.resume(
                    with: Result {
                        try perp.run()
                        let said = try errors.fileHandleForReading.readToEnd() ?? Data()
                        perp.waitUntilExit()
                        return String(decoding: said, as: UTF8.self)
                    })
            }
        }
        guard perp.terminationStatus != 0 else { return }
        let last = said.split(separator: "\n").last.map(String.init) ?? "It did not open."
        throw DaemonError(message: String(last.trimmingPrefix("perp: ")))
    }

    private func call(_ command: [String: Sendable]) async throws -> Reply {
        let request = command.merging(["protocol": Self.version]) { $1 }
        // Its own connection for each call, so that a slow one holds up nothing else.
        return try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                continuation.resume(with: Result { try exchange(request) })
            }
        }
    }

    private func exchange(_ request: [String: Sendable]) throws -> Reply {
        let connection = try connect()
        var message = try JSONSerialization.data(withJSONObject: request)
        message.append(0x0a)
        try connection.write(contentsOf: message)
        var answer = Data()
        var part = [UInt8](repeating: 0, count: 1 << 16)
        while answer.last != 0x0a {
            // `FileHandle` would wait until the buffer is full.
            let count = Darwin.read(connection.fileDescriptor, &part, part.count)
            if count < 0, errno == EINTR { continue }
            guard count > 0 else {
                throw DaemonError(message: "The background service closed the connection.")
            }
            answer.append(contentsOf: part[..<count])
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(Response.self, from: answer)
        if let error = response.error {
            throw DaemonError(message: error.message)
        }
        return response.ok ?? Reply()
    }

    // MARK: Starting

    private static let starting = NSLock()

    private func connect() throws -> FileHandle {
        if let connection = open() { return connection }
        // Calls that come in the meantime wait here for the same daemon.
        return try Self.starting.withLock {
            if let connection = open() { return connection }
            let daemon = try start()
            for _ in 0..<600 {
                if let connection = open() { return connection }
                if !daemon.isRunning, daemon.terminationStatus != 0 { break }
                usleep(50_000)
            }
            throw DaemonError(message: "The background service did not start. See \(log.path).")
        }
    }

    private var log: URL { root.appending(path: "perpd.log") }

    private func start() throws -> Process {
        let files = FileManager.default
        try files.createDirectory(
            at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        if !files.fileExists(atPath: log.path) {
            files.createFile(atPath: log.path, contents: nil)
        }
        let output = try FileHandle(forWritingTo: log)
        try output.seekToEnd()
        let daemon = Process()
        daemon.executableURL = program
        daemon.standardInput = FileHandle.nullDevice
        daemon.standardOutput = output
        daemon.standardError = output
        // Machines run on when this app quits, and so does the daemon.
        try daemon.run()
        return daemon
    }

    private func open() -> FileHandle? {
        let path = root.appending(path: "run/perpd.sock").path
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        guard bytes.count < MemoryLayout.size(ofValue: address.sun_path) else { return nil }
        withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: bytes) }
        let descriptor = socket(AF_UNIX, SOCK_STREAM, 0)
        guard descriptor >= 0 else { return nil }
        let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
        _ = fcntl(descriptor, F_SETFD, FD_CLOEXEC)
        // Without this, a daemon that goes away in the middle ends the app.
        var on: Int32 = 1
        setsockopt(descriptor, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        let size = socklen_t(MemoryLayout<sockaddr_un>.size)
        let result = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(descriptor, $0, size)
            }
        }
        return result == 0 ? handle : nil
    }
}

private struct Response: Decodable {
    let ok: Reply?
    let error: Failure?

    struct Failure: Decodable {
        let message: String
    }
}

private struct Reply: Decodable {
    var vm: Machine?
    var vms: [Machine]?
    var limits: Limits?

    init() {}

    init(from decoder: Decoder) throws {
        // "done" is just a word.
        guard let container = try? decoder.container(keyedBy: Key.self) else { return }
        vm = try container.decodeIfPresent(Machine.self, forKey: .vm)
        vms = try container.decodeIfPresent([Machine].self, forKey: .vms)
        limits = try container.decodeIfPresent(Limits.self, forKey: .limits)
    }

    enum Key: CodingKey { case vm, vms, limits }
}
