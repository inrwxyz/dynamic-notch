// Inex Island - Direct Serverless P2P Handshake Codec.
// Packs WebRTC ICE credentials, DTLS SHA-256 fingerprint, and up to 2 candidates
// into a compact alphanumeric Base62 string with CRC16 validation (IX...) while
// retaining backward decode compatibility for DN... and legacy Base32 (ISL-...) codes.

export interface P2pCandidate {
  ip: number[];
  port: number;
}

export interface P2pSdpInfo {
  ufrag: string;
  pwd: string;
  fp: Uint8Array;
  passive: boolean;
  cands: P2pCandidate[];
  host: boolean;
}

export interface P2pEncodePayload {
  type: 'offer' | 'answer';
  code: string;
  minutes?: number;
  info: P2pSdpInfo;
}

export interface P2pDecodedCode {
  type: 'offer' | 'answer';
  code: string;
  minutes: number | null;
  info: P2pSdpInfo;
}

const B32_ALPHA = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789';
const B62_ALPHA = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz';
const B64_ALPHA = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
const EPOCH_MIN = Math.floor(Date.UTC(2026, 0, 1) / 60000);
const VERSION_V4 = 2;
const VERSION_V3 = 3;
export const PREFIX = 'IX';
const LEGACY_PREFIX = 'ISL-';
const MAX_CANDS_V4 = 2;
const MAX_CANDS_V3 = 3;

export function nowMinutes(): number {
  return Math.floor(Date.now() / 60000) - EPOCH_MIN;
}

/* ---------------- Base62 (single-token alphanumeric, no punctuation) ---------------- */
function b62Enc(bytes: Uint8Array): string {
  // Prefix sentinel 0x01 preserves leading zero bytes cleanly
  let val = 1n;
  for (const b of bytes) {
    val = (val << 8n) | BigInt(b);
  }
  const chars: string[] = [];
  const base = 62n;
  while (val > 0n) {
    chars.push(B62_ALPHA[Number(val % base)]);
    val /= base;
  }
  return chars.reverse().join('');
}

function b62Dec(str: string): Uint8Array {
  let val = 0n;
  const base = 62n;
  for (const ch of str) {
    const idx = B62_ALPHA.indexOf(ch);
    if (idx < 0) throw new Error('Invalid code character.');
    val = val * base + BigInt(idx);
  }
  const out: number[] = [];
  while (val > 1n) {
    out.push(Number(val & 255n));
    val >>= 8n;
  }
  if (val !== 1n) throw new Error('Invalid code framing.');
  return Uint8Array.from(out.reverse());
}

/* ---------------- Base32 (legacy ISL- compatibility) ---------------- */
function b32Dec(str: string): Uint8Array {
  const bytes: number[] = [];
  let buf = 0;
  let bits = 0;
  for (const ch of str) {
    const v = B32_ALPHA.indexOf(ch);
    if (v < 0) continue;
    buf = (buf << 5) | v;
    bits += 5;
    if (bits >= 8) {
      bytes.push((buf >> (bits - 8)) & 255);
      bits -= 8;
    }
    buf &= (1 << bits) - 1;
  }
  return Uint8Array.from(bytes);
}

function crc16(bytes: number[] | Uint8Array): number {
  let c = 0xffff;
  for (const b of bytes) {
    c ^= b << 8;
    for (let i = 0; i < 8; i++) {
      c = (c & 0x8000) ? ((c << 1) ^ 0x1021) & 0xffff : (c << 1) & 0xffff;
    }
  }
  return c;
}

export function randomCode(): string {
  return generateSessionId();
}

function sidToBytes(code: string): number[] {
  const n = Math.imul(code.charCodeAt(0) || 0, 1) >= 0 && /^[0-9A-Za-z]{4,}$/.test(code)
    ? (() => {
        // Store 4 uppercase hex-like or hash cleanly into 3 deterministic bytes
        let h = 0;
        for (let i = 0; i < code.length; i++) h = ((h * 31) ^ code.charCodeAt(i)) & 0xffffff;
        return h;
      })()
    : 0;
  return [(n >>> 16) & 255, (n >>> 8) & 255, n & 255];
}

function bytesToHexSid(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('').toUpperCase();
}

function isUsableHostIp(ip: number[]): boolean {
  if (ip[0] === 127 || ip[0] === 0) return false;
  if (ip[0] === 169 && ip[1] === 254) return false;
  return true;
}

function isPrivateLan(ip: number[]): boolean {
  return (ip[0] === 192 && ip[1] === 168) || ip[0] === 10 || (ip[0] === 172 && ip[1] >= 16 && ip[1] <= 31);
}

export function parseSdp(sdp: string): P2pSdpInfo {
  const info: {
    ufrag: string;
    pwd: string;
    fp: Uint8Array | null;
    passive: boolean;
    cands: P2pCandidate[];
    host: boolean;
  } = { ufrag: '', pwd: '', fp: null, passive: false, cands: [], host: false };

  const srflx: Array<P2pCandidate & { key: string }> = [];
  const host: Array<P2pCandidate & { key: string }> = [];

  String(sdp).split(/\r?\n/).forEach((l) => {
    if (l.startsWith('a=ice-ufrag:') && !info.ufrag) info.ufrag = l.slice(12).trim();
    else if (l.startsWith('a=ice-pwd:') && !info.pwd) info.pwd = l.slice(10).trim();
    else if (l.startsWith('a=setup:')) info.passive = l.slice(8).trim() === 'passive';
    else if (l.startsWith('a=fingerprint:') && !info.fp) {
      const m = l.match(/^a=fingerprint:(\S+)\s+([0-9A-Fa-f:]+)/);
      if (m && m[1].toLowerCase() === 'sha-256') {
        const hex = m[2].split(':');
        if (hex.length === 32) info.fp = Uint8Array.from(hex.map((h) => parseInt(h, 16)));
      }
    } else if (l.startsWith('a=candidate:')) {
      const t = l.slice(12).trim().split(/\s+/);
      if (t.length < 8 || t[1] !== '1' || t[2].toLowerCase() !== 'udp' || t[6] !== 'typ') return;
      const ip = t[4].split('.').map(Number);
      const port = Number(t[5]);
      if (ip.length !== 4 || ip.some((n) => !(n >= 0 && n <= 255)) || !(port > 0 && port < 65536)) return;
      if (t[7] === 'host' && !isUsableHostIp(ip)) return;
      const key = `${ip.join('.')}:${port}`;
      const list = t[7] === 'srflx' ? srflx : (t[7] === 'host' ? host : null);
      if (list && !list.some((c) => c.key === key)) list.push({ ip, port, key });
    }
  });

  host.sort((a, b) => (isPrivateLan(b.ip) ? 1 : 0) - (isPrivateLan(a.ip) ? 1 : 0));
  const lanHosts = host.filter((c) => isPrivateLan(c.ip));
  let pick: Array<P2pCandidate & { key: string }>;
  if (srflx.length) {
    // Include 1 public srflx + 1 private LAN candidate so both Internet & same-Wi-Fi peers connect cleanly
    pick = lanHosts.length ? [srflx[0], lanHosts[0]] : srflx.slice(0, MAX_CANDS_V4);
  } else {
    pick = host.slice(0, MAX_CANDS_V4);
  }

  info.host = !srflx.length && host.length > 0;
  info.cands = pick.map((c) => ({ ip: c.ip, port: c.port }));
  if (!info.ufrag || !info.pwd || !info.fp) throw new Error('Could not parse WebRTC connection parameters.');
  if (!info.cands.length) throw new Error('No network address found. Check internet connection or STUN access.');
  return info as P2pSdpInfo;
}

export function toSdp(info: P2pSdpInfo, kind: 'offer' | 'answer'): string {
  const fp = Array.from(info.fp).map((b) => (b < 16 ? '0' : '') + b.toString(16).toUpperCase()).join(':');
  const lines = [
    'v=0',
    'o=- 4611731400430051336 2 IN IP4 127.0.0.1',
    's=-',
    't=0 0',
    'a=group:BUNDLE 0',
    'a=extmap-allow-mixed',
    'a=msid-semantic: WMS',
    'm=application 9 UDP/DTLS/SCTP webrtc-datachannel',
    'c=IN IP4 0.0.0.0',
  ];
  info.cands.forEach((c, i) => {
    const ip = c.ip.join('.');
    lines.push(
      info.host
        ? `a=candidate:${i + 1} 1 udp 2122260223 ${ip} ${c.port} typ host generation 0`
        : `a=candidate:${i + 1} 1 udp 1677729535 ${ip} ${c.port} typ srflx raddr 0.0.0.0 rport 0 generation 0`,
    );
  });
  lines.push(
    `a=ice-ufrag:${info.ufrag}`,
    `a=ice-pwd:${info.pwd}`,
    `a=fingerprint:sha-256 ${fp}`,
    `a=setup:${kind === 'offer' ? 'actpass' : (info.passive ? 'passive' : 'active')}`,
    'a=mid:0',
    'a=sctp-port:5000',
    'a=max-message-size:262144',
  );
  return `${lines.join('\r\n')}\r\n`;
}

const isB64 = (s: string): boolean => s.split('').every((c) => B64_ALPHA.indexOf(c) >= 0);

export function encode(payload: P2pEncodePayload): string {
  const { type, code, minutes, info } = payload;
  const isAnswer = type === 'answer';
  const compact = info.ufrag.length === 4 && info.pwd.length === 24 && isB64(info.ufrag + info.pwd);
  const n = Math.min(info.cands.length, MAX_CANDS_V4);
  const out: number[] = [];

  out.push(
    (VERSION_V4 << 6) |
    ((isAnswer ? 1 : 0) << 5) |
    ((isAnswer && info.passive ? 1 : 0) << 4) |
    ((compact ? 1 : 0) << 3) |
    (n << 1) |
    (info.host ? 1 : 0),
  );

  // 3-byte session ID (hex string 6 chars like "A1B2C3" or fallback hash of code)
  if (/^[0-9A-Fa-f]{6}$/.test(code)) {
    out.push(parseInt(code.slice(0, 2), 16), parseInt(code.slice(2, 4), 16), parseInt(code.slice(4, 6), 16));
  } else {
    out.push(...sidToBytes(code));
  }

  if (!isAnswer) {
    const m = (minutes == null ? nowMinutes() : minutes) & 0xffff;
    out.push((m >> 8) & 255, m & 255);
  }

  if (compact) {
    let buf = 0;
    let bits = 0;
    for (const ch of info.ufrag + info.pwd) {
      buf = (buf << 6) | B64_ALPHA.indexOf(ch);
      bits += 6;
      while (bits >= 8) {
        out.push((buf >> (bits - 8)) & 255);
        bits -= 8;
      }
      buf &= (1 << bits) - 1;
    }
    if (bits > 0) out.push((buf << (8 - bits)) & 255);
  } else {
    const u = Array.from(info.ufrag, (c) => c.charCodeAt(0) & 127);
    const p = Array.from(info.pwd, (c) => c.charCodeAt(0) & 127);
    out.push(u.length, ...u, p.length, ...p);
  }

  out.push(...info.fp);
  info.cands.slice(0, n).forEach((c) => out.push(...c.ip, (c.port >> 8) & 255, c.port & 255));
  const crc = crc16(out);
  out.push((crc >> 8) & 255, crc & 255);

  return PREFIX + b62Enc(Uint8Array.from(out));
}

export function generateSessionId(): string {
  const arr = new Uint8Array(3);
  if (typeof globalThis.crypto?.getRandomValues === 'function') {
    globalThis.crypto.getRandomValues(arr);
  } else {
    for (let i = 0; i < 3; i++) arr[i] = Math.floor(Math.random() * 256);
  }
  return bytesToHexSid(arr);
}

function decodeBody(bytes: Uint8Array, legacyV3: boolean): P2pDecodedCode {
  const bad = (): Error => new Error('This code is invalid, incomplete, or corrupted.');
  const minLen = legacyV3 ? 40 : 38;
  if (bytes.length < minLen) throw bad();
  const body = bytes.slice(0, bytes.length - 2);
  const crc = (bytes[bytes.length - 2] << 8) | bytes[bytes.length - 1];
  if (crc16(body) !== crc) throw bad();

  const b0 = body[0];
  const ver = b0 >> 6;
  if (legacyV3 && ver !== VERSION_V3) {
    throw new Error('This code is not compatible with Inex Island.');
  }
  if (!legacyV3 && ver !== VERSION_V4) {
    throw new Error('This code is not compatible with Inex Island.');
  }

  const isAnswer = ((b0 >> 5) & 1) === 1;
  const passive = ((b0 >> 4) & 1) === 1;
  const compact = ((b0 >> 3) & 1) === 1;
  const maxCands = legacyV3 ? MAX_CANDS_V3 : MAX_CANDS_V4;
  const n = Math.min(maxCands, (b0 >> 1) & 3);
  const hostFlag = (b0 & 1) === 1;

  let i = 1;
  let code: string;
  let minutes: number | null = null;
  if (legacyV3) {
    const sidBytes = body.slice(i, i + 5);
    i += 5;
    // Encode raw 5 bytes back cleanly via Base32 for legacy ID matching
    let s = '';
    let buf = 0;
    let bits = 0;
    for (const b of sidBytes) {
      buf = (buf << 8) | b;
      bits += 8;
      while (bits >= 5) {
        s += B32_ALPHA[(buf >> (bits - 5)) & 31];
        bits -= 5;
      }
      buf &= (1 << bits) - 1;
    }
    code = s.slice(0, 8);
    if (!isAnswer) {
      minutes = (body[i] << 16) | (body[i + 1] << 8) | body[i + 2];
      i += 3;
    }
  } else {
    code = bytesToHexSid(body.slice(i, i + 3));
    i += 3;
    if (!isAnswer) {
      const m16 = (body[i] << 8) | body[i + 1];
      i += 2;
      const cur = nowMinutes();
      const diff = (cur - m16) & 0xffff;
      minutes = cur - diff;
    }
  }

  let ufrag = '';
  let pwd = '';
  if (compact) {
    let s = '';
    let buf = 0;
    let bits = 0;
    let got = 0;
    while (got < 28 && i < body.length) {
      buf = (buf << 8) | body[i++];
      bits += 8;
      while (bits >= 6 && got < 28) {
        s += B64_ALPHA[(buf >> (bits - 6)) & 63];
        bits -= 6;
        got++;
      }
      buf &= (1 << bits) - 1;
    }
    if (got < 28) throw bad();
    ufrag = s.slice(0, 4);
    pwd = s.slice(4);
  } else {
    const ul = body[i++];
    ufrag = String.fromCharCode(...body.slice(i, i + ul));
    i += ul;
    const pl = body[i++];
    pwd = String.fromCharCode(...body.slice(i, i + pl));
    i += pl;
  }

  const fp = body.slice(i, i + 32);
  i += 32;
  const cands: P2pCandidate[] = [];
  for (let k = 0; k < n; k++) {
    cands.push({ ip: Array.from(body.slice(i, i + 4)), port: (body[i + 4] << 8) | body[i + 5] });
    i += 6;
  }
  if (i !== body.length || fp.length !== 32 || !cands.length) throw bad();

  return {
    type: isAnswer ? 'answer' : 'offer',
    code,
    minutes,
    info: { ufrag, pwd, fp, passive, cands, host: hostFlag },
  };
}

export function decode(raw: string): P2pDecodedCode {
  const trimmed = String(raw || '').trim();
  if (!trimmed) throw new Error('This code is invalid, incomplete, or corrupted.');

  // Legacy ISL- Base32 support
  const upper = trimmed.toUpperCase();
  if (upper.startsWith(LEGACY_PREFIX) || (upper.startsWith('ISL') && trimmed.includes('-'))) {
    const cleaned = upper.replace(/^ISL-?/, '').split('').filter((c) => B32_ALPHA.indexOf(c) >= 0).join('');
    return decodeBody(b32Dec(cleaned), true);
  }

  // Strip optional IX / DN prefix and all whitespace/newlines
  const noWs = trimmed.replace(/\s+/g, '');
  const stripped = noWs.replace(/^(?:IX|DN)-?/i, '');
  return decodeBody(b62Dec(stripped), false);
}
