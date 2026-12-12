#!/usr/bin/env node
// test-peers-audit.cjs — #4611: every webrtc-rs peer a test builds gathers on loopback, and so
// does production's session peer when a test drives it. #4631: so do the agent's tunnel peers.
//
// WHY THIS EXISTS
//
//   #4500's rule (docs/testing.md, "How tests bind"): a test binds loopback, and a webrtc-rs peer it
//   builds gathers loopback candidates only. On Windows the first bind a program makes off loopback
//   asks the person at the machine to allow it, and cargo names each test binary after a hash, so
//   every fresh build asks again. Left at its defaults, a peer also gathers on every address its host
//   has, which ties the test to that host: on one with eight addresses each peer took about 7 s to
//   gather, and a DataChannel test timed out in 9 runs of 10 (#4598).
//
//   The runtime half of the rule, scripts/test-binds-audit.ps1, watches the Windows `roomlerd --lib`
//   suite and the vendored webrtc crate's tests, never an integration test (#4550 is its extension).
//   An integration test links a `roomlerd` built without cfg(test), so no switch confines anything
//   for it: a peer it builds gathers wherever the test left it, and so does a session peer it drives.
//   This audit reads the test sources and fails a peer the test did not confine.
//
// WHAT IT READS
//
//   The test sources: agents/*/tests/**/*.rs, crates/*/tests/**/*.rs and crates/tests/src/**/*.rs
//   (that crate's tests are its lib's modules), never crates/vendored/. Comments and the text of
//   string and char literals are blanked first, so a peer named in a comment is no peer.
//
// THE RULES. A fault names the file, the line, the rule and the fix.
//
//   1. `APIBuilder::new()`: the builder is given `.with_setting_engine(E)` before it is built, and E
//      is confined. E is an engine the function calls `confine_to_loopback(&mut E)` on, or puts on a
//      vnet (`E.set_vnet(..)`) with mDNS off (`E.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled)`),
//      or E is a call to a closure of that function, or to a function of the same file, whose body
//      does one of the two. A vnet's addresses are virtual, but its mDNS socket is a real one.
//   2. `signaling::run(`: the loop's `OrgCtx`, its first argument, is given
//      `.with_rc_gather(Gather::LoopbackOnly)`, so each session peer and each tunnel answerer the
//      loop builds gathers on loopback (production's loops are given nothing, and gather on every
//      interface).
//   3. `AgentPeer::new(`: it is passed `Gather::LoopbackOnly`, or the function that calls it puts the
//      session on a vnet with mDNS off through the L0 hook (`l0::set_setting_engine_hook`).
//   4. `TunnelClientHub::new(`: the agent's tunnel client builds the offering peer of every webrtc
//      flow it drives, and a hub built with `new` gives that peer every interface. A test builds its
//      hub with `TunnelClientHub::new_with(.., Gather::LoopbackOnly)`; a `new_with(` not passed
//      `Gather::LoopbackOnly` is a fault too (#4631).
//   5. `TunnelPeer::new(`: outside tunnel-core's own tests it gathers on every interface. A tunnel
//      peer a test builds itself is `TunnelPeer::new_with(.., Gather::LoopbackOnly)`, and an answerer
//      `AgentTunnelPeer::accept_offer(.., Gather::LoopbackOnly)`; either one passed anything else is a
//      fault (#4631).
//
//   What it cannot see: a peer built through an alias or a `use` of these paths, or an engine made in
//   another file. Write a test's peers in the forms above.
//
// USAGE
//   node scripts/test-peers-audit.cjs              # audit this repository; exit 1 on a fault
//   node scripts/test-peers-audit.cjs --selftest   # plant each fault and each sound form in a
//                                                  # throwaway tree; fail unless every fault is
//                                                  # caught and every sound form passes
//   node scripts/test-peers-audit.cjs --root <dir> # audit another tree laid out the same way

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');

const REPO = path.resolve(__dirname, '..');

// The test sources under `root`: paths relative to it, with `/`, sorted.
function testSources(root) {
  const out = new Set();
  const walk = (rel) => {
    let entries;
    try {
      entries = fs.readdirSync(path.join(root, rel), { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      const r = `${rel}/${e.name}`;
      if (e.isDirectory()) walk(r);
      else if (e.isFile() && e.name.endsWith('.rs')) out.add(r);
    }
  };
  for (const top of ['agents', 'crates']) {
    let dirs;
    try {
      dirs = fs.readdirSync(path.join(root, top), { withFileTypes: true });
    } catch {
      continue;
    }
    for (const d of dirs) {
      if (!d.isDirectory() || (top === 'crates' && d.name === 'vendored')) continue;
      walk(`${top}/${d.name}/tests`);
    }
  }
  walk('crates/tests/src');
  return [...out].sort();
}

// `src` with every comment, and the text of every string and char literal, turned to spaces.
// Line ends stay, so an offset and a line number mean the same in both.
function blank(src) {
  const out = src.split('');
  const n = src.length;
  const wipe = (a, b) => {
    for (let k = a; k < b && k < n; k++) if (out[k] !== '\n' && out[k] !== '\r') out[k] = ' ';
  };
  const ident = (ch) => ch !== undefined && /[A-Za-z0-9_]/.test(ch);
  let i = 0;
  while (i < n) {
    const c = src[i];
    const d = src[i + 1];
    if (c === '/' && d === '/') {
      let j = i;
      while (j < n && src[j] !== '\n') j++;
      wipe(i, j);
      i = j;
      continue;
    }
    if (c === '/' && d === '*') {
      let depth = 1;
      let j = i + 2;
      while (j < n && depth > 0) {
        if (src[j] === '/' && src[j + 1] === '*') {
          depth++;
          j += 2;
        } else if (src[j] === '*' && src[j + 1] === '/') {
          depth--;
          j += 2;
        } else j++;
      }
      wipe(i, j);
      i = j;
      continue;
    }
    // A raw string, r"…" or r#"…"# (after a b or c too): no escapes; it ends at a quote followed
    // by as many hashes as it opened with.
    if ((c === 'r' || ((c === 'b' || c === 'c') && d === 'r')) && !ident(src[i - 1])) {
      const from = c === 'r' ? i + 1 : i + 2;
      let j = from;
      while (src[j] === '#') j++;
      if (src[j] === '"') {
        const close = `"${'#'.repeat(j - from)}`;
        const end = src.indexOf(close, j + 1);
        const stop = end < 0 ? n : end;
        wipe(j + 1, stop);
        i = end < 0 ? n : end + close.length;
        continue;
      }
    }
    if (c === '"') {
      let j = i + 1;
      while (j < n && src[j] !== '"') j += src[j] === '\\' ? 2 : 1;
      wipe(i + 1, j);
      i = j + 1;
      continue;
    }
    if (c === "'") {
      // A char literal: '\…' or one character (a surrogate pair is one). Anything else is a
      // lifetime or a label, which is code.
      if (d === '\\') {
        let j = i + 3;
        while (j < n && src[j] !== "'" && src[j] !== '\n') j++;
        wipe(i + 1, j);
        i = j + 1;
        continue;
      }
      if (d !== undefined && d !== '\n' && src[i + 2] === "'") {
        wipe(i + 1, i + 2);
        i += 3;
        continue;
      }
      const code = src.charCodeAt(i + 1);
      if (code >= 0xd800 && code <= 0xdbff && src[i + 3] === "'") {
        wipe(i + 1, i + 3);
        i += 4;
        continue;
      }
    }
    i++;
  }
  return out.join('');
}

const OPEN = '([{';
const CLOSE = ')]}';

// The offset just past the bracket that closes the one at `open`, or -1.
function closing(t, open) {
  let depth = 0;
  for (let k = open; k < t.length; k++) {
    if (OPEN.includes(t[k])) depth++;
    else if (CLOSE.includes(t[k])) {
      depth--;
      if (depth === 0) return k + 1;
    }
  }
  return -1;
}

// Where the expression that starts at `from` ends: a `;` at its own depth, or the bracket that
// closes the one it sits in.
function exprEnd(t, from) {
  let depth = 0;
  for (let k = from; k < t.length; k++) {
    if (OPEN.includes(t[k])) depth++;
    else if (CLOSE.includes(t[k])) {
      depth--;
      if (depth < 0) return k;
    } else if (t[k] === ';' && depth === 0) return k;
  }
  return t.length;
}

// The arguments between a call's parentheses, split at the commas of its own depth.
function args(inner) {
  const out = [];
  let depth = 0;
  let from = 0;
  for (let k = 0; k < inner.length; k++) {
    if (OPEN.includes(inner[k])) depth++;
    else if (CLOSE.includes(inner[k])) depth--;
    else if (inner[k] === ',' && depth === 0) {
      out.push(inner.slice(from, k));
      from = k + 1;
    }
  }
  out.push(inner.slice(from));
  return out.map((s) => s.trim()).filter(Boolean);
}

// Every `fn` with a body: its name and the offsets of its `{` and of the end of its body.
function fnItems(t) {
  const out = [];
  const re = /\bfn\s+([A-Za-z_][A-Za-z0-9_]*)/g;
  let m;
  while ((m = re.exec(t))) {
    let depth = 0;
    let body = -1;
    for (let k = re.lastIndex; k < t.length; k++) {
      const ch = t[k];
      if (ch === '(' || ch === '[') depth++;
      else if (ch === ')' || ch === ']') depth--;
      else if (depth === 0 && ch === ';') break;
      else if (depth === 0 && ch === '{') {
        body = k;
        break;
      }
    }
    if (body < 0) continue;
    const end = closing(t, body);
    out.push({ name: m[1], body, end: end < 0 ? t.length : end });
  }
  return out;
}

const esc = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
const PATH = '(?:[A-Za-z_][A-Za-z0-9_]*::)*';
const LOOPBACK_ONLY = new RegExp(`\\b${PATH}Gather::LoopbackOnly\\b`);
const MDNS_OFF = `\\s*\\(\\s*${PATH}MulticastDnsMode::Disabled\\s*\\)`;

// Does this body build a confined engine: through `confine_to_loopback`, or on a vnet with mDNS off?
function bodyConfines(body) {
  if (/\bconfine_to_loopback\s*\(/.test(body)) return true;
  return (
    /\.\s*set_vnet\s*\(/.test(body) && new RegExp(`\\.\\s*set_ice_multicast_dns_mode${MDNS_OFF}`).test(body)
  );
}

// Is the engine bound to `id` confined in `text`, the function that builds the peer up to the peer?
function identConfines(text, id) {
  const e = esc(id);
  if (new RegExp(`\\bconfine_to_loopback\\s*\\(\\s*&\\s*mut\\s+${e}\\s*\\)`).test(text)) return true;
  return (
    new RegExp(`\\b${e}\\s*\\.\\s*set_vnet\\s*\\(`).test(text) &&
    new RegExp(`\\b${e}\\s*\\.\\s*set_ice_multicast_dns_mode${MDNS_OFF}`).test(text)
  );
}

// The body of `name` as a peer's engine is made: its last `let name = …;` in `text` (a closure), or
// a `fn name` of the file. Every body found, or none.
function helperBodies(t, text, textAt, fns, name) {
  const bodies = [];
  const re = new RegExp(`\\blet\\s+(?:mut\\s+)?${esc(name)}\\s*(?::[^=;]*)?=`, 'g');
  let m;
  let last = -1;
  while ((m = re.exec(text))) last = m.index + m[0].length;
  if (last >= 0) {
    const from = textAt + last;
    bodies.push(t.slice(from, exprEnd(t, from)));
  }
  for (const f of fns) if (f.name === name) bodies.push(t.slice(f.body, f.end));
  return bodies;
}

// Is the engine expression `arg` (what `.with_setting_engine(` was given) confined?
function engineConfined(t, text, textAt, fns, arg) {
  if (/^[A-Za-z_][A-Za-z0-9_]*$/.test(arg)) {
    if (identConfines(text, arg)) return true;
    // `let engine = helper(…);`: the helper's body decides.
    const bound = new RegExp(
      `\\blet\\s+(?:mut\\s+)?${esc(arg)}\\s*(?::[^=;]*)?=\\s*${PATH}([A-Za-z_][A-Za-z0-9_]*)\\s*\\(`,
      'g'
    );
    let m;
    let helper = null;
    while ((m = bound.exec(text))) helper = m[1];
    return helper !== null && helperBodies(t, text, textAt, fns, helper).some(bodyConfines);
  }
  const call = new RegExp(`^${PATH}([A-Za-z_][A-Za-z0-9_]*)\\s*\\(`).exec(arg);
  if (call) return helperBodies(t, text, textAt, fns, call[1]).some(bodyConfines);
  return arg.startsWith('{') && bodyConfines(arg);
}

function lineStarts(src) {
  const starts = [0];
  for (let k = 0; k < src.length; k++) if (src[k] === '\n') starts.push(k + 1);
  return starts;
}

function lineOf(starts, off) {
  let lo = 0;
  let hi = starts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (starts[mid] <= off) lo = mid;
    else hi = mid - 1;
  }
  return lo + 1;
}

// One file's faults, and what it read.
function auditFile(rel, src) {
  const t = blank(src);
  const starts = lineStarts(src);
  const fns = fnItems(t);
  const faults = [];
  const seen = { peers: 0, loops: 0, sessions: 0, hubs: 0, tunnels: 0 };
  // The function an offset sits in, from its `{` up to the offset, and where that text starts.
  const upTo = (off) => {
    let best = null;
    for (const f of fns) if (f.body < off && off < f.end && (!best || f.body > best.body)) best = f;
    const at = best ? best.body : 0;
    return { text: t.slice(at, off), at, fn: best };
  };
  const fault = (off, rule, msg) => faults.push(`${rel}:${lineOf(starts, off)}: rule ${rule}: ${msg}`);
  // Is `Gather::LoopbackOnly` among the arguments of the call whose `(` is at `open`?
  const passesLoopback = (open) => {
    const close = closing(t, open);
    return LOOPBACK_ONLY.test(t.slice(open + 1, close < 0 ? t.length : close - 1));
  };

  let m;
  const builders = /\bAPIBuilder::new\s*\(\s*\)/g;
  while ((m = builders.exec(t))) {
    seen.peers++;
    const chain = t.slice(m.index, exprEnd(t, builders.lastIndex));
    const engine = /\.\s*with_setting_engine\s*\(/.exec(chain);
    if (!engine) {
      fault(
        m.index,
        1,
        'a peer built with no setting engine gathers on every interface and opens an mDNS socket. ' +
          'Give the builder .with_setting_engine(E) with E through confine_to_loopback(&mut E) ' +
          '(tunnel_core::transport::webrtc_dc), or on a vnet with mDNS off.'
      );
      continue;
    }
    const open = m.index + engine.index + engine[0].length - 1;
    const close = closing(t, open);
    const arg = t.slice(open + 1, close < 0 ? t.length : close - 1).trim();
    const { text, at } = upTo(m.index);
    if (!engineConfined(t, text, at, fns, arg)) {
      fault(
        m.index,
        1,
        `the peer's engine \`${arg.replace(/\s+/g, ' ')}\` is not confined where this audit can see it. ` +
          'Call confine_to_loopback(&mut E) on it in this function, or put it on a vnet with mDNS off, ' +
          'or make it in a closure or a function of this file that does.'
      );
    }
  }

  const loops = /\bsignaling::run\s*\(/g;
  while ((m = loops.exec(t))) {
    seen.loops++;
    const open = loops.lastIndex - 1;
    const close = closing(t, open);
    const ctx = args(t.slice(open + 1, close < 0 ? t.length : close - 1))[0] || '';
    if (!new RegExp(`\\.\\s*with_rc_gather\\s*\\(\\s*${PATH}Gather::LoopbackOnly\\s*\\)`).test(ctx)) {
      fault(
        m.index,
        2,
        'the session peers and tunnel answerers this loop builds gather on every interface. ' +
          'Give it its OrgCtx as `<ctx>.with_rc_gather(Gather::LoopbackOnly)`.'
      );
    }
  }

  const sessions = /\bAgentPeer::new\s*\(/g;
  while ((m = sessions.exec(t))) {
    seen.sessions++;
    const open = sessions.lastIndex - 1;
    const close = closing(t, open);
    if (LOOPBACK_ONLY.test(t.slice(open + 1, close < 0 ? t.length : close - 1))) continue;
    const { fn } = upTo(m.index);
    const body = fn ? t.slice(fn.body, fn.end) : t;
    const vnetHook =
      /\bset_setting_engine_hook\s*\(/.test(body) &&
      /\.\s*set_vnet\s*\(/.test(body) &&
      new RegExp(`\\.\\s*set_ice_multicast_dns_mode${MDNS_OFF}`).test(body);
    if (!vnetHook) {
      fault(
        m.index,
        3,
        'this session peer gathers on every interface. Pass it Gather::LoopbackOnly, or put the ' +
          'session on a vnet with mDNS off through l0::set_setting_engine_hook.'
      );
    }
  }

  const hubs = /\bTunnelClientHub::(new|new_with)\s*\(/g;
  while ((m = hubs.exec(t))) {
    seen.hubs++;
    if (m[1] === 'new_with' && passesLoopback(hubs.lastIndex - 1)) continue;
    fault(
      m.index,
      4,
      m[1] === 'new'
        ? 'a webrtc flow this hub drives builds its peer on every interface. ' +
            'Build the hub with TunnelClientHub::new_with(.., Gather::LoopbackOnly).'
        : 'a webrtc flow this hub drives builds its peer on every interface. Pass it Gather::LoopbackOnly.'
    );
  }

  const tunnels = /\b(TunnelPeer::new|TunnelPeer::new_with|AgentTunnelPeer::accept_offer)\s*\(/g;
  while ((m = tunnels.exec(t))) {
    seen.tunnels++;
    if (m[1] !== 'TunnelPeer::new' && passesLoopback(tunnels.lastIndex - 1)) continue;
    fault(
      m.index,
      5,
      m[1] === 'TunnelPeer::new'
        ? "outside tunnel-core's own tests this tunnel peer gathers on every interface. " +
            'Build it with TunnelPeer::new_with(.., Gather::LoopbackOnly).'
        : 'this tunnel peer gathers on every interface. Pass it Gather::LoopbackOnly.'
    );
  }
  return { faults, seen };
}

function audit(root) {
  const faults = [];
  const seen = { files: 0, peers: 0, loops: 0, sessions: 0, hubs: 0, tunnels: 0 };
  for (const rel of testSources(root)) {
    const r = auditFile(rel, fs.readFileSync(path.join(root, rel), 'utf8'));
    seen.files++;
    seen.peers += r.seen.peers;
    seen.loops += r.seen.loops;
    seen.sessions += r.seen.sessions;
    seen.hubs += r.seen.hubs;
    seen.tunnels += r.seen.tunnels;
    faults.push(...r.faults);
  }
  return { faults, seen };
}

// --selftest: each cell is a throwaway tree with one planted file. A fault must be caught under its
// rule; a sound form must pass. The first cell is #4611's planted peer.
const USE = 'use std::sync::Arc;\n';
const CELLS = [
  {
    name: 'a planted peer with no setting engine (#4611)',
    rel: 'agents/roomlerd/tests/planted.rs',
    rule: 1,
    src: `${USE}async fn pair() {\n    let api = APIBuilder::new().with_media_engine(me).build();\n}\n`,
  },
  {
    name: 'a peer whose engine keeps only an overlay filter',
    rel: 'crates/tests/src/planted_tests.rs',
    rule: 1,
    src:
      'async fn peer() {\n    let mut setting = SettingEngine::default();\n' +
      '    setting.set_ip_filter(Box::new(|ip| !is_overlay_range(ip)));\n' +
      '    let api = APIBuilder::new()\n        .with_media_engine(me)\n' +
      '        .with_setting_engine(setting)\n        .build();\n}\n',
  },
  {
    name: 'a peer on a vnet whose mDNS socket is real',
    rel: 'agents/roomlerd/tests/planted.rs',
    rule: 1,
    src:
      'async fn peer(net: Arc<Net>) {\n    let mut setting = SettingEngine::default();\n' +
      '    setting.set_vnet(Some(net));\n' +
      '    let api = APIBuilder::new().with_setting_engine(setting).build();\n}\n',
  },
  {
    name: 'two peers in one function, the second unconfined',
    rel: 'crates/tests/tests/planted.rs',
    rule: 1,
    src:
      'async fn pair() {\n    let mut a = SettingEngine::default();\n    confine_to_loopback(&mut a);\n' +
      '    let one = APIBuilder::new().with_setting_engine(a).build();\n' +
      '    let b = SettingEngine::default();\n' +
      '    let two = APIBuilder::new().with_setting_engine(b).build();\n}\n',
  },
  {
    name: 'a peer whose engine is made inline at its defaults',
    rel: 'agents/roomlerd/tests/planted.rs',
    rule: 1,
    src: 'fn peer() {\n    let api = APIBuilder::new().with_setting_engine(SettingEngine::default()).build();\n}\n',
  },
  {
    name: "an agent loop given production's OrgCtx",
    rel: 'crates/tests/src/planted_tests.rs',
    rule: 2,
    src:
      'fn spawn() {\n    tokio::spawn(signaling::run(\n' +
      '        signaling::OrgCtx::primary(TokenSlot::new(token)),\n        Delegation::Off,\n        cfg,\n    ));\n}\n',
  },
  {
    name: 'an agent loop asked for every interface',
    rel: 'crates/tests/src/planted_tests.rs',
    rule: 2,
    src: 'async fn run(ctx: OrgCtx) {\n    signaling::run(ctx.with_rc_gather(Gather::AllInterfaces), cfg).await;\n}\n',
  },
  {
    name: 'a session peer built for every interface, with no vnet',
    rel: 'agents/roomlerd/tests/planted.rs',
    rule: 3,
    src: 'async fn agent() {\n    let peer = AgentPeer::new(id, &[], tx, media_paths, Gather::AllInterfaces).await;\n}\n',
  },
  {
    name: 'a session peer on a vnet whose mDNS socket is real',
    rel: 'agents/roomlerd/tests/planted.rs',
    rule: 3,
    src:
      'async fn agent(net: Arc<Net>) {\n' +
      '    l0::set_setting_engine_hook(Some(Arc::new(move |s: &mut SettingEngine| {\n' +
      '        s.set_vnet(Some(Arc::clone(&net)));\n    })));\n' +
      '    let peer = AgentPeer::new(id, &[], tx, Gather::AllInterfaces).await;\n}\n',
  },
  {
    name: "a tunnel client hub built with production's constructor (#4631)",
    rel: 'crates/tests/src/planted_tests.rs',
    rule: 4,
    src: 'async fn agent() {\n    let hub = roomlerd::tunnel::client_mgr::TunnelClientHub::new("0.3.0-test".into());\n}\n',
  },
  {
    name: 'a tunnel client hub asked for every interface',
    rel: 'crates/tests/src/planted_tests.rs',
    rule: 4,
    src: 'fn hub() -> TunnelClientHub {\n    TunnelClientHub::new_with("test".into(), Gather::AllInterfaces)\n}\n',
  },
  {
    name: "a tunnel peer built with tunnel-core's constructor, outside its tests",
    rel: 'crates/tunnel-core/tests/planted.rs',
    rule: 5,
    src: 'async fn offer() {\n    let peer = TunnelPeer::new(vec![]).await.unwrap();\n}\n',
  },
  {
    name: 'a tunnel peer asked for every interface',
    rel: 'agents/roomler-cli/tests/planted.rs',
    rule: 5,
    src:
      'async fn offer() {\n    let peer = tunnel_core::transport::webrtc_dc::TunnelPeer::new_with(\n' +
      '        vec![],\n        Gather::AllInterfaces,\n    )\n    .await;\n}\n',
  },
  {
    name: 'a tunnel answerer asked for every interface',
    rel: 'crates/tests/src/planted_tests.rs',
    rule: 5,
    src:
      'async fn answer() {\n    let (peer, sdp) =\n' +
      '        AgentTunnelPeer::accept_offer(id, &offer, vec![], tx, reap_tx, Gather::AllInterfaces).await?;\n}\n',
  },
  {
    name: 'an engine confined in the function',
    rel: 'agents/roomlerd/tests/sound.rs',
    src:
      'async fn peer() {\n    let mut setting = SettingEngine::default();\n' +
      '    confine_to_loopback(&mut setting);\n' +
      '    let api = APIBuilder::new()\n        .with_media_engine(me)\n' +
      '        .with_setting_engine(setting)\n        .build();\n}\n',
  },
  {
    name: 'an engine from a closure that confines it',
    rel: 'agents/roomlerd/tests/sound.rs',
    src:
      'async fn pair() {\n    let loopback = || {\n        let mut setting = SettingEngine::default();\n' +
      '        confine_to_loopback(&mut setting);\n        setting\n    };\n' +
      '    let a = APIBuilder::new().with_setting_engine(loopback()).build();\n' +
      '    let b = APIBuilder::new().with_setting_engine(loopback()).build();\n}\n',
  },
  {
    name: 'an engine from a function of the file, bound first',
    rel: 'crates/tests/src/sound_tests.rs',
    src:
      'fn engine() -> SettingEngine {\n    let mut s = SettingEngine::default();\n' +
      '    tunnel_core::transport::webrtc_dc::confine_to_loopback(&mut s);\n    s\n}\n' +
      'async fn peer() {\n    let setting = engine();\n' +
      '    let api = APIBuilder::new().with_setting_engine(setting).build();\n}\n',
  },
  {
    name: 'an engine on a vnet with mDNS off',
    rel: 'agents/roomlerd/tests/sound.rs',
    src:
      'async fn peer(net: Arc<Net>) {\n    let mut setting = SettingEngine::default();\n' +
      '    setting.set_vnet(Some(net));\n' +
      '    setting.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);\n' +
      '    let api = APIBuilder::new().with_setting_engine(setting).build();\n}\n',
  },
  {
    name: 'an agent loop asked for loopback',
    rel: 'crates/tests/src/sound_tests.rs',
    src:
      'fn spawn(ctx: OrgCtx) {\n    tokio::spawn(signaling::run(\n' +
      '        ctx.with_rc_gather(tunnel_core::transport::webrtc_dc::Gather::LoopbackOnly),\n' +
      '        Delegation::Off,\n        cfg,\n    ));\n}\n',
  },
  {
    name: 'a session peer built for loopback',
    rel: 'agents/roomlerd/tests/sound.rs',
    src: 'async fn agent() {\n    let peer = AgentPeer::new(id, &[], tx, media_paths, Gather::LoopbackOnly).await;\n}\n',
  },
  {
    name: 'a session peer on a vnet with mDNS off, through the L0 hook',
    rel: 'agents/roomlerd/tests/sound.rs',
    src:
      'async fn agent(net: Arc<Net>) {\n' +
      '    l0::set_setting_engine_hook(Some(Arc::new(move |s: &mut SettingEngine| {\n' +
      '        s.set_vnet(Some(Arc::clone(&net)));\n' +
      '        s.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);\n    })));\n' +
      '    let peer = AgentPeer::new(id, &[], tx, Gather::AllInterfaces).await;\n}\n',
  },
  {
    name: 'a tunnel client hub built for loopback',
    rel: 'crates/tests/src/sound_tests.rs',
    src:
      'async fn agent() {\n    let hub = roomlerd::tunnel::client_mgr::TunnelClientHub::new_with(\n' +
      '        "0.3.0-test".into(),\n        Gather::LoopbackOnly,\n    );\n}\n',
  },
  {
    name: 'a tunnel peer built for loopback',
    rel: 'crates/tunnel-core/tests/sound.rs',
    src:
      'async fn offer() {\n' +
      '    let peer = TunnelPeer::new_with(vec![], webrtc_dc::Gather::LoopbackOnly).await.unwrap();\n}\n',
  },
  {
    name: 'a tunnel answerer built for loopback',
    rel: 'crates/tests/src/sound_tests.rs',
    src:
      'async fn answer() {\n    let (peer, sdp) = roomlerd::tunnel::peer::AgentTunnelPeer::accept_offer(\n' +
      '        id,\n        &offer,\n        vec![],\n        tx,\n        reap_tx,\n        Gather::LoopbackOnly,\n' +
      '    )\n    .await?;\n}\n',
  },
  {
    name: 'peers named in comments and strings, and one in a vendored crate',
    rel: 'agents/roomlerd/tests/sound.rs',
    extra: {
      rel: 'crates/vendored/webrtc/tests/upstream.rs',
      src: 'fn f() {\n    let api = APIBuilder::new().build();\n}\n',
    },
    src:
      '/// Built from `APIBuilder::new()`, as `signaling::run(` does.\n' +
      '/* AgentPeer::new( in a block comment /* nested */ */\n' +
      '// A hub from `TunnelClientHub::new(`, and a peer from `TunnelPeer::new(`.\n' +
      'fn f() {\n    let s = "APIBuilder::new() in a string";\n' +
      "    let r = r#\"signaling::run( in a raw string\"#;\n    let c = '\"';\n" +
      "    let l: &'static str = \"AgentPeer::new(\";\n" +
      '    let h = "TunnelClientHub::new( and TunnelPeer::new( in a string";\n}\n',
  },
];

function selftest() {
  let wrong = 0;
  for (const cell of CELLS) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'test-peers-audit-'));
    try {
      for (const f of [cell, cell.extra].filter(Boolean)) {
        fs.mkdirSync(path.dirname(path.join(root, f.rel)), { recursive: true });
        fs.writeFileSync(path.join(root, f.rel), f.src);
      }
      const { faults } = audit(root);
      if (cell.rule) {
        const hit = faults.filter((f) => f.includes(`: rule ${cell.rule}: `));
        if (hit.length === 1 && faults.length === 1) {
          console.log(`caught   ${cell.name}\n         ${hit[0]}`);
        } else {
          wrong++;
          console.log(`MISSED   ${cell.name}: expected one rule ${cell.rule} fault, read ${faults.length}`);
          for (const f of faults) console.log(`         ${f}`);
        }
      } else if (faults.length === 0) {
        console.log(`passes   ${cell.name}`);
      } else {
        wrong++;
        console.log(`REFUSED  ${cell.name}`);
        for (const f of faults) console.log(`         ${f}`);
      }
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  }
  console.log(
    wrong === 0
      ? `test-peers-audit selftest: all ${CELLS.length} cells as expected`
      : `test-peers-audit selftest: ${wrong} of ${CELLS.length} cells wrong`
  );
  return wrong === 0 ? 0 : 1;
}

function main(argv) {
  if (argv[0] === '--selftest') return selftest();
  let root = REPO;
  if (argv[0] === '--root') {
    if (!argv[1]) {
      console.error('usage: node scripts/test-peers-audit.cjs [--selftest | --root <dir>]');
      return 2;
    }
    root = path.resolve(argv[1]);
  } else if (argv.length) {
    console.error('usage: node scripts/test-peers-audit.cjs [--selftest | --root <dir>]');
    return 2;
  }
  const { faults, seen } = audit(root);
  for (const f of faults) console.log(f);
  console.log(
    `test-peers-audit: ${seen.files} test sources, ${seen.peers} peers built, ${seen.loops} agent loops run, ` +
      `${seen.sessions} session peers built, ${seen.hubs} tunnel hubs built, ${seen.tunnels} tunnel peers built; ` +
      `${faults.length} fault${faults.length === 1 ? '' : 's'}`
  );
  return faults.length ? 1 : 0;
}

process.exitCode = main(process.argv.slice(2));
