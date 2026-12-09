// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Boots unkernel v0.3.0 (Linux aarch64 over WebAssembly) via UnkernelCore.createKernelOn:
// - Guest Swap (zswap on /data/swapfile or zram)
// - High-level vsock (exec, connect, fetch, spawn)
// - 9p Host FS mounts (/mnt/host)
// - Host Commands (/run/kw/bin/df-host-*)
// - Shared Memory (kwshm)
// - VM Snapshots & automatic restore with disk generation sidecar (.kwsnap)
// - Multi-Isolate SMP (smpKernelFromBundle + spawnCpu + KWBLK_F_ANY_CPU direct reads)
// - Runtime & JIT statistics logging
(function () {
  "use strict";

  const {
    createKernelOn,
    NetStack,
    FlushTracker,
    FsError,
    bundledBoot,
    decodeKwsparse,
    smpKernelFromBundle,
    encodeSnapshot,
    decodeSnapshot,
    snapshotCpuMismatch,
    snapshotDeviceMismatch,
    snapshotDiskMismatch,
    F_RO,
    F_FLUSH,
    F_DISCARD,
  } = globalThis.UnkernelCore;

  // Periodic GC hook: prevents freed dynamic kwemu Wasm modules from accumulating
  // inside the fixed 192 MiB TXM CodeRange and keeps mobile RSS flat.
  if (typeof globalThis.gc === "function") {
    const OrigWasmModule = WebAssembly.Module;
    let compileCount = 0;
    WebAssembly.Module = new Proxy(OrigWasmModule, {
      construct(target, args, newTarget) {
        compileCount++;
        if ((compileCount & 63) === 0) globalThis.gc();
        return Reflect.construct(target, args, target);
      },
    });
  }

  const textEncoder = new TextEncoder();
  const textDecoder = new TextDecoder();

  // -------------------------------------------------------------------------
  // Persistent FileDisk (read-only distro erofs with KWBLK_F_ANY_CPU &
  // read-write ext4 data disk with FlushTracker + .kwsnap generation sidecar)
  // -------------------------------------------------------------------------

  const DEFAULT_DATA_DISK_BYTES = 4 * 1024 * 1024 * 1024; // 4 GiB sparse file

  function openFileDisk(path, readOnly, identity) {
    const info = __host_disk_open(path, !!readOnly);
    const fd = info.fd;
    const size = Math.floor(info.size / 512) * 512;
    const tracker = readOnly ? null : new FlushTracker();
    const diskIdentity = identity || (readOnly ? `ro:${path}:${size}` : `rw:${path}`);

    const dev = {
      size,
      readOnly: !!readOnly,
      flags: readOnly ? F_RO : (F_FLUSH | F_DISCARD),
      blockSize: 4096,
      persistent: !readOnly,
      get flushSeq() {
        return tracker ? tracker.flushSeq : 0;
      },
      whenFlushed(after) {
        return tracker ? tracker.whenFlushed(after) : Promise.resolve();
      },
      read(off, views) {
        let pos = off;
        for (const v of views) {
          __host_disk_pread_into(fd, pos, v);
          pos += v.byteLength;
        }
      },
      write(off, views) {
        if (readOnly) throw new Error("read-only disk");
        let pos = off;
        for (const v of views) {
          __host_disk_pwrite(fd, pos, v);
          pos += v.byteLength;
        }
      },
      flush() {
        if (readOnly) return;
        const seq = tracker.begin();
        try {
          __host_disk_flush(fd);
          tracker.done(seq);
        } catch (err) {
          tracker.done(seq);
          throw err;
        }
      },
      discard(off, len) {
        if (!readOnly) __host_disk_discard(fd, off, len);
      },
      directRead() {
        return readOnly ? { kind: "fd", fd } : undefined;
      },
      snapshotState() {
        return {
          name: path,
          identity: diskIdentity,
          gen: readOnly ? 0 : __host_disk_get_gen(fd),
        };
      },
      snapshotSeal() {
        const gen = readOnly ? 0 : __host_disk_seal(fd);
        return {
          state: { name: path, identity: diskIdentity, gen },
          done: Promise.resolve(),
        };
      },
      close() {
        __host_disk_close(fd);
      },
    };
    return dev;
  }

  function ensureDataDiskInitialized(dataPath, mod) {
    if (__host_file_exists(dataPath)) {
      const existing = __host_disk_open(dataPath, true);
      const sz = existing.size;
      __host_disk_close(existing.fd);
      if (sz >= 1024 * 1024) {
        return;
      }
    }
    const bootMeta = bundledBoot(mod);
    if (!bootMeta.datadisk) {
      throw new Error("unkernel.wasm does not contain a bundled kwdata template");
    }
    const rawSparse = __host_gunzip(bootMeta.datadisk);
    const img = decodeKwsparse(rawSparse);
    const targetSize = Math.max(img.size, DEFAULT_DATA_DISK_BYTES);
    __host_disk_create_sparse(dataPath, targetSize);
    const created = __host_disk_open(dataPath, false);
    const bs = img.blockSize;
    for (let i = 0; i < img.indices.length; i++) {
      __host_disk_pwrite(created.fd, img.indices[i] * bs, img.block(i));
    }
    __host_disk_flush(created.fd);
    __host_disk_close(created.fd);
    __host_log(`[unkernel-v8] Initialized sparse kwdata disk (${img.indices.length} blocks, ${targetSize / (1024 * 1024)} MiB logical)`);
  }

  // -------------------------------------------------------------------------
  // Sandboxed Host Fs adapter for unkernel 9p-over-vsock MountTable
  // -------------------------------------------------------------------------

  function rethrowFsError(err) {
    const msg = String(err?.message ?? err ?? "");
    const m = msg.match(/^FS_ERR:([A-Z0-9_]+):(.*)$/);
    if (m) throw new FsError(m[1], m[2] || m[1]);
    throw err;
  }

  function createHostFs(rootPath, readOnly) {
    const mountId = __host_fs_register(rootPath, !!readOnly);
    const wrapOpenFile = (fd, ro) => ({
      read(offset, length) {
        try { return __host_fs_read(fd, offset, length); } catch (e) { rethrowFsError(e); }
      },
      write: ro ? undefined : (offset, data) => {
        try { return __host_fs_write(fd, offset, data); } catch (e) { rethrowFsError(e); }
      },
      getattr() {
        try { return __host_fs_fgetattr(fd); } catch (e) { rethrowFsError(e); }
      },
      setattr: ro ? undefined : (attr) => {
        try {
          __host_fs_fsetattr(
            fd,
            attr.size !== undefined ? attr.size : -1,
            attr.mode !== undefined ? attr.mode : -1,
          );
        } catch (e) { rethrowFsError(e); }
      },
      fsync() {
        try { __host_fs_fsync(fd); } catch (e) { rethrowFsError(e); }
      },
      close() {
        try { __host_fs_close(fd); } catch {}
      },
    });

    const fs = {
      getattr(path) {
        try { return __host_fs_getattr(mountId, path); } catch (e) { rethrowFsError(e); }
      },
      readdir(path) {
        try { return __host_fs_readdir(mountId, path); } catch (e) { rethrowFsError(e); }
      },
      open(path, flags) {
        try {
          const fd = __host_fs_open(mountId, path, !!flags.read, !!flags.write, !!flags.truncate, !!flags.append);
          return wrapOpenFile(fd, readOnly || !flags.write);
        } catch (e) { rethrowFsError(e); }
      },
      statfs() {
        try { return __host_fs_statfs(mountId); } catch (e) { rethrowFsError(e); }
      },
    };
    if (!readOnly) {
      fs.create = (path, mode) => {
        try {
          const fd = __host_fs_create(mountId, path, mode ?? 0o644);
          return wrapOpenFile(fd, false);
        } catch (e) { rethrowFsError(e); }
      };
      fs.mkdir = (path, mode) => {
        try { __host_fs_mkdir(mountId, path, mode ?? 0o755); } catch (e) { rethrowFsError(e); }
      };
      fs.remove = (path, isDir) => {
        try { __host_fs_remove(mountId, path, !!isDir); } catch (e) { rethrowFsError(e); }
      };
      fs.rename = (from, to) => {
        try { __host_fs_rename(mountId, from, to); } catch (e) { rethrowFsError(e); }
      };
      fs.setattr = (path, attr) => {
        try {
          __host_fs_setattr(
            mountId,
            path,
            attr.size !== undefined ? attr.size : -1,
            attr.mode !== undefined ? attr.mode : -1,
          );
        } catch (e) { rethrowFsError(e); }
      };
    }
    return fs;
  }

  // -------------------------------------------------------------------------
  // Native BSD socket NetBackend for unkernel NetStack (TCP + UDP + DNS)
  // -------------------------------------------------------------------------

  const tcpConns = new Map();
  const udpConns = new Map();
  const dnsReqs = new Map();
  let nextNetId = 1;

  globalThis.__on_net_event = (kind, id, a, b) => {
    switch (kind) {
      case "tcp_connect": { const c = tcpConns.get(id); if (c && !c.destroyed) c.ev.onConnect(); break; }
      case "tcp_data": { const c = tcpConns.get(id); if (c && !c.destroyed) c.ev.onData(a); break; }
      case "tcp_end": { const c = tcpConns.get(id); if (c && !c.destroyed) c.ev.onEnd(); break; }
      case "tcp_drain": {
        const c = tcpConns.get(id);
        if (c && !c.destroyed) { c.buffered = a || 0; c.ev.onDrain(); }
        break;
      }
      case "tcp_close": {
        const c = tcpConns.get(id);
        tcpConns.delete(id);
        if (c && !c.destroyed) { c.destroyed = true; c.ev.onClose(a ? new Error(String(a)) : null); }
        break;
      }
      case "udp_message": { const u = udpConns.get(id); if (u && !u.closed) u.ev.onMessage(a); break; }
      case "udp_close": {
        const u = udpConns.get(id);
        udpConns.delete(id);
        if (u && !u.closed) {
          u.closed = true;
          let err = null;
          if (a) { err = new Error(String(b || a)); err.code = String(a); }
          u.ev.onClose(err);
        }
        break;
      }
      case "dns_ok": { const d = dnsReqs.get(id); dnsReqs.delete(id); if (d) d.resolve(a); break; }
      case "dns_err": {
        const d = dnsReqs.get(id);
        dnsReqs.delete(id);
        if (d) {
          const err = new Error(String(b || a || "DNS lookup failed"));
          err.code = String(a || "ENOTFOUND");
          d.reject(err);
        }
        break;
      }
    }
  };

  function createNativeNetBackend() {
    return {
      connect({ host, port }, ev) {
        const id = nextNetId++;
        const state = { id, ev, destroyed: false, buffered: 0 };
        tcpConns.set(id, state);
        __host_net_tcp_connect(id, host, port);
        return {
          write(u8) { if (!state.destroyed) { state.buffered += u8.byteLength; __host_net_tcp_write(id, u8); } },
          end() { if (!state.destroyed) __host_net_tcp_end(id); },
          destroy() { if (!state.destroyed) { state.destroyed = true; tcpConns.delete(id); __host_net_tcp_destroy(id); } },
          pause() { if (!state.destroyed) __host_net_tcp_pause(id, true); },
          resume() { if (!state.destroyed) __host_net_tcp_pause(id, false); },
          get buffered() { return state.buffered; },
        };
      },
      udp({ host, port }, ev) {
        const id = nextNetId++;
        const state = { id, ev, closed: false };
        udpConns.set(id, state);
        __host_net_udp_open(id, host, port);
        return {
          send(data) { if (!state.closed) __host_net_udp_send(id, data); },
          close() { if (!state.closed) { state.closed = true; udpConns.delete(id); __host_net_udp_close(id); } },
        };
      },
      lookup(name) {
        const id = nextNetId++;
        return new Promise((resolve, reject) => {
          dnsReqs.set(id, { resolve, reject });
          __host_net_dns_lookup(id, name);
        });
      },
      close() {
        for (const [id, c] of tcpConns) { c.destroyed = true; __host_net_tcp_destroy(id); }
        tcpConns.clear();
        for (const [id, u] of udpConns) { u.closed = true; __host_net_udp_close(id); }
        udpConns.clear();
      },
    };
  }

  // -------------------------------------------------------------------------
  // SMP secondary CPU endpoint dispatcher
  // -------------------------------------------------------------------------

  const cpuListeners = new Map();

  globalThis.__on_cpu_message = (workerId, msgJson, bytes) => {
    const h = cpuListeners.get(workerId);
    if (!h) return;
    try {
      const msg = JSON.parse(msgJson);
      if (bytes !== undefined) msg.bytes = bytes;
      h.message(msg);
    } catch (err) {
      h.error?.(err);
    }
  };

  function spawnSecondaryCpu(init) {
    const workerId = __host_spawn_cpu(init);
    return {
      listen(h) {
        cpuListeners.set(workerId, h);
      },
      terminate() {
        cpuListeners.delete(workerId);
        __host_terminate_cpu(workerId);
      },
    };
  }

  // -------------------------------------------------------------------------
  // Framed Host <-> Guest Exec Channel backed by high-level vm.exec()
  // Wire format:
  //   Request:  "<id> <utf8_len>\n<shell_script_bytes>"
  //   Response: "\n<id> <exit_code> <out_len>\n<output_bytes>"
  // -------------------------------------------------------------------------

  const cfg = __host_get_config();
  let activeVm = null;
  let bootInfo = { restored: false, bootMs: 0, cpusRequested: cfg.cpus || 1 };
  let stopping = false;
  let statsTimer = null;
  let rxBuf = new Uint8Array(0);
  const pendingExecQueue = [];
  const pendingControlQueue = [];
  const shmHandles = new Map();
  let nextShmHandleId = 1;

  function sendExecReply(id, exitCode, outputText) {
    const body = textEncoder.encode(outputText);
    const header = textEncoder.encode(`\n${id} ${exitCode} ${body.length}\n`);
    const reply = new Uint8Array(header.length + body.length);
    reply.set(header, 0);
    reply.set(body, header.length);
    __host_channel_reply(reply);
  }

  async function runExecRequest(id, script) {
    if (!activeVm) {
      sendExecReply(id, 125, "VM not ready\n");
      return;
    }
    try {
      const res = await activeVm.exec("/bin/sh", ["-s"], {
        input: script,
        user: "root",
        cwd: "/root",
        timeout: 240000,
      });
      const combined = (res.stdout || "") + (res.stderr || "");
      const code = res.exitCode !== null && res.exitCode !== undefined
        ? res.exitCode
        : (res.signal ? 128 : 0);
      sendExecReply(id, code, combined);
    } catch (err) {
      sendExecReply(id, 125, `${err?.message ?? err}\n`);
    }
  }

  function parseExecRequests() {
    while (true) {
      const nl = rxBuf.indexOf(0x0a);
      if (nl < 0) return;
      const headerLine = textDecoder.decode(rxBuf.subarray(0, nl)).trim();
      if (!headerLine) { rxBuf = rxBuf.subarray(nl + 1); continue; }
      const parts = headerLine.split(/\s+/);
      if (parts.length !== 2) { rxBuf = rxBuf.subarray(nl + 1); continue; }
      const id = parts[0];
      const byteLen = Number(parts[1]);
      if (!Number.isInteger(byteLen) || byteLen < 0) { rxBuf = rxBuf.subarray(nl + 1); continue; }
      const total = nl + 1 + byteLen;
      if (rxBuf.length < total) return;
      const body = rxBuf.slice(nl + 1, total);
      rxBuf = rxBuf.subarray(total);
      const script = textDecoder.decode(body);
      if (activeVm) {
        void runExecRequest(id, script);
      } else {
        pendingExecQueue.push({ id, script });
      }
    }
  }

  globalThis.__on_channel_data = (bytes) => {
    if (!bytes || !bytes.length) return;
    const merged = new Uint8Array(rxBuf.length + bytes.length);
    merged.set(rxBuf, 0);
    merged.set(bytes, rxBuf.length);
    rxBuf = merged;
    parseExecRequests();
  };

  // -------------------------------------------------------------------------
  // Stats formatting & Control RPC dispatcher
  // -------------------------------------------------------------------------

  function collectStatsPayload() {
    if (!activeVm) return null;
    const s = activeVm.stats();
    return {
      ...s,
      restored: bootInfo.restored,
      bootMs: Math.round(bootInfo.bootMs * 10) / 10,
      swapMode: cfg.swapMode || "zswap",
      memoryMiB: activeVm.memoryMiB,
      memory64: activeVm.memory64,
    };
  }

  function logStatsSummary(tag) {
    const s = collectStatsPayload();
    if (!s) return;
    const jit = s.jit || {};
    const blk = s.block || {};
    const net = s.net || {};
    const limitNote = s.cpuLimit ? ` cpuLimit=${s.cpuLimit.reason}(req=${s.cpuLimit.requested})` : "";
    __host_log(
      `[unkernel-v8] stats(${tag}): cpus=${s.cpus}${limitNote} mem=${s.memoryMiB}MiB swap=${s.swapMode} restored=${s.restored} ` +
      `sw=${s.switches} idle=${s.idles} yield=${s.yields} ` +
      `jit(compiled=${jit.compiled ?? 0} live=${jit.live ?? 0} max=${jit.maxLive ?? 0} ret=${jit.retained ?? 0} ref=${jit.refused ?? 0} ms=${Math.round(jit.compileMs ?? 0)}) ` +
      `blk(r=${blk.reads ?? 0} direct=${blk.direct ?? 0} w=${blk.writes ?? 0}) ` +
      `net(rx=${net.rxPackets ?? 0} tx=${net.txPackets ?? 0})`,
    );
  }

  function bytesToBase64(u8) {
    const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let out = "";
    for (let i = 0; i < u8.length; i += 3) {
      const a = u8[i], b = i + 1 < u8.length ? u8[i + 1] : 0, c = i + 2 < u8.length ? u8[i + 2] : 0;
      const n = (a << 16) | (b << 8) | c;
      out += chars[(n >> 18) & 63] + chars[(n >> 12) & 63] +
        (i + 1 < u8.length ? chars[(n >> 6) & 63] : "=") +
        (i + 2 < u8.length ? chars[n & 63] : "=");
    }
    return out;
  }

  function base64ToBytes(b64) {
    const clean = String(b64 || "").replace(/[^A-Za-z0-9+/=]/g, "");
    const table = new Int16Array(128).fill(-1);
    const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for (let i = 0; i < 64; i++) table[chars.charCodeAt(i)] = i;
    let pad = 0;
    if (clean.endsWith("==")) pad = 2;
    else if (clean.endsWith("=")) pad = 1;
    const out = new Uint8Array(((clean.length * 3) >> 2) - pad);
    let p = 0;
    for (let i = 0; i < clean.length; i += 4) {
      const v0 = table[clean.charCodeAt(i)], v1 = table[clean.charCodeAt(i + 1)];
      const v2 = clean[i + 2] === "=" ? 0 : table[clean.charCodeAt(i + 2)];
      const v3 = clean[i + 3] === "=" ? 0 : table[clean.charCodeAt(i + 3)];
      const n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
      if (p < out.length) out[p++] = (n >> 16) & 0xff;
      if (p < out.length) out[p++] = (n >> 8) & 0xff;
      if (p < out.length) out[p++] = n & 0xff;
    }
    return out;
  }

  async function handleControlRpc(id, method, paramsJson) {
    if (!activeVm) {
      __host_control_reply(id, false, "VM not ready");
      return;
    }
    let params = {};
    try {
      if (paramsJson && paramsJson.trim()) params = JSON.parse(paramsJson);
    } catch (e) {
      __host_control_reply(id, false, `invalid params: ${e}`);
      return;
    }

    try {
      let result;
      switch (method) {
        case "stats": {
          result = collectStatsPayload();
          if (params.log) logStatsSummary(params.tag || "query");
          break;
        }
        case "snapshot": {
          const path = params.path;
          if (!path) throw new Error("missing snapshot path");
          const stop = !!params.stop;
          const dropCaches = params.dropCaches !== undefined ? !!params.dropCaches : stop;
          const t0 = performance.now();
          logStatsSummary(stop ? "pre-suspend-snapshot" : "pre-warm-snapshot");
          const snap = await activeVm.snapshot({ stop, dropCaches });
          const encoded = encodeSnapshot(snap);
          __host_write_file_atomic(path, encoded);
          const elapsedMs = Math.round((performance.now() - t0) * 10) / 10;
          __host_log(`[unkernel-v8] Snapshot saved (${(encoded.byteLength / (1024 * 1024)).toFixed(1)} MiB, stop=${stop}, ${elapsedMs} ms)`);
          result = {
            path,
            bytes: encoded.byteLength,
            freeBytes: snap.freeBytes || 0,
            cpus: snap.cpus || 1,
            elapsedMs,
            stopped: stop,
          };
          break;
        }
        case "guest_connect_rpc": {
          // Direct TCP round-trip to guest 127.0.0.1:<port> over vsock without spawning a shell.
          const port = Number(params.port);
          const payloadBytes = params.payloadBase64
            ? base64ToBytes(params.payloadBase64)
            : textEncoder.encode(String(params.payload || ""));
          const sock = await activeVm.connect(port, { timeout: Number(params.timeoutMs) || 10000 });
          try {
            const writer = sock.writable.getWriter();
            if (payloadBytes.length > 0) await writer.write(payloadBytes);
            await writer.close();
            writer.releaseLock();
            const reader = sock.readable.getReader();
            const chunks = [];
            let total = 0;
            while (true) {
              const { done, value } = await reader.read();
              if (done) break;
              chunks.push(value);
              total += value.length;
            }
            reader.releaseLock();
            const out = new Uint8Array(total);
            let off = 0;
            for (const c of chunks) { out.set(c, off); off += c.length; }
            result = params.binary
              ? { bytesBase64: bytesToBase64(out), bytes: out.length }
              : { text: textDecoder.decode(out), bytes: out.length };
          } finally {
            await sock.close().catch(() => {});
          }
          break;
        }
        case "guest_fetch": {
          const url = String(params.url || "");
          const res = await activeVm.fetch(url, {
            method: params.method || "GET",
            headers: params.headers,
            body: params.body,
          });
          const bodyText = await res.text();
          result = { status: res.status, ok: res.ok, body: bodyText };
          break;
        }
        case "shm_create": {
          if (!activeVm.shm) throw new Error("kwshm is disabled");
          const f = await activeVm.shm.create(String(params.name), Number(params.size));
          const hid = nextShmHandleId++;
          shmHandles.set(hid, f);
          result = { handleId: hid, id: f.id, size: f.size, writable: f.writable, inPlace: f.inPlace };
          break;
        }
        case "shm_open": {
          if (!activeVm.shm) throw new Error("kwshm is disabled");
          const f = params.id !== undefined
            ? await activeVm.shm.openId(Number(params.id))
            : await activeVm.shm.open(String(params.name), { readOnly: !!params.readOnly });
          const hid = nextShmHandleId++;
          shmHandles.set(hid, f);
          result = { handleId: hid, id: f.id, size: f.size, writable: f.writable, inPlace: f.inPlace };
          break;
        }
        case "shm_write": {
          const f = shmHandles.get(Number(params.handleId));
          if (!f) throw new Error("unknown shm handle");
          const data = params.bytesBase64
            ? base64ToBytes(params.bytesBase64)
            : textEncoder.encode(String(params.text || ""));
          await f.write(Number(params.offset) || 0, data);
          result = { written: data.length };
          break;
        }
        case "shm_read": {
          const f = shmHandles.get(Number(params.handleId));
          if (!f) throw new Error("unknown shm handle");
          const off = Number(params.offset) || 0;
          const len = params.length !== undefined ? Number(params.length) : (f.size - off);
          const data = f.inPlace ? f.readSync(off, len) : await f.read(off, len);
          result = params.binary
            ? { bytesBase64: bytesToBase64(data), bytes: data.length }
            : { text: textDecoder.decode(data), bytes: data.length };
          break;
        }
        case "shm_close": {
          const hid = Number(params.handleId);
          const f = shmHandles.get(hid);
          shmHandles.delete(hid);
          if (f) await f.close();
          result = { closed: true };
          break;
        }
        case "shm_bench": {
          // Zero-copy in-place shm transfer throughput benchmark (writes & reads sizeBytes * rounds).
          if (!activeVm.shm) throw new Error("kwshm is disabled");
          const sizeBytes = Math.max(4096, Number(params.sizeBytes) || (1024 * 1024));
          const rounds = Math.max(1, Number(params.rounds) || 20);
          const name = String(params.name || "df_bench");
          const f = await activeVm.shm.create(name, sizeBytes);
          try {
            const pattern = new Uint8Array(sizeBytes);
            for (let i = 0; i < sizeBytes; i += 4096) pattern[i] = (i >> 12) & 0xff;
            const tw0 = performance.now();
            for (let r = 0; r < rounds; r++) {
              await f.write(0, pattern);
            }
            const writeMs = performance.now() - tw0;
            const tr0 = performance.now();
            let checksum = 0;
            for (let r = 0; r < rounds; r++) {
              const views = f.views();
              for (const v of views) checksum = (checksum + v[0]) & 0xffffffff;
            }
            const readViewsMs = performance.now() - tr0;
            const trc0 = performance.now();
            for (let r = 0; r < rounds; r++) {
              const copy = f.readSync(0, sizeBytes);
              checksum = (checksum + copy[0]) & 0xffffffff;
            }
            const readCopyMs = performance.now() - trc0;
            result = {
              sizeBytes,
              rounds,
              inPlace: f.inPlace,
              writeMs: Math.round(writeMs * 100) / 100,
              readViewsMs: Math.round(readViewsMs * 100) / 100,
              readCopyMs: Math.round(readCopyMs * 100) / 100,
              writeMiBs: Math.round(((sizeBytes * rounds) / (1024 * 1024)) / (writeMs / 1000) * 10) / 10,
              readViewsMiBs: Math.round(((sizeBytes * rounds) / (1024 * 1024)) / (readViewsMs / 1000) * 10) / 10,
              readCopyMiBs: Math.round(((sizeBytes * rounds) / (1024 * 1024)) / (readCopyMs / 1000) * 10) / 10,
              checksum,
            };
          } finally {
            await f.close();
          }
          break;
        }
        case "mount_host": {
          const guestPath = String(params.guestPath || "");
          const hostPath = String(params.hostPath || "");
          const readOnly = !!params.readOnly;
          const m = await activeVm.mount(guestPath, createHostFs(hostPath, readOnly), { readOnly });
          result = { path: m.path, mounted: m.mounted };
          break;
        }
        default:
          throw new Error(`unknown control method: ${method}`);
      }
      __host_control_reply(id, true, JSON.stringify(result ?? {}));
    } catch (err) {
      __host_control_reply(id, false, String(err?.message ?? err));
    }
  }

  globalThis.__on_host_control = (id, method, paramsJson) => {
    if (activeVm) {
      void handleControlRpc(id, method, paramsJson);
    } else {
      pendingControlQueue.push({ id, method, paramsJson });
    }
  };

  // -------------------------------------------------------------------------
  // Graceful shutdown & teardown
  // -------------------------------------------------------------------------

  async function shutdownVm() {
    if (statsTimer !== null) {
      clearInterval(statsTimer);
      statsTimer = null;
    }
    logStatsSummary("shutdown");
    for (const f of shmHandles.values()) {
      try { await f.close(); } catch {}
    }
    shmHandles.clear();
    const vm = activeVm;
    activeVm = null;
    if (vm) {
      try { await vm.stop({ code: 0, reason: "host stop" }); } catch {}
    }
    if (typeof globalThis.gc === "function") {
      try { globalThis.gc(); } catch {}
    }
  }

  globalThis.__on_host_stop = () => {
    if (stopping) return;
    stopping = true;
    __host_log("[unkernel-v8] Graceful shutdown requested...");
    const finish = () => {
      shutdownVm().finally(() => Promise.resolve().then(() => __host_exit(0)));
    };
    if (activeVm) {
      Promise.race([
        activeVm.sync({ timeout: 1500 }).catch(() => false),
        new Promise((r) => setTimeout(r, 1500)),
      ]).then(finish, finish);
    } else {
      finish();
    }
  };

  // -------------------------------------------------------------------------
  // Main boot / restore flow
  // -------------------------------------------------------------------------

  async function loadKernelMod(wantSmp) {
    if (wantSmp) {
      const raw = __host_read_file(cfg.kernelWasmPath);
      const patched = await smpKernelFromBundle(raw);
      return __host_get_or_compile_kernel_wasm(cfg.kernelWasmPath, true, patched);
    }
    return __host_get_or_compile_kernel_wasm(cfg.kernelWasmPath, false);
  }

  async function main() {
    const t0 = performance.now();
    const requestedCpus = Math.max(1, Math.min(16, Number(cfg.cpus) || 1));
    const wantSmp = requestedCpus > 1;
    __host_log(`[unkernel-v8] Loading kernel wasm (cpus=${requestedCpus}, swap=${cfg.swapMode || "zswap"}): ${cfg.kernelWasmPath}`);
    const mod = await loadKernelMod(wantSmp);
    __host_log(`[unkernel-v8] Kernel wasm ready in ${(performance.now() - t0).toFixed(1)} ms`);

    const disks = [];
    if (cfg.distroDiskPath) {
      const distroId = cfg.distroSha256 ? `sha256:${cfg.distroSha256}` : undefined;
      disks.push(openFileDisk(cfg.distroDiskPath, true, distroId));
    }
    if (cfg.dataDiskPath) {
      ensureDataDiskInitialized(cfg.dataDiskPath, mod);
      disks.push(openFileDisk(cfg.dataDiskPath, false, `kwdata:${cfg.dataDiskPath}`));
    }

    const buildMounts = () => {
      const m = {};
      if (Array.isArray(cfg.hostMounts)) {
        for (const item of cfg.hostMounts) {
          if (item && item.guestPath && item.hostPath) {
            m[item.guestPath] = {
              fs: createHostFs(item.hostPath, !!item.readOnly),
              readOnly: !!item.readOnly,
            };
          }
        }
      }
      return Object.keys(m).length > 0 ? m : undefined;
    };

    const commands = {
      "df-host-info": () => JSON.stringify({
        platform: cfg.hostPlatform || "mobile",
        versionName: cfg.versionName || "0.0.0",
        memoryMiB: activeVm?.memoryMiB ?? cfg.memoryMiB,
        cpus: activeVm?.stats().cpus ?? requestedCpus,
        swapMode: cfg.swapMode || "zswap",
        shm: cfg.enableShm !== false,
        mounts: (cfg.hostMounts || []).map((m) => ({ guestPath: m.guestPath, readOnly: !!m.readOnly })),
      }) + "\n",
      "df-host-stats": () => JSON.stringify(collectStatsPayload() || {}) + "\n",
      "df-host-ping": (c) => `pong ${c.args.join(" ")}\n`,
    };

    const swapOpts = {};
    const swapMode = String(cfg.swapMode || "zswap");
    if (swapMode === "zswap" && cfg.dataDiskPath) {
      swapOpts.zswap = cfg.swapSizeMiB || true;
    } else if (swapMode === "zram" || (swapMode === "zswap" && !cfg.dataDiskPath)) {
      swapOpts.zram = cfg.swapSizeMiB || true;
    }

    const platform = {
      defaultKernel: () => mod,
      spawnCpu: spawnSecondaryCpu,
      whyNoCpus: () => undefined,
    };

    const makeNet = () => cfg.enableNetwork
      ? new NetStack({
          backend: createNativeNetBackend(),
          hostLoopback: true,
          log: (m) => __host_log(`[net] ${m}`),
        })
      : undefined;

    let restoreSnap = undefined;
    if (cfg.restoreSnapshotPath && __host_file_exists(cfg.restoreSnapshotPath)) {
      try {
        const rawSnap = __host_read_file(cfg.restoreSnapshotPath);
        const decoded = decodeSnapshot(rawSnap);
        const diskErr = snapshotDiskMismatch(decoded, disks);
        const cpuErr = snapshotCpuMismatch(decoded, requestedCpus);
        if (diskErr || cpuErr) {
          __host_log(`[unkernel-v8] Skipping stale snapshot (${diskErr || cpuErr}); cold booting.`);
          __host_delete_file(cfg.restoreSnapshotPath);
        } else {
          restoreSnap = decoded;
          __host_log(`[unkernel-v8] Restoring VM from snapshot ${cfg.restoreSnapshotPath}...`);
        }
      } catch (err) {
        __host_log(`[unkernel-v8] Corrupt snapshot ignored (${err?.message ?? err}); cold booting.`);
        __host_delete_file(cfg.restoreSnapshotPath);
      }
    }

    const bootWith = async (snap) => createKernelOn(
      platform,
      {
        kernel: mod,
        memoryMiB: cfg.memoryMiB || 512,
        memoryFallbackMiB: [768, 512, 384],
        cpus: requestedCpus,
        disks,
        net: makeNet(),
        vsock: true,
        shm: cfg.enableShm !== false,
        jit: true,
        mounts: buildMounts(),
        commands,
        ...swapOpts,
        ...(snap ? { restore: snap } : {}),
        log: (msg) => __host_log(`[kernel] ${msg}`),
        onProgress: (p) => {
          if (p.stage === "memory") {
            __host_log(`[unkernel-v8] Memory allocated: ${p.mib} MiB (memory64=${p.memory64})`);
          } else if (p.stage === "start") {
            __host_log(`[unkernel-v8] Kernel entered at ${(performance.now() - t0).toFixed(1)} ms`);
          }
        },
      },
    );

    let vm;
    try {
      vm = await bootWith(restoreSnap);
    } catch (err) {
      if (restoreSnap) {
        __host_log(`[unkernel-v8] Snapshot restore failed (${err?.message ?? err}); falling back to cold boot.`);
        __host_delete_file(cfg.restoreSnapshotPath);
        restoreSnap = undefined;
        vm = await bootWith(undefined);
      } else {
        throw err;
      }
    }

    vm.onOutput((bytes) => __host_console_write(bytes));
    activeVm = vm;
    bootInfo = {
      restored: !!restoreSnap,
      bootMs: performance.now() - t0,
      cpusRequested: requestedCpus,
    };
    logStatsSummary(bootInfo.restored ? "restored" : "booted");

    // Flush any queued exec or control calls that arrived during kernel startup.
    for (const req of pendingExecQueue.splice(0)) {
      void runExecRequest(req.id, req.script);
    }
    for (const req of pendingControlQueue.splice(0)) {
      void handleControlRpc(req.id, req.method, req.paramsJson);
    }

    statsTimer = setInterval(() => logStatsSummary("periodic"), 60000);

    const exit = await vm.exited;
    __host_log(`[unkernel-v8] Kernel exited: kind=${exit.kind} code=${exit.code} reason=${exit.reason}`);
    await shutdownVm();
    __host_exit(exit.code || 0);
  }

  main().catch((err) => {
    const msg = err && err.stack ? String(err.stack) : String(err);
    __host_log(`[unkernel-v8] FATAL: ${msg}`);
    __host_exit(1);
  });
})();
