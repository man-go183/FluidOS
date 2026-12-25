//! Inter-experience messaging: transport statics, the up-pipe write,
//! the incoming queue, and the JS-side Engine messaging API block.
//! Extracted from lib.rs (which keeps the send binding and tick dispatch).

/// Inter-experience messaging transport (supervisor-brokered).
/// Outgoing: the up-pipe handle (set by the host's run_runtime) for
/// `IX <json>` lines. Incoming: envelopes parsed by the down-pipe
/// reader thread into this queue, dispatched on the JS tick.
static IX_UP_HANDLE: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);
static IX_INCOMING: std::sync::Mutex<std::collections::VecDeque<serde_json::Value>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

/// Serializes ALL writes to the up-pipe handle (heartbeat thread in
/// the host + JS thread here). The pipe is byte-type: per Microsoft's
/// "Named Pipe Type, Read, and Wait Modes" doc, a byte pipe is an
/// undifferentiated byte stream — concurrent WriteFile calls from two
/// threads are not guaranteed to stay intact as units and can
/// interleave byte-wise, corrupting line framing on the reader side.
static UP_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Lock held across a batch of up-pipe writes (one WriteFile, or the
/// heartbeat STATS+PONG pair) so batches cannot interleave.
pub fn lock_up_write() -> std::sync::MutexGuard<'static, ()> {
    UP_WRITE_LOCK.lock().unwrap()
}

/// Host entry point: register the up-pipe handle for IX writes.
pub fn set_ix_up_handle(handle: usize) {
    *IX_UP_HANDLE.lock().unwrap() = Some(handle);
}

/// Host entry point: queue one supervisor JSON envelope (the part
/// after the `IX ` prefix) for dispatch on the next JS tick.
pub fn push_ix_incoming(line: &str) {
    match serde_json::from_str::<serde_json::Value>(line) {
        Ok(v) => IX_INCOMING.lock().unwrap().push_back(v),
        Err(_) => {
            tracing::warn!(target: "js", line_len = line.len(), preview = %line.chars().take(80).collect::<String>(), "ignoring malformed inter-experience message")
        }
    }
}

pub fn ix_write_line(json: &str) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::WriteFile;
    let handle = match *IX_UP_HANDLE.lock().unwrap() {
        Some(h) => h,
        None => return false,
    };
    // Wire format: the supervisor reader only classifies up-pipe
    // lines starting with "IX " — the prefix is part of the frame
    // and must be written here (its absence silently dropped every
    // inter-experience message; caught by reader preview warns).
    let mut buf = b"IX ".to_vec();
    buf.extend_from_slice(json.as_bytes());
    buf.push(b'\n');
    let mut written: u32 = 0;
    let _write_guard = lock_up_write();
    let ok = unsafe {
        WriteFile(
            HANDLE(handle as *mut core::ffi::c_void),
            Some(buf.as_slice()),
            Some(&mut written),
            None,
        )
        .is_ok()
    };
    tracing::debug!(target: "js", handle = handle, bytes = buf.len(), written = written, ok = ok, "ix_write_line result");
    if !ok {
        tracing::warn!(target: "js", bytes = buf.len(), "inter-experience pipe write failed; message lost");
    }
    ok
}

/// JS-side timers + event registry, installed before the user script runs.
/// Kept in JS so no `Function<'js>` values ever live in Rust structs.
/// Inter-experience API, JS-side (mirrors the timers/events block):
/// handlers, held deliveries and request correlation live here so no
/// Function values live in Rust structs. Transport is the Rust
/// binding __fluidosIxSendRaw (permission-gated). Envelopes from the
/// supervisor arrive via __fluidosIxPump (called from tick_js).
pub const IX_JS: &str = r#"
globalThis.__fluidosIxHandlers = { onMessage: null, onRequest: null };
globalThis.__fluidosIxHeld = [];
globalThis.__fluidosIxPending = new Map();
globalThis.__fluidosIxSeq = 1;
globalThis.__fluidosIxSend = function (obj) {
  globalThis.__fluidosIxSendRaw(JSON.stringify(obj));
};
globalThis.__fluidosIxLog = function (m) {
  try { Engine.log(m); } catch (e) {}
};
Engine.send = function (name, data) {
  globalThis.__fluidosIxSend({ t: 'send', to: String(name), data: data === undefined ? null : data });
};
Engine.broadcast = function (data) {
  globalThis.__fluidosIxSend({ t: 'broadcast', data: data === undefined ? null : data });
};
Engine.request = function (name, data, timeoutMs) {
  const corr = globalThis.__fluidosIxSeq++;
  const ms = (typeof timeoutMs === 'number' && timeoutMs > 0) ? timeoutMs : 10000;
  try {
    globalThis.__fluidosIxSend({ t: 'request', to: String(name), corr: corr, data: data === undefined ? null : data });
  } catch (e) {
    return Promise.reject(e);
  }
  return new Promise(function (resolve, reject) {
    const timer = setTimeout(function () {
      if (globalThis.__fluidosIxPending.delete(corr)) {
        reject(new Error('request to ' + name + ' timed out'));
      }
    }, ms);
    globalThis.__fluidosIxPending.set(corr, {
      resolve: function (v) { clearTimeout(timer); resolve(v); },
      reject: function (e) { clearTimeout(timer); reject(e); }
    });
  });
};
Engine.listExperiences = function () {
  const corr = globalThis.__fluidosIxSeq++;
  try {
    globalThis.__fluidosIxSend({ t: 'list', corr: corr });
  } catch (e) {
    return Promise.reject(e);
  }
  return new Promise(function (resolve, reject) {
    const timer = setTimeout(function () {
      if (globalThis.__fluidosIxPending.delete(corr)) {
        reject(new Error('listExperiences timed out'));
      }
    }, 10000);
    globalThis.__fluidosIxPending.set(corr, {
      resolve: function (v) { clearTimeout(timer); resolve(v); },
      reject: function (e) { clearTimeout(timer); reject(e); }
    });
  });
};
Engine.onMessage = function (fn) {
  globalThis.__fluidosIxHandlers.onMessage = fn;
  const held = globalThis.__fluidosIxHeld.splice(0, globalThis.__fluidosIxHeld.length);
  for (const env of held) {
    try { fn(env.data, env.from, env.at); }
    catch (e) { globalThis.__fluidosIxLog('onMessage handler error: ' + (e && e.message || e)); }
  }
};
Engine.onRequest = function (fn) {
  globalThis.__fluidosIxHandlers.onRequest = fn;
};
globalThis.__fluidosIxPump = function (json) {
  let batch;
  try { batch = JSON.parse(json); } catch (e) { return; }
  for (const env of batch) {
    if (env.t === 'deliver') {
      const h = globalThis.__fluidosIxHandlers.onMessage;
      if (h) {
        try { h(env.data, env.from, env.at); }
        catch (e) { globalThis.__fluidosIxLog('onMessage handler error: ' + (e && e.message || e)); }
      } else {
        globalThis.__fluidosIxHeld.push(env);
      }
    } else if (env.t === 'request') {
      const h = globalThis.__fluidosIxHandlers.onRequest;
      const reqId = env.req;
      const replyErr = function (msg) {
        try { globalThis.__fluidosIxSend({ t: 'resperr', req: reqId, error: String(msg) }); } catch (e) {}
      };
      if (!h) {
        replyErr('no request handler registered');
      } else {
        let out;
        try { out = h(env.data, env.from, env.at); }
        catch (e) { replyErr(e && e.message || e); continue; }
        if (out && typeof out.then === 'function') {
          out.then(function (v) {
            try { globalThis.__fluidosIxSend({ t: 'response', req: reqId, data: v === undefined ? null : v }); } catch (e) {}
          }, function (e) { replyErr(e && e.message || e); });
        } else {
          try { globalThis.__fluidosIxSend({ t: 'response', req: reqId, data: out === undefined ? null : out }); } catch (e) {}
        }
      }
    } else if (env.t === 'response' || env.t === 'resperr') {
      const p = globalThis.__fluidosIxPending.get(env.corr);
      if (p) {
        globalThis.__fluidosIxPending.delete(env.corr);
        if (env.t === 'response') p.resolve(env.data);
        else p.reject(new Error(env.error || 'request failed'));
      }
    }
  }
};
"#;

/// Drain all queued incoming envelopes (called from tick_js).
pub fn take_incoming() -> Vec<serde_json::Value> {
    let mut q = IX_INCOMING.lock().unwrap();
    q.drain(..).collect()
}

static IX_PUMP_MISSING_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Diagnostic: the JS pump function was not installed when a batch
/// arrived. Warns once per process so a broken install is visible
/// without spamming every tick.
pub fn warn_pump_missing_once(dropped: usize) {
    if IX_PUMP_MISSING_WARNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    tracing::warn!(target: "js", dropped = dropped, "inter-experience pump (__fluidosIxPump) missing; incoming messages dropped");
}
