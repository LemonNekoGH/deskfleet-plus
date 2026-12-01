// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Minimal Web globals shim for the embedded V8 Isolate running unkernel on iOS.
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

globalThis.crypto = {
  getRandomValues(arr) {
    __host_random_fill(arr);
    return arr;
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
  decode(buf) {
    if (!buf) return "";
    const u8 = buf instanceof Uint8Array
      ? buf
      : new Uint8Array(buf.buffer ?? buf, buf.byteOffset ?? 0, buf.byteLength ?? buf.length ?? 0);
    let out = "";
    let i = 0;
    const n = u8.length;
    while (i < n) {
      const b0 = u8[i++];
      if (b0 < 0x80) {
        out += String.fromCharCode(b0);
      } else if ((b0 & 0xe0) === 0xc0 && i < n) {
        const b1 = u8[i++];
        out += String.fromCharCode(((b0 & 0x1f) << 6) | (b1 & 0x3f));
      } else if ((b0 & 0xf0) === 0xe0 && i + 1 < n) {
        const b1 = u8[i++];
        const b2 = u8[i++];
        out += String.fromCharCode(((b0 & 0x0f) << 12) | ((b1 & 0x3f) << 6) | (b2 & 0x3f));
      } else if ((b0 & 0xf8) === 0xf0 && i + 2 < n) {
        const b1 = u8[i++];
        const b2 = u8[i++];
        const b3 = u8[i++];
        const cp = (((b0 & 0x07) << 18) | ((b1 & 0x3f) << 12) | ((b2 & 0x3f) << 6) | (b3 & 0x3f)) - 0x10000;
        if (cp >= 0 && cp <= 0xfffff) {
          out += String.fromCharCode(0xd800 + (cp >> 10), 0xdc00 + (cp & 0x3ff));
        } else {
          out += "\ufffd";
        }
      } else {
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

globalThis.AbortController = class AbortController {
  constructor() {
    this.signal = {
      aborted: false,
      reason: undefined,
      _ls: [],
      addEventListener(type, listener) {
        if (type === "abort") this._ls.push(listener);
      },
      removeEventListener(type, listener) {
        if (type === "abort") {
          const idx = this._ls.indexOf(listener);
          if (idx >= 0) this._ls.splice(idx, 1);
        }
      },
    };
  }
  abort(reason) {
    if (this.signal.aborted) return;
    this.signal.aborted = true;
    this.signal.reason = reason ?? new Error("Aborted");
    for (const fn of [...this.signal._ls]) {
      try { fn(); } catch {}
    }
  }
};
