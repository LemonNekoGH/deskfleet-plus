// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Minimal Web globals & WHATWG Streams shim for embedded V8 Isolates running unkernel on mobile.
globalThis.performance = {
  timeOrigin: Date.now(),
  now: () => __host_now_ms(),
};

globalThis.console = {
  log: (...a) => __host_log(a.map(String).join(" ")),
  info: (...a) => __host_log(a.map(String).join(" ")),
  warn: (...a) => __host_log("[warn] " + a.map(String).join(" ")),
  error: (...a) => __host_log("[error] " + a.map(String).join(" ")),
};

globalThis.DOMException = class DOMException extends Error {
  constructor(message = "", name = "Error") {
    super(String(message));
    this.name = String(name);
  }
};

globalThis.crypto = {
  getRandomValues(arr) {
    __host_random_fill(arr);
    return arr;
  },
  subtle: {
    async digest(algorithm, data) {
      const name = typeof algorithm === "string" ? algorithm : algorithm?.name;
      if (String(name || "").toUpperCase() !== "SHA-256") {
        throw new DOMException(`Unsupported digest algorithm: ${name}`, "NotSupportedError");
      }
      const bytes = data instanceof Uint8Array
        ? data
        : ArrayBuffer.isView(data)
          ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
          : new Uint8Array(data);
      const out = __host_sha256(bytes);
      return out.buffer.slice(out.byteOffset, out.byteOffset + out.byteLength);
    },
  },
};

globalThis.TextEncoder = class TextEncoder {
  encode(str = "") {
    const out = [];
    for (let i = 0; i < str.length; i++) {
      let c = str.charCodeAt(i);
      if (c >= 0xd800 && c <= 0xdbff && i + 1 < str.length) {
        const lo = str.charCodeAt(i + 1);
        if (lo >= 0xdc00 && lo <= 0xdfff) {
          i++;
          c = 0x10000 + ((c - 0xd800) << 10) + (lo - 0xdc00);
        }
      }
      if (c < 0x80) {
        out.push(c);
      } else if (c < 0x800) {
        out.push(0xc0 | (c >> 6), 0x80 | (c & 0x3f));
      } else if (c < 0x10000) {
        out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 0x3f), 0x80 | (c & 0x3f));
      } else {
        out.push(
          0xf0 | (c >> 18),
          0x80 | ((c >> 12) & 0x3f),
          0x80 | ((c >> 6) & 0x3f),
          0x80 | (c & 0x3f),
        );
      }
    }
    return new Uint8Array(out);
  }
};

globalThis.TextDecoder = class TextDecoder {
  constructor(label = "utf-8", options = {}) {
    const norm = String(label || "utf-8").trim().toLowerCase();
    this.encoding = norm === "latin1" || norm === "iso-8859-1" || norm === "windows-1252" ? "latin1" : "utf-8";
    this.fatal = !!options?.fatal;
  }
  decode(buf) {
    if (!buf) return "";
    const u8 = buf instanceof Uint8Array
      ? buf
      : new Uint8Array(buf.buffer ?? buf, buf.byteOffset ?? 0, buf.byteLength ?? buf.length ?? 0);
    if (this.encoding === "latin1") {
      let out = "";
      for (let i = 0; i < u8.length; i++) out += String.fromCharCode(u8[i]);
      return out;
    }
    let out = "";
    let i = 0;
    const n = u8.length;
    while (i < n) {
      const b0 = u8[i++];
      if (b0 < 0x80) {
        out += String.fromCharCode(b0);
      } else if ((b0 & 0xe0) === 0xc0 && i < n) {
        const b1 = u8[i++];
        const cp = ((b0 & 0x1f) << 6) | (b1 & 0x3f);
        if ((b1 & 0xc0) !== 0x80 || cp < 0x80) {
          if (this.fatal) throw new TypeError("Invalid UTF-8 sequence");
          out += "\ufffd";
        } else {
          out += String.fromCharCode(cp);
        }
      } else if ((b0 & 0xf0) === 0xe0 && i + 1 < n) {
        const b1 = u8[i++];
        const b2 = u8[i++];
        const cp = ((b0 & 0x0f) << 12) | ((b1 & 0x3f) << 6) | (b2 & 0x3f);
        if ((b1 & 0xc0) !== 0x80 || (b2 & 0xc0) !== 0x80 || cp < 0x800 || (cp >= 0xd800 && cp <= 0xdfff)) {
          if (this.fatal) throw new TypeError("Invalid UTF-8 sequence");
          out += "\ufffd";
        } else {
          out += String.fromCharCode(cp);
        }
      } else if ((b0 & 0xf8) === 0xf0 && i + 2 < n) {
        const b1 = u8[i++];
        const b2 = u8[i++];
        const b3 = u8[i++];
        const cp = (((b0 & 0x07) << 18) | ((b1 & 0x3f) << 12) | ((b2 & 0x3f) << 6) | (b3 & 0x3f)) - 0x10000;
        if ((b1 & 0xc0) !== 0x80 || (b2 & 0xc0) !== 0x80 || (b3 & 0xc0) !== 0x80 || cp < 0 || cp > 0xfffff) {
          if (this.fatal) throw new TypeError("Invalid UTF-8 sequence");
          out += "\ufffd";
        } else {
          out += String.fromCharCode(0xd800 + (cp >> 10), 0xdc00 + (cp & 0x3ff));
        }
      } else {
        if (this.fatal) throw new TypeError("Invalid UTF-8 sequence");
        out += "\ufffd";
      }
    }
    return out;
  }
};

const _timers = new Map();
let _nextTimerId = 1;

globalThis.setTimeout = (fn, ms = 0, ...args) => {
  const id = _nextTimerId++;
  _timers.set(id, { fn: () => fn(...args), interval: null });
  __host_set_timer(id, Math.max(0, Number(ms) || 0));
  return id;
};

globalThis.clearTimeout = (id) => {
  _timers.delete(id);
  __host_clear_timer(id);
};

globalThis.setInterval = (fn, ms = 0, ...args) => {
  const id = _nextTimerId++;
  const period = Math.max(1, Number(ms) || 1);
  _timers.set(id, { fn: () => fn(...args), interval: period });
  __host_set_timer(id, period);
  return id;
};

globalThis.clearInterval = (id) => {
  _timers.delete(id);
  __host_clear_timer(id);
};

globalThis.setImmediate = (fn, ...args) => globalThis.setTimeout(fn, 0, ...args);
globalThis.clearImmediate = (id) => globalThis.clearTimeout(id);

globalThis.__fire_timer = (id) => {
  const entry = _timers.get(id);
  if (!entry) return;
  if (entry.interval === null) {
    _timers.delete(id);
  } else {
    __host_set_timer(id, entry.interval);
  }
  entry.fn();
};

globalThis.queueMicrotask = (fn) => Promise.resolve().then(fn);

class AbortSignalImpl {
  constructor() {
    this.aborted = false;
    this.reason = undefined;
    this._ls = [];
  }
  addEventListener(type, listener, opts) {
    if (type !== "abort" || typeof listener !== "function") return;
    if (opts && opts.once) {
      const wrapped = (...a) => {
        this.removeEventListener("abort", wrapped);
        listener(...a);
      };
      this._ls.push(wrapped);
    } else {
      this._ls.push(listener);
    }
  }
  removeEventListener(type, listener) {
    if (type !== "abort") return;
    const idx = this._ls.indexOf(listener);
    if (idx >= 0) this._ls.splice(idx, 1);
  }
  throwIfAborted() {
    if (this.aborted) throw this.reason;
  }
  _trigger(reason) {
    if (this.aborted) return;
    this.aborted = true;
    this.reason = reason !== undefined ? reason : new DOMException("The operation was aborted.", "AbortError");
    for (const fn of [...this._ls]) {
      try { fn({ type: "abort", target: this }); } catch {}
    }
    this._ls.length = 0;
  }
  static abort(reason) {
    const s = new AbortSignalImpl();
    s._trigger(reason);
    return s;
  }
  static timeout(ms) {
    const s = new AbortSignalImpl();
    setTimeout(() => s._trigger(new DOMException("The operation timed out.", "TimeoutError")), ms);
    return s;
  }
  static any(signals) {
    const out = new AbortSignalImpl();
    for (const sig of signals) {
      if (!sig) continue;
      if (sig.aborted) {
        out._trigger(sig.reason);
        return out;
      }
    }
    for (const sig of signals) {
      if (!sig) continue;
      sig.addEventListener("abort", () => out._trigger(sig.reason), { once: true });
    }
    return out;
  }
}

globalThis.AbortSignal = AbortSignalImpl;
globalThis.AbortController = class AbortController {
  constructor() {
    this.signal = new AbortSignalImpl();
  }
  abort(reason) {
    this.signal._trigger(reason);
  }
};

globalThis.MessageChannel = class MessageChannel {
  constructor() {
    const p1 = { onmessage: null, postMessage: (d) => setImmediate(() => p2.onmessage?.({ data: d })), close() {}, unref() {} };
    const p2 = { onmessage: null, postMessage: (d) => setImmediate(() => p1.onmessage?.({ data: d })), close() {}, unref() {} };
    this.port1 = p1;
    this.port2 = p2;
  }
};

// Minimal WHATWG ReadableStream & WritableStream sufficient for unkernel's VsockHost,
// tty (spawnPty/execSubprocess/connectGuest), 9p MountTable, and CommandTable.
globalThis.ReadableStream = class ReadableStream {
  constructor(source = {}, strategy = {}) {
    this._source = source || {};
    this._hwm = strategy?.highWaterMark !== undefined ? Number(strategy.highWaterMark) : 1;
    this._sizeFn = typeof strategy?.size === "function" ? strategy.size : () => 1;
    this._queue = [];
    this._queueSize = 0;
    this._state = "readable"; // readable | closed | errored
    this._storedError = undefined;
    this._reader = null;
    this._readReqs = [];
    this._pulling = false;
    this._pullAgain = false;
    this._enqueuedCount = 0;
    this._started = false;
    this._closeRequested = false;

    const stream = this;
    const controller = {
      get desiredSize() {
        if (stream._state === "errored") return null;
        if (stream._state === "closed" || stream._closeRequested) return 0;
        return stream._hwm - stream._queueSize;
      },
      enqueue: (chunk) => {
        if (this._state !== "readable" || this._closeRequested) return;
        this._enqueuedCount++;
        if (this._readReqs.length > 0) {
          const req = this._readReqs.shift();
          req.resolve({ value: chunk, done: false });
        } else {
          const sz = Number(this._sizeFn(chunk)) || 1;
          this._queue.push({ chunk, sz });
          this._queueSize += sz;
        }
        this._maybePull();
      },
      close: () => {
        if (this._state !== "readable" || this._closeRequested) return;
        this._closeRequested = true;
        if (this._queue.length === 0) {
          this._finishClose();
        }
      },
      error: (err) => {
        if (this._state !== "readable") return;
        this._state = "errored";
        this._storedError = err;
        this._queue.length = 0;
        this._queueSize = 0;
        const reqs = this._readReqs.splice(0);
        for (const r of reqs) r.reject(err);
        if (this._reader) this._reader._rejectClosed(err);
      },
    };
    this._controller = controller;

    Promise.resolve(this._source.start?.(controller)).then(
      () => {
        this._started = true;
        this._maybePull();
      },
      (err) => controller.error(err),
    );
  }

  _finishClose() {
    if (this._state !== "readable") return;
    this._state = "closed";
    const reqs = this._readReqs.splice(0);
    for (const r of reqs) r.resolve({ value: undefined, done: true });
    if (this._reader) this._reader._resolveClosed();
  }

  _shouldPull() {
    if (this._state !== "readable" || this._closeRequested || !this._started) return false;
    if (typeof this._source.pull !== "function") return false;
    if (this._readReqs.length > 0 && this._queue.length === 0) return true;
    return this._hwm - this._queueSize > 0;
  }

  _maybePull() {
    if (!this._shouldPull()) return;
    if (this._pulling) {
      this._pullAgain = true;
      return;
    }
    this._pulling = true;
    const beforeEnqueued = this._enqueuedCount;
    Promise.resolve()
      .then(() => this._source.pull(this._controller))
      .then(
        () => {
          this._pulling = false;
          const again = this._pullAgain;
          this._pullAgain = false;
          // Only re-pull immediately if pullAgain was requested or pull() synchronously/asynchronously
          // produced data; if pull() produced nothing, wait for the async source to call enqueue().
          if (again || this._enqueuedCount > beforeEnqueued) {
            this._maybePull();
          }
        },
        (err) => {
          this._pulling = false;
          this._controller.error(err);
        },
      );
  }

  get locked() {
    return this._reader !== null;
  }

  getReader() {
    if (this._reader) throw new TypeError("ReadableStream is locked");
    const stream = this;
    let resolveClosed, rejectClosed;
    const closed = new Promise((res, rej) => {
      resolveClosed = res;
      rejectClosed = rej;
    });
    closed.catch(() => {});
    const reader = {
      closed,
      _resolveClosed: () => resolveClosed?.(),
      _rejectClosed: (e) => rejectClosed?.(e),
      read() {
        if (stream._reader !== reader) {
          return Promise.reject(new TypeError("Reader lock released"));
        }
        if (stream._queue.length > 0) {
          const item = stream._queue.shift();
          stream._queueSize -= item.sz;
          if (stream._closeRequested && stream._queue.length === 0) {
            stream._finishClose();
          } else {
            stream._maybePull();
          }
          return Promise.resolve({ value: item.chunk, done: false });
        }
        if (stream._state === "closed") {
          return Promise.resolve({ value: undefined, done: true });
        }
        if (stream._state === "errored") {
          return Promise.reject(stream._storedError);
        }
        return new Promise((resolve, reject) => {
          stream._readReqs.push({ resolve, reject });
          stream._maybePull();
        });
      },
      cancel(reason) {
        if (stream._reader !== reader) {
          return Promise.reject(new TypeError("Reader lock released"));
        }
        return stream._cancelInternal(reason);
      },
      releaseLock() {
        if (stream._reader === reader) {
          stream._reader = null;
        }
      },
    };
    this._reader = reader;
    if (this._state === "closed") resolveClosed();
    else if (this._state === "errored") rejectClosed(this._storedError);
    return reader;
  }

  _cancelInternal(reason) {
    if (this._state === "closed") return Promise.resolve();
    if (this._state === "errored") return Promise.reject(this._storedError);
    this._queue.length = 0;
    this._queueSize = 0;
    this._finishClose();
    return Promise.resolve(this._source.cancel?.(reason)).then(() => undefined);
  }

  cancel(reason) {
    if (this._reader) return Promise.reject(new TypeError("ReadableStream is locked"));
    return this._cancelInternal(reason);
  }

  async pipeTo(dest, options = {}) {
    const reader = this.getReader();
    const writer = dest.getWriter();
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) {
          if (!options.preventClose) await writer.close();
          break;
        }
        await writer.write(value);
      }
    } catch (err) {
      if (!options.preventAbort) await writer.abort(err).catch(() => {});
      if (!options.preventCancel) await reader.cancel(err).catch(() => {});
      throw err;
    } finally {
      reader.releaseLock();
      writer.releaseLock();
    }
  }

  async *[Symbol.asyncIterator]() {
    const reader = this.getReader();
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) return;
        yield value;
      }
    } finally {
      reader.releaseLock();
    }
  }
};

globalThis.WritableStream = class WritableStream {
  constructor(sink = {}) {
    this._sink = sink || {};
    this._state = "writable"; // writable | closed | errored
    this._storedError = undefined;
    this._writer = null;
    this._abortCtrl = new AbortController();
    this._controller = {
      signal: this._abortCtrl.signal,
      error: (err) => {
        if (this._state !== "writable") return;
        this._state = "errored";
        this._storedError = err;
        this._abortCtrl.abort(err);
        if (this._writer) this._writer._rejectClosed(err);
      },
    };
    this._chain = Promise.resolve(this._sink.start?.(this._controller)).catch((err) => {
      this._controller.error(err);
    });
  }

  get locked() {
    return this._writer !== null;
  }

  getWriter() {
    if (this._writer) throw new TypeError("WritableStream is locked");
    const stream = this;
    let resolveClosed, rejectClosed;
    const closed = new Promise((res, rej) => {
      resolveClosed = res;
      rejectClosed = rej;
    });
    closed.catch(() => {});
    const writer = {
      closed,
      get desiredSize() {
        if (stream._state === "errored") return null;
        if (stream._state === "closed") return 0;
        return 1;
      },
      get ready() {
        return stream._state === "errored" ? Promise.reject(stream._storedError) : Promise.resolve();
      },
      _resolveClosed: () => resolveClosed?.(),
      _rejectClosed: (e) => rejectClosed?.(e),
      write(chunk) {
        if (stream._writer !== writer) return Promise.reject(new TypeError("Writer lock released"));
        if (stream._state === "errored") return Promise.reject(stream._storedError);
        if (stream._state === "closed") return Promise.reject(new TypeError("WritableStream is closed"));
        const p = stream._chain.then(() => {
          if (stream._state !== "writable") throw stream._storedError || new TypeError("WritableStream not writable");
          return stream._sink.write?.(chunk, stream._controller);
        });
        stream._chain = p.catch((err) => {
          stream._controller.error(err);
        });
        return p;
      },
      close() {
        if (stream._writer !== writer) return Promise.reject(new TypeError("Writer lock released"));
        if (stream._state === "closed") return Promise.resolve();
        if (stream._state === "errored") return Promise.reject(stream._storedError);
        const p = stream._chain.then(async () => {
          if (stream._state !== "writable") return;
          await stream._sink.close?.();
          stream._state = "closed";
          writer._resolveClosed();
        });
        stream._chain = p.catch((err) => {
          stream._controller.error(err);
        });
        return p;
      },
      abort(reason) {
        if (stream._writer !== writer) return Promise.reject(new TypeError("Writer lock released"));
        return stream._abortInternal(reason);
      },
      releaseLock() {
        if (stream._writer === writer) stream._writer = null;
      },
    };
    this._writer = writer;
    if (this._state === "closed") resolveClosed();
    else if (this._state === "errored") rejectClosed(this._storedError);
    return writer;
  }

  _abortInternal(reason) {
    if (this._state === "closed") return Promise.resolve();
    this._state = "errored";
    this._storedError = reason;
    this._abortCtrl.abort(reason);
    if (this._writer) this._writer._rejectClosed(reason);
    return Promise.resolve(this._sink.abort?.(reason)).then(() => undefined);
  }

  abort(reason) {
    if (this._writer) return Promise.reject(new TypeError("WritableStream is locked"));
    return this._abortInternal(reason);
  }

  close() {
    const w = this.getWriter();
    return w.close().finally(() => w.releaseLock());
  }
};

globalThis.URL = class URL {
  constructor(input, base) {
    let raw = String(input);
    if (base !== undefined && !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(raw)) {
      const b = String(base);
      const m = b.match(/^([a-zA-Z][a-zA-Z0-9+.-]*:\/\/[^/?#]*)/);
      if (m) raw = m[1] + (raw.startsWith("/") ? raw : "/" + raw);
    }
    const m = raw.match(/^([a-zA-Z][a-zA-Z0-9+.-]*:)(?:\/\/([^/?#]*))?([^?#]*)(\?[^#]*)?(#.*)?$/);
    if (!m) throw new TypeError(`Invalid URL: ${raw}`);
    this.protocol = m[1].toLowerCase();
    this.host = m[2] || "";
    const colon = this.host.lastIndexOf(":");
    if (colon >= 0) {
      this.hostname = this.host.slice(0, colon);
      this.port = this.host.slice(colon + 1);
    } else {
      this.hostname = this.host;
      this.port = "";
    }
    this.pathname = m[3] || "/";
    this.search = m[4] || "";
    this.hash = m[5] || "";
    this.origin = this.host ? `${this.protocol}//${this.host}` : "null";
    this.href = `${this.protocol}${this.host ? "//" + this.host : ""}${this.pathname}${this.search}${this.hash}`;
  }
  toString() { return this.href; }
};

globalThis.Headers = class Headers {
  constructor(init) {
    this._map = new Map();
    if (init instanceof Headers) {
      for (const [k, v] of init._map) this._map.set(k, v);
    } else if (Array.isArray(init)) {
      for (const [k, v] of init) this.append(k, v);
    } else if (init && typeof init === "object") {
      for (const [k, v] of Object.entries(init)) this.set(k, v);
    }
  }
  get(name) { return this._map.get(String(name).toLowerCase()) ?? null; }
  has(name) { return this._map.has(String(name).toLowerCase()); }
  set(name, value) { this._map.set(String(name).toLowerCase(), String(value)); }
  append(name, value) {
    const k = String(name).toLowerCase();
    const prev = this._map.get(k);
    this._map.set(k, prev ? `${prev}, ${value}` : String(value));
  }
  delete(name) { this._map.delete(String(name).toLowerCase()); }
  entries() { return this._map.entries(); }
  [Symbol.iterator]() { return this._map.entries(); }
  forEach(fn) { for (const [k, v] of this._map) fn(v, k, this); }
};

globalThis.Response = class Response {
  constructor(body = null, init = {}) {
    this.status = init.status ?? 200;
    this.statusText = init.statusText ?? "";
    this.ok = this.status >= 200 && this.status < 300;
    this.headers = new Headers(init.headers);
    this.body = body instanceof ReadableStream ? body : null;
    this._rawBody = body;
  }
  async bytes() {
    if (this.body) {
      const reader = this.body.getReader();
      const chunks = [];
      let total = 0;
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        const u8 = value instanceof Uint8Array ? value : new TextEncoder().encode(String(value));
        chunks.push(u8);
        total += u8.length;
      }
      const out = new Uint8Array(total);
      let off = 0;
      for (const c of chunks) { out.set(c, off); off += c.length; }
      return out;
    }
    if (this._rawBody instanceof Uint8Array) return this._rawBody;
    if (this._rawBody == null) return new Uint8Array(0);
    return new TextEncoder().encode(String(this._rawBody));
  }
  async arrayBuffer() { const b = await this.bytes(); return b.buffer.slice(b.byteOffset, b.byteOffset + b.byteLength); }
  async text() { return new TextDecoder().decode(await this.bytes()); }
  async json() { return JSON.parse(await this.text()); }
};
