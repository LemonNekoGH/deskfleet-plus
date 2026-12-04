// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Boots unkernel (Linux aarch64 over WebAssembly) inside the embedded iOS V8 TXM isolate,
// attaches read-only distro erofs + persistent sparse ext4 data disk, bridges kwnet to
// native BSD sockets, and serves DeskFleet's framed exec channel over AF_VSOCK kwtty.
(function () {
  "use strict";

  const {
    Kernel,
    NetStack,
    bundledBoot,
    decodeKwsparse,
    decodeVsockHeader,
    encodeVsockPacket,
    encodeTtyOpen,
    encodeTtyFrame,
    TtyFrameParser,
    F_RO,
    F_FLUSH,
    F_DISCARD,
    TTY_PORT,
    VSOCK_HOST_CID,
    VSOCK_GUEST_CID,
    VSOCK_HEADER_SIZE,
  } = globalThis.UnkernelCore;

  // Periodic GC hook: prevents freed dynamic kwemu Wasm modules from accumulating
  // inside the fixed 192 MiB TXM CodeRange and keeps RSS flat.
  if (typeof globalThis.gc === "function") {
    const OrigWasmModule = WebAssembly.Module;
    let compileCount = 0;
    const WrappedModule = function (bytes) {
      compileCount++;
      if ((compileCount & 63) === 0) {
        globalThis.gc();
      }
      return new OrigWasmModule(bytes);
    };
    WrappedModule.prototype = OrigWasmModule.prototype;
    Object.setPrototypeOf(WrappedModule, OrigWasmModule);
    WebAssembly.Module = WrappedModule;
  }

  const textEncoder = new TextEncoder();
  const textDecoder = new TextDecoder();

  // -------------------------------------------------------------------------
  // Persistent FileDisk (read-only distro erofs & read-write ext4 data disk)
  // -------------------------------------------------------------------------

  const DEFAULT_DATA_DISK_BYTES = 4 * 1024 * 1024 * 1024; // 4 GiB sparse APFS file

  function openFileDisk(path, readOnly) {
    const info = __host_disk_open(path, !!readOnly);
    const fd = info.fd;
    const size = info.size;
    return {
      size,
      readOnly: !!readOnly,
      flags: readOnly ? F_RO : (F_FLUSH | F_DISCARD),
      blockSize: 4096,
      persistent: !readOnly,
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
        if (!readOnly) __host_disk_flush(fd);
      },
      discard(off, len) {
        if (!readOnly) __host_disk_discard(fd, off, len);
      },
    };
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
  // Native BSD socket NetBackend for unkernel NetStack (TCP + UDP + DNS)
  // -------------------------------------------------------------------------

  const tcpConns = new Map();
  const udpConns = new Map();
  const dnsReqs = new Map();
  let nextNetId = 1;

  globalThis.__on_net_event = (kind, id, a, b) => {
    switch (kind) {
      case "tcp_connect": {
        const c = tcpConns.get(id);
        if (c && !c.destroyed) c.ev.onConnect();
        break;
      }
      case "tcp_data": {
        const c = tcpConns.get(id);
        if (c && !c.destroyed) c.ev.onData(a);
        break;
      }
      case "tcp_end": {
        const c = tcpConns.get(id);
        if (c && !c.destroyed) c.ev.onEnd();
        break;
      }
      case "tcp_drain": {
        const c = tcpConns.get(id);
        if (c && !c.destroyed) {
          c.buffered = a || 0;
          c.ev.onDrain();
        }
        break;
      }
      case "tcp_close": {
        const c = tcpConns.get(id);
        tcpConns.delete(id);
        if (c && !c.destroyed) {
          c.destroyed = true;
          c.ev.onClose(a ? new Error(String(a)) : null);
        }
        break;
      }
      case "udp_message": {
        const u = udpConns.get(id);
        if (u && !u.closed) u.ev.onMessage(a);
        break;
      }
      case "udp_close": {
        const u = udpConns.get(id);
        udpConns.delete(id);
        if (u && !u.closed) {
          u.closed = true;
          let err = null;
          if (a) {
            err = new Error(String(b || a));
            err.code = String(a);
          }
          u.ev.onClose(err);
        }
        break;
      }
      case "dns_ok": {
        const d = dnsReqs.get(id);
        dnsReqs.delete(id);
        if (d) d.resolve(a);
        break;
      }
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
          write(u8) {
            if (state.destroyed) return;
            state.buffered += u8.byteLength;
            __host_net_tcp_write(id, u8);
          },
          end() {
            if (state.destroyed) return;
            __host_net_tcp_end(id);
          },
          destroy() {
            if (state.destroyed) return;
            state.destroyed = true;
            tcpConns.delete(id);
            __host_net_tcp_destroy(id);
          },
          pause() {
            if (!state.destroyed) __host_net_tcp_pause(id, true);
          },
          resume() {
            if (!state.destroyed) __host_net_tcp_pause(id, false);
          },
          get buffered() {
            return state.buffered;
          },
        };
      },
      udp({ host, port }, ev) {
        const id = nextNetId++;
        const state = { id, ev, closed: false };
        udpConns.set(id, state);
        __host_net_udp_open(id, host, port);
        return {
          send(data) {
            if (!state.closed) __host_net_udp_send(id, data);
          },
          close() {
            if (state.closed) return;
            state.closed = true;
            udpConns.delete(id);
            __host_net_udp_close(id);
          },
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
        for (const [id, c] of tcpConns) {
          c.destroyed = true;
          __host_net_tcp_destroy(id);
        }
        tcpConns.clear();
        for (const [id, u] of udpConns) {
          u.closed = true;
          __host_net_udp_close(id);
        }
        udpConns.clear();
      },
    };
  }

  // -------------------------------------------------------------------------
  // Framed Host <-> Guest Exec Channel over AF_VSOCK kwtty (port 1022)
  // Wire format with Swift UnkernelDaemonManager:
  //   Request:  "<id> <utf8_len>\n<shell_script_bytes>"
  //   Response: "<id> <exit_code> <out_len>\n<output_bytes>"
  // -------------------------------------------------------------------------

  const VSOCK_TYPE_STREAM = 1;
  const VSOCK_OP_REQUEST = 1;
  const VSOCK_OP_RESPONSE = 2;
  const VSOCK_OP_RST = 3;
  const VSOCK_OP_SHUTDOWN = 4;
  const VSOCK_OP_RW = 5;
  const VSOCK_OP_CREDIT_UPDATE = 6;
  const VSOCK_OP_CREDIT_REQUEST = 7;
  const VSOCK_SHUTDOWN_RCV = 1;
  const VSOCK_SHUTDOWN_SEND = 2;

  const TTY_OPEN = 1;
  const TTY_OPENED = 1;
  const TTY_DATA = 2;
  const TTY_EXIT = 4;
  const TTY_ERROR = 5;
  const TTY_EOF = 7;
  const TTY_STDERR = 8;

  const VSOCK_BUF_ALLOC = 256 * 1024;
  const TTY_CHUNK_SIZE = 4096;

  class KwttyExecBridge {
    constructor() {
      this.kernel = null;
      this.guestCid = VSOCK_GUEST_CID;
      this.rxMax = 65536;
      this.vsockReady = false;
      this.nextLocalPort = 49152;
      this.sessions = new Map(); // localPort -> session
      this.pendingQueue = [];
      this.rxBuf = new Uint8Array(0);
    }

    attach(kernel) {
      this.kernel = kernel;
    }

    onInit(guestCid, rxMax) {
      this.guestCid = guestCid || VSOCK_GUEST_CID;
      this.rxMax = Math.max(4096, rxMax || 65536);
      this.vsockReady = true;
      for (const req of this.pendingQueue.splice(0)) {
        this.startRequest(req.id, req.script);
      }
    }

    onHostBytes(chunk) {
      if (!chunk || !chunk.length) return;
      const merged = new Uint8Array(this.rxBuf.length + chunk.length);
      merged.set(this.rxBuf, 0);
      merged.set(chunk, this.rxBuf.length);
      this.rxBuf = merged;
      this.parseRequests();
    }

    parseRequests() {
      while (true) {
        const nl = this.rxBuf.indexOf(0x0a);
        if (nl < 0) return;
        const headerLine = textDecoder.decode(this.rxBuf.subarray(0, nl)).trim();
        if (!headerLine) {
          this.rxBuf = this.rxBuf.subarray(nl + 1);
          continue;
        }
        const parts = headerLine.split(/\s+/);
        if (parts.length !== 2) {
          this.rxBuf = this.rxBuf.subarray(nl + 1);
          continue;
        }
        const id = parts[0];
        const byteLen = Number(parts[1]);
        if (!Number.isInteger(byteLen) || byteLen < 0) {
          this.rxBuf = this.rxBuf.subarray(nl + 1);
          continue;
        }
        const total = nl + 1 + byteLen;
        if (this.rxBuf.length < total) return;
        const body = this.rxBuf.slice(nl + 1, total);
        this.rxBuf = this.rxBuf.subarray(total);
        const script = textDecoder.decode(body);
        if (this.vsockReady) {
          this.startRequest(id, script);
        } else {
          this.pendingQueue.push({ id, script });
        }
      }
    }

    allocPort() {
      for (let i = 0; i < 16384; i++) {
        const port = this.nextLocalPort++;
        if (this.nextLocalPort > 65000) this.nextLocalPort = 49152;
        if (!this.sessions.has(port)) return port;
      }
      throw new Error("vsock ephemeral ports exhausted");
    }

    sendVsock(session, op, flags = 0, payload) {
      session.sentFwd = session.fwdCnt;
      const pkt = encodeVsockPacket(
        {
          srcCid: VSOCK_HOST_CID,
          dstCid: this.guestCid,
          srcPort: session.localPort,
          dstPort: TTY_PORT,
          type: VSOCK_TYPE_STREAM,
          op,
          flags,
          bufAlloc: VSOCK_BUF_ALLOC,
          fwdCnt: session.fwdCnt,
        },
        payload,
      );
      this.kernel.vsock.deliver(pkt);
    }

    startRequest(id, script, attempt = 0) {
      const localPort = this.allocPort();
      const openPayload = encodeTtyOpen({
        cols: 80,
        rows: 24,
        file: "/bin/sh",
        args: ["-s"],
        pipes: true,
        user: "root",
        cwd: "/root",
      });
      const scriptBytes = textEncoder.encode(script);
      const txFrames = [encodeTtyFrame(TTY_OPEN, openPayload)];
      for (let off = 0; off < scriptBytes.length; off += TTY_CHUNK_SIZE) {
        txFrames.push(encodeTtyFrame(TTY_DATA, scriptBytes.subarray(off, off + TTY_CHUNK_SIZE)));
      }
      txFrames.push(encodeTtyFrame(TTY_EOF));

      let totalTx = 0;
      for (const f of txFrames) totalTx += f.length;
      const txBuf = new Uint8Array(totalTx);
      let pos = 0;
      for (const f of txFrames) {
        txBuf.set(f, pos);
        pos += f.length;
      }

      const session = {
        id,
        script,
        attempt,
        localPort,
        state: "connecting",
        txBuf,
        txOff: 0,
        txCnt: 0,
        peerBufAlloc: 0,
        peerFwdCnt: 0,
        fwdCnt: 0,
        sentFwd: 0,
        parser: new TtyFrameParser(),
        outChunks: [],
        outBytes: 0,
        done: false,
      };
      this.sessions.set(localPort, session);
      this.sendVsock(session, VSOCK_OP_REQUEST);
    }

    flushTx(session) {
      if (session.state !== "established" || session.done) return;
      const maxPayload = Math.max(1024, this.rxMax - VSOCK_HEADER_SIZE);
      while (session.txOff < session.txBuf.length) {
        const credit = session.peerBufAlloc - ((session.txCnt - session.peerFwdCnt) >>> 0);
        if (credit <= 0) {
          this.sendVsock(session, VSOCK_OP_CREDIT_REQUEST);
          return;
        }
        const n = Math.min(session.txBuf.length - session.txOff, credit, maxPayload);
        const slice = session.txBuf.subarray(session.txOff, session.txOff + n);
        session.txOff += n;
        session.txCnt = (session.txCnt + n) >>> 0;
        this.sendVsock(session, VSOCK_OP_RW, 0, slice);
      }
    }

    finishSession(session, exitCode, extraMsg) {
      if (session.done) return;
      session.done = true;
      this.sessions.delete(session.localPort);
      try {
        this.sendVsock(session, VSOCK_OP_SHUTDOWN, VSOCK_SHUTDOWN_RCV | VSOCK_SHUTDOWN_SEND);
      } catch {}

      if (extraMsg) {
        const b = textEncoder.encode(extraMsg);
        session.outChunks.push(b);
        session.outBytes += b.length;
      }
      const header = textEncoder.encode(`\n${session.id} ${exitCode} ${session.outBytes}\n`);
      const reply = new Uint8Array(header.length + session.outBytes);
      reply.set(header, 0);
      let off = header.length;
      for (const c of session.outChunks) {
        reply.set(c, off);
        off += c.length;
      }
      __host_channel_reply(reply);
    }

    onPacket(pkt) {
      if (pkt.length < VSOCK_HEADER_SIZE) return;
      const h = decodeVsockHeader(pkt);
      const session = this.sessions.get(h.dstPort);
      if (!session || session.done) {
        if (h.op !== VSOCK_OP_RST && this.kernel) {
          const rst = encodeVsockPacket({
            srcCid: VSOCK_HOST_CID,
            dstCid: h.srcCid,
            srcPort: h.dstPort,
            dstPort: h.srcPort,
            type: VSOCK_TYPE_STREAM,
            op: VSOCK_OP_RST,
            flags: 0,
            bufAlloc: 0,
            fwdCnt: 0,
          });
          this.kernel.vsock.deliver(rst);
        }
        return;
      }

      session.peerBufAlloc = h.bufAlloc;
      session.peerFwdCnt = h.fwdCnt;

      if (h.op === VSOCK_OP_RESPONSE) {
        if (session.state === "connecting") {
          session.state = "established";
          this.flushTx(session);
        }
        return;
      }

      if (h.op === VSOCK_OP_RST) {
        if (session.state === "connecting" && session.attempt < 150) {
          // kwbox tty serve not listening yet during early boot; retry cleanly.
          this.sessions.delete(session.localPort);
          const { id, script, attempt } = session;
          setTimeout(() => this.startRequest(id, script, attempt + 1), 100);
          return;
        }
        this.finishSession(session, 125, "vsock connection reset by guest\n");
        return;
      }

      if (h.op === VSOCK_OP_CREDIT_REQUEST) {
        this.sendVsock(session, VSOCK_OP_CREDIT_UPDATE);
        this.flushTx(session);
        return;
      }

      if (h.op === VSOCK_OP_CREDIT_UPDATE) {
        this.flushTx(session);
        return;
      }

      if (h.op === VSOCK_OP_RW && h.len > 0) {
        const data = pkt.subarray(VSOCK_HEADER_SIZE, VSOCK_HEADER_SIZE + h.len);
        session.fwdCnt = (session.fwdCnt + data.length) >>> 0;
        if (((session.fwdCnt - session.sentFwd) >>> 0) >= (VSOCK_BUF_ALLOC >> 2)) {
          this.sendVsock(session, VSOCK_OP_CREDIT_UPDATE);
        }
        session.parser.push(data);
        let frame;
        while ((frame = session.parser.next()) !== undefined) {
          if (frame.type === TTY_DATA || frame.type === TTY_STDERR) {
            if (frame.payload.length > 0) {
              const copy = frame.payload.slice();
              session.outChunks.push(copy);
              session.outBytes += copy.length;
            }
          } else if (frame.type === TTY_EXIT) {
            const how = frame.payload.length >= 1 ? frame.payload[0] : 0;
            const code = frame.payload.length >= 2 ? frame.payload[1] : 0;
            const exitCode = how === 0 ? code : (128 + code);
            this.finishSession(session, exitCode);
            return;
          } else if (frame.type === TTY_ERROR) {
            const msg = textDecoder.decode(frame.payload);
            this.finishSession(session, 127, `${msg}\n`);
            return;
          } else if (frame.type === TTY_OPENED) {
            // Session opened cleanly.
          }
        }
        this.flushTx(session);
        return;
      }

      if (h.op === VSOCK_OP_SHUTDOWN) {
        if (h.flags & VSOCK_SHUTDOWN_SEND) {
          this.finishSession(session, 0);
        }
      }
    }
  }

  // -------------------------------------------------------------------------
  // Main boot flow
  // -------------------------------------------------------------------------

  const cfg = __host_get_config();
  const execBridge = new KwttyExecBridge();
  const liveJitSlots = new Set();
  let activeKernel = null;
  let activeNet = null;
  let stopping = false;

  function teardownKernel() {
    try { activeNet?.close?.(); } catch {}
    activeNet = null;
    execBridge.kernel = null;
    execBridge.sessions.clear();
    execBridge.pendingQueue.length = 0;
    const k = activeKernel;
    activeKernel = null;
    if (!k) return;
    try { k.stop(); } catch {}
    k.log = () => {};
    if (k.resumers && typeof k.resumers.values === "function") {
      for (const resume of [...k.resumers.values()]) {
        const rej = Promise.reject("stopped");
        rej.catch(() => {});
        try { resume(rej); } catch {}
      }
      k.resumers.clear();
    }
    if (k.jit && typeof k.jit.free === "function") {
      for (const slot of [...liveJitSlots]) {
        try { k.jit.free(slot); } catch {}
      }
    }
    liveJitSlots.clear();
    try { k.resumers?.clear?.(); } catch {}
    k.idleWake = null;
    k.exports = undefined;
    k.memory = undefined;
    if (typeof globalThis.gc === "function") {
      try { globalThis.gc(); } catch {}
    }
  }

  globalThis.__on_channel_data = (bytes) => {
    execBridge.onHostBytes(bytes);
  };

  globalThis.__on_host_stop = () => {
    if (stopping) return;
    stopping = true;
    __host_log("[unkernel-v8] Graceful shutdown requested...");
    const finish = () => {
      teardownKernel();
      Promise.resolve().then(() => __host_exit(0));
    };
    if (activeKernel && typeof activeKernel.requestSync === "function") {
      Promise.race([
        activeKernel.requestSync().catch(() => {}),
        new Promise((r) => setTimeout(r, 1500)),
      ]).then(finish, finish);
    } else {
      finish();
    }
  };

  async function main() {
    const t0 = performance.now();
    __host_log(`[unkernel-v8] Loading kernel wasm: ${cfg.kernelWasmPath}`);
    const mod = typeof __host_get_or_compile_kernel_wasm === "function"
      ? __host_get_or_compile_kernel_wasm(cfg.kernelWasmPath)
      : new WebAssembly.Module(__host_read_file(cfg.kernelWasmPath));
    __host_log(`[unkernel-v8] Kernel wasm ready in ${(performance.now() - t0).toFixed(1)} ms`);

    const disks = [];
    if (cfg.distroDiskPath) {
      disks.push(openFileDisk(cfg.distroDiskPath, true));
    }
    if (cfg.dataDiskPath) {
      ensureDataDiskInitialized(cfg.dataDiskPath, mod);
      disks.push(openFileDisk(cfg.dataDiskPath, false));
    }

    const netStack = cfg.enableNetwork
      ? new NetStack({
          backend: createNativeNetBackend(),
          hostLoopback: true,
          log: (m) => __host_log(`[net] ${m}`),
        })
      : undefined;
    activeNet = netStack;

    const kernel = new Kernel({
      module: mod,
      memoryMiB: cfg.memoryMiB || 512,
      memoryFallbackMiB: [768, 512, 384],
      disks,
      net: netStack,
      vsock: true,
      jit: true,
      write: (bytes) => __host_console_write(bytes),
      log: (msg) => __host_log(`[kernel] ${msg}`),
      onVsockInit: (cid, rxMax) => execBridge.onInit(cid, rxMax),
      onVsockPacket: (pkt) => execBridge.onPacket(pkt),
      onStage: (stage, detail) => {
        if (stage === "memory" && detail) {
          __host_log(`[unkernel-v8] Memory allocated: ${detail.mib} MiB (memory64=${detail.memory64})`);
        } else if (stage === "start") {
          __host_log(`[unkernel-v8] Kernel entered at ${(performance.now() - t0).toFixed(1)} ms`);
        }
      },
    });
    activeKernel = kernel;
    if (kernel.jit && typeof kernel.jit.compile === "function" && typeof kernel.jit.free === "function") {
      const origCompile = kernel.jit.compile.bind(kernel.jit);
      const origFree = kernel.jit.free.bind(kernel.jit);
      kernel.jit.compile = (ptr, len, slot, flags) => {
        const rc = origCompile(ptr, len, slot, flags);
        if (rc === 0) liveJitSlots.add(slot);
        return rc;
      };
      kernel.jit.free = (slot) => {
        liveJitSlots.delete(slot);
        return origFree(slot);
      };
    }
    execBridge.attach(kernel);

    const exit = await kernel.boot();
    __host_log(`[unkernel-v8] Kernel exited: kind=${exit.kind} code=${exit.code} reason=${exit.reason}`);
    teardownKernel();
    __host_exit(exit.code || 0);
  }

  main().catch((err) => {
    const msg = err && err.stack ? String(err.stack) : String(err);
    __host_log(`[unkernel-v8] FATAL: ${msg}`);
    __host_exit(1);
  });
})();
