// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
import CryptoKit
import Foundation

/// Streams guest runtime assets (`unkernel.wasm` and `debian.erofs`) directly from upstream
/// `pithings/unkernel` releases into the app sandbox with SHA-256 verification so no GPL-2.0
/// Linux kernel or Debian rootfs binaries need to be bundled inside the distributed iOS IPA.
internal enum UnkernelAssetDownloader {
    struct AssetSpec {
        let filename: String
        let displayName: String
        let expectedSha256: String
        let minimumValidBytes: UInt64
    }

    static func ensureAsset(
        _ spec: AssetSpec,
        vmDirectory: URL,
        baseURL: String,
        defaultReleaseBase: String,
        onStep: (String) -> Void,
        onSuccess: (String) -> Void,
        onError: (String) -> Void,
        onLog: @escaping (String) -> Void
    ) throws -> URL {
        let cachedURL = vmDirectory.appendingPathComponent(spec.filename)
        if FileManager.default.fileExists(atPath: cachedURL.path),
           fileSize(cachedURL) >= spec.minimumValidBytes {
            onSuccess("Using cached \(spec.displayName) (\(spec.filename)).")
            return cachedURL
        }

        // Optional local developer override (never shipped in release IPAs).
        let ext = (spec.filename as NSString).pathExtension
        let stem = (spec.filename as NSString).deletingPathExtension
        if let bundled = Bundle.main.url(forResource: stem, withExtension: ext, subdirectory: "Guest") {
            onSuccess("Using local override \(spec.displayName) (\(spec.filename)).")
            return bundled
        }

        return try downloadAndVerify(
            spec,
            vmDirectory: vmDirectory,
            baseURL: baseURL,
            defaultReleaseBase: defaultReleaseBase,
            onStep: onStep,
            onSuccess: onSuccess,
            onError: onError,
            onLog: onLog
        )
    }

    static func sha256Hex(fileURL: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: fileURL)
        defer { try? handle.close() }
        var hasher = SHA256()
        while true {
            let chunk = autoreleasepool { handle.readData(ofLength: 256 * 1024) }
            if chunk.isEmpty { break }
            hasher.update(data: chunk)
        }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    private static func fileSize(_ url: URL) -> UInt64 {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: url.path),
              let size = attrs[.size] as? NSNumber else {
            return 0
        }
        return size.uint64Value
    }

    private static func downloadAndVerify(
        _ spec: AssetSpec,
        vmDirectory: URL,
        baseURL: String,
        defaultReleaseBase: String,
        onStep: (String) -> Void,
        onSuccess: (String) -> Void,
        onError: (String) -> Void,
        onLog: @escaping (String) -> Void
    ) throws -> URL {
        let targetURL = vmDirectory.appendingPathComponent(spec.filename)
        let partURL = vmDirectory.appendingPathComponent("\(spec.filename).download")
        let downloadURLString = "\(baseURL)/\(spec.filename)"
        guard let remoteURL = URL(string: downloadURLString) else {
            throw NSError(
                domain: "UnkernelAssetDownloader",
                code: 21,
                userInfo: [NSLocalizedDescriptionKey: "Invalid guest asset URL: \(downloadURLString)"]
            )
        }

        onStep("Downloading \(spec.displayName) (\(spec.filename))...")
        let delegate = UnkernelAssetDownloadDelegate(stagingURL: partURL, assetName: spec.filename) { downloaded, total in
            let line: String
            if total > 0 {
                let pct = min(max((downloaded * 100) / total, 0), 100)
                line = "Downloaded \(UnkernelDaemonCommands.formatByteCount(downloaded)) / \(UnkernelDaemonCommands.formatByteCount(total)) (\(pct)%)"
            } else {
                line = "Downloaded \(UnkernelDaemonCommands.formatByteCount(downloaded))"
            }
            onLog("\r\u{1B}[2K  \(line)")
        }

        let session = URLSession(configuration: .default, delegate: delegate, delegateQueue: nil)
        let downloadedURL: URL
        var emittedDownloadProgress = false
        do {
            defer { session.finishTasksAndInvalidate() }
            let task = session.downloadTask(with: remoteURL)
            task.resume()
            let outcome = try delegate.waitForResult()
            downloadedURL = outcome.url
            emittedDownloadProgress = outcome.emittedProgress
            if emittedDownloadProgress {
                onLog("\n")
            }
        } catch {
            if delegate.didEmitProgress() && !emittedDownloadProgress {
                onLog("\n")
            }
            onError(error.localizedDescription)
            throw error
        }

        if baseURL == defaultReleaseBase && !spec.expectedSha256.isEmpty {
            onStep("Verifying \(spec.filename) SHA-256 checksum...")
            let actual = try sha256Hex(fileURL: downloadedURL)
            guard actual == spec.expectedSha256 else {
                try? FileManager.default.removeItem(at: downloadedURL)
                let msg = "SHA-256 mismatch for \(spec.filename): expected \(spec.expectedSha256), got \(actual)"
                onError(msg)
                throw NSError(
                    domain: "UnkernelAssetDownloader",
                    code: 24,
                    userInfo: [NSLocalizedDescriptionKey: msg]
                )
            }
        }

        try? FileManager.default.removeItem(at: targetURL)
        try FileManager.default.moveItem(at: downloadedURL, to: targetURL)
        onSuccess("\(spec.displayName) ready.")
        return targetURL
    }
}

private final class UnkernelAssetDownloadDelegate: NSObject, URLSessionDownloadDelegate {
    private let stagingURL: URL
    private let assetName: String
    private let onProgress: (Int64, Int64) -> Void
    private let lock = NSLock()
    private let semaphore = DispatchSemaphore(value: 0)
    private var lastEmitTime: TimeInterval = 0
    private var lastEmitBytes: Int64 = -1
    private var sawProgress = false
    private var result: Result<URL, Error>?

    init(stagingURL: URL, assetName: String, onProgress: @escaping (Int64, Int64) -> Void) {
        self.stagingURL = stagingURL
        self.assetName = assetName
        self.onProgress = onProgress
    }

    func didEmitProgress() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return sawProgress
    }

    func waitForResult() throws -> (url: URL, emittedProgress: Bool) {
        semaphore.wait()
        lock.lock()
        let current = result
        let emitted = sawProgress
        lock.unlock()
        switch current {
        case .success(let url):
            return (url, emitted)
        case .failure(let error):
            throw error
        case .none:
            throw NSError(
                domain: "UnkernelAssetDownloader",
                code: 23,
                userInfo: [NSLocalizedDescriptionKey: "Unable to stage downloaded asset \(assetName)"]
            )
        }
    }

    private func complete(with outcome: Result<URL, Error>) {
        lock.lock()
        guard result == nil else {
            lock.unlock()
            return
        }
        result = outcome
        lock.unlock()
        semaphore.signal()
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didWriteData bytesWritten: Int64,
        totalBytesWritten: Int64,
        totalBytesExpectedToWrite: Int64
    ) {
        let now = ProcessInfo.processInfo.systemUptime
        let shouldEmit: Bool
        lock.lock()
        if lastEmitBytes < 0
            || totalBytesWritten - lastEmitBytes >= 256 * 1024
            || now - lastEmitTime >= 0.25
            || (totalBytesExpectedToWrite > 0 && totalBytesWritten >= totalBytesExpectedToWrite) {
            lastEmitBytes = totalBytesWritten
            lastEmitTime = now
            sawProgress = true
            shouldEmit = true
        } else {
            shouldEmit = false
        }
        lock.unlock()
        if shouldEmit {
            onProgress(totalBytesWritten, totalBytesExpectedToWrite)
        }
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didFinishDownloadingTo location: URL
    ) {
        if let http = downloadTask.response as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
            complete(with: .failure(NSError(
                domain: "UnkernelAssetDownloader",
                code: http.statusCode,
                userInfo: [NSLocalizedDescriptionKey: "Failed to download \(assetName): HTTP \(http.statusCode)"]
            )))
            return
        }
        try? FileManager.default.removeItem(at: stagingURL)
        do {
            try FileManager.default.moveItem(at: location, to: stagingURL)
            complete(with: .success(stagingURL))
        } catch {
            complete(with: .failure(error))
        }
    }

    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        didCompleteWithError error: Error?
    ) {
        if let error {
            complete(with: .failure(error))
        } else if let http = task.response as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
            complete(with: .failure(NSError(
                domain: "UnkernelAssetDownloader",
                code: http.statusCode,
                userInfo: [NSLocalizedDescriptionKey: "Failed to download \(assetName): HTTP \(http.statusCode)"]
            )))
        } else {
            complete(with: .failure(NSError(
                domain: "UnkernelAssetDownloader",
                code: 22,
                userInfo: [NSLocalizedDescriptionKey: "Empty download location for \(assetName)"]
            )))
        }
    }
}
