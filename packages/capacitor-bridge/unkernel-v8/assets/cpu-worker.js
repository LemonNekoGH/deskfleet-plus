// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Secondary SMP CPU worker running inside a dedicated V8 Isolate thread.
// Shares WebAssembly.Memory & SharedArrayBuffers with CPU 0 via V8 ValueSerializer/Deserializer,
// runs JitHost independently, and serves direct read-only disk reads (KWBLK_F_ANY_CPU).
(function () {
  "use strict";

  const { JitHost } = globalThis.UnkernelCore;

  // Periodic GC hook for secondary CPUs (matches CPU 0 TXM CodeRange protection).
  if (typeof globalThis.gc === "function") {
    const OrigWasmModule = WebAssembly.Module;
    let compileCount = 0;
    WebAssembly.Module = new Proxy(OrigWasmModule, {
      construct(target, args) {
        compileCount++;
        if ((compileCount & 63) === 0) globalThis.gc();
        return Reflect.construct(target, args, target);
      },
    });
  }

  const ERRNO = { SUCCESS: 0, BADF: 8, INVAL: 28 };
  const CLOCK_REALTIME = 0;
  const CLOCK_THREAD_CPUTIME = 3;
  const IPI_STOP = 1 << 26;
  const STACK_DROPPED = Symbol("stack-dropped");

  const OP_READ = 0;
  const SUBMIT_DEFER = 2;
  const EIO = 5;
  const REQ_SEGS = 32;

  // ConsoleRing layout (matches unkernel js/core/console-ring.ts).
  const HEAD = 0, TAIL = 1, WAITING = 2, SPACE = 3, CLOSED = 4, LOCK = 5, BATCH = 6, BATCHES = 7, DROPPED = 8, TAKEN = 9;
  const CTL_BYTES = 64;
  const MAX_BATCHES = 16;
  const STALL_MS = 50;

  class SecondaryConsoleRing {
    constructor(buffer) {
      this.buffer = buffer;
      this.cap = buffer.byteLength - CTL_BYTES;
      this.ctl = new Int32Array(buffer, 0, CTL_BYTES / 4);
      this.words = new Int32Array(buffer, CTL_BYTES, this.cap / 4);
      this.data = new Uint8Array(buffer, CTL_BYTES, this.cap);
      this.maxRecord = this.cap >> 2;
      this.lazyBytes = this.cap >> 3;
      this.stalledAt = -1;
    }

    kick(w = Atomics.load(this.ctl, WAITING)) {
      if (w !== 0 && Atomics.compareExchange(this.ctl, WAITING, w, 0) === w) {
        Atomics.notify(this.ctl, WAITING);
      }
    }

    tryWrite(src, p, len) {
      const c = this.ctl, cap = this.cap;
      const need = 4 + ((len + 3) & ~3);
      let head = Atomics.load(c, HEAD);
      let used = 0;
      for (;;) {
        used = ((head - Atomics.load(c, TAIL)) | 0) + need;
        if (used > cap) return false;
        const was = Atomics.compareExchange(c, HEAD, head, (head + need) | 0);
        if (was === head) break;
        head = was;
      }
      const mask = cap - 1;
      const at = (head + 4) & mask;
      const first = Math.min(len, cap - at);
      this.data.set(src.subarray(p, p + first), at);
      if (len > first) this.data.set(src.subarray(p + first, p + len), 0);
      Atomics.store(this.words, (head & mask) >> 2, len);
      const w = Atomics.load(c, WAITING);
      if (w !== 0 && (w === 1 || used >= this.lazyBytes)) this.kick(w);
      return true;
    }

    take(spin = false) {
      const c = this.ctl;
      for (let i = 0; Atomics.compareExchange(c, LOCK, 0, 1) !== 0; i++) {
        if (!spin || i > 100) return null;
        Atomics.wait(c, LOCK, 1, 1);
      }
      try {
        const cap = this.cap, mask = cap - 1, words = this.words, data = this.data;
        const tail0 = Atomics.load(c, TAIL), head = Atomics.load(c, HEAD);
        let tail = tail0, total = 0;
        while (tail !== head) {
          const len = Atomics.load(words, (tail & mask) >> 2);
          if (!len) break;
          total += len;
          tail = (tail + 4 + ((len + 3) & ~3)) | 0;
        }
        if (tail === tail0) return null;
        const out = new Uint8Array(total);
        let o = 0;
        for (let cur = tail0; cur !== tail;) {
          const idx = (cur & mask) >> 2;
          const len = Atomics.load(words, idx);
          const at = (cur + 4) & mask;
          const first = Math.min(len, cap - at);
          out.set(data.subarray(at, at + first), o);
          if (len > first) out.set(data.subarray(0, len - first), o + first);
          Atomics.store(words, idx, 0);
          o += len;
          cur = (cur + 4 + ((len + 3) & ~3)) | 0;
        }
        const seq = Atomics.add(c, BATCH, 1);
        Atomics.store(c, TAIL, tail);
        if (Atomics.load(c, SPACE) > 0) Atomics.notify(c, TAIL);
        return { seq, bytes: out };
      } finally {
        Atomics.store(c, LOCK, 0);
        Atomics.notify(c, LOCK, 1);
      }
    }

    write(src, p, len, full, sink) {
      if (Atomics.load(this.ctl, CLOSED)) return len;
      for (let off = 0; off < len;) {
        const n = Math.min(len - off, this.maxRecord);
        if (!this.tryWrite(src, p + off, n)) {
          const ok = full === "wait"
            ? this._waitWrite(src, p + off, n)
            : this._takeWrite(src, p + off, n, sink, full === "post");
          if (!ok) {
            Atomics.add(this.ctl, DROPPED, len - off);
            return len - off;
          }
        }
        off += n;
      }
      return 0;
    }

    _waitWrite(src, p, len) {
      const c = this.ctl;
      Atomics.add(c, SPACE, 1);
      try {
        for (;;) {
          if (Atomics.load(c, CLOSED)) return false;
          const tail = Atomics.load(c, TAIL);
          if (this.tryWrite(src, p, len)) return true;
          this.kick();
          Atomics.wait(c, TAIL, tail, 100);
        }
      } finally {
        Atomics.sub(c, SPACE, 1);
      }
    }

    _takeWrite(src, p, len, sink, post) {
      const c = this.ctl;
      for (let idle = 0;;) {
        if (Atomics.load(c, CLOSED)) return false;
        if (this.tryWrite(src, p, len)) return true;
        if (post && Atomics.load(c, BATCHES) >= MAX_BATCHES) {
          const taken = Atomics.load(c, TAKEN);
          if (taken === this.stalledAt) return false;
          const deadline = performance.now() + STALL_MS;
          let left = STALL_MS;
          while (Atomics.load(c, TAKEN) === taken && left > 0 && !Atomics.load(c, CLOSED)) {
            Atomics.wait(c, TAKEN, taken, left);
            left = deadline - performance.now();
          }
          if (Atomics.load(c, TAKEN) === taken) {
            this.stalledAt = taken;
            return false;
          }
          continue;
        }
        const b = this.take(true);
        if (b) {
          if (post) Atomics.add(c, BATCHES, 1);
          sink(b);
          idle = 0;
          continue;
        }
        if (++idle > 200) return false;
        Atomics.wait(c, CLOSED, 0, 0.1);
      }
    }
  }

  class SecondaryDirectBlocks {
    constructor(disks = [], counters) {
      this.readers = new Map();
      this.counters = counters;
      for (const d of disks) {
        if (d.spec && d.spec.kind === "fd") {
          const fd = d.spec.fd;
          this.readers.set(d.dev, {
            size: d.size,
            read(off, views) {
              let pos = off;
              for (const v of views) {
                __host_disk_pread_into(fd, pos, v);
                pos += v.byteLength;
              }
            },
          });
        }
      }
    }

    submit(dv, u8, reqPtr, log) {
      const p = Number(reqPtr);
      const dev = dv.getUint32(p, true);
      const r = this.readers.get(dev);
      if (!r || dv.getUint32(p + 4, true) !== OP_READ) return SUBMIT_DEFER;
      const off = Number(dv.getBigUint64(p + 8, true)) * 512;
      const bytes = Number(dv.getBigUint64(p + 16, true));
      if (off + bytes > r.size) return -EIO;
      const nseg = dv.getUint32(p + 24, true);
      const views = [];
      for (let i = 0; i < nseg; i++) {
        const a = Number(dv.getBigUint64(p + REQ_SEGS + 16 * i, true));
        const l = Number(dv.getBigUint64(p + REQ_SEGS + 16 * i + 8, true));
        views.push(u8.subarray(a, a + l));
      }
      if (this.counters) {
        this.counters[0]++;
        this.counters[1] += bytes;
      }
      try {
        r.read(off, views);
      } catch (e) {
        log(`[host] block: wd${String.fromCharCode(97 + dev)} read @${off}+${bytes}: ${e?.message ?? e}`);
        return -EIO;
      }
      return 0;
    }
  }

  function never() {
    return new Promise(() => {});
  }

  function stackDropped() {
    const p = Promise.reject(STACK_DROPPED);
    p.catch(() => {});
    return p;
  }

  function dropStack(resumers, task) {
    const resume = resumers.get(task);
    if (!resume) return;
    resumers.delete(task);
    resume(stackDropped());
  }

  function yieldToEventLoop() {
    return new Promise((r) => setImmediate(r));
  }

  function postMsg(msg, bytes) {
    if (bytes) {
      __host_cpu_post(JSON.stringify(msg), bytes);
    } else {
      __host_cpu_post(JSON.stringify(msg));
    }
  }

  globalThis.__run_secondary_cpu = async function (init) {
    const { cpu, memory, module, clock } = init;
    const i32 = new Int32Array(memory.buffer);
    const dv = () => new DataView(memory.buffer);
    const u8 = () => new Uint8Array(memory.buffer);
    const ring = new SecondaryConsoleRing(init.console);
    const resumers = new Map();

    const stopCpu0 = () => {
      if (!init.irqWord0) return;
      Atomics.or(i32, init.irqWord0 >> 2, IPI_STOP);
      Atomics.notify(i32, init.irqWord0 >> 2);
    };
    const fatal = (msg) => {
      postMsg({ t: "fatal", msg: `CPU ${cpu}: ${msg}` });
      if (!init.go || Atomics.compareExchange(init.go, 0, 0, 2) !== 0) stopCpu0();
    };

    if (typeof WebAssembly.Suspending !== "function" || typeof WebAssembly.promising !== "function") {
      fatal("this thread has no JSPI");
      return;
    }
    if (!init.initFlag || Atomics.load(i32, init.initFlag >> 2) !== 2) {
      fatal(`data-segment flag at ${init.initFlag} is not 2`);
      return;
    }

    const postBatch = (b) => postMsg({ t: "out", seq: b.seq }, b.bytes);
    let exited = false;
    let retFromFork;
    const trap = (e) => {
      if (exited || e === STACK_DROPPED) return;
      exited = true;
      postMsg({ t: "trap", error: `CPU ${cpu}: ${e?.stack || e?.message || String(e)}` });
      stopCpu0();
    };

    globalThis.__stop_secondary_cpu = () => {
      if (exited) return;
      exited = true;
      for (const resume of [...resumers.values()]) {
        try { resume(stackDropped()); } catch {}
      }
      resumers.clear();
    };

    const wasi = {
      clock_time_get(id, _precision, time) {
        if (id === CLOCK_REALTIME) {
          dv().setBigUint64(time, BigInt(Date.now()) * 1000000n, true);
          return ERRNO.SUCCESS;
        }
        if (id > CLOCK_THREAD_CPUTIME) return ERRNO.INVAL;
        const ns = Math.round((performance.timeOrigin + performance.now() - (clock ? clock[0] : init.epochMs)) * 1e6);
        const v = dv();
        v.setUint32(time, ns >>> 0, true);
        v.setUint32(time + 4, Math.floor(ns / 4294967296), true);
        return ERRNO.SUCCESS;
      },
      random_get(buf, len) {
        const m = u8();
        for (let off = 0; off < len; off += 65536) {
          const n = Math.min(len - off, 65536);
          m.set(crypto.getRandomValues(new Uint8Array(n)), buf + off);
        }
        return ERRNO.SUCCESS;
      },
      fd_write(fd, iovs, n, nwritten) {
        if (fd !== 1 && fd !== 2) return ERRNO.BADF;
        const v = dv(), m = u8();
        let total = 0;
        for (let i = 0; i < n; i++) {
          const p = v.getUint32(iovs + 8 * i, true), len = v.getUint32(iovs + 8 * i + 4, true);
          if (!len) continue;
          if (fd === 1) ring.write(m, p, len, init.consoleFull, postBatch);
          else postMsg({ t: "err" }, m.slice(p, p + len));
          total += len;
        }
        v.setUint32(nwritten, total, true);
        return ERRNO.SUCCESS;
      },
      sched_yield: new WebAssembly.Suspending(() => {
        if (exited) return never();
        return yieldToEventLoop().then(() => (exited ? never() : ERRNO.SUCCESS));
      }),
      proc_exit: new WebAssembly.Suspending((code) => {
        if (!exited) {
          exited = true;
          postMsg({ t: "exit", code });
          stopCpu0();
        }
        return never();
      }),
    };

    const blocks = new SecondaryDirectBlocks(init.blocks, init.blockCounters);
    const jit = new JitHost({
      enabled: init.jit,
      memory: () => memory,
      memory64: () => init.memory64,
      mirror: init.jitMirror,
      log: (msg) => postMsg({ t: "log", msg: `CPU ${cpu}: ${msg}` }),
    });

    const unkernel = {
      wasm_init_flag: () => BigInt(init.initFlag),
      wasm_cpu_count: () => init.cpus,
      wasm_cpu_start: () => -38,
      ...jit.imports(),
      wasm_driver_block_submit: (req) => blocks.submit(dv(), u8(), req, (msg) => postMsg({ t: "log", msg: `CPU ${cpu}: ${msg}` })),
      wasm_stack_drop(task) {
        dropStack(resumers, task);
      },
      wasm_dump_stacktrace(buf, max) {
        const s = new TextEncoder().encode(new Error().stack ?? "");
        const n = Math.min(s.length, Number(max) - 1);
        u8().set(s.subarray(0, n), Number(buf));
        u8()[Number(buf) + n] = 0;
      },
      wasm_switch_to: new WebAssembly.Suspending((prev, next, isNew, prevDead) => {
        if (exited) return never();
        const parked = prevDead ? stackDropped() : new Promise((r) => resumers.set(prev, r));
        if (isNew) {
          dropStack(resumers, next);
          queueMicrotask(() => {
            retFromFork(prev, next).then(() => trap(new Error("task returned from ret_from_fork")), trap);
          });
        } else {
          const resume = resumers.get(next);
          if (!resume) {
            trap(new Error(`switch to unknown task 0x${next.toString(16)}`));
            return never();
          }
          resumers.delete(next);
          resume(prev);
        }
        return parked;
      }),
    };

    const imports = { env: { memory }, unkernel, wasi_snapshot_preview1: wasi };
    for (const imp of WebAssembly.Module.imports(module)) {
      const mod = (imports[imp.module] ??= {});
      if (imp.name in mod) continue;
      const name = `${imp.module}.${imp.name}`;
      mod[imp.name] = () => {
        fatal(`the kernel called ${name}, which only CPU 0's host serves`);
        throw new Error(`${name} called on CPU ${cpu}`);
      };
    }

    let instance;
    try {
      instance = await WebAssembly.instantiate(module, imports);
    } catch (e) {
      fatal(`instantiation failed: ${e?.message ?? e}`);
      return;
    }
    const ex = instance.exports;
    const entryName = init.resume ? "kw_secondary_resume" : "kw_secondary_entry";
    if (typeof ex[entryName] !== "function") {
      fatal(`this kernel has no ${entryName} export`);
      return;
    }
    jit.attach(ex);
    retFromFork = WebAssembly.promising(ex.ret_from_fork);
    const entry = WebAssembly.promising(ex[entryName]);
    let idle = init.idle;
    if (init.go) {
      const go = init.go;
      while (!exited && Atomics.load(go, 0) === 0) {
        const w = Atomics.waitAsync(go, 0, 0);
        if (w.async) await w.value;
      }
      if (exited) return;
      idle = new BigInt64Array(go.buffer)[1];
    }
    postMsg({ t: "running" });
    entry(idle).then(() => trap(new Error(`${entryName} returned`)), trap);
  };
})();
