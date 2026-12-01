// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
import Foundation
import UnkernelRuntime

/// Framed host<->guest exec transport over unkernel's AF_VSOCK kwtty bridge.
internal final class UnkernelExecChannel {
    private let execLock = NSLock()
    private let stateLock = NSLock()
    private var nextRequestId: UInt64 = 1
    private var rxBuffer = Data()
    private var ready = false

    func reset() {
        stateLock.lock()
        ready = false
        rxBuffer.removeAll(keepingCapacity: false)
        stateLock.unlock()
    }

    func fileSize(_ url: URL) -> UInt64 {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: url.path),
              let size = attrs[.size] as? NSNumber else {
            return 0
        }
        return size.uint64Value
    }

    func drainFileLog(
        url: URL?,
        offset: UInt64,
        flushPartial: Bool = false,
        onLog: (String) -> Void
    ) -> UInt64 {
        guard let url, let handle = try? FileHandle(forReadingFrom: url) else {
            return offset
        }
        defer { try? handle.close() }
        guard let endOffset = try? handle.seekToEnd(), endOffset > offset else {
            return offset
        }
        do {
            try handle.seek(toOffset: offset)
            let chunkSize = Int(min(endOffset - offset, 64 * 1024))
            guard chunkSize > 0 else { return offset }
            let data = handle.readData(ofLength: chunkSize)
            guard !data.isEmpty else { return offset }

            let emitData: Data
            if !flushPartial, let lastNewline = data.lastIndex(of: 0x0A) {
                emitData = data.subdata(in: 0..<(lastNewline + 1))
            } else if flushPartial {
                emitData = data
            } else {
                return offset
            }

            let text = String(decoding: emitData, as: UTF8.self)
            if !text.isEmpty {
                onLog(text)
            }
            return offset + UInt64(emitData.count)
        } catch {
            return offset
        }
    }

    func waitUntilReady(
        handleProvider: () -> OpaquePointer?,
        timeoutSeconds: TimeInterval,
        consoleLogURL: URL?,
        initialConsoleOffset: UInt64,
        onLog: (String) -> Void,
        onSuccess: (String) -> Void,
        onError: (String) -> Void
    ) throws {
        stateLock.lock()
        if ready {
            stateLock.unlock()
            return
        }
        stateLock.unlock()

        var consoleOffset = initialConsoleOffset
        let deadline = Date().addingTimeInterval(timeoutSeconds)
        var lastError: Error?
        while Date() < deadline {
            consoleOffset = drainFileLog(url: consoleLogURL, offset: consoleOffset, onLog: onLog)
            do {
                let pong = try exec(
                    command: "printf 'ready\\n'\n",
                    handleProvider: handleProvider,
                    timeoutSeconds: 3
                )
                consoleOffset = drainFileLog(url: consoleLogURL, offset: consoleOffset, onLog: onLog)
                if pong.trimmingCharacters(in: .whitespacesAndNewlines) == "ready" {
                    _ = drainFileLog(url: consoleLogURL, offset: consoleOffset, flushPartial: true, onLog: onLog)
                    stateLock.lock()
                    ready = true
                    stateLock.unlock()
                    onSuccess("Linux guest is ready.")
                    return
                }
            } catch {
                lastError = error
                consoleOffset = drainFileLog(url: consoleLogURL, offset: consoleOffset, onLog: onLog)
            }
            Thread.sleep(forTimeInterval: 0.5)
        }
        _ = drainFileLog(url: consoleLogURL, offset: consoleOffset, flushPartial: true, onLog: onLog)
        let err = lastError ?? NSError(
            domain: "UnkernelExecChannel",
            code: 13,
            userInfo: [NSLocalizedDescriptionKey: "Timed out waiting for Linux guest kwtty exec channel"]
        )
        onError(err.localizedDescription)
        throw err
    }

    func exec(
        command: String,
        handleProvider: () -> OpaquePointer?,
        timeoutSeconds: TimeInterval
    ) throws -> String {
        execLock.lock()
        defer { execLock.unlock() }

        guard let handle = handleProvider(), unkernel_host_is_running(handle) else {
            throw NSError(
                domain: "UnkernelExecChannel",
                code: 14,
                userInfo: [NSLocalizedDescriptionKey: "Embedded Linux guest is not running"]
            )
        }

        let reqId = nextRequestId
        nextRequestId += 1
        let frame = UnkernelDaemonCommands.formatExecRequest(id: reqId, command: command)

        let deadline = Date().addingTimeInterval(timeoutSeconds)
        try writeAll(handle: handle, data: frame, deadline: deadline)

        while Date() < deadline {
            let line = try readLine(handle: handle, deadline: deadline)
            guard let header = UnkernelDaemonCommands.parseExecResponseHeader(line) else {
                continue
            }
            let payloadData = try readExact(handle: handle, count: header.byteLength, deadline: deadline)
            guard header.id == reqId else {
                continue
            }
            let text = String(data: payloadData, encoding: .utf8) ?? ""
            if header.exitCode != 0 {
                throw NSError(
                    domain: "UnkernelExecChannel",
                    code: header.exitCode,
                    userInfo: [NSLocalizedDescriptionKey: text.isEmpty ? "Guest command failed (exit \(header.exitCode))" : text]
                )
            }
            return text
        }

        throw NSError(
            domain: "UnkernelExecChannel",
            code: 15,
            userInfo: [NSLocalizedDescriptionKey: "Timed out waiting for guest command response"]
        )
    }

    private func writeAll(handle: OpaquePointer, data: Data, deadline: Date) throws {
        var offset = 0
        try data.withUnsafeBytes { raw in
            guard let base = raw.bindMemory(to: UInt8.self).baseAddress else { return }
            while offset < data.count {
                if Date() >= deadline {
                    throw NSError(
                        domain: "UnkernelExecChannel",
                        code: 16,
                        userInfo: [NSLocalizedDescriptionKey: "Timed out writing command to kwtty exec channel"]
                    )
                }
                let written = unkernel_host_channel_write(handle, base.advanced(by: offset), data.count - offset)
                if written == 0 {
                    Thread.sleep(forTimeInterval: 0.01)
                } else {
                    offset += written
                }
            }
        }
    }

    private func readLine(handle: OpaquePointer, deadline: Date) throws -> String {
        while true {
            if let newlineIdx = rxBuffer.firstIndex(of: 0x0A) {
                let lineData = rxBuffer.subdata(in: 0..<newlineIdx)
                rxBuffer.removeSubrange(0...newlineIdx)
                return String(data: lineData, encoding: .utf8) ?? ""
            }
            try pumpRx(handle: handle, deadline: deadline)
        }
    }

    private func readExact(handle: OpaquePointer, count: Int, deadline: Date) throws -> Data {
        while rxBuffer.count < count {
            try pumpRx(handle: handle, deadline: deadline)
        }
        let result = rxBuffer.subdata(in: 0..<count)
        rxBuffer.removeSubrange(0..<count)
        return result
    }

    private func pumpRx(handle: OpaquePointer, deadline: Date) throws {
        let remainingMs = Int(deadline.timeIntervalSinceNow * 1000.0)
        if remainingMs <= 0 {
            throw NSError(
                domain: "UnkernelExecChannel",
                code: 17,
                userInfo: [NSLocalizedDescriptionKey: "Timed out reading from kwtty exec channel"]
            )
        }
        let waitMs = UInt32(min(max(remainingMs, 10), 250))
        var chunk = [UInt8](repeating: 0, count: 4096)
        let n = unkernel_host_channel_read(handle, &chunk, chunk.count, waitMs)
        if n < 0 {
            throw NSError(
                domain: "UnkernelExecChannel",
                code: 18,
                userInfo: [NSLocalizedDescriptionKey: "kwtty exec channel closed"]
            )
        }
        if n > 0 {
            rxBuffer.append(contentsOf: chunk[0..<Int(n)])
        }
    }
}
